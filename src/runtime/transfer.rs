//! Moving one file into or out of a running container (ADR-0076 §8, docs/architecture.md §14
//! "File transfer").
//!
//! [`ContainerRuntime::download`] yields a [`Download`]: the file's name, its size and its bytes
//! as a stream read from podman's archive as the caller reads it. [`ContainerRuntime::upload`]
//! sends an [`Upload`], a file on disk, as a one-entry tar stream. Neither holds the file in
//! memory, and neither needs `sh` in the image. [`ContainerRuntime::volume_at`] says whether a
//! path is in one of the container's volumes or in its layer, which a redeploy discards.
//!
//! This module holds what needs no podman: the paths and names a transfer accepts, the refusals
//! ([`TransferRefusal`]), reading the one regular file out of podman's tar stream
//! ([`TarReader`]) and framing an upload as a tar stream ([`UploadArchive`]).
//!
//! [`ContainerRuntime::download`]: super::ContainerRuntime::download
//! [`ContainerRuntime::upload`]: super::ContainerRuntime::upload
//! [`ContainerRuntime::volume_at`]: super::ContainerRuntime::volume_at

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::str::FromStr;
use std::task::{Context, Poll};

use bytes::{Bytes, BytesMut};
use futures_util::stream::{self, BoxStream};
use futures_util::{Stream, StreamExt};

use super::{Operation, RuntimeError};

/// An absolute path in a container, as the operator names a file to download or the directory
/// an upload goes to: no `.` or `..` segments and no NUL. Repeated and trailing slashes are
/// dropped, so `/data//dump/` is `/data/dump`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TransferPath(String);

impl TransferPath {
    /// The file `name` in this directory.
    pub fn join(&self, name: &FileName) -> Self {
        if self.0 == "/" {
            Self(format!("/{name}"))
        } else {
            Self(format!("{}/{name}", self.0))
        }
    }

    /// The volume among `volumes` that this path is in: the one mounted deepest at or above it.
    pub(super) fn volume_in(
        &self,
        volumes: impl IntoIterator<Item = MountedVolume>,
    ) -> Option<MountedVolume> {
        volumes
            .into_iter()
            .filter(|volume| self.is_within(&volume.target))
            .max_by_key(|volume| volume.target.trim_end_matches('/').len())
    }

    /// Whether this path is `base` or below it; `base` is an absolute path as podman reports a
    /// mount's destination.
    pub(super) fn is_within(&self, base: &str) -> bool {
        let base = base.trim_end_matches('/');
        base.is_empty()
            || self.0 == base
            || self
                .0
                .strip_prefix(base)
                .is_some_and(|rest| rest.starts_with('/'))
    }
}

impl FromStr for TransferPath {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if !s.starts_with('/') {
            return Err(format!("`{}` is not an absolute path", s.escape_debug()));
        }
        if s.contains('\0') {
            return Err("a path cannot contain a NUL character".to_owned());
        }
        let segments: Vec<&str> = s.split('/').filter(|segment| !segment.is_empty()).collect();
        if segments
            .iter()
            .any(|segment| matches!(*segment, "." | ".."))
        {
            return Err(format!(
                "`{}` has a `.` or `..` segment; give the path without them",
                s.escape_debug()
            ));
        }
        Ok(Self(format!("/{}", segments.join("/"))))
    }
}

impl AsRef<str> for TransferPath {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TransferPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The name an uploaded file gets in its directory: one path segment, not `.` or `..`, without
/// `/` or NUL, at most 255 bytes (Linux's `NAME_MAX`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FileName(String);

impl FileName {
    /// Linux's `NAME_MAX`.
    const MAX_BYTES: usize = 255;
}

impl FromStr for FileName {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "" => Err("a file name cannot be empty".to_owned()),
            "." | ".." => Err(format!("`{s}` is not a file name")),
            _ if s.contains('/') => Err(format!(
                "`{}` is not a file name: it contains `/`",
                s.escape_debug()
            )),
            _ if s.contains('\0') => Err("a file name cannot contain a NUL character".to_owned()),
            _ if s.len() > Self::MAX_BYTES => Err(format!(
                "a file name can be at most {} bytes long",
                Self::MAX_BYTES
            )),
            _ => Ok(Self(s.to_owned())),
        }
    }
}

