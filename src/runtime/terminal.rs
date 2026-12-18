//! Interactive TTY execs: an operator's terminal in a running container (ADR-0076,
//! docs/architecture.md §14).
//!
//! [`ContainerRuntime::open_terminal`] starts a [`TerminalSession`]: raw output, an input sink,
//! and a [`TerminalHandle`] to resize it, end it and read how it ended. Closing the input or
//! dropping the output ends nothing (§1.10), so every ending but the command's own exit is
//! [`TerminalHandle::end`], which signals the session's process groups from inside the
//! container. That needs `sh` in the image, which [`ContainerRuntime::probe_sh`] checks before a
//! session opens. [`ContainerRuntime::leftover_terminals`] finds the sessions a crashed hoster
//! left behind.
//!
//! Nothing typed or shown is logged: tracing names exec ids and lifecycle only.
//!
//! [`ContainerRuntime::open_terminal`]: super::ContainerRuntime::open_terminal
//! [`ContainerRuntime::probe_sh`]: super::ContainerRuntime::probe_sh
//! [`ContainerRuntime::leftover_terminals`]: super::ContainerRuntime::leftover_terminals

use std::fmt;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures_util::Stream;
use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use super::exec::{ExecOutput, ExecProcess, OutputTail};
use super::{ContainerInfo, ExecOutcome, RuntimeError};

/// A terminal's size in character cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TerminalSize {
    pub cols: u16,
    pub rows: u16,
}

/// What to run in a terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalSpec {
    /// argv[0] and its arguments, run without a shell. Never empty.
    pub argv: Vec<String>,
    /// The exec's `User` (`postgres`, `0`, `1000:1000`); the container's user when `None`.
    pub user: Option<String>,
    /// The first size, set at create: podman refuses a resize before the exec has started.
    pub size: TerminalSize,
}

/// What ADR-0076 §1's `sh` probe found: `["sh", "-c", "exit 0"]` run as the session's user,
/// without a TTY or stdin. A terminal opens only after [`ShProbe::Ready`].
///
/// A container that is gone or stopping is not a probe result but
/// [`RuntimeError::NotFound`] or [`RuntimeError::NotRunning`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShProbe {
    /// `sh` ran and exited 0.
    Ready,
    /// Podman could not execute `sh` (architecture §5.5's cannot-run detection): the image has
    /// none. `reason` is podman's OCI runtime error.
    NoSh { reason: String },
    /// Podman does not know the user or group (`unable to find user nosuchuser: no matching
    /// entries in passwd file`). `message` is podman's.
    UnknownUser { message: String },
    /// Anything else: `sh` exited non-zero or did not answer in time. `message` says which, with
    /// the end of what it printed.
    Failed { message: String },
}

impl ShProbe {
    /// The probe's command.
    pub const ARGV: [&str; 3] = ["sh", "-c", "exit 0"];
    /// How long the probe may take.
    pub const TIMEOUT: Duration = Duration::from_secs(10);
    /// How much of a failed probe's output its message keeps.
    const MESSAGE_CHARS: usize = 256;

    /// Whether podman's message for a refused exec start says the user or group is unknown.
    pub(super) fn unknown_user(message: &str) -> bool {
        const PHRASES: [&str; 3] = [
            "unable to find user",
            "unable to find group",
            "no matching entries in",
        ];
        let message = message.to_ascii_lowercase();
        PHRASES.iter().any(|phrase| message.contains(phrase))
    }
}

/// The probe's result from its exec's outcome.
impl From<&ExecOutcome> for ShProbe {
    fn from(outcome: &ExecOutcome) -> Self {
        match outcome {
            ExecOutcome::Exited { code: 0, .. } => Self::Ready,
            ExecOutcome::CannotRun { reason, .. } => Self::NoSh {
                reason: reason.clone(),
            },
            ExecOutcome::Exited { code, output } => {
                let output = output.as_ref().trim();
                let start = output
                    .char_indices()
                    .rev()
                    .nth(Self::MESSAGE_CHARS - 1)
                    .map_or(0, |(i, _)| i);
                let message = if output.is_empty() {
                    format!("sh exited with {code}")
                } else {
                    format!("sh exited with {code}: {}", output[start..].escape_debug())
                };
                Self::Failed { message }
            }
            ExecOutcome::TimedOut { .. } => Self::Failed {
                message: format!("sh did not exit within {} s", Self::TIMEOUT.as_secs()),
            },
        }
    }
}

