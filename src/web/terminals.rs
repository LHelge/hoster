//! Operator terminals in running containers (ADR-0076, architecture §14): the manager that owns
//! the open sessions, the POST that opens one, the ticketed WebSocket that carries it, the
//! System page's End button and the startup sweep.
//!
//! - `GET /stacks/{stack}/services/{service}/terminal` is the terminal page (`page.rs`), from
//!   which `assets/terminal.js` opens a session.
//! - `POST /stacks/{stack}/services/{service}/terminal` (CSRF and the guard's origin check, as
//!   every state change) takes the form fields `generation` (`7` or `g7`; the current
//!   generation, or the newest running one, when empty), `command` (a command line split into
//!   POSIX words; the default shell when empty) and `user` (the container's user when empty).
//!   It resolves the running container by its labels, refuses at the session cap, runs the
//!   runtime's `sh` probe as that user and answers JSON: `{"ticket": …, "socket": …,
//!   "container": …, "generation": …}`, or
//!   `{"error": …}` with a 404 (unknown stack or service), 409 (not running, or the cap, which
//!   adds `"sessions": "/system#terminals"`), 422 (no `sh`, unknown user, a command line that
//!   does not split) or 502 (podman failed). Nothing runs in podman yet.
//! - `GET /terminal/sessions/{ticket}/socket` is the WebSocket. The auth guard checks the login
//!   and the exact `Origin` ([`Access::Socket`](super::auth)); this handler takes the ticket out
//!   of the map (any attempt uses it up) and needs it to be the same login's and unexpired, or
//!   answers 403. The frames and every way a session ends are in `bridge.rs`.
//! - `POST /system/terminals/{id}/end` ends an open session from the System page's list.
//! - `…/services/{service}/files`, `…/files/download` and `…/files/upload` are file transfer
//!   with the same containers (`transfer.rs`), which needs no terminal session and no `sh`.
//!
//! A ticket is 256 random bits, kept only in memory with the login session's token hash, for
//! 30 s and one use. At most [`Terminals::MAX_SESSIONS`] sessions are open across hoster, each
//! counted from its handshake: the POST refuses at the cap, and the handshake checks again, so
//! two tickets issued with three sessions open cannot make a fifth.
//!
//! Nothing typed or shown is logged or recorded: tracing names session ids and lifecycle only,
//! and the event log gets `terminal_opened` and `terminal_closed` (ADR-0076 §7).

mod bridge;
mod command_line;
mod page;
#[cfg(test)]
mod tests;
mod transfer;

pub use self::transfer::Spool;
use self::transfer::Transfers;

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use axum::extract::ws::{WebSocketUpgrade, rejection::WebSocketUpgradeRejection};
use axum::extract::{Form, Path};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use self::bridge::{Bridge, ReadError};
use self::command_line::CommandLine;
use super::auth::{Auth, RandomToken, Session, SocketGrant};
use super::containers::ContainerSource;
use super::stacks::{Outcome, StackControl};
use super::ui::Uptime;
use crate::health::Command;
use crate::orchestrator::{Operator, ServiceState, TerminalCloseReason, TerminalEvents};
use crate::runtime::{
    ContainerId, ContainerInfo, LeftoverTerminal, RuntimeError, ServiceGeneration, ShProbe, label,
};
use crate::secrets::Redactor;
use crate::store::{EventKind, EventQuery};

/// The terminal manager: one per app, shared by the handlers as a request extension.
#[derive(Clone)]
pub struct Terminals {
    inner: Arc<Inner>,
    /// Cancelled when the app stops: every session ends with `hoster stopping`.
    stop: CancellationToken,
    /// File transfer's limits and spool (`transfer.rs`).
    transfers: Arc<Transfers>,
}

/// The session's time limits (ADR-0076 §2, §3, §6). Tests shorten them.
#[derive(Debug, Clone, Copy)]
struct Timing {
    /// How long a ticket is valid.
    ticket: Duration,
    /// How long after the handshake the browser has to send its size.
    first_frame: Duration,
    /// How often hoster pings the browser.
    ping_every: Duration,
    /// A browser not heard from for this long is gone.
    peer_timeout: Duration,
    /// How often the login is checked.
    login_check: Duration,
    /// No input and no output for this long ends the session.
    idle: Duration,
    /// The warning comes this long before the idle end.
    idle_warning: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            ticket: Duration::from_secs(30),
            first_frame: Duration::from_secs(10),
            ping_every: Duration::from_secs(30),
            peer_timeout: Duration::from_secs(90),
            login_check: Duration::from_secs(60),
            idle: Duration::from_secs(30 * 60),
            idle_warning: Duration::from_secs(2 * 60),
        }
    }
}