impl AsRef<str> for FileName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for FileName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A file to put into a container: `source` on the host (the web layer's spooled upload) becomes
/// `name` in `dir`, owned by the container's user with mode `0644`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upload {
    /// The file to send. It is read as it is sent and must not change meanwhile.
    pub source: PathBuf,
    /// The directory in the container; missing directories are created, owned by the
    /// container's user.
    pub dir: TransferPath,
    pub name: FileName,
    /// Whether an existing file of that name is replaced; without it, it is
    /// [`TransferRefusal::Exists`].
    pub overwrite: bool,
}

/// What [`ContainerRuntime::upload`](super::ContainerRuntime::upload) wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Uploaded {
    /// The file's path in the container: the upload's `dir` joined with its `name`.
    pub path: TransferPath,
    /// Its size in bytes.
    pub size: u64,
    /// Whether a file was there before and was replaced.
    pub replaced: bool,
}

/// One regular file being read out of a container.
#[derive(Debug)]
#[allow(dead_code, reason = "the file transfer pages (Bears nqr.by) read it")]
pub struct Download {
    /// The file's name: the last segment of the path asked for, also for a symbolic link (whose
    /// target's content it carries).
    pub name: String,
    /// Its size in bytes: exactly what [`Self::body`] yields when it does not fail.
    pub size: u64,
    pub body: DownloadBody,
}

/// A download's bytes, read from podman as they are polled, so a slow reader slows the transfer
/// instead of buffering it. An error ends it; one after the last byte means podman's archive
/// held more than the one file.
pub struct DownloadBody(BoxStream<'static, Result<Bytes, RuntimeError>>);

impl DownloadBody {
    pub(super) fn new(stream: BoxStream<'static, Result<Bytes, RuntimeError>>) -> Self {
        Self(stream)
    }
}

impl Stream for DownloadBody {
    type Item = Result<Bytes, RuntimeError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.as_mut().poll_next(cx)
    }
}

impl fmt::Debug for DownloadBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DownloadBody")
    }
}

/// A named volume mounted into a container, as its inspect lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountedVolume {
    /// The podman volume's name: `hoster-<stack>-<volume>` for a stack's volume, a generated id
    /// for an image's anonymous `VOLUME`.
    pub name: String,
    /// Where it is mounted in the container.
    pub target: String,
}

/// Why a transfer was refused, about the path in the container. The messages name container
/// paths only.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransferRefusal {
    /// Nothing is at the path, or only a symbolic link to nothing.
    #[error("there is no file at `{path}`")]
    Missing { path: String },
    /// A download of a directory, or an upload over one.
    #[error("`{path}` is a directory")]
    Directory { path: String },
    /// A download of a device, pipe or socket.
    #[error("`{path}` is not a regular file")]
    NotRegular { path: String },
    /// An upload whose directory is a file, or a symbolic link to nothing.
    #[error("`{path}` is not a directory")]
    NotDirectory { path: String },
    /// An upload over an existing file without overwrite.
    #[error("`{path}` already exists")]
    Exists { path: String },
    /// Podman refused the upload; `reason` is its reason, reduced as ADR-0057's uploads reduce
    /// it (container paths only).
    #[error("podman refused to write `{path}`: {reason}")]
    Rejected { path: String, reason: String },
}

/// Reads the one regular file out of podman's archive of a path (`GET …/archive`), as a stream.
pub(super) struct TarReader<S> {
    inner: S,
    /// Bytes read from `inner` and not yet used.
    pending: Bytes,
    /// The path asked for, for messages.
    path: TransferPath,
}