/// How a terminal's command ended, from exec inspect once its output has closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalExit {
    /// The command exited with `code`, the container still running. After
    /// [`TerminalHandle::end`] this is the signal's code (129 for `SIGHUP`, 137 for `SIGKILL`).
    Exited { code: i64 },
    /// Podman could not execute argv[0] (architecture §5.5); `reason` is its OCI runtime
    /// error, the only thing the session printed.
    CannotRun { code: i64, reason: String },
    /// The container stopped, crashed or was removed under the session: exit 137 with the
    /// container no longer running, or the session gone with it.
    ContainerStopped,
}

/// What [`TerminalHandle::end`] (or [`ContainerRuntime::end_leftover_terminal`]) achieved.
///
/// [`ContainerRuntime::end_leftover_terminal`]: super::ContainerRuntime::end_leftover_terminal
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalEnding {
    /// Exec inspect shows the session ended: signalled, or it had ended already.
    Ended,
    /// The container is stopping or gone, so nothing was signalled. The session's output ends
    /// by itself once the container's processes are gone.
    ContainerGone,
    /// It still ran after `SIGHUP` and `SIGKILL` (a warning is logged); it ends with the
    /// container.
    Abandoned,
}

/// A running terminal, in three parts that can be moved to different tasks: read `output` until
/// it ends, write the operator's keys to `input`, and resize, end and await the exit through
/// `handle`.
#[derive(Debug)]
pub struct TerminalSession {
    pub output: TerminalOutput,
    pub input: TerminalInput,
    pub handle: TerminalHandle,
}

/// The terminal's output: raw bytes as the TTY wrote them (stdout and stderr in one stream, no
/// multiplex header), in chunks as read, not split at lines. It is read only as fast as it is
/// polled, so a slow reader slows the session instead of buffering. It ends when the command
/// exits, the container stops or the connection to podman fails; dropping it ends nothing.
pub struct TerminalOutput(BoxStream<'static, Bytes>);

impl TerminalOutput {
    pub(super) fn new(stream: BoxStream<'static, Bytes>) -> Self {
        Self(stream)
    }
}

impl Stream for TerminalOutput {
    type Item = Bytes;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Bytes>> {
        self.0.as_mut().poll_next(cx)
    }
}

impl fmt::Debug for TerminalOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TerminalOutput")
    }
}

/// The terminal's input: what is written reaches the TTY as typed (`\x03` is Ctrl-C). Closing
/// or dropping it ends nothing.
pub struct TerminalInput(Pin<Box<dyn AsyncWrite + Send>>);

impl TerminalInput {
    pub(super) fn new(sink: Pin<Box<dyn AsyncWrite + Send>>) -> Self {
        Self(sink)
    }

    /// Writes `bytes` and flushes them.
    pub async fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.0.write_all(bytes).await?;
        self.0.flush().await
    }
}

impl fmt::Debug for TerminalInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TerminalInput")
    }
}

/// Controls a terminal session; clones control the same one.
///
/// Once no clone is left, a session whose exit was never read is ended in the background, so a
/// caller that forgets [`Self::end`] leaves nothing running.
#[derive(Debug, Clone)]
pub struct TerminalHandle(Arc<dyn Control>);

impl TerminalHandle {
    pub(super) fn new(control: Arc<dyn Control>) -> Self {
        Self(control)
    }

    /// The exec session's id, for logs.
    pub fn id(&self) -> &str {
        self.0.id()
    }

    /// Resizes the TTY.
    pub async fn resize(&self, size: TerminalSize) -> Result<(), RuntimeError> {
        self.0.resize(size).await
    }

    /// Ends the session (ADR-0076 §5 "Ending the exec"): `SIGHUP` to the terminal's foreground
    /// process group when a job runs there, to the shell's group 0.5 s later, each from a short
    /// `sh -c "kill …"` exec as the session's user; `SIGKILL` the same way when exec inspect
    /// still shows it running 2 s later. Returns once exec inspect shows it ended, or with
    /// [`TerminalEnding::ContainerGone`] or [`TerminalEnding::Abandoned`]. The output then ends;
    /// read [`Self::exit`] as usual.
    pub async fn end(&self) -> Result<TerminalEnding, RuntimeError> {
        self.0.end().await
    }

