//! Single-file transfer with a running container (ADR-0076 §8, architecture §14 "File
//! transfer"): a download, an upload and the small page that offers both. They work without
//! JavaScript (a GET form and a multipart form) and without `sh` in the image, so they are the
//! way in where a terminal is refused.
//!
//! - `GET /stacks/{stack}/services/{service}/files` is the page ([`FilesPage`]): the service's
//!   running generations (`?generation=` preselects one, as on the terminal page) and the
//!   [`TransferCard`], which the terminal page shows too.
//! - `GET /stacks/{stack}/services/{service}/files/download?generation=&path=` streams the one
//!   regular file at `path` as `application/octet-stream`, with its size as `Content-Length`
//!   and its name in `Content-Disposition`. Nothing is spooled and there is no size cap. A
//!   refusal (no such file, a directory, not running, another download running) is the page
//!   with the reason. It is a GET, but audited, so the guard asks a same-origin
//!   `Sec-Fetch-Site` of it (see `auth/`). `file_downloaded` is written once the server is done
//!   with the body and every byte the file had went out without an error from podman; a
//!   download that fails or is abandoned midway writes none.
//! - `POST /stacks/{stack}/services/{service}/files/upload` takes a multipart form: `csrf` (the
//!   session's CSRF token, unless the header carries it), `generation`, `dir` (the target
//!   directory), `overwrite` (replace an existing file; refused without it) and last `file`.
//!   Every field before `file` is checked, the CSRF token first, before a byte of the file is
//!   read, and so is the target: the directory must not be a file, and an existing file needs
//!   `overwrite` (the runtime's upload checks both again). The file goes to a spool file in the state directory ([`Spool`]), at most
//!   [`Terminals::MAX_UPLOAD`], and from there to podman; the spool file is deleted afterwards,
//!   whatever happened, and at startup. The answer is the page, saying where the file went and
//!   whether that is in a volume or in the container's layer, which a redeploy discards.
//!
//! One download and one upload run at a time across hoster; another is refused, not queued.
//! Nothing of a file's content reaches tracing or the event log: they get the path and the size.

use std::fmt;
use std::io;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use askama::Template;
use axum::body::{Body, Bytes};
use axum::extract::multipart::{Field, MultipartError, MultipartRejection};
use axum::extract::{Extension, Multipart, Path, Query};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::stream::{self, StreamExt};
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::task::TaskTracker;

use super::page::{GenerationOption, PageQuery};
use super::{OpenError, Running, Terminals};
use crate::orchestrator::{FileEvents, FileSize, Operator};
use crate::runtime::{
    ContainerId, DownloadBody, FileName, RuntimeError, ServiceGeneration, TransferPath,
    TransferRefusal, Upload,
};
use crate::store::NewEvent;
use crate::web::auth::{Auth, RandomToken, Session};
use crate::web::pages::{Flash, FlashKind, Layout, Page, Section, Shell};
use crate::web::stacks::{Outcome, StackControl};

/// The directory in the state directory that uploads are spooled to: one file per upload in
/// progress, deleted when it is sent or fails, and every leftover at startup.
#[derive(Debug, Clone)]
pub struct Spool {
    dir: PathBuf,
}

impl Spool {
    /// Its name in the state directory.
    const DIR: &str = "upload-spool";

    /// The spool in `state_dir`. Nothing is created until the first upload.
    pub fn in_state_dir(state_dir: &FsPath) -> Self {
        Self {
            dir: state_dir.join(Self::DIR),
        }
    }