struct Inner {
    timing: Timing,
    runtime: Arc<dyn ContainerSource>,
    stacks: Arc<dyn StackControl>,
    auth: Arc<Auth>,
    state: Mutex<State>,
    /// The sessions' and the sweep's tasks, which a stopping app waits for.
    tasks: TaskTracker,
    next_id: AtomicU64,
}

#[derive(Default)]
struct State {
    /// The unused tickets, by the SHA-256 of the ticket.
    tickets: HashMap<String, Ticket>,
    /// The sessions past their handshake, by id.
    sessions: BTreeMap<u64, Live>,
}

/// What a ticket opens, decided by the POST.
#[derive(Debug, Clone)]
struct Target {
    container: ContainerId,
    container_name: String,
    generation: ServiceGeneration,
    argv: Vec<String>,
    user: Option<String>,
    by: Operator,
    /// Takes the stack's secret values out of the command and error reasons.
    redactor: Redactor,
}

impl Target {
    /// `notes/db (g7)`.
    fn place(&self) -> String {
        format!(
            "{}/{} (g{})",
            self.generation.stack, self.generation.service, self.generation.generation
        )
    }

    /// The newer generation of the session's service that `info` is, when it is one and runs:
    /// what tells `replaced by g<n>` from `container stopped`.
    fn replaced_by(&self, info: &ContainerInfo) -> Option<u32> {
        let of = &self.generation;
        let label = |key: &str| info.labels.get(key).map(String::as_str);
        let same = label(label::STACK) == Some(of.stack.as_ref())
            && label(label::SERVICE) == Some(of.service.as_ref());
        let generation: u32 = label(label::GENERATION)?.parse().ok()?;
        (same && info.state.is_running() && generation > of.generation).then_some(generation)
    }

    /// The command as the System page shows it, without the stack's secret values.
    fn command(&self) -> String {
        let args: Vec<String> = self
            .argv
            .iter()
            .map(|arg| self.redactor.redact(arg).into_owned())
            .collect();
        self.redactor
            .redact(&Command(&args).to_string())
            .into_owned()
    }
}

#[derive(Debug)]
struct Ticket {
    /// The login session's token hash it belongs to.
    login: String,
    expires: Instant,
    target: Target,
}

/// A session past its handshake.
struct Live {
    target: Arc<Target>,
    since: SystemTime,
    /// Its short id, once its exec runs.
    session: Option<String>,
    /// Cancelled by the System page's End button.
    end: CancellationToken,
}

/// An open session as the System page lists it.
#[derive(Debug, Clone)]
pub struct OpenTerminal {
    pub id: u64,
    /// `notes/api (g2)`.
    pub place: String,
    /// The exec's user; `None` for the container's own.
    pub user: Option<String>,
    /// The command, without the stack's secret values.
    pub command: String,
    /// Who opened it.
    pub by: String,
    pub open_for: Uptime,
    /// Its short id, once its exec runs (before that it waits for the browser's size).
    pub session: Option<String>,
}

/// The form of `POST /stacks/{stack}/services/{service}/terminal`.
#[derive(Debug, Default, Deserialize)]
pub struct OpenForm {
    #[serde(default)]
    generation: String,
    #[serde(default)]
    command: String,
    #[serde(default)]
    user: String,
}

/// The answer to a successful open.
#[derive(Debug, Serialize)]
struct OpenReply {
    /// Used once, within 30 s.
    ticket: String,
    /// The WebSocket's path.
    socket: String,
    /// The container it opens in, for the terminal page's status line.
    container: String,
    /// That container's generation.
    generation: u32,
}

