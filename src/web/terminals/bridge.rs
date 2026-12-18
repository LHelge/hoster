//! One terminal session: its WebSocket bridged to its exec (ADR-0076 §2, §5, §6; architecture
//! §14 "Frames", "The bridge", "How it ends").
//!
//! The browser's first frame must be `{"resize":{"cols":c,"rows":r}}`, within
//! [`Timing::first_frame`] of the handshake: the exec is created only then, with that size.
//! After it, binary frames carry raw terminal bytes both ways and text frames small JSON
//! control messages: later `resize`s from the browser, and `{"exit":n}`, `{"closed":"<reason>"}`
//! and `{"warning":"<text>"}` from hoster, which then closes the socket with 1000, or 1001 when
//! hoster stops.
//!
//! The exec's output reaches the socket through a bounded channel, read only as fast as the
//! socket takes it; input goes to the exec through another. A writer task owns the socket's
//! sending half, so a slow browser never stops the loop from reading input, pinging or
//! noticing that the session must end.
//!
//! Nothing typed or shown is logged: tracing names the session's short id and lifecycle only.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message};
use bytes::Bytes;
use futures_util::stream::Fuse;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use super::{Admission, Inner, ShortId, Slot, Target, Terminals, Timing};
use crate::orchestrator::{TerminalCloseReason, TerminalEvents};
use crate::runtime::{
    TerminalEnding, TerminalExit, TerminalHandle, TerminalOutput, TerminalSession, TerminalSize,
    TerminalSpec,
};

/// A session from its handshake to its end.
pub(super) struct Bridge {
    inner: Arc<Inner>,
    stop: CancellationToken,
    admission: Admission,
    /// The token hash of the login that opened it.
    login: String,
}

/// A control message from the browser.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
enum FromBrowser {
    Resize { cols: u16, rows: u16 },
}

/// A control message to the browser.
#[derive(Debug, Serialize)]
#[serde(rename_all = "lowercase")]
enum ToBrowser {
    /// The command ended with this code.
    Exit(i64),
    /// hoster ended the session; the reason is the event's.
    Closed(String),
    /// The idle warning.
    Warning(String),
}

impl From<&ToBrowser> for Message {
    fn from(control: &ToBrowser) -> Self {
        let json = serde_json::to_string(control).expect("control messages serialize");
        Message::Text(json.into())
    }
}

/// Why reading the socket failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReadError {
    /// A message over [`Bridge::MAX_MESSAGE`]: refused like any input frame over the limit.
    TooLarge,
    /// The connection failed.
    Other,
}

impl From<axum::Error> for ReadError {
    fn from(err: axum::Error) -> Self {
        match err.into_inner().downcast_ref::<tungstenite::Error>() {
            Some(tungstenite::Error::Capacity(_)) => Self::TooLarge,
            _ => Self::Other,
        }
    }
}

/// What the browser's first frame was.
enum First {
    Size(TerminalSize),
    /// Anything but a valid `resize`.
    Other,
    /// The socket closed or failed first.
    Gone,
}

/// Why the loop stopped.
enum Ending {
    /// The exec's output ended by itself: the command exited or the container went away.
    Output,
    /// hoster ends the session, for this reason.
    End(TerminalCloseReason),
}

/// The sending half of the socket, behind its writer task.
struct Socket {
    frames: mpsc::Sender<Message>,
    writer: JoinHandle<()>,
}

impl Socket {
    /// Starts the writer task for `tx`.
    fn new<Tx>(tx: Tx) -> Self
    where
        Tx: Sink<Message> + Unpin + Send + 'static,
    {
        let (frames, queued) = mpsc::channel(Bridge::OUTGOING);
        Self {
            frames,
            writer: tokio::spawn(Self::write(tx, queued)),
        }
    }

    async fn write<Tx>(mut tx: Tx, mut queued: mpsc::Receiver<Message>)
    where
        Tx: Sink<Message> + Unpin,
    {
        while let Some(frame) = queued.recv().await {
            let last = matches!(frame, Message::Close(_));
            if tx.send(frame).await.is_err() || last {
                break;
            }
        }
        let _ = tx.close().await;
    }

    /// Sends `control`, unless the socket is gone or does not take it in time.
    async fn send(&self, control: &ToBrowser) {
        let _ = tokio::time::timeout(Bridge::CLOSE_WAIT, self.frames.send(control.into())).await;
    }

    /// Sends `control` when there is room, without waiting.
    fn try_send(&self, control: &ToBrowser) {
        let _ = self.frames.try_send(control.into());
    }