    /// Deletes what an earlier hoster left in the spool (an upload cut off by a crash or a
    /// kill). Run at startup, before the app serves.
    pub async fn clear(&self) {
        let mut entries = match tokio::fs::read_dir(&self.dir).await {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return,
            Err(err) => {
                tracing::warn!(dir = %self.dir.display(), error = %err, "cannot read the upload spool");
                return;
            }
        };
        let mut removed = 0u32;
        while let Ok(Some(entry)) = entries.next_entry().await {
            match tokio::fs::remove_file(entry.path()).await {
                Ok(()) => removed += 1,
                Err(err) => {
                    tracing::warn!(file = %entry.path().display(), error = %err, "cannot delete a leftover upload");
                }
            }
        }
        if removed > 0 {
            tracing::info!(
                count = removed,
                "deleted uploads an earlier hoster left in the spool"
            );
        }
    }

    /// Where the spool files go (tests).
    #[cfg(test)]
    pub(super) fn dir(&self) -> &FsPath {
        &self.dir
    }

    /// A new, empty spool file (0600, in a 0700 directory).
    async fn create(&self) -> io::Result<SpoolFile> {
        tokio::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)
            .await?;
        let name = RandomToken::hash(RandomToken::generate().as_ref());
        let path = self.dir.join(format!("{name}.part"));
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .await?;
        Ok(SpoolFile {
            path,
            file,
            written: 0,
        })
    }
}

/// One upload's spool file; dropping it deletes the file, so a failed, refused or abandoned
/// upload leaves nothing behind.
struct SpoolFile {
    path: PathBuf,
    file: tokio::fs::File,
    written: u64,
}

impl SpoolFile {
    /// Appends `chunk`, refusing to grow past `cap` bytes.
    async fn write(&mut self, chunk: &[u8], cap: u64) -> Result<(), TransferError> {
        self.written += chunk.len() as u64;
        if self.written > cap {
            return Err(TransferError::TooLarge(cap));
        }
        self.file
            .write_all(chunk)
            .await
            .map_err(TransferError::Spool)
    }

    /// Writes out what is buffered, so the file on disk is the whole upload.
    async fn finish(&mut self) -> Result<(), TransferError> {
        self.file.flush().await.map_err(TransferError::Spool)
    }
}

impl Drop for SpoolFile {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_file(&self.path)
            && err.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(file = %self.path.display(), error = %err, "cannot delete a spooled upload");
        }
    }
}

/// The transfers' limits: one download and one upload at a time, the upload's size cap and
/// where it is spooled.
pub(super) struct Transfers {
    downloads: Arc<Semaphore>,
    uploads: Arc<Semaphore>,
    spool: Spool,
    /// The largest upload, [`Terminals::MAX_UPLOAD`] but in tests.
    cap: u64,
}

impl Transfers {
    pub(super) fn new(spool: Spool, cap: u64) -> Self {
        Self {
            downloads: Arc::new(Semaphore::new(1)),
            uploads: Arc::new(Semaphore::new(1)),
            spool,
            cap,
        }
    }

    pub(super) fn spool(&self) -> &Spool {
        &self.spool
    }

    pub(super) fn start(
        &self,
        direction: Direction,
    ) -> Result<OwnedSemaphorePermit, TransferError> {
        let slot = match direction {
            Direction::Download => &self.downloads,
            Direction::Upload => &self.uploads,
        };
        Arc::clone(slot)
            .try_acquire_owned()
            .map_err(|_| TransferError::Busy(direction))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Direction {
    Download,
    Upload,
}

impl fmt::Display for Direction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Direction::Download => "download",
            Direction::Upload => "upload",
        })
    }
}