/// Why a terminal cannot be opened.
#[derive(Debug, thiserror::Error)]
enum OpenError {
    #[error("There is no stack {0}.")]
    UnknownStack(String),
    #[error("Stack {stack} has no service {service}.")]
    UnknownService { stack: String, service: String },
    #[error("{0} is not running.")]
    NotRunning(String),
    #[error("g{generation} of {service} is not running.")]
    GenerationNotRunning { service: String, generation: u32 },
    #[error("{0:?} is not a generation.")]
    BadGeneration(String),
    #[error("The command line cannot be split into words: {0}.")]
    CommandLine(#[from] command_line::CommandLineError),
    #[error(
        "{} terminals are already open. End one on the System page first.",
        Terminals::MAX_SESSIONS
    )]
    Full,
    #[error("This image has no `sh`, which a terminal needs; file transfer still works.")]
    NoSh,
    /// Podman's own text names the container's id and its HTTP status; it is logged, not shown.
    #[error("The container has no user `{user}`.")]
    UnknownUser { user: String },
    #[error("The `sh` check in {container} failed: {message}")]
    ProbeFailed { container: String, message: String },
    #[error("{0}")]
    Runtime(#[from] RuntimeError),
    #[error("Cannot read the stack: {0}")]
    Stack(String),
}

impl OpenError {
    fn status(&self) -> StatusCode {
        match self {
            Self::UnknownStack(_) | Self::UnknownService { .. } => StatusCode::NOT_FOUND,
            Self::NotRunning(_) | Self::GenerationNotRunning { .. } | Self::Full => {
                StatusCode::CONFLICT
            }
            Self::BadGeneration(_)
            | Self::CommandLine(_)
            | Self::NoSh
            | Self::UnknownUser { .. } => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Runtime(RuntimeError::NotRunning { .. } | RuntimeError::NotFound { .. }) => {
                StatusCode::CONFLICT
            }
            Self::ProbeFailed { .. } | Self::Runtime(_) | Self::Stack(_) => StatusCode::BAD_GATEWAY,
        }
    }
}

impl IntoResponse for OpenError {
    fn into_response(self) -> Response {
        let status = self.status();
        if status.is_server_error() {
            tracing::warn!(error = %self, "opening a terminal failed");
        }
        let sessions = matches!(self, Self::Full).then_some(Terminals::SESSIONS_URL);
        let body = serde_json::json!({ "error": self.to_string(), "sessions": sessions });
        (status, Json(body)).into_response()
    }
}

/// The running containers of one service, oldest generation first.
struct Running {
    service: String,
    /// The generation the orchestrator runs it at, when it runs.
    current: Option<u32>,
    containers: Vec<(ContainerId, String, ServiceGeneration)>,
}

impl Running {
    /// The index of generation `generation`, when it runs.
    fn position(&self, generation: u32) -> Option<usize> {
        self.containers
            .iter()
            .position(|(_, _, g)| g.generation == generation)
    }

    /// The generation an open without one picks: the current one when it runs, or else the
    /// newest that runs.
    fn preferred(&self) -> Option<u32> {
        self.current
            .filter(|&generation| self.position(generation).is_some())
            .or_else(|| self.containers.last().map(|(_, _, g)| g.generation))
    }

    /// The generation a form's `generation` field names: `7` or `g7`, `None` when empty.
    fn wanted(field: &str) -> Result<Option<u32>, OpenError> {
        match field.trim().trim_start_matches('g') {
            "" => Ok(None),
            number => number
                .parse()
                .map(Some)
                .map_err(|_| OpenError::BadGeneration(field.to_owned())),
        }
    }

    /// The container of generation `wanted`, or else of [`Running::preferred`].
    fn pick(
        &self,
        wanted: Option<u32>,
    ) -> Result<(ContainerId, String, ServiceGeneration), OpenError> {
        let index = match wanted {
            Some(generation) => {
                self.position(generation)
                    .ok_or_else(|| OpenError::GenerationNotRunning {
                        service: self.service.clone(),
                        generation,
                    })?
            }
            None => self
                .preferred()
                .and_then(|generation| self.position(generation))
                .ok_or_else(|| OpenError::NotRunning(self.service.clone()))?,
        };
        Ok(self.containers[index].clone())
    }
}

/// What the handshake found for a ticket.
enum Admission {
    /// The session may run; it counts toward the cap until the slot is dropped.
    Admitted(Slot),
    /// [`Terminals::MAX_SESSIONS`] are open already.
    Full,
}

/// A session's place in the manager's list; dropping it takes the session off.
struct Slot {
    inner: Arc<Inner>,
    id: u64,
    target: Arc<Target>,
    end: CancellationToken,
}