    /// Closes the socket with `code` and waits a little for the writer to send what is queued.
    async fn close(self, code: u16) {
        let frame = Message::Close(Some(CloseFrame {
            code,
            reason: "".into(),
        }));
        let _ = tokio::time::timeout(Bridge::CLOSE_WAIT, self.frames.send(frame)).await;
        drop(self.frames);
        let mut writer = self.writer;
        if tokio::time::timeout(Bridge::CLOSE_WAIT, &mut writer)
            .await
            .is_err()
        {
            writer.abort();
        }
    }
}

impl Bridge {
    /// The largest WebSocket message the socket reads at all; bigger ones fail the socket.
    pub(super) const MAX_MESSAGE: usize = 1024 * 1024;
    /// An input frame over this ends the session (a huge paste).
    const MAX_INPUT: usize = 64 * 1024;
    /// How long the exit may take to show once the output ended or the exec was ended.
    const EXIT_WAIT: Duration = Duration::from_secs(10);
    /// How long the output may take to end when the container is stopping.
    const GONE_WAIT: Duration = Duration::from_secs(30);
    /// How long the last frames may take to leave.
    const CLOSE_WAIT: Duration = Duration::from_secs(5);
    /// Frames queued for the socket.
    const OUTGOING: usize = 8;
    /// Input frames queued for the exec.
    const INCOMING: usize = 8;
    /// The close code for every ending but hoster's own stop.
    const NORMAL: u16 = 1000;
    /// The close code when hoster stops.
    const GOING_AWAY: u16 = 1001;

    /// The reason for an input frame over [`Self::MAX_INPUT`].
    fn too_large() -> TerminalCloseReason {
        TerminalCloseReason::Error(format!(
            "an input frame over {} KiB",
            Self::MAX_INPUT / 1024
        ))
    }

    pub(super) fn new(terminals: &Terminals, admission: Admission, login: &str) -> Self {
        Self {
            inner: Arc::clone(&terminals.inner),
            stop: terminals.stop.clone(),
            admission,
            login: login.to_owned(),
        }
    }

    /// Runs the session on a socket split into `tx` and `rx` until it ends; see the module docs.
    pub(super) async fn run<Tx, Rx>(self, tx: Tx, mut rx: Rx)
    where
        Tx: Sink<Message> + Unpin + Send + 'static,
        Rx: Stream<Item = Result<Message, ReadError>> + Unpin + Send,
    {
        let socket = Socket::new(tx);
        let slot = match self.admission {
            Admission::Admitted(slot) => slot,
            Admission::Full => {
                tracing::info!("terminal refused at the handshake: the session cap is reached");
                let reason = TerminalCloseReason::Error(format!(
                    "{} terminals are already open",
                    Terminals::MAX_SESSIONS
                ));
                socket.send(&ToBrowser::Closed(reason.to_string())).await;
                socket.close(Self::NORMAL).await;
                return;
            }
        };
        let session = Session {
            inner: Arc::clone(&self.inner),
            target: Arc::clone(&slot.target),
            login: self.login,
        };
        let timing = self.inner.timing;
        let size = tokio::select! {
            biased;
            () = self.stop.cancelled() => {
                return session.refuse(socket, TerminalCloseReason::HosterStopping).await;
            }
            () = slot.end.cancelled() => {
                return session.refuse(socket, TerminalCloseReason::EndedFromSystemPage).await;
            }
            first = tokio::time::timeout(timing.first_frame, Self::first_frame(&mut rx)) => {
                match first {
                    Ok(First::Size(size)) => size,
                    Ok(First::Gone) => return,
                    Ok(First::Other) => {
                        let reason = TerminalCloseReason::Error(
                            "the first frame must be the terminal's size".into(),
                        );
                        return session.refuse(socket, reason).await;
                    }
                    Err(_) => {
                        let reason = TerminalCloseReason::Error(format!(
                            "no terminal size within {} s",
                            timing.first_frame.as_secs()
                        ));
                        return session.refuse(socket, reason).await;
                    }
                }
            }
        };
        let spec = TerminalSpec {
            argv: session.target.argv.clone(),
            user: session.target.user.clone(),
            size,
        };
        match self
            .inner
            .runtime
            .open_terminal(&session.target.container, &spec)
            .await
        {
            Ok(terminal) => {
                session
                    .bridge(terminal, &slot, socket, rx, &self.stop)
                    .await;
            }
            Err(err) => {
                let reason = TerminalCloseReason::Error(format!("cannot start it: {err}"));
                session.refuse(socket, reason).await;
            }
        }
    }