impl<S> TarReader<S>
where
    S: Stream<Item = Result<Bytes, RuntimeError>> + Send + Unpin + 'static,
{
    /// A tar block.
    const BLOCK: usize = 512;
    /// The most a header extension (PAX records, a GNU long name) may hold.
    const MAX_EXTENSION: u64 = 1 << 20;

    /// Reads the archive up to the first file's content: its header extensions and header.
    /// A directory or anything else but a regular file is refused.
    pub async fn open(inner: S, path: TransferPath) -> Result<Download, RuntimeError> {
        let mut reader = Self {
            inner,
            pending: Bytes::new(),
            path,
        };
        let mut long_name: Option<Vec<u8>> = None;
        let mut pax_size: Option<u64> = None;
        loop {
            let block = reader
                .exact(Self::BLOCK)
                .await?
                .ok_or_else(|| reader.malformed("is empty"))?;
            if block.iter().all(|&b| b == 0) {
                return Err(reader.malformed("holds no file"));
            }
            let header = tar::Header::from_byte_slice(&block);
            if !Self::checksum_ok(header) {
                return Err(reader.malformed("has a corrupt header"));
            }
            let size = header
                .entry_size()
                .map_err(|err| reader.malformed(&format!("has an unreadable size: {err}")))?;
            let kind = header.entry_type();
            match kind {
                tar::EntryType::XHeader => {
                    let data = reader.extension(size).await?;
                    for extension in tar::PaxExtensions::new(&data) {
                        let extension = extension.map_err(|err| {
                            reader.malformed(&format!("has unreadable PAX records: {err}"))
                        })?;
                        match extension.key_bytes() {
                            b"path" => long_name = Some(extension.value_bytes().to_vec()),
                            b"size" => {
                                let value = extension.value().ok().and_then(|v| v.parse().ok());
                                pax_size = Some(value.ok_or_else(|| {
                                    reader.malformed("has an unreadable PAX size")
                                })?);
                            }
                            _ => {}
                        }
                    }
                }
                tar::EntryType::GNULongName => {
                    let mut data = reader.extension(size).await?.to_vec();
                    while data.last() == Some(&0) {
                        data.pop();
                    }
                    long_name = Some(data);
                }
                tar::EntryType::XGlobalHeader | tar::EntryType::GNULongLink => {
                    reader.extension(size).await?;
                }
                tar::EntryType::Regular | tar::EntryType::Continuous => {
                    let raw = long_name.unwrap_or_else(|| header.path_bytes().into_owned());
                    let name = String::from_utf8_lossy(&raw)
                        .trim_end_matches('/')
                        .rsplit('/')
                        .next()
                        .unwrap_or_default()
                        .to_owned();
                    if name.is_empty() {
                        return Err(reader.malformed("names no file"));
                    }
                    let size = pax_size.unwrap_or(size);
                    return Ok(Download {
                        name,
                        size,
                        body: reader.body(size),
                    });
                }
                tar::EntryType::Directory => {
                    return Err(TransferRefusal::Directory {
                        path: reader.path.to_string(),
                    }
                    .into());
                }
                _ => {
                    return Err(TransferRefusal::NotRegular {
                        path: reader.path.to_string(),
                    }
                    .into());
                }
            }
        }
    }

    /// The file's `size` bytes as they arrive, then a check that the archive ends there.
    fn body(self, size: u64) -> DownloadBody {
        let stream = stream::try_unfold((self, size), move |(mut reader, left)| async move {
            if left == 0 {
                reader.finish(size).await?;
                return Ok(None);
            }
            let Some(mut chunk) = reader.chunk().await? else {
                return Err(reader.malformed("ends before the file does"));
            };
            if chunk.len() as u64 > left {
                // `left` is below the chunk's length, so it fits in a usize.
                reader.pending = chunk.split_off(left as usize);
            }
            let left = left - chunk.len() as u64;
            Ok(Some((chunk, (reader, left))))
        });
        DownloadBody::new(stream.boxed())
    }

    /// Reads the padding after the file and checks that no other entry follows.
    async fn finish(&mut self, size: u64) -> Result<(), RuntimeError> {
        let padding = Self::padding(size);
        if padding > 0 && self.exact(padding).await?.is_none() {
            return Err(self.malformed("ends before the file's padding"));
        }
        match self.exact(Self::BLOCK).await? {
            // podman ends an archive with zero blocks; a stream that simply ends is read as one.
            None => Ok(()),
            Some(block) if block.iter().all(|&b| b == 0) => Ok(()),
            Some(_) => Err(self.malformed("holds more than one entry")),
        }
    }

    /// The content of a header extension of `size` bytes, and its padding.
    async fn extension(&mut self, size: u64) -> Result<Bytes, RuntimeError> {
        if size > Self::MAX_EXTENSION {
            return Err(self.malformed("has an oversized header extension"));
        }
        // At most MAX_EXTENSION, so it fits in a usize.
        let padded = size as usize + Self::padding(size);
        let mut data = self
            .exact(padded)
            .await?
            .ok_or_else(|| self.malformed("ends inside a header extension"))?;
        data.truncate(size as usize);
        Ok(data)
    }

    /// The next bytes: what is pending, else the next non-empty chunk; `None` at the end.
    async fn chunk(&mut self) -> Result<Option<Bytes>, RuntimeError> {
        if !self.pending.is_empty() {
            return Ok(Some(std::mem::take(&mut self.pending)));
        }
        while let Some(chunk) = self.inner.next().await {
            let chunk = chunk?;
            if !chunk.is_empty() {
                return Ok(Some(chunk));
            }
        }
        Ok(None)
    }

    /// Exactly `n` bytes; `None` when the stream ended before the first of them.
    async fn exact(&mut self, n: usize) -> Result<Option<Bytes>, RuntimeError> {
        if self.pending.len() >= n {
            return Ok(Some(self.pending.split_to(n)));
        }
        let mut buf = BytesMut::with_capacity(n);
        while buf.len() < n {
            let Some(mut chunk) = self.chunk().await? else {
                return if buf.is_empty() {
                    Ok(None)
                } else {
                    Err(self.malformed("ends inside a block"))
                };
            };
            let need = n - buf.len();
            if chunk.len() > need {
                self.pending = chunk.split_off(need);
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(Some(buf.freeze()))
    }

    /// How many zero bytes follow `size` bytes of content to fill their last block.
    fn padding(size: u64) -> usize {
        let block = Self::BLOCK as u64;
        // Below one block, so it fits in a usize.
        ((block - size % block) % block) as usize
    }

    /// Whether the header's checksum matches its bytes.
    fn checksum_ok(header: &tar::Header) -> bool {
        let bytes = header.as_bytes();
        let computed: u32 = bytes[..148]
            .iter()
            .chain(&[b' '; 8])
            .chain(&bytes[156..])
            .map(|&b| u32::from(b))
            .sum();
        header.cksum().is_ok_and(|stored| stored == computed)
    }

    fn malformed(&self, what: &str) -> RuntimeError {
        RuntimeError::Api {
            operation: Operation::Transfer,
            message: format!("podman's archive of `{}` {what}", self.path),
        }
    }
}

/// The tar framing of an upload: one regular file, mode `0644`, owner `0:0` (podman's
/// `copyUIDGID` gives it to the container's user), around content streamed from disk.
#[derive(Debug, Clone)]
pub(super) struct UploadArchive {
    /// The header block, after a GNU long-name entry for a name over 100 bytes.
    header: Bytes,
    size: u64,
}

impl UploadArchive {
    /// The uploaded file's mode (ADR-0076 §8).
    pub const MODE: u32 = 0o644;
    /// The end of an archive: two zero blocks.
    const END_LEN: usize = 1024;
    /// Zeros enough for the last block's padding and the end of the archive.
    const END: [u8; 512 + Self::END_LEN] = [0; 512 + Self::END_LEN];

    /// The framing of a file `name` of `size` bytes, modified at `mtime` (seconds since the
    /// epoch).
    pub fn new(name: &FileName, size: u64, mtime: u64) -> io::Result<Self> {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mode(Self::MODE);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(mtime);
        header.set_size(size);
        let mut builder = tar::Builder::new(Vec::new());
        // With no data only the header blocks are written; the content follows as a stream.
        builder.append_data(&mut header, name.as_ref(), io::empty())?;
        let header = Bytes::from(std::mem::take(builder.get_mut()));
        Ok(Self { header, size })
    }

    /// The whole archive: the header, `content`, which must be exactly the size given, its
    /// padding and the end of the archive. Content of another length ends the stream with an
    /// error, so podman never gets a well-formed archive of the wrong file.
    pub fn stream<S>(self, content: S) -> impl Stream<Item = io::Result<Bytes>> + Send + 'static
    where
        S: Stream<Item = io::Result<Bytes>> + Send + Unpin + 'static,
    {
        let Self { header, size } = self;
        let trailer = move |sent: u64| -> io::Result<Bytes> {
            if sent != size {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("the file changed while it was sent: {sent} bytes of {size}"),
                ));
            }
            // Below one block, so it fits in a usize.
            let padding = ((512 - size % 512) % 512) as usize;
            Ok(Bytes::from_static(&Self::END).slice(..padding + Self::END_LEN))
        };
        let counted = stream::unfold(
            (content, 0u64, false),
            move |(mut content, sent, done)| async move {
                if done {
                    return None;
                }
                match content.next().await {
                    Some(Ok(chunk)) => {
                        let sent = sent + chunk.len() as u64;
                        if sent > size {
                            let err = io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("the file grew while it was sent, past {size} bytes"),
                            );
                            return Some((Err(err), (content, sent, true)));
                        }
                        Some((Ok(chunk), (content, sent, false)))
                    }
                    Some(Err(err)) => Some((Err(err), (content, sent, true))),
                    None => Some((trailer(sent), (content, sent, true))),
                }
            },
        );
        stream::once(async move { Ok(header) }).chain(counted)
    }
}

#[cfg(test)]
mod tests;