impl Slot {
    /// Notes the session's short id once its exec runs.
    fn started(&self, session: &str) {
        if let Some(live) = self.inner.lock().sessions.get_mut(&self.id) {
            live.session = Some(session.to_owned());
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.inner.lock().sessions.remove(&self.id);
    }
}

/// A session's short id, which ties its `terminal_opened` and `terminal_closed` events
/// together: the first 12 characters of a podman exec id (as `podman ps` shortens ids), any
/// other id whole. Derived from the exec id, so the startup sweep names a leftover the same way.
struct ShortId(String);

impl From<&str> for ShortId {
    fn from(exec: &str) -> Self {
        let short = if exec.len() > Self::LEN && exec.bytes().all(|b| b.is_ascii_hexdigit()) {
            &exec[..Self::LEN]
        } else {
            exec
        };
        Self(short.to_owned())
    }
}

impl ShortId {
    const LEN: usize = 12;
}

impl fmt::Display for ShortId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Terminals {
    /// At most this many sessions are open at once (ADR-0076 §6).
    pub const MAX_SESSIONS: usize = 4;
    /// What a terminal runs unless the operator gives a command: bash where the image has it,
    /// sh otherwise, in one exec and one process group (ADR-0076 §1).
    pub const DEFAULT_COMMAND: [&str; 3] = [
        "/bin/sh",
        "-c",
        "command -v bash >/dev/null 2>&1 && exec bash || exec sh",
    ];
    /// The System page's list of open sessions, which the cap's refusal links to.
    pub const SESSIONS_URL: &str = "/system#terminals";
    /// How many earlier `terminal_opened` events of a stack the sweep looks through for a
    /// leftover's start.
    const SWEEP_LOOKBACK: u32 = EventQuery::MAX;