    /// Reads up to the browser's first data frame, skipping pings and pongs.
    async fn first_frame<Rx>(rx: &mut Rx) -> First
    where
        Rx: Stream<Item = Result<Message, ReadError>> + Unpin,
    {
        loop {
            return match rx.next().await {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                Some(Ok(Message::Text(text))) => match serde_json::from_str(text.as_str()) {
                    Ok(FromBrowser::Resize { cols, rows }) if cols > 0 && rows > 0 => {
                        First::Size(TerminalSize { cols, rows })
                    }
                    _ => First::Other,
                },
                Some(Ok(Message::Binary(_)) | Err(ReadError::TooLarge)) => First::Other,
                Some(Ok(Message::Close(_)) | Err(ReadError::Other)) | None => First::Gone,
            };
        }
    }
}

/// A session past its handshake.
struct Session {
    inner: Arc<Inner>,
    target: Arc<Target>,
    login: String,
}

impl Session {
    /// Ends a session that never got its exec: the reason to the browser, no events.
    async fn refuse(self, socket: Socket, reason: TerminalCloseReason) {
        let text = self.redacted(&reason);
        tracing::info!(reason = %text, "terminal closed before it started");
        socket.send(&ToBrowser::Closed(text)).await;
        socket.close(Self::close_code(&reason)).await;
    }

    fn close_code(reason: &TerminalCloseReason) -> u16 {
        if *reason == TerminalCloseReason::HosterStopping {
            Bridge::GOING_AWAY
        } else {
            Bridge::NORMAL
        }
    }

    fn redacted(&self, reason: &TerminalCloseReason) -> String {
        self.target
            .redactor
            .redact(&reason.to_string())
            .into_owned()
    }

    /// Bridges the socket and `terminal` until the session ends, ends the exec and writes the
    /// events.
    async fn bridge<Rx>(
        self,
        terminal: TerminalSession,
        slot: &Slot,
        socket: Socket,
        mut rx: Rx,
        stop: &CancellationToken,
    ) where
        Rx: Stream<Item = Result<Message, ReadError>> + Unpin + Send,
    {
        let TerminalSession {
            output,
            input,
            handle,
        } = terminal;
        let mut output = output.fuse();
        let short = ShortId::from(handle.id());
        slot.started(&short.0);
        let opened = Instant::now();
        let target = &self.target;
        let events = TerminalEvents::new(&target.generation, &short.0, Some(&target.by));
        self.inner
            .stacks
            .record_event(events.opened(
                &target.container_name,
                target.user.as_deref(),
                &target.argv,
                &target.redactor,
            ))
            .await;
        tracing::info!(
            session = %short,
            stack = %target.generation.stack,
            service = %target.generation.service,
            generation = target.generation.generation,
            "terminal opened"
        );

        let (keys, mut typed) = mpsc::channel::<Bytes>(Bridge::INCOMING);
        let writer = tokio::spawn(async move {
            let mut input = input;
            while let Some(bytes) = typed.recv().await {
                if input.write(&bytes).await.is_err() {
                    break;
                }
            }
        });

        let ending = self
            .pump(&mut output, &mut rx, &keys, &socket, &handle, slot, stop)
            .await;
        drop(keys);
        writer.abort();

        let (reason, exit_code) = match ending {
            Ending::Output => {
                let (reason, exit_code) = self.classify(&handle, &mut output).await;
                match (&reason, exit_code) {
                    (TerminalCloseReason::Exited, Some(code)) => {
                        socket.send(&ToBrowser::Exit(code)).await;
                    }
                    _ => {
                        socket
                            .send(&ToBrowser::Closed(self.redacted(&reason)))
                            .await
                    }
                }
                socket.close(Bridge::NORMAL).await;
                (reason, exit_code)
            }
            Ending::End(cause) => {
                let ending = Self::signal(&short, &handle).await;
                // A container that is stopping or gone ended the session itself (ADR-0076 §5).
                let reason = if ending == Some(TerminalEnding::ContainerGone) {
                    self.stopped().await
                } else {
                    cause.clone()
                };
                if cause != TerminalCloseReason::Disconnected {
                    socket
                        .send(&ToBrowser::Closed(self.redacted(&reason)))
                        .await;
                }
                socket.close(Self::close_code(&cause)).await;
                let exit_code = Self::exit_code(&short, &handle, &mut output, ending).await;
                (reason, exit_code)
            }
        };
        let after = opened.elapsed();
        tracing::info!(
            session = %short,
            reason = %self.redacted(&reason),
            exit_code,
            after_secs = after.as_secs(),
            "terminal closed"
        );
        self.inner
            .stacks
            .record_event(events.closed(after, exit_code, &reason, &target.redactor))
            .await;
    }

