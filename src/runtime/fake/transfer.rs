//! The fake runtime's file transfer: each container has a table of [`FakeFile`]s by path, which
//! the test fills ([`FakeRuntime::put_file`]) and reads ([`FakeRuntime::file`],
//! [`FakeRuntime::uploads`]). Downloads and uploads are checked as podman's are, with the same
//! refusals; injected failures use [`Operation::Transfer`].

use bytes::Bytes;
use futures_util::{StreamExt, stream};

use super::super::{
    ContainerId, Download, DownloadBody, FileName, MountedVolume, Operation, RuntimeError,
    TransferPath, TransferRefusal, Upload, Uploaded,
};
use super::{FakeRuntime, State};

/// What is at a path in a fake container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FakeFile {
    /// A regular file with this content: what an upload writes, too.
    Content(Bytes),
    /// A regular file of `size` bytes whose content is generated as it is read, in chunks of
    /// [`FakeFile::CHUNK`]: byte `i` is [`FakeFile::generated_byte`]`(i)`. For large downloads
    /// that never sit in memory.
    Generated { size: u64 },
    /// Like [`Self::Generated`], but its download fails once `after` bytes have been read, as a
    /// lost connection to podman would.
    Broken { size: u64, after: u64 },
    /// A directory. A path with files below it is one too, without an entry of its own.
    Directory,
    /// A device, pipe or socket.
    Special,
}

impl FakeFile {
    /// The size of a generated file's chunks.
    pub const CHUNK: usize = 64 * 1024;

    /// Byte `offset` of a [`Self::Generated`] file.
    pub fn generated_byte(offset: u64) -> u8 {
        // 251 is prime, so the pattern does not line up with chunk or block sizes.
        (offset % 251) as u8
    }

    /// The download body of a regular file.
    fn body(&self) -> DownloadBody {
        let (size, fail_at) = match *self {
            Self::Content(ref bytes) => {
                let bytes = bytes.clone();
                return DownloadBody::new(stream::iter([Ok(bytes)]).boxed());
            }
            Self::Generated { size } => (size, None),
            Self::Broken { size, after } => (size, Some(after.min(size))),
            Self::Directory | Self::Special => unreachable!("only regular files are read"),
        };
        let stream = stream::unfold(0u64, move |offset| async move {
            let end = fail_at.unwrap_or(size);
            if offset >= end {
                return fail_at.filter(|_| offset < size).map(|_| {
                    let lost = RuntimeError::Api {
                        operation: Operation::Transfer,
                        message: "the fake's connection to podman was lost".to_owned(),
                    };
                    (Err(lost), size)
                });
            }
            let len = (end - offset).min(Self::CHUNK as u64);
            let chunk: Bytes = (offset..offset + len).map(Self::generated_byte).collect();
            Some((Ok(chunk), offset + len))
        });
        DownloadBody::new(stream.boxed())
    }

    fn size(&self) -> u64 {
        match self {
            Self::Content(bytes) => bytes.len() as u64,
            Self::Generated { size } | Self::Broken { size, .. } => *size,
            Self::Directory | Self::Special => 0,
        }
    }
}

/// One upload that reached a running fake container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeUpload {
    /// The container's name.
    pub container: String,
    pub path: TransferPath,
    pub size: u64,
    pub overwrite: bool,
    pub replaced: bool,
}

impl State {
    /// What is at `path` in container `id`: its entry, or [`FakeFile::Directory`] when files lie
    /// below it.
    fn path_in(&self, id: &ContainerId, path: &TransferPath) -> Option<FakeFile> {
        let files = &self.containers.get(id)?.files;
        let path = path.as_ref();
        if let Some(file) = files.get(path) {
            return Some(file.clone());
        }
        let below = if path == "/" {
            "/".to_owned()
        } else {
            format!("{path}/")
        };
        files
            .keys()
            .any(|other| other.starts_with(&below))
            .then_some(FakeFile::Directory)
    }
}

impl State {
    /// Whether a file may be written at `target` in `dir`, as podman's checks decide: whether
    /// it replaces one, or why not.
    fn upload_check(
        &self,
        id: &ContainerId,
        dir: &TransferPath,
        target: &TransferPath,
        overwrite: bool,
    ) -> Result<bool, TransferRefusal> {
        match (self.path_in(id, dir), self.path_in(id, target)) {
            (Some(FakeFile::Directory) | None, None) => Ok(false),
            (Some(FakeFile::Directory) | None, Some(FakeFile::Directory)) => {
                Err(TransferRefusal::Directory {
                    path: target.to_string(),
                })
            }
            (Some(FakeFile::Directory) | None, Some(_)) if overwrite => Ok(true),
            (Some(FakeFile::Directory) | None, Some(_)) => Err(TransferRefusal::Exists {
                path: target.to_string(),
            }),
            (Some(_), _) => Err(TransferRefusal::NotDirectory {
                path: dir.to_string(),
            }),
        }
    }
}