/// Why a transfer did not happen.
#[derive(Debug, thiserror::Error)]
pub(super) enum TransferError {
    #[error("{0}")]
    Target(#[from] OpenError),
    /// A path or file name that cannot be one.
    #[error("{0}.")]
    Path(String),
    #[error("Choose a file to upload.")]
    NoFile,
    #[error("Another {0} is running; try again once it has finished.")]
    Busy(Direction),
    #[error("The file is larger than {}, the most an upload can be.", FileSize::from(*.0))]
    TooLarge(u64),
    #[error("The form is incomplete: {0}.")]
    Form(String),
    /// The body could not be read: the connection was lost, or it was over the route's limit.
    #[error("Cannot read the upload: {message}")]
    Body { status: StatusCode, message: String },
    #[error("Cannot keep the upload for sending: {0}")]
    Spool(io::Error),
    #[error("{}", Refusal(.0))]
    Refused(TransferRefusal),
    #[error("{0}")]
    Runtime(RuntimeError),
}

impl From<RuntimeError> for TransferError {
    fn from(err: RuntimeError) -> Self {
        match err {
            RuntimeError::Transfer(refusal) => Self::Refused(refusal),
            other => Self::Runtime(other),
        }
    }
}

impl From<MultipartError> for TransferError {
    fn from(err: MultipartError) -> Self {
        let status = err.status();
        if status == StatusCode::PAYLOAD_TOO_LARGE {
            return Self::TooLarge(Terminals::MAX_UPLOAD);
        }
        Self::Body {
            status,
            message: err.body_text(),
        }
    }
}

/// A refusal as the page words it, with what to do about it.
struct Refusal<'a>(&'a TransferRefusal);

impl fmt::Display for Refusal<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut text = self.0.to_string();
        if let Some(first) = text.get_mut(..1) {
            first.make_ascii_uppercase();
        }
        f.write_str(&text)?;
        f.write_str(match self.0 {
            TransferRefusal::Directory { .. } => {
                ": only a single file can be moved; make an archive of it in the terminal first."
            }
            TransferRefusal::Exists { .. } => {
                ": tick \u{201c}Replace an existing file\u{201d} to replace it."
            }
            _ => ".",
        })
    }
}

impl TransferError {
    fn status(&self) -> StatusCode {
        match self {
            Self::Target(err) => err.status(),
            Self::Path(_) | Self::NoFile | Self::Form(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Busy(_) => StatusCode::CONFLICT,
            Self::TooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Body { status, .. } => *status,
            Self::Spool(_) => StatusCode::INTERNAL_SERVER_ERROR,
            Self::Refused(refusal) => match refusal {
                TransferRefusal::Missing { .. } => StatusCode::NOT_FOUND,
                TransferRefusal::Exists { .. } => StatusCode::CONFLICT,
                TransferRefusal::Directory { .. }
                | TransferRefusal::NotRegular { .. }
                | TransferRefusal::NotDirectory { .. }
                | TransferRefusal::Rejected { .. } => StatusCode::UNPROCESSABLE_ENTITY,
            },
            Self::Runtime(RuntimeError::NotRunning { .. } | RuntimeError::NotFound { .. }) => {
                StatusCode::CONFLICT
            }
            Self::Runtime(_) => StatusCode::BAD_GATEWAY,
        }
    }
}

/// The transfer forms: on the terminal page beside the terminal, and on [`FilesPage`].
pub struct TransferCard {
    pub(super) stack: String,
    pub(super) service: String,
    pub(super) generations: Vec<GenerationOption>,
    /// The session's CSRF token, sent as the upload's first field so the form needs no script.
    pub(super) csrf: String,
    /// The download path to show again after a refusal.
    pub(super) path: String,
    /// The upload directory to show again.
    pub(super) dir: String,
    /// On the terminal page: the forms answer in a new tab, so the terminal stays open.
    pub(super) beside_terminal: bool,
}

impl TransferCard {
    /// The card for `running`, with `wanted` preselected when it runs.
    pub(super) fn new(
        stack: &str,
        running: &Running,
        wanted: Option<u32>,
        session: &Session,
    ) -> Self {
        Self {
            stack: stack.to_owned(),
            service: running.service.clone(),
            generations: running.options(wanted),
            csrf: session.csrf_token().to_owned(),
            path: String::new(),
            dir: String::new(),
            beside_terminal: false,
        }
    }

    /// The card as the terminal page shows it.
    pub(super) fn beside_terminal(mut self) -> Self {
        self.beside_terminal = true;
        self
    }