    /// How the session ended. Waits until exec inspect shows it ended, so read the output to its
    /// end first: a command blocked on writing never ends. Every call answers the same, and
    /// reading it removes the finished session in the background.
    pub async fn exit(&self) -> Result<TerminalExit, RuntimeError> {
        self.0.exit().await
    }
}

/// What a runtime implements behind a [`TerminalHandle`].
pub(super) trait Control: Send + Sync + fmt::Debug {
    fn id(&self) -> &str;
    fn resize(&self, size: TerminalSize) -> BoxFuture<'_, Result<(), RuntimeError>>;
    fn end(&self) -> BoxFuture<'_, Result<TerminalEnding, RuntimeError>>;
    fn exit(&self) -> BoxFuture<'_, Result<TerminalExit, RuntimeError>>;
}

/// A session hoster did not open in this run, found by
/// [`ContainerRuntime::leftover_terminals`]: a running exec with a TTY in a running managed
/// container.
///
/// [`ContainerRuntime::leftover_terminals`]: super::ContainerRuntime::leftover_terminals
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftoverTerminal {
    /// The container, with the labels that name its stack, service and generation.
    pub container: ContainerInfo,
    /// The exec session's id.
    pub exec: String,
    /// The user it runs as, as exec inspect reports it; `None` for the container's.
    pub user: Option<String>,
    /// Its command, as exec inspect reports it.
    pub command: Vec<String>,
}

/// The start of a session's output, kept only to tell podman's cannot-run error from the
/// command's own output (architecture §5.5): once more than [`ExecOutput::MAX_BYTES`] arrived,
/// it is no longer podman's one line and nothing more is kept.
#[derive(Debug, Default)]
pub(super) struct OutputHead {
    head: OutputTail,
    seen: usize,
}

impl OutputHead {
    /// Notes a chunk of output.
    pub(super) fn push(&mut self, bytes: &[u8]) {
        self.seen = self.seen.saturating_add(bytes.len());
        if self.seen <= ExecOutput::MAX_BYTES {
            self.head.push(bytes);
        }
    }

    /// How a session whose command exited with `code` ended, the container still running.
    pub(super) fn exit(&self, code: i64) -> TerminalExit {
        if self.seen > ExecOutput::MAX_BYTES {
            return TerminalExit::Exited { code };
        }
        match ExecOutcome::finished(code, self.head.snapshot()) {
            ExecOutcome::CannotRun { code, reason, .. } => TerminalExit::CannotRun { code, reason },
            _ => TerminalExit::Exited { code },
        }
    }
}

/// A shared [`OutputHead`].
pub(super) type SharedHead = Arc<Mutex<OutputHead>>;

/// The two process groups of a running terminal, in the container's PID numbering, read from
/// `/proc` through the exec's host PID (architecture §14 "How it ends", step 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SessionGroups {
    /// The shell's group: the exec's own (`NSpgid` in `/proc/<pid>/status`).
    pub(super) shell: u32,
    /// The terminal's foreground group when a job other than the shell holds it, mapped from
    /// `tpgid` in `/proc/<pid>/stat` through `/proc/<tpgid>/status` (`NSpid`). `None` with an idle
    /// shell, and when the group's leader is gone so `/proc/<tpgid>` cannot be read.
    pub(super) foreground: Option<u32>,
}

impl SessionGroups {
    /// How long the foreground group gets before the shell's is signalled.
    pub(super) const FOREGROUND_FIRST: Duration = Duration::from_millis(500);
    /// How long after the last signal exec inspect must show the session ended.
    pub(super) const SETTLE: Duration = Duration::from_secs(2);