impl FakeRuntime {
    /// [`ContainerRuntime::check_upload`](super::super::ContainerRuntime::check_upload): the
    /// upload's own checks, without recording an upload. Failures injected for
    /// [`Operation::Transfer`] are left for the upload itself.
    pub(super) fn check_upload_target(
        &self,
        id: &ContainerId,
        dir: &TransferPath,
        name: &FileName,
        overwrite: bool,
    ) -> Result<(), RuntimeError> {
        let mut state = self.lock();
        state.container(id)?.running(id)?;
        state.upload_check(id, dir, &dir.join(name), overwrite)?;
        Ok(())
    }

    /// Puts `file` at `path` in container `id`, replacing what was there.
    ///
    /// # Panics
    /// When there is no such container or `path` is not a [`TransferPath`].
    pub fn put_file(&self, id: &ContainerId, path: &str, file: FakeFile) {
        let path: TransferPath = path.parse().expect("an absolute path");
        let mut state = self.lock();
        let container = state.containers.get_mut(id).expect("a fake container");
        container.files.insert(path.to_string(), file);
    }

    /// What is at `path` in container `id`, as [`Self::put_file`] or an upload left it.
    pub fn file(&self, id: &ContainerId, path: &str) -> Option<FakeFile> {
        let path: TransferPath = path.parse().ok()?;
        self.lock().path_in(id, &path)
    }

    /// Every upload that reached a running container, in order, refused ones too.
    pub fn uploads(&self) -> Vec<FakeUpload> {
        self.lock().uploads.clone()
    }

    /// [`ContainerRuntime::download`](super::super::ContainerRuntime::download).
    pub(super) fn download_file(
        &self,
        id: &ContainerId,
        path: &TransferPath,
    ) -> Result<Download, RuntimeError> {
        let mut state = self.lock();
        state.enter(Operation::Transfer)?;
        state.container(id)?.running(id)?;
        let refused =
            |refusal: fn(String) -> TransferRefusal| Err(refusal(path.to_string()).into());
        let file = match state.path_in(id, path) {
            None => return refused(|path| TransferRefusal::Missing { path }),
            Some(FakeFile::Directory) => {
                return refused(|path| TransferRefusal::Directory { path });
            }
            Some(FakeFile::Special) => return refused(|path| TransferRefusal::NotRegular { path }),
            Some(file) => file,
        };
        let name = path
            .as_ref()
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_owned();
        Ok(Download {
            name,
            size: file.size(),
            body: file.body(),
        })
    }

    /// [`ContainerRuntime::upload`](super::super::ContainerRuntime::upload). The fake keeps the
    /// uploaded bytes in memory, so tests upload small files.
    pub(super) async fn upload_file(
        &self,
        id: &ContainerId,
        upload: &Upload,
    ) -> Result<Uploaded, RuntimeError> {
        let target = upload.dir.join(&upload.name);
        let replaced = {
            let mut state = self.lock();
            state.enter(Operation::Transfer)?;
            let name = state.container(id)?.running(id)?.spec.name.clone();
            let checked = state.upload_check(id, &upload.dir, &target, upload.overwrite);
            state.uploads.push(FakeUpload {
                container: name,
                path: target.clone(),
                size: 0,
                overwrite: upload.overwrite,
                replaced: checked == Ok(true),
            });
            checked?
        };
        let content = tokio::fs::read(&upload.source)
            .await
            .map_err(|err| RuntimeError::Api {
                operation: Operation::Transfer,
                message: format!("cannot read the file to upload as `{target}`: {err}"),
            })?;
        let size = content.len() as u64;
        let mut state = self.lock();
        if let Some(last) = state.uploads.last_mut() {
            last.size = size;
        }
        state
            .container(id)?
            .running(id)?
            .files
            .insert(target.to_string(), FakeFile::Content(content.into()));
        Ok(Uploaded {
            path: target,
            size,
            replaced,
        })
    }

    /// [`ContainerRuntime::volume_at`](super::super::ContainerRuntime::volume_at): from the
    /// container spec's volumes.
    pub(super) fn volume_of(
        &self,
        id: &ContainerId,
        path: &TransferPath,
    ) -> Result<Option<MountedVolume>, RuntimeError> {
        let mut state = self.lock();
        state.enter(Operation::Transfer)?;
        let volumes = state
            .container(id)?
            .spec
            .volumes
            .iter()
            .map(|mount| MountedVolume {
                name: mount.volume().to_owned(),
                target: mount.target().to_owned(),
            });
        Ok(path.volume_in(volumes.collect::<Vec<_>>()))
    }
}