    fn with_fields(mut self, path: &str, dir: &str) -> Self {
        path.clone_into(&mut self.path);
        dir.clone_into(&mut self.dir);
        self
    }

    pub fn download_url(&self) -> String {
        format!(
            "{}/download",
            Terminals::files_url(&self.stack, &self.service)
        )
    }

    pub fn upload_url(&self) -> String {
        format!(
            "{}/upload",
            Terminals::files_url(&self.stack, &self.service)
        )
    }

    /// The upload cap as the form states it.
    pub fn max_upload(&self) -> String {
        FileSize::from(Terminals::MAX_UPLOAD)
            .to_string()
            .replace(".0", "")
    }
}

/// `GET /stacks/{stack}/services/{service}/files`, and the answer to a transfer's form.
#[derive(Template)]
#[template(path = "files.html")]
pub struct FilesPage {
    layout: Layout,
    stack: String,
    service: String,
    transfer: TransferCard,
}

impl FilesPage {
    fn new(layout: Layout, transfer: TransferCard) -> Self {
        Self {
            layout,
            stack: transfer.stack.clone(),
            service: transfer.service.clone(),
            transfer,
        }
    }

    pub fn stack_url(&self) -> String {
        format!("/stacks/{}", self.stack)
    }

    /// The page with `flash` above it, answered with `status`.
    fn answer(mut self, status: StatusCode, flash: Flash) -> Response {
        self.layout = self.layout.with_flash(flash);
        (status, Page(self)).into_response()
    }

    /// The page saying why the transfer did not happen.
    fn refused(self, err: &TransferError) -> Response {
        let status = err.status();
        if status.is_server_error() {
            tracing::warn!(error = %err, "a file transfer failed");
        }
        self.answer(
            status,
            Flash {
                kind: FlashKind::Error,
                message: err.to_string(),
            },
        )
    }
}

/// The query of a download.
#[derive(Debug, Default, Deserialize)]
pub struct DownloadQuery {
    #[serde(default)]
    generation: String,
    #[serde(default)]
    path: String,
}

/// The upload form's fields before its file.
#[derive(Debug, Default)]
struct UploadFields {
    generation: String,
    dir: String,
    overwrite: bool,
    /// Whether the CSRF token was sent, in the header or as the `csrf` field, and matched.
    csrf: bool,
}

impl UploadFields {
    /// The longest a text field may be: a path or a token, never a file.
    const MAX_TEXT: usize = 4096;

    /// Reads a text field, refusing one longer than [`Self::MAX_TEXT`].
    async fn text(field: &mut Field<'_>) -> Result<String, TransferError> {
        let mut text = Vec::new();
        while let Some(chunk) = field.chunk().await? {
            if text.len() + chunk.len() > Self::MAX_TEXT {
                return Err(TransferError::Form(format!(
                    "the field {} is too long",
                    field.name().unwrap_or_default()
                )));
            }
            text.extend_from_slice(&chunk);
        }
        String::from_utf8(text).map_err(|_| TransferError::Form("a field is not UTF-8".into()))
    }
}

/// A container a transfer goes to, picked as the terminal picks it.
struct Picked {
    id: ContainerId,
    name: String,
    generation: ServiceGeneration,
}

impl Picked {
    fn of(running: &Running, generation: &str) -> Result<Self, OpenError> {
        let (id, name, generation) = running.pick(Running::wanted(generation)?)?;
        Ok(Self {
            id,
            name,
            generation,
        })
    }

    /// `g7 (hoster-notes-db-g7)`.
    fn label(&self) -> String {
        format!("g{} ({})", self.generation.generation, self.name)
    }
}

/// `attachment` with a file name, as RFC 6266 has it: an ASCII fallback in `filename` and the
/// name itself in `filename*`.
struct Attachment<'a>(&'a str);