    /// Moves bytes both ways until something ends the session.
    #[expect(
        clippy::too_many_arguments,
        reason = "the session's parts, borrowed by one loop"
    )]
    async fn pump<Rx>(
        &self,
        output: &mut Fuse<TerminalOutput>,
        rx: &mut Rx,
        keys: &mpsc::Sender<Bytes>,
        socket: &Socket,
        handle: &TerminalHandle,
        slot: &Slot,
        stop: &CancellationToken,
    ) -> Ending
    where
        Rx: Stream<Item = Result<Message, ReadError>> + Unpin + Send,
    {
        let Timing {
            ping_every,
            peer_timeout,
            login_check,
            idle,
            idle_warning,
            ..
        } = self.inner.timing;
        let start = Instant::now();
        let mut pending_output: Option<Bytes> = None;
        let mut pending_input: Option<Bytes> = None;
        let mut last_activity = start;
        let mut last_heard = start;
        let mut warned = false;
        let mut ping = tokio::time::interval_at(start + ping_every, ping_every);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut login = tokio::time::interval_at(start + login_check, login_check);
        login.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                () = stop.cancelled() => return Ending::End(TerminalCloseReason::HosterStopping),
                () = slot.end.cancelled() => {
                    return Ending::End(TerminalCloseReason::EndedFromSystemPage);
                }
                chunk = output.next(), if pending_output.is_none() => match chunk {
                    Some(chunk) => {
                        last_activity = Instant::now();
                        warned = false;
                        pending_output = Some(chunk);
                    }
                    None => return Ending::Output,
                },
                permit = socket.frames.reserve(), if pending_output.is_some() => match permit {
                    Ok(permit) => {
                        permit.send(Message::Binary(pending_output.take().unwrap_or_default()));
                    }
                    Err(_) => return Ending::End(TerminalCloseReason::Disconnected),
                },
                permit = keys.reserve(), if pending_input.is_some() => match permit {
                    Ok(permit) => permit.send(pending_input.take().unwrap_or_default()),
                    // The exec no longer reads input; its output will say how it ended.
                    Err(_) => pending_input = None,
                },
                frame = rx.next(), if pending_input.is_none() => {
                    last_heard = Instant::now();
                    match frame {
                        Some(Ok(Message::Binary(bytes))) if bytes.len() > Bridge::MAX_INPUT => {
                            return Ending::End(Bridge::too_large());
                        }
                        // Bigger than the socket reads at all: the same refusal.
                        Some(Err(ReadError::TooLarge)) => return Ending::End(Bridge::too_large()),
                        Some(Ok(Message::Binary(bytes))) => {
                            last_activity = last_heard;
                            warned = false;
                            pending_input = Some(bytes);
                        }
                        Some(Ok(Message::Text(text))) => {
                            if let Ok(FromBrowser::Resize { cols, rows }) =
                                serde_json::from_str(text.as_str())
                                && cols > 0
                                && rows > 0
                                && let Err(err) = handle.resize(TerminalSize { cols, rows }).await
                            {
                                tracing::debug!(error = %err, "resizing a terminal failed");
                            }
                        }
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                        Some(Ok(Message::Close(_)) | Err(ReadError::Other)) | None => {
                            return Ending::End(TerminalCloseReason::Disconnected);
                        }
                    }
                }
                _ = ping.tick() => {
                    // While input waits for the exec the socket is not read, so pongs wait
                    // unread too: the peer's deadline does not run then.
                    if pending_input.is_some() {
                        last_heard = Instant::now();
                    }
                    if last_heard.elapsed() >= peer_timeout {
                        return Ending::End(TerminalCloseReason::Disconnected);
                    }
                    let _ = socket.frames.try_send(Message::Ping(Bytes::new()));
                }
                // The open session keeps its login alive, as a followed log does; logout,
                // revocation and the 12 h expiry still end it, and its own idle timer below
                // ends an unused one.
                _ = login.tick() => match self.inner.auth.keep_alive(&self.login).await {
                    Ok(true) => {}
                    Ok(false) => return Ending::End(TerminalCloseReason::SignedOut),
                    Err(err) => {
                        tracing::warn!(error = %err, "cannot check the login session of a terminal");
                        return Ending::End(TerminalCloseReason::Error(
                            "cannot check the login session".into(),
                        ));
                    }
                },
                () = tokio::time::sleep_until(last_activity + idle - idle_warning), if !warned => {
                    warned = true;
                    socket.try_send(&ToBrowser::Warning(format!(
                        "This terminal has been idle for {} minutes and closes in {} minutes. \
                         Press any key to keep it open.",
                        (idle - idle_warning).as_secs() / 60,
                        idle_warning.as_secs() / 60
                    )));
                }
                () = tokio::time::sleep_until(last_activity + idle) => {
                    return Ending::End(TerminalCloseReason::Idle);
                }
            }
        }
    }

    /// How a session whose output ended by itself ended: exec inspect's exit, or, when the
    /// exec still runs (the connection to podman broke), an end and an error.
    async fn classify(
        &self,
        handle: &TerminalHandle,
        output: &mut Fuse<TerminalOutput>,
    ) -> (TerminalCloseReason, Option<i64>) {
        let short = ShortId::from(handle.id());
        let exit = match tokio::time::timeout(Bridge::EXIT_WAIT, handle.exit()).await {
            Ok(Ok(exit)) => exit,
            Ok(Err(err)) => {
                return (
                    TerminalCloseReason::Error(format!("cannot tell how it ended: {err}")),
                    None,
                );
            }
            Err(_) => {
                tracing::warn!(session = %short, "a terminal's output ended while it still runs; ending it");
                let code = Self::end_exec(&short, handle, output).await;
                return (
                    TerminalCloseReason::Error("the connection to podman was lost".into()),
                    code,
                );
            }
        };
        match exit {
            TerminalExit::Exited { code } => (TerminalCloseReason::Exited, Some(code)),
            TerminalExit::CannotRun { code, .. } => {
                let command = self.target.argv.first().map_or("", String::as_str);
                (
                    TerminalCloseReason::Error(format!("cannot run {command}")),
                    Some(code),
                )
            }
            TerminalExit::ContainerStopped => (self.stopped().await, None),
        }
    }

    /// `replaced by g<n>` when a newer generation of the service runs, `container stopped`
    /// otherwise.
    async fn stopped(&self) -> TerminalCloseReason {
        let newer = match self.inner.runtime.managed().await {
            Ok(containers) => containers
                .iter()
                .filter_map(|info| self.target.replaced_by(info))
                .max(),
            Err(err) => {
                tracing::warn!(error = %err, "cannot list containers to tell a replaced terminal");
                None
            }
        };
        match newer {
            Some(generation) => TerminalCloseReason::ReplacedBy { generation },
            None => TerminalCloseReason::ContainerStopped,
        }
    }

    /// Ends the exec through the runtime and waits for its exit; its code when one shows.
    async fn end_exec(
        short: &ShortId,
        handle: &TerminalHandle,
        output: &mut Fuse<TerminalOutput>,
    ) -> Option<i64> {
        let ending = Self::signal(short, handle).await;
        Self::exit_code(short, handle, output, ending).await
    }

    /// Signals the exec to end (ADR-0076 §5); `None` when that failed.
    async fn signal(short: &ShortId, handle: &TerminalHandle) -> Option<TerminalEnding> {
        match handle.end().await {
            Ok(TerminalEnding::Abandoned) => {
                tracing::warn!(session = %short, "a terminal still runs after SIGHUP and SIGKILL; it ends with its container");
                Some(TerminalEnding::Abandoned)
            }
            Ok(ending) => Some(ending),
            Err(err) => {
                tracing::warn!(session = %short, error = %err, "cannot end a terminal");
                None
            }
        }
    }

    /// Waits for the exit of an exec that `ending` ended; its code when one shows.
    async fn exit_code(
        short: &ShortId,
        handle: &TerminalHandle,
        output: &mut Fuse<TerminalOutput>,
        ending: Option<TerminalEnding>,
    ) -> Option<i64> {
        let wait = match ending? {
            TerminalEnding::Ended => Bridge::EXIT_WAIT,
            TerminalEnding::ContainerGone => Bridge::GONE_WAIT,
            TerminalEnding::Abandoned => return None,
        };
        let drain = async { while output.next().await.is_some() {} };
        let exit = tokio::time::timeout(wait, async { tokio::join!(drain, handle.exit()).1 }).await;
        match exit {
            Ok(Ok(TerminalExit::Exited { code } | TerminalExit::CannotRun { code, .. })) => {
                Some(code)
            }
            Ok(Ok(TerminalExit::ContainerStopped)) => None,
            Ok(Err(err)) => {
                tracing::warn!(session = %short, error = %err, "cannot read how an ended terminal exited");
                None
            }
            Err(_) => {
                tracing::warn!(session = %short, "an ended terminal did not exit in time");
                None
            }
        }
    }
}