    /// Reads the groups of `process`, checking through its pidfd that it was alive throughout:
    /// `None` once it has exited, also when that made `/proc` unreadable under the read.
    pub(super) fn read_live(process: &ExecProcess) -> io::Result<Option<Self>> {
        match Self::read(process.pid()) {
            Ok(groups) => Ok(process.is_alive().then_some(groups)),
            Err(_) if !process.is_alive() => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Reads the groups of the process with host PID `pid`.
    pub(super) fn read(pid: i64) -> io::Result<Self> {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
        let shell = Self::namespaced(&status, "NSpgid:")?;
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
        let (group, terminal_group) = Self::stat_groups(&stat)?;
        let foreground = (terminal_group > 0 && terminal_group != group)
            .then(|| std::fs::read_to_string(format!("/proc/{terminal_group}/status")))
            .and_then(Result::ok)
            .and_then(|status| Self::namespaced(&status, "NSpid:").ok())
            .filter(|&foreground| foreground != shell);
        Ok(Self { shell, foreground })
    }

    /// The last (innermost namespace's) value of a `/proc/<pid>/status` line such as
    /// `NSpgid:\t1947671\t92`.
    fn namespaced(status: &str, key: &str) -> io::Result<u32> {
        status
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .and_then(|values| values.split_whitespace().last())
            .and_then(|value| value.parse().ok())
            .filter(|&id| id > 0)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("no {key}")))
    }

    /// The process group (field 5) and the terminal's foreground group (field 8, `tpgid`, -1
    /// without a terminal) from `/proc/<pid>/stat`, in the reader's numbering. The command
    /// name (field 2) may hold spaces and parentheses, so fields are counted from its last `)`.
    fn stat_groups(stat: &str) -> io::Result<(i64, i64)> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "unreadable stat");
        let (_, fields) = stat.rsplit_once(')').ok_or_else(invalid)?;
        let fields: Vec<&str> = fields.split_whitespace().collect();
        let field = |n: usize| {
            fields
                .get(n - 3)
                .and_then(|value| value.parse::<i64>().ok())
                .ok_or_else(invalid)
        };
        Ok((field(5)?, field(8)?))
    }

    /// The groups to signal, the foreground one first.
    pub(super) fn in_order(self) -> impl Iterator<Item = u32> {
        self.foreground
            .into_iter()
            .chain(std::iter::once(self.shell))
    }
}

/// A signal sent to a terminal's process groups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GroupSignal {
    Hangup,
    Kill,
}

impl GroupSignal {
    /// The in-container command that sends it to `group`: the shell's `kill` builtin, the only
    /// portable one (procps-ng's binary exits 1 even when it signalled, busybox's rejects `--`,
    /// and slim images have none).
    pub(super) fn argv(self, group: u32) -> Vec<String> {
        let name = match self {
            Self::Hangup => "HUP",
            Self::Kill => "KILL",
        };
        vec![
            "sh".to_owned(),
            "-c".to_owned(),
            format!("kill -{name} -{group}"),
        ]
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::CommandExt;

    use super::*;

    #[test]
    fn groups_come_from_the_innermost_namespace() {
        let status = "Name:\tbash\nNSpid:\t1947671\t92\nNSpgid:\t1947671\t92\nNSsid:\t1\t1\n";
        assert_eq!(SessionGroups::namespaced(status, "NSpgid:").unwrap(), 92);
        assert_eq!(SessionGroups::namespaced(status, "NSpid:").unwrap(), 92);
        // Outside a PID namespace there is one value.
        assert_eq!(
            SessionGroups::namespaced("NSpgid:\t4711\n", "NSpgid:").unwrap(),
            4711
        );
        assert!(SessionGroups::namespaced("Name:\tx\n", "NSpgid:").is_err());
        assert!(SessionGroups::namespaced("NSpgid:\t0\n", "NSpgid:").is_err());
    }

    #[test]
    fn stat_groups_skip_a_command_name_with_spaces_and_parentheses() {
        let stat = "1953638 (we ird) (x) S 1953600 1953638 1953638 34816 1953700 4194560 0 0";
        assert_eq!(
            SessionGroups::stat_groups(stat).unwrap(),
            (1_953_638, 1_953_700)
        );
        let no_tty = "12 (sleep) S 1 12 12 0 -1 4194560";
        assert_eq!(SessionGroups::stat_groups(no_tty).unwrap(), (12, -1));
        assert!(SessionGroups::stat_groups("12 (sleep").is_err());
        assert!(SessionGroups::stat_groups("12 (sleep) S 1").is_err());
    }

    #[test]
    fn a_process_without_a_terminal_has_only_its_own_group() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = i64::from(child.id());
        let groups = SessionGroups::read(pid).unwrap();
        assert_eq!(i64::from(groups.shell), pid);
        assert_eq!(groups.foreground, None);
        assert_eq!(groups.in_order().collect::<Vec<_>>(), [groups.shell]);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(SessionGroups::read(i64::from(u32::MAX)).is_err());
    }