impl fmt::Display for Attachment<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let fallback: String = self
            .0
            .chars()
            .map(|c| match c {
                ' '..='~' if c != '"' && c != '\\' => c,
                _ => '_',
            })
            .collect();
        write!(f, "attachment; filename=\"{fallback}\"; filename*=UTF-8''")?;
        for byte in self.0.bytes() {
            if byte.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&byte) {
                write!(f, "{}", byte as char)?;
            } else {
                write!(f, "%{byte:02X}")?;
            }
        }
        Ok(())
    }
}

/// A download's body as it is sent: the bytes from podman, counted. It holds the download slot
/// and writes `file_downloaded` when it is dropped, which is when the server is done with it:
/// only when every byte of the file went out and podman's stream reported no error. A server
/// that knows the length from `Content-Length` stops reading at the last byte, so the event
/// cannot wait for the stream's own end.
struct Sending {
    body: DownloadBody,
    size: u64,
    sent: u64,
    /// The event, until it is written or the body failed.
    done: Option<(Arc<dyn StackControl>, NewEvent)>,
    /// Where the event is written from, so a stopping app waits for it.
    tasks: TaskTracker,
    _slot: OwnedSemaphorePermit,
}

impl Sending {
    fn into_body(self) -> Body {
        Body::from_stream(stream::unfold(self, |mut sending| async move {
            sending.done.as_ref()?;
            match sending.body.next().await? {
                Ok(bytes) => {
                    sending.sent += bytes.len() as u64;
                    Some((Ok::<Bytes, RuntimeError>(bytes), sending))
                }
                Err(err) => {
                    tracing::warn!(error = %err, sent = sending.sent, size = sending.size, "a file download failed midway");
                    sending.done = None;
                    Some((Err(err), sending))
                }
            }
        }))
    }
}

impl Drop for Sending {
    fn drop(&mut self) {
        let Some((stacks, event)) = self.done.take() else {
            return;
        };
        if self.sent == self.size {
            self.tasks
                .spawn(async move { stacks.record_event(event).await });
        } else {
            tracing::info!(
                sent = self.sent,
                size = self.size,
                "a file download was abandoned midway"
            );
        }
    }
}

impl Terminals {
    /// The largest upload (ADR-0076 §8): 4 GiB.
    pub const MAX_UPLOAD: u64 = 4 * 1024 * 1024 * 1024;
    /// The upload route's body limit: [`Self::MAX_UPLOAD`] and room for the form's other
    /// fields and the multipart framing.
    pub const UPLOAD_BODY_LIMIT: usize = Self::MAX_UPLOAD as usize + 64 * 1024;

    /// The file transfer page of `service` in `stack`, which its Files actions link to.
    pub fn files_url(stack: &str, service: &str) -> String {
        format!("/stacks/{stack}/services/{service}/files")
    }

    /// Deletes the uploads an earlier hoster left in the spool; see [`Spool::clear`].
    pub async fn clear_spool(&self) {
        self.transfers.spool().clear().await;
    }

    /// `GET /stacks/{stack}/services/{service}/files`: see the module docs.
    pub async fn files_page(
        Extension(terminals): Extension<Terminals>,
        Extension(session): Extension<Session>,
        shell: Shell,
        Path((stack, service)): Path<(String, String)>,
        Query(query): Query<PageQuery>,
    ) -> Response {
        let layout = shell.layout(Section::Stacks);
        match terminals.running(&stack, &service).await {
            Ok(running) => {
                let card = TransferCard::new(&stack, &running, query.generation(), &session);
                Page(FilesPage::new(layout, card)).into_response()
            }
            Err(err) => Self::unknown(layout, &err),
        }
    }