    /// The manager for containers from `runtime`, stacks and the event log through `stacks`,
    /// and logins checked by `auth`, with uploads spooled to `spool`.
    pub fn new(
        runtime: Arc<dyn ContainerSource>,
        stacks: Arc<dyn StackControl>,
        auth: Arc<Auth>,
        spool: Spool,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                timing: Timing::default(),
                runtime,
                stacks,
                auth,
                state: Mutex::new(State::default()),
                tasks: TaskTracker::new(),
                next_id: AtomicU64::new(1),
            }),
            stop: CancellationToken::new(),
            transfers: Arc::new(Transfers::new(spool, Self::MAX_UPLOAD)),
        }
    }

    /// The same manager, whose uploads may be at most `cap` bytes (tests).
    #[cfg(test)]
    fn with_upload_cap(mut self, cap: u64) -> Self {
        self.transfers = Arc::new(Transfers::new(self.transfers.spool().clone(), cap));
        self
    }

    /// A fresh manager like this one, with the time limits `timing` (tests).
    #[cfg(test)]
    fn with_timing(self, timing: Timing) -> Self {
        let inner = &self.inner;
        Self {
            inner: Arc::new(Inner {
                timing,
                runtime: Arc::clone(&inner.runtime),
                stacks: Arc::clone(&inner.stacks),
                auth: Arc::clone(&inner.auth),
                state: Mutex::new(State::default()),
                tasks: TaskTracker::new(),
                next_id: AtomicU64::new(1),
            }),
            stop: self.stop,
            transfers: self.transfers,
        }
    }

    /// The same manager, whose sessions end with `hoster stopping` once `token` is cancelled.
    pub fn closing_with(mut self, token: CancellationToken) -> Self {
        self.stop = token;
        self
    }

    /// The sessions' tasks: a stopping app waits for them to end their execs and write their
    /// events.
    pub fn tasks(&self) -> TaskTracker {
        self.inner.tasks.clone()
    }

    /// The open sessions, oldest first, for the System page.
    pub fn open_sessions(&self) -> Vec<OpenTerminal> {
        let now = SystemTime::now();
        self.inner
            .lock()
            .sessions
            .iter()
            .map(|(&id, live)| OpenTerminal {
                id,
                place: live.target.place(),
                user: live.target.user.clone(),
                command: live.target.command(),
                by: live.target.by.to_string(),
                open_for: Uptime(now.duration_since(live.since).unwrap_or_default()),
                session: live.session.clone(),
            })
            .collect()
    }

    /// What a deploy that replaces `services` of `stack` does to open terminals: "1 terminal
    /// open in db will end.", or `None` when none is open there (ADR-0076 §5).
    pub fn note(&self, stack: &str, services: &[String]) -> Option<String> {
        let (count, names) =
            self.open_in(stack, |service| services.iter().any(|s| s == service))?;
        Some(format!("{} will end.", Self::open_text(count, &names)))
    }

    /// What redeploying or rolling back a deployment of `stack` may do to open terminals.
    /// Which services it replaces is known only once it runs, so this counts every open
    /// terminal of the stack: "1 terminal open in db ends if the redeploy replaces its
    /// service.", or `None` when none is open (ADR-0076 §5).
    pub fn redeploy_note(&self, stack: &str) -> Option<String> {
        let (count, names) = self.open_in(stack, |_| true)?;
        let (verb, whose) = if count == 1 {
            ("ends", "its service")
        } else {
            ("end", "their services")
        };
        Some(format!(
            "{} {verb} if the redeploy replaces {whose}.",
            Self::open_text(count, &names)
        ))
    }

    /// How many terminals are open in the services of `stack` that `replaced` picks, and the
    /// names of those services in order; `None` when there are none.
    fn open_in(
        &self,
        stack: &str,
        replaced: impl Fn(&str) -> bool,
    ) -> Option<(usize, Vec<String>)> {
        let state = self.inner.lock();
        let mut open: BTreeMap<&str, usize> = BTreeMap::new();
        for live in state.sessions.values() {
            let generation = &live.target.generation;
            if generation.stack.as_ref() == stack && replaced(generation.service.as_ref()) {
                *open.entry(generation.service.as_ref()).or_default() += 1;
            }
        }
        let count: usize = open.values().sum();
        (count > 0).then(|| (count, open.keys().map(|&name| name.to_owned()).collect()))
    }

    /// "2 terminals open in api, db".
    fn open_text(count: usize, names: &[String]) -> String {
        format!(
            "{count} terminal{} open in {}",
            if count == 1 { "" } else { "s" },
            names.join(", ")
        )
    }

    /// The startup sweep (architecture §14): lists the sessions an earlier hoster left running,
    /// then ends exactly those in the background, writing a `terminal_closed` (`hoster
    /// restarted`) for each. Returns once the listing is done, so the app starts only then;
    /// the handle resolves when every leftover is dealt with.
    pub async fn sweep(&self) -> JoinHandle<()> {
        let leftovers = match self.inner.runtime.leftover_terminals().await {
            Ok(leftovers) => leftovers,
            Err(err) => {
                tracing::warn!(error = %err, "cannot list the terminals an earlier hoster left running");
                Vec::new()
            }
        };
        if !leftovers.is_empty() {
            tracing::info!(
                count = leftovers.len(),
                "ending the terminals an earlier hoster left running"
            );
        }
        let this = self.clone();
        self.inner.tasks.spawn(async move {
            for leftover in leftovers {
                this.end_leftover(&leftover).await;
            }
        })
    }

    /// Ends one leftover and writes its event, also when its container is gone by now.
    async fn end_leftover(&self, leftover: &LeftoverTerminal) {
        let session = ShortId::from(leftover.exec.as_str());
        match self.inner.runtime.end_leftover_terminal(leftover).await {
            Ok(ending) => {
                tracing::info!(session = %session, ?ending, "ended a terminal left by an earlier hoster");
            }
            Err(err) => {
                tracing::warn!(session = %session, error = %err, "cannot end a terminal left by an earlier hoster");
            }
        }
        let generation = match ServiceGeneration::try_from(&leftover.container) {
            Ok(generation) => generation,
            Err(reason) => {
                tracing::warn!(session = %session, container = %leftover.container.name, %reason, "a leftover terminal's container names no service; no event written");
                return;
            }
        };
        let stack = generation.stack.to_string();
        let redactor = self
            .inner
            .stacks
            .secret_redactor(&stack)
            .await
            .unwrap_or_default();
        let after = self.opened_ago(&stack, &session).await.unwrap_or_default();
        let event = TerminalEvents::new(&generation, &session.0, None).closed(
            after,
            None,
            &TerminalCloseReason::HosterRestarted,
            &redactor,
        );
        self.inner.stacks.record_event(event).await;
    }

    /// How long ago the session `session` of `stack` was opened, from its `terminal_opened`.
    async fn opened_ago(&self, stack: &str, session: &ShortId) -> Option<Duration> {
        let query = EventQuery {
            stack: Some(stack.to_owned()),
            kinds: [EventKind::TerminalOpened].into(),
            limit: Self::SWEEP_LOOKBACK,
            ..EventQuery::default()
        };
        let page = self.inner.stacks.event_page(&query).await.ok()?;
        let prefix = format!("{session} · ");
        let opened = page.events.iter().find(|event| {
            event
                .meta
                .as_deref()
                .is_some_and(|m| m.starts_with(&prefix))
        })?;
        SystemTime::now()
            .duration_since(SystemTime::from(opened.at))
            .ok()
    }

    /// `POST /stacks/{stack}/services/{service}/terminal`: checks the target and issues a
    /// ticket; see the module docs.
    pub async fn open(
        Extension(terminals): Extension<Terminals>,
        Extension(session): Extension<Session>,
        Path((stack, service)): Path<(String, String)>,
        Form(form): Form<OpenForm>,
    ) -> Response {
        match terminals.ticket_for(&session, &stack, &service, form).await {
            Ok((ticket, target)) => Json(OpenReply {
                socket: format!("/terminal/sessions/{ticket}/socket"),
                ticket,
                container: target.container_name,
                generation: target.generation.generation,
            })
            .into_response(),
            Err(err) => err.into_response(),
        }
    }

    /// Resolves and checks the target, runs the `sh` probe and keeps a ticket for it. Returns
    /// the ticket and a copy of its target.
    async fn ticket_for(
        &self,
        session: &Session,
        stack: &str,
        service: &str,
        form: OpenForm,
    ) -> Result<(String, Target), OpenError> {
        let wanted = Running::wanted(&form.generation)?;
        let argv = match form.command.trim() {
            "" => Vec::new(),
            line => line.parse::<CommandLine>()?.into(),
        };
        let argv = if argv.is_empty() {
            Self::DEFAULT_COMMAND.map(str::to_owned).to_vec()
        } else {
            argv
        };
        let user = Some(form.user.trim()).filter(|u| !u.is_empty());
        let (container, container_name, generation) = self.resolve(stack, service, wanted).await?;
        if self.inner.lock().sessions.len() >= Self::MAX_SESSIONS {
            return Err(OpenError::Full);
        }
        let redactor = self
            .inner
            .stacks
            .secret_redactor(stack)
            .await
            .map_err(|err| OpenError::Stack(err.to_string()))?;
        match self.inner.runtime.probe_sh(&container, user).await? {
            ShProbe::Ready => {}
            ShProbe::NoSh { .. } => return Err(OpenError::NoSh),
            ShProbe::UnknownUser { message } => {
                let user = user.unwrap_or_default().to_owned();
                tracing::info!(%user, %message, "terminal open refused: the container has no such user");
                return Err(OpenError::UnknownUser { user });
            }
            ShProbe::Failed { message } => {
                return Err(OpenError::ProbeFailed {
                    container: container_name,
                    message,
                });
            }
        }
        let ticket = RandomToken::generate();
        let target = Target {
            container,
            container_name,
            generation,
            argv,
            user: user.map(str::to_owned),
            by: Operator::from(session.login()),
            redactor,
        };
        let now = Instant::now();
        let mut state = self.inner.lock();
        state.tickets.retain(|_, ticket| ticket.expires > now);
        state.tickets.insert(
            RandomToken::hash(ticket.as_ref()),
            Ticket {
                login: session.token_hash().to_owned(),
                expires: now + self.inner.timing.ticket,
                target: target.clone(),
            },
        );
        Ok((ticket.into(), target))
    }

    /// The running container of `service` in `stack`: generation `wanted`, or else the current
    /// one when it runs, or else the newest that runs.
    async fn resolve(
        &self,
        stack: &str,
        service: &str,
        wanted: Option<u32>,
    ) -> Result<(ContainerId, String, ServiceGeneration), OpenError> {
        self.running(stack, service).await?.pick(wanted)
    }

    /// The running containers of `service` in `stack`, which the terminal page offers and the
    /// open picks from. Errors when the stack or the service is unknown, or podman fails.
    async fn running(&self, stack: &str, service: &str) -> Result<Running, OpenError> {
        let stacks = self
            .inner
            .stacks
            .status()
            .await
            .map_err(|err| OpenError::Stack(err.to_string()))?;
        let status = stacks
            .iter()
            .find(|s| s.name == stack)
            .ok_or_else(|| OpenError::UnknownStack(stack.to_owned()))?;
        let state = status
            .services
            .iter()
            .find(|s| s.name == service)
            .map(|s| &s.state)
            .ok_or_else(|| OpenError::UnknownService {
                stack: stack.to_owned(),
                service: service.to_owned(),
            })?;
        let current = match state {
            ServiceState::Running { generation, .. } => Some(*generation),
            _ => None,
        };
        let mut containers: Vec<_> = self
            .inner
            .runtime
            .managed()
            .await?
            .into_iter()
            .filter(|c| c.state.is_running())
            .filter_map(|c| {
                let generation = ServiceGeneration::try_from(&c).ok()?;
                (generation.stack.as_ref() == stack && generation.service.as_ref() == service)
                    .then_some((c.id, c.name, generation))
            })
            .collect();
        containers.sort_by_key(|(_, _, generation)| generation.generation);
        Ok(Running {
            service: service.to_owned(),
            current,
            containers,
        })
    }

    /// Takes the ticket out of the map, whether or not the rest passes, and admits its session
    /// when it belongs to the login with `login` (its token hash) and has not expired. `None`
    /// for an unknown, used, expired or another login's ticket.
    /// `login` is `None` when the guard refused the handshake: the ticket is used up all the
    /// same.
    fn admit(&self, ticket: &str, login: Option<&str>) -> Option<Admission> {
        let now = Instant::now();
        let mut state = self.inner.lock();
        let taken = state.tickets.remove(&RandomToken::hash(ticket));
        state.tickets.retain(|_, ticket| ticket.expires > now);
        let login = login?;
        let ticket = taken
            .filter(|t| t.expires > now)
            .filter(|t| RandomToken::eq_secret(&t.login, login))?;
        if state.sessions.len() >= Self::MAX_SESSIONS {
            return Some(Admission::Full);
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let target = Arc::new(ticket.target);
        let end = CancellationToken::new();
        state.sessions.insert(
            id,
            Live {
                target: Arc::clone(&target),
                since: SystemTime::now(),
                session: None,
                end: end.clone(),
            },
        );
        Some(Admission::Admitted(Slot {
            inner: Arc::clone(&self.inner),
            id,
            target,
            end,
        }))
    }

    /// `GET /terminal/sessions/{ticket}/socket`: the terminal's WebSocket; see the module docs.
    pub async fn socket(
        Extension(terminals): Extension<Terminals>,
        Extension(SocketGrant(grant)): Extension<SocketGrant>,
        Path(ticket): Path<String>,
        upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
    ) -> Response {
        // The ticket is used up first, whatever the guard decided; the path is never logged.
        let admission = terminals.admit(&ticket, grant.as_ref().ok().map(Session::token_hash));
        let session = match grant {
            Ok(session) => session,
            Err(refusal) => {
                tracing::warn!(%refusal, "terminal handshake refused");
                return (StatusCode::FORBIDDEN, format!("{refusal}\n")).into_response();
            }
        };
        let Some(admission) = admission else {
            tracing::warn!("terminal handshake with an unknown, used or expired ticket refused");
            return (
                StatusCode::FORBIDDEN,
                "unknown, used or expired terminal ticket\n",
            )
                .into_response();
        };
        let upgrade = match upgrade {
            Ok(upgrade) => upgrade,
            Err(rejection) => return rejection.into_response(),
        };
        let bridge = Bridge::new(&terminals, admission, session.token_hash());
        let running = terminals.inner.tasks.token();
        upgrade
            .max_message_size(Bridge::MAX_MESSAGE)
            .on_upgrade(move |socket| async move {
                let _running = running;
                let (tx, rx) = socket.split();
                bridge
                    .run(tx, rx.map(|frame| frame.map_err(ReadError::from)))
                    .await;
            })
    }

    /// `POST /system/terminals/{id}/end`: ends an open session from the System page's list.
    pub async fn end(
        Extension(terminals): Extension<Terminals>,
        Extension(session): Extension<Session>,
        Path(id): Path<u64>,
    ) -> Response {
        let ended = terminals.inner.lock().sessions.get(&id).map(|live| {
            live.end.cancel();
            live.target.place()
        });
        match ended {
            Some(place) => {
                tracing::info!(terminal = id, login = %session.login(), "terminal ended from the System page");
                Outcome::success(format!("The terminal in {place} is ending.")).into_response()
            }
            None => Outcome::error(StatusCode::NOT_FOUND, "That terminal is no longer open.")
                .into_response(),
        }
    }
}