    #[test]
    fn a_process_that_exits_under_the_read_has_no_groups() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let process = ExecProcess::open(i64::from(child.id())).unwrap();
        let groups = SessionGroups::read_live(&process).unwrap().unwrap();
        assert_eq!(i64::from(groups.shell), process.pid());
        // Reaped: its `/proc` entry is gone, as when conmon reaps an exec's process.
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(SessionGroups::read(process.pid()).is_err());
        assert_eq!(SessionGroups::read_live(&process).unwrap(), None);
    }

    #[test]
    fn the_foreground_group_goes_first() {
        let groups = SessionGroups {
            shell: 92,
            foreground: Some(161),
        };
        assert_eq!(groups.in_order().collect::<Vec<_>>(), [161, 92]);
    }

    #[test]
    fn signals_use_the_shells_kill_builtin() {
        assert_eq!(GroupSignal::Hangup.argv(92), ["sh", "-c", "kill -HUP -92"]);
        assert_eq!(GroupSignal::Kill.argv(7), ["sh", "-c", "kill -KILL -7"]);
    }

    #[test]
    fn the_probe_tells_no_sh_from_other_failures() {
        assert_eq!(
            ShProbe::from(&ExecOutcome::finished(0, ExecOutput::default())),
            ShProbe::Ready
        );
        let no_sh = "Error: crun: executable file `sh` not found in $PATH: No such file or \
                     directory: OCI runtime attempted to invoke a command that was not found\n";
        let ShProbe::NoSh { reason } =
            ShProbe::from(&ExecOutcome::finished(127, ExecOutput::from(no_sh)))
        else {
            panic!("not NoSh");
        };
        assert!(reason.contains("`sh` not found"), "{reason}");
        assert_eq!(
            ShProbe::from(&ExecOutcome::finished(2, "boom\n".into())),
            ShProbe::Failed {
                message: "sh exited with 2: boom".into()
            }
        );
        assert_eq!(
            ShProbe::from(&ExecOutcome::finished(1, ExecOutput::default())),
            ShProbe::Failed {
                message: "sh exited with 1".into()
            }
        );
        let long = format!("{}end", "x".repeat(1000));
        let ShProbe::Failed { message } =
            ShProbe::from(&ExecOutcome::finished(1, long.as_str().into()))
        else {
            panic!("not Failed");
        };
        assert!(message.ends_with("xxxend"), "{message}");
        assert!(message.len() < 300, "{message}");
        let (exec, _guard) = super::super::RunningExec::new();
        assert!(matches!(
            ShProbe::from(&ExecOutcome::TimedOut {
                output: ExecOutput::default(),
                exec
            }),
            ShProbe::Failed { .. }
        ));
    }

    #[test]
    fn unknown_users_and_groups_are_recognised() {
        for message in [
            "container c: unable to find user nosuchuser: no matching entries in passwd file \
             (HTTP 500)",
            "unable to find group nogroup: no matching entries in group file",
        ] {
            assert!(ShProbe::unknown_user(message), "{message}");
        }
        assert!(!ShProbe::unknown_user("container state improper"));
    }

    #[test]
    fn only_podmans_lone_error_is_cannot_run() {
        let mut head = OutputHead::default();
        head.push(b"Error: crun: executable file `nope` not found in $PATH: OCI runtime ");
        head.push(b"attempted to invoke a command that was not found\r\n");
        assert!(matches!(
            head.exit(127),
            TerminalExit::CannotRun { code: 127, .. }
        ));
        assert_eq!(head.exit(0), TerminalExit::Exited { code: 0 });

        let mut head = OutputHead::default();
        head.push(b"$ nope\r\nsh: nope: not found\r\n");
        assert_eq!(head.exit(127), TerminalExit::Exited { code: 127 });

        // Once more than the ring arrived, nothing is podman's lone error any more.
        let mut head = OutputHead::default();
        head.push(&[b'x'; ExecOutput::MAX_BYTES]);
        head.push(b"Error: x: OCI runtime error\n");
        assert_eq!(head.exit(127), TerminalExit::Exited { code: 127 });
    }
}