    /// `GET /stacks/{stack}/services/{service}/files/download`: see the module docs.
    pub async fn download(
        Extension(terminals): Extension<Terminals>,
        Extension(session): Extension<Session>,
        shell: Shell,
        Path((stack, service)): Path<(String, String)>,
        Query(query): Query<DownloadQuery>,
    ) -> Response {
        let layout = shell.layout(Section::Stacks);
        let running = match terminals.running(&stack, &service).await {
            Ok(running) => running,
            Err(err) => return Self::unknown(layout, &err),
        };
        match terminals.send_file(&session, &running, &query).await {
            Ok(response) => response,
            Err(err) => {
                let wanted = Running::wanted(&query.generation).ok().flatten();
                let card = TransferCard::new(&stack, &running, wanted, &session)
                    .with_fields(&query.path, "");
                FilesPage::new(layout, card).refused(&err)
            }
        }
    }

    /// Starts the download `query` asks for, as a streamed response.
    async fn send_file(
        &self,
        session: &Session,
        running: &Running,
        query: &DownloadQuery,
    ) -> Result<Response, TransferError> {
        let path: TransferPath = query.path.trim().parse().map_err(TransferError::Path)?;
        let target = Picked::of(running, &query.generation)?;
        let slot = self.transfers.start(Direction::Download)?;
        let download = self.inner.runtime.download(&target.id, &path).await?;
        tracing::info!(container = %target.name, %path, size = download.size, "file download started");
        let by = Operator::from(session.login());
        let event = FileEvents::new(&target.generation, &target.name, Some(&by))
            .downloaded(path.as_ref(), download.size);
        let disposition = Attachment(&download.name).to_string();
        let sending = Sending {
            body: download.body,
            size: download.size,
            sent: 0,
            done: Some((Arc::clone(&self.inner.stacks), event)),
            tasks: self.inner.tasks.clone(),
            _slot: slot,
        };
        Ok((
            [
                (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
                (header::CONTENT_LENGTH, download.size.to_string()),
                (header::CONTENT_DISPOSITION, disposition),
                (header::CACHE_CONTROL, "no-store".to_owned()),
            ],
            sending.into_body(),
        )
            .into_response())
    }

    /// `POST /stacks/{stack}/services/{service}/files/upload`: see the module docs.
    pub async fn upload(
        Extension(terminals): Extension<Terminals>,
        Extension(session): Extension<Session>,
        shell: Shell,
        Path((stack, service)): Path<(String, String)>,
        headers: HeaderMap,
        multipart: Result<Multipart, MultipartRejection>,
    ) -> Response {
        let csrf =
            Auth::csrf_header(&headers).is_some_and(|sent| Auth::csrf_matches(&session, sent));
        let multipart = match multipart {
            Ok(multipart) => multipart,
            Err(rejection) if csrf => return rejection.into_response(),
            Err(_) => return Self::forbidden(),
        };
        let layout = shell.layout(Section::Stacks);
        let running = match terminals.running(&stack, &service).await {
            Ok(running) => running,
            Err(err) if csrf => return Self::unknown(layout, &err),
            Err(_) => return Self::forbidden(),
        };
        let mut fields = UploadFields {
            csrf,
            ..UploadFields::default()
        };
        let result = terminals
            .receive_file(&session, &running, multipart, &mut fields)
            .await;
        if !fields.csrf {
            return Self::forbidden();
        }
        let wanted = Running::wanted(&fields.generation).ok().flatten();
        let card =
            TransferCard::new(&stack, &running, wanted, &session).with_fields("", &fields.dir);
        let page = FilesPage::new(layout, card);
        match result {
            Ok(message) => page.answer(
                StatusCode::OK,
                Flash {
                    kind: FlashKind::Success,
                    message,
                },
            ),
            Err(err) => page.refused(&err),
        }
    }

    /// Reads the upload form into `fields`, spools its file and sends it to the container.
    /// Returns what the page says about it. Stops before the file when the CSRF token did not
    /// match, leaving `fields.csrf` false.
    async fn receive_file(
        &self,
        session: &Session,
        running: &Running,
        mut multipart: Multipart,
        fields: &mut UploadFields,
    ) -> Result<String, TransferError> {
        let mut field = loop {
            let Some(mut field) = multipart.next_field().await? else {
                return Err(TransferError::NoFile);
            };
            match field.name() {
                Some("csrf") => {
                    let sent = UploadFields::text(&mut field).await?;
                    fields.csrf |= Auth::csrf_matches(session, &sent);
                }
                Some("generation") => fields.generation = UploadFields::text(&mut field).await?,
                Some("dir") => fields.dir = UploadFields::text(&mut field).await?,
                Some("overwrite") => {
                    UploadFields::text(&mut field).await?;
                    fields.overwrite = true;
                }
                Some("file") => break field,
                _ => {
                    UploadFields::text(&mut field).await?;
                }
            }
        };
        if !fields.csrf {
            return Err(TransferError::Form("no valid CSRF token".into()));
        }
        let dir: TransferPath = fields.dir.trim().parse().map_err(TransferError::Path)?;
        let name = match field.file_name() {
            None | Some("") => return Err(TransferError::NoFile),
            Some(name) => name.parse::<FileName>().map_err(TransferError::Path)?,
        };
        let target = Picked::of(running, &fields.generation)?;
        let _slot = self.transfers.start(Direction::Upload)?;
        // Refuse an existing file without overwrite, or a directory that is a file, before the
        // file is received; the upload checks again.
        self.inner
            .runtime
            .check_upload(&target.id, &dir, &name, fields.overwrite)
            .await?;
        let mut spooled = self
            .transfers
            .spool
            .create()
            .await
            .map_err(TransferError::Spool)?;
        while let Some(chunk) = field.chunk().await? {
            spooled.write(&chunk, self.transfers.cap).await?;
        }
        spooled.finish().await?;
        let upload = Upload {
            source: spooled.path.clone(),
            dir,
            name,
            overwrite: fields.overwrite,
        };
        tracing::info!(container = %target.name, dir = %upload.dir, size = spooled.written, "file upload started");
        let uploaded = self.inner.runtime.upload(&target.id, &upload).await?;
        drop(spooled);
        let by = Operator::from(session.login());
        let event = FileEvents::new(&target.generation, &target.name, Some(&by))
            .uploaded(uploaded.path.as_ref(), uploaded.size);
        self.inner.stacks.record_event(event).await;
        let place = match self
            .inner
            .runtime
            .volume_at(&target.id, &uploaded.path)
            .await
        {
            Ok(Some(volume)) => format!(
                "It is in the volume {} (mounted at {}), which a redeploy keeps.",
                volume.name, volume.target
            ),
            Ok(None) => "It is in the container's own layer, which a redeploy discards: \
                         move it into a volume if it has to stay."
                .to_owned(),
            Err(err) => {
                tracing::warn!(error = %err, "cannot tell whether an upload is in a volume");
                "Whether it is in a volume could not be read.".to_owned()
            }
        };
        Ok(format!(
            "Uploaded {} ({}) to {}{}. {place}",
            uploaded.path,
            FileSize::from(uploaded.size),
            target.label(),
            if uploaded.replaced {
                ", replacing the file that was there"
            } else {
                ""
            },
        ))
    }

    /// An unknown stack or service, or a stack that cannot be read, as a page.
    fn unknown(layout: Layout, err: &OpenError) -> Response {
        let status = err.status();
        if status.is_server_error() {
            tracing::warn!(error = %err, "listing a service's containers for file transfer failed");
        }
        Outcome::error(status, err.to_string()).page(layout)
    }

    /// An upload without the session's CSRF token, refused as the guard refuses a POST.
    fn forbidden() -> Response {
        tracing::warn!("file upload without a valid CSRF token refused");
        (StatusCode::FORBIDDEN, "missing or invalid CSRF token\n").into_response()
    }
}

#[cfg(test)]
mod tests;
