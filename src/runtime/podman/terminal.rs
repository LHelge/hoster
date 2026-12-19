//! Terminals on podman (ADR-0076, architecture §14): a TTY exec through the compat API, ended
//! from inside the container by `sh -c "kill …"` execs as the session's user, never by the
//! host's `kill(-pgid)` of §5.5 (architecture §1.10 has the podman facts).

use std::io;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::Duration;

use bollard::container::LogOutput;
use bollard::errors::Error as BollardError;
use bollard::exec::{ResizeExecOptions, StartExecOptions, StartExecResults};
use bollard::models::{ExecConfig, ExecInspectResponse};
use futures_util::future::BoxFuture;
use futures_util::stream::{self, BoxStream};
use futures_util::{FutureExt, StreamExt};
use tokio::sync::OnceCell;
use tokio::time::Instant;

use super::super::exec::{Argv, ExecProcess};
use super::super::terminal::{
    Control, GroupSignal, SessionGroups, SharedHead, TerminalHandle, TerminalInput, TerminalOutput,
    TerminalSize,
};
use super::super::{
    ContainerId, ContainerInfo, ContainerRuntime, ExecOutcome, LeftoverTerminal, ObjectKind,
    Operation, RuntimeError, ShProbe, TerminalEnding, TerminalExit, TerminalSession, TerminalSpec,
};
use super::{Call, PodmanRuntime, joined};

impl PodmanRuntime {
    /// How long one `kill` exec may take.
    const KILL_TIMEOUT: Duration = Duration::from_secs(5);
    /// How often exec inspect is asked whether a signalled terminal has ended.
    const ENDED_POLL: Duration = Duration::from_millis(100);
    /// How long a container that a terminal's exit 137 came with may still report `running`:
    /// compat inspect does while it stops (architecture §5.5).
    const STOPPING: Duration = Duration::from_secs(2);

    /// [`ContainerRuntime::probe_sh`]: an ordinary exec as `user`, read by
    /// `ShProbe::from`. Podman refuses to start an exec for an unknown user or group
    /// with a 500 whose message says so.
    pub(super) async fn probe_terminal_shell(
        &self,
        id: &ContainerId,
        user: Option<&str>,
    ) -> Result<ShProbe, RuntimeError> {
        let argv = ShProbe::ARGV.map(str::to_owned);
        match self.exec_as(id, &argv, user, ShProbe::TIMEOUT).await {
            Ok(outcome) => Ok(ShProbe::from(&outcome)),
            Err(RuntimeError::Api { message, .. }) if ShProbe::unknown_user(&message) => {
                Ok(ShProbe::UnknownUser { message })
            }
            Err(err) => Err(err),
        }
    }

    /// [`ContainerRuntime::open_terminal`]. Create and start run as a task of their own, so a
    /// caller that gives up half-way still gets a session built, whose drop then ends the exec.
    pub(super) async fn start_terminal(
        &self,
        id: &ContainerId,
        spec: &TerminalSpec,
    ) -> Result<TerminalSession, RuntimeError> {
        Argv::try_from(&spec.argv[..])?;
        let runtime = self.clone();
        let container = id.to_string();
        let spec = spec.clone();
        joined(tokio::spawn(async move { runtime.attach_terminal(container, spec).await }).await)
    }

    /// Creates the TTY exec and starts it attached.
    async fn attach_terminal(
        self,
        container: String,
        spec: TerminalSpec,
    ) -> Result<TerminalSession, RuntimeError> {
        let call = Call::new(Operation::Terminal, ObjectKind::Container, &container);
        let created = self
            .docker
            .create_exec(&container, TerminalRequest(&spec))
            .await
            .map_err(|err| call.error(err))?;
        let exec = created.id;
        let options = StartExecOptions {
            detach: false,
            tty: true,
            output_capacity: None,
        };
        let started = match self.docker.start_exec(&exec, Some(options)).await {
            Ok(StartExecResults::Attached { output, input }) => (output, input),
            Ok(StartExecResults::Detached) => {
                self.remove_later(exec);
                return Err(RuntimeError::Api {
                    operation: Operation::Terminal,
                    message: format!("container {container}: podman started the exec detached"),
                });
            }
            Err(err) => {
                self.remove_later(exec);
                return Err(match err {
                    // The session went between create and start, with its container.
                    BollardError::DockerResponseServerError {
                        status_code: 404, ..
                    } => RuntimeError::NotRunning { name: container },
                    other => call.error(other),
                });
            }
        };
        let (output, input) = started;
        tracing::debug!(%container, %exec, "terminal started");
        let head = SharedHead::default();
        let output = TerminalOutput::new(Self::terminal_output(
            output,
            Arc::clone(&head),
            exec.clone(),
        ));
        let control = PodmanTerminal {
            session: Session {
                runtime: self,
                container,
                exec,
                user: spec.user,
                head,
            },
            exit: OnceCell::new(),
        };
        Ok(TerminalSession {
            output,
            input: TerminalInput::new(input),
            handle: TerminalHandle::new(Arc::new(control)),
        })
    }

    /// The attached stream's raw chunks, noted in `head`, until it ends or fails. A failure is
    /// logged without content: the exec may run on, and exec inspect tells.
    fn terminal_output(
        output: std::pin::Pin<
            Box<dyn futures_util::Stream<Item = Result<LogOutput, BollardError>> + Send>,
        >,
        head: SharedHead,
        exec: String,
    ) -> BoxStream<'static, bytes::Bytes> {
        stream::unfold(output, move |mut output| {
            let head = Arc::clone(&head);
            let exec = exec.clone();
            async move {
                loop {
                    match output.next().await? {
                        Ok(
                            LogOutput::Console { message }
                            | LogOutput::StdOut { message }
                            | LogOutput::StdErr { message },
                        ) => {
                            head.lock().expect("never poisoned").push(&message);
                            return Some((message, output));
                        }
                        Ok(LogOutput::StdIn { .. }) => {}
                        Err(err) => {
                            tracing::debug!(%exec, error = %err, "terminal output ended with an error");
                            return None;
                        }
                    }
                }
            }
        })
        .boxed()
    }

    /// [`ContainerRuntime::leftover_terminals`]: inspects each exec session in `ExecIDs` of
    /// every running managed container. `ExecIDs` keeps exited sessions too, so only one that
    /// is `Running` with `ProcessConfig.tty` counts. A container or session that went away
    /// meanwhile is skipped (podman 6.2.1 answers the inspect of a container it is removing
    /// with a 500 "no such container", not a 404).
    pub(super) async fn list_leftover_terminals(
        &self,
    ) -> Result<Vec<LeftoverTerminal>, RuntimeError> {
        let mut leftovers = Vec::new();
        for container in self.list_managed().await? {
            if !container.state.is_running() {
                continue;
            }
            let call = Call::new(
                Operation::Terminal,
                ObjectKind::Container,
                container.id.as_ref(),
            );
            let inspect = match self
                .docker
                .inspect_container(container.id.as_ref(), None)
                .await
            {
                Ok(inspect) => inspect,
                // Removed since the listing: a 404, or a 500 "no such container" while podman
                // is removing it.
                Err(BollardError::DockerResponseServerError {
                    status_code: 404, ..
                }) => continue,
                Err(BollardError::DockerResponseServerError { message, .. })
                    if message.contains("no such container") =>
                {
                    continue;
                }
                Err(err) => return Err(call.error(err)),
            };
            let sessions = inspect.exec_ids.clone().unwrap_or_default();
            if sessions.is_empty() {
                continue;
            }
            let info = ContainerInfo::from(inspect);
            for exec in sessions {
                let session = match self.docker.inspect_exec(&exec).await {
                    Ok(session) => session,
                    Err(BollardError::DockerResponseServerError {
                        status_code: 404, ..
                    }) => continue,
                    Err(err) => {
                        tracing::warn!(%exec, error = %err, "cannot inspect an exec session; it is not swept");
                        continue;
                    }
                };
                let config = session.process_config.unwrap_or_default();
                if session.running != Some(true) || config.tty != Some(true) {
                    continue;
                }
                let command = config
                    .entrypoint
                    .filter(|entrypoint| !entrypoint.is_empty())
                    .into_iter()
                    .chain(config.arguments.unwrap_or_default())
                    .collect();
                leftovers.push(LeftoverTerminal {
                    container: info.clone(),
                    exec,
                    user: config.user.filter(|user| !user.is_empty()),
                    command,
                });
            }
        }
        Ok(leftovers)
    }

    /// [`ContainerRuntime::end_leftover_terminal`].
    pub(super) async fn end_leftover(
        &self,
        terminal: &LeftoverTerminal,
    ) -> Result<TerminalEnding, RuntimeError> {
        let session = Session {
            runtime: self.clone(),
            container: terminal.container.id.to_string(),
            exec: terminal.exec.clone(),
            user: terminal.user.clone(),
            head: SharedHead::default(),
        };
        let ending = session.end().await?;
        if ending == TerminalEnding::Ended {
            self.remove_later(terminal.exec.clone());
        }
        Ok(ending)
    }
}

/// One terminal's exec session, by the ids and user that ending it needs.
#[derive(Debug, Clone)]
struct Session {
    runtime: PodmanRuntime,
    container: String,
    exec: String,
    /// The exec's `User`, which the `kill` execs run as.
    user: Option<String>,
    head: SharedHead,
}

impl Session {
    fn call(&self) -> Call<'_> {
        Call::new(Operation::Terminal, ObjectKind::Container, &self.container)
    }

    async fn resize(&self, size: TerminalSize) -> Result<(), RuntimeError> {
        let options = ResizeExecOptions {
            height: size.rows,
            width: size.cols,
        };
        self.runtime
            .docker
            .resize_exec(&self.exec, options)
            .await
            .map_err(|err| self.call().error(err))
    }

    /// ADR-0076 §5 "Ending the exec": `SIGHUP` to the groups, the foreground one first, then
    /// `SIGKILL` the same way if exec inspect still shows the session running
    /// [`SessionGroups::SETTLE`] later, then a warning.
    async fn end(&self) -> Result<TerminalEnding, RuntimeError> {
        let Some(groups) = self.groups().await? else {
            return Ok(TerminalEnding::Ended);
        };
        for signal in [GroupSignal::Hangup, GroupSignal::Kill] {
            if self.signal(groups, signal).await.is_break() {
                tracing::debug!(exec = %self.exec, "the terminal's container is stopping or gone");
                return Ok(TerminalEnding::ContainerGone);
            }
            if self.ended_within(SessionGroups::SETTLE).await {
                tracing::debug!(exec = %self.exec, ?signal, "ended a terminal");
                return Ok(TerminalEnding::Ended);
            }
        }
        tracing::warn!(
            container = %self.container,
            exec = %self.exec,
            "a terminal still runs after SIGHUP and SIGKILL; it ends with its container"
        );
        Ok(TerminalEnding::Abandoned)
    }

    /// The process groups of the running session, read behind architecture §5.5's pidfd guard:
    /// the host PID while exec inspect shows it running, a pidfd for it, inspect again for the
    /// same PID, `/proc`, and the pidfd still live after. `None` once it is not running.
    async fn groups(&self) -> Result<Option<SessionGroups>, RuntimeError> {
        let Some(pid) = self.running_pid().await? else {
            return Ok(None);
        };
        let process = match ExecProcess::open(pid) {
            Ok(process) => process,
            Err(err) if err.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error()) => {
                return Ok(None);
            }
            Err(err) => return Err(self.unreadable(pid, &err)),
        };
        if self.running_pid().await? != Some(process.pid()) {
            return Ok(None);
        }
        // A session that ends under the read is no error: there is nothing left to signal.
        SessionGroups::read_live(&process).map_err(|err| self.unreadable(pid, &err))
    }

    /// The host PID while exec inspect shows the session running.
    async fn running_pid(&self) -> Result<Option<i64>, RuntimeError> {
        match self.runtime.docker.inspect_exec(&self.exec).await {
            Ok(ExecInspectResponse {
                running: Some(true),
                pid: Some(pid),
                ..
            }) if pid > 0 => Ok(Some(pid)),
            Ok(_)
            | Err(BollardError::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(None),
            Err(err) => Err(self.call().error(err)),
        }
    }

    fn unreadable(&self, pid: i64, err: &io::Error) -> RuntimeError {
        RuntimeError::Api {
            operation: Operation::Terminal,
            message: format!(
                "container {}: cannot read the process groups of exec {} (PID {pid}): {err}",
                self.container, self.exec
            ),
        }
    }

    /// Sends `signal` to each group, the foreground one first and the shell's
    /// [`SessionGroups::FOREGROUND_FIRST`] later, each by a `kill` exec as the session's user.
    /// The kill's exit code says nothing (exec inspect decides). Breaks when the container is
    /// stopping or gone, so nothing could be signalled.
    async fn signal(&self, groups: SessionGroups, signal: GroupSignal) -> ControlFlow<()> {
        let id = ContainerId::from(self.container.clone());
        for (n, group) in groups.in_order().enumerate() {
            if n > 0 {
                tokio::time::sleep(SessionGroups::FOREGROUND_FIRST).await;
            }
            let argv = signal.argv(group);
            match self
                .runtime
                .exec_as(
                    &id,
                    &argv,
                    self.user.as_deref(),
                    PodmanRuntime::KILL_TIMEOUT,
                )
                .await
            {
                Ok(ExecOutcome::CannotRun { reason, .. }) => {
                    tracing::warn!(exec = %self.exec, %reason, "cannot run sh to end a terminal");
                }
                Ok(_) => {}
                Err(RuntimeError::NotRunning { .. } | RuntimeError::NotFound { .. }) => {
                    return ControlFlow::Break(());
                }
                Err(err) => {
                    tracing::debug!(exec = %self.exec, error = %err, "a kill exec for a terminal failed");
                }
            }
        }
        ControlFlow::Continue(())
    }

    /// Whether exec inspect shows the session ended within `limit`.
    async fn ended_within(&self, limit: Duration) -> bool {
        let until = Instant::now() + limit;
        loop {
            if !self.runtime.exec_runs(&self.exec).await {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            tokio::time::sleep(PodmanRuntime::ENDED_POLL).await;
        }
    }

    /// How the session ended, once exec inspect shows it has (architecture §14 "How it ends"),
    /// and the finished session removed in the background.
    async fn exit(&self) -> Result<TerminalExit, RuntimeError> {
        const FIRST_WAIT: Duration = Duration::from_millis(20);
        const MAX_WAIT: Duration = Duration::from_millis(250);
        let mut wait = FIRST_WAIT;
        let code = loop {
            match self.runtime.docker.inspect_exec(&self.exec).await {
                Ok(inspect) if inspect.running == Some(true) => {
                    tokio::time::sleep(wait).await;
                    wait = (wait * 2).min(MAX_WAIT);
                }
                Ok(inspect) => break inspect.exit_code,
                // Removed with its container.
                Err(BollardError::DockerResponseServerError {
                    status_code: 404, ..
                }) => return Ok(TerminalExit::ContainerStopped),
                Err(err) => return Err(self.call().error(err)),
            }
        };
        self.runtime.remove_later(self.exec.clone());
        let code = code.ok_or_else(|| RuntimeError::Api {
            operation: Operation::Terminal,
            message: format!(
                "container {}: exec {} has no exit code",
                self.container, self.exec
            ),
        })?;
        if code == 137 && self.container_stopped().await {
            return Ok(TerminalExit::ContainerStopped);
        }
        Ok(self.head.lock().expect("never poisoned").exit(code))
    }

    /// Whether the container is gone or no longer running, allowing for compat inspect's
    /// `running` while it stops.
    async fn container_stopped(&self) -> bool {
        let id = ContainerId::from(self.container.clone());
        let until = Instant::now() + PodmanRuntime::STOPPING;
        loop {
            match self.runtime.inspect(&id).await {
                Ok(info) if info.state.is_running() => {
                    if Instant::now() >= until {
                        return false;
                    }
                    tokio::time::sleep(PodmanRuntime::ENDED_POLL).await;
                }
                Ok(_) | Err(RuntimeError::NotFound { .. }) => return true,
                Err(_) => return false,
            }
        }
    }
}

/// The [`Control`] behind a podman [`TerminalHandle`].
#[derive(Debug)]
struct PodmanTerminal {
    session: Session,
    exit: OnceCell<TerminalExit>,
}

impl Control for PodmanTerminal {
    fn id(&self) -> &str {
        &self.session.exec
    }

    fn resize(&self, size: TerminalSize) -> BoxFuture<'_, Result<(), RuntimeError>> {
        self.session.resize(size).boxed()
    }

    fn end(&self) -> BoxFuture<'_, Result<TerminalEnding, RuntimeError>> {
        self.session.end().boxed()
    }

    fn exit(&self) -> BoxFuture<'_, Result<TerminalExit, RuntimeError>> {
        async {
            self.exit
                .get_or_try_init(|| self.session.exit())
                .await
                .cloned()
        }
        .boxed()
    }
}

impl Drop for PodmanTerminal {
    /// The last handle is gone and nobody read the exit: end the session in the background, so
    /// a forgotten one leaves nothing running, then read its exit to remove it.
    fn drop(&mut self) {
        if self.exit.initialized() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let session = self.session.clone();
        runtime.spawn(async move {
            match session.end().await {
                Ok(TerminalEnding::Abandoned) => {}
                Ok(_) => {
                    if let Err(err) = session.exit().await {
                        tracing::debug!(exec = %session.exec, error = %err, "cannot read a dropped terminal's exit");
                    }
                }
                Err(err) => {
                    tracing::warn!(exec = %session.exec, error = %err, "cannot end a dropped terminal");
                }
            }
        });
    }
}

/// The compat exec create body of a terminal: a TTY of the spec's size, stdin, stdout and stderr
/// attached, `TERM=xterm-256color` on top of the container's environment, the spec's user, and
/// never privileged.
struct TerminalRequest<'a>(&'a TerminalSpec);

impl TerminalRequest<'_> {
    const TERM: &str = "TERM=xterm-256color";
}

impl From<TerminalRequest<'_>> for ExecConfig {
    fn from(TerminalRequest(spec): TerminalRequest<'_>) -> Self {
        Self {
            attach_stdin: Some(true),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            tty: Some(true),
            // `[rows, cols]`: the first size, since a resize before start fails (§1.10).
            console_size: Some(vec![spec.size.rows.into(), spec.size.cols.into()]),
            env: Some(vec![TerminalRequest::TERM.to_owned()]),
            cmd: Some(spec.argv.clone()),
            user: spec.user.clone(),
            privileged: Some(false),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use futures_util::TryStreamExt;

    use super::super::tests::{argv, exec_sessions, running_sleeper, sh, spec_for, with_stack};
    use super::*;
    use crate::runtime::{LogOptions, label};
    use crate::stack::Name;

    #[test]
    fn a_terminal_has_a_tty_of_its_first_size_and_is_never_privileged() {
        let spec = TerminalSpec {
            argv: vec!["psql".into()],
            user: Some("postgres".into()),
            size: TerminalSize {
                cols: 100,
                rows: 40,
            },
        };
        let config = ExecConfig::from(TerminalRequest(&spec));
        assert_eq!(config.tty, Some(true));
        assert_eq!(config.attach_stdin, Some(true));
        assert_eq!(config.attach_stdout, Some(true));
        assert_eq!(config.attach_stderr, Some(true));
        assert_eq!(config.console_size, Some(vec![40, 100]));
        assert_eq!(config.env, Some(vec!["TERM=xterm-256color".to_owned()]));
        assert_eq!(config.cmd, Some(vec!["psql".to_owned()]));
        assert_eq!(config.user.as_deref(), Some("postgres"));
        assert_eq!(config.privileged, Some(false));
        assert_eq!(config.working_dir, None);

        let spec = TerminalSpec { user: None, ..spec };
        assert_eq!(ExecConfig::from(TerminalRequest(&spec)).user, None);
    }

    /// How long a terminal test waits for output it expects.
    const WAIT: Duration = Duration::from_secs(20);

    fn terminal(args: &[&str], user: Option<&str>) -> TerminalSpec {
        TerminalSpec {
            argv: argv(args),
            user: user.map(str::to_owned),
            size: TerminalSize {
                cols: 100,
                rows: 40,
            },
        }
    }

    /// Reads `output` into `seen` until it holds `needle`.
    async fn read_until(output: &mut TerminalOutput, seen: &mut String, needle: &str) {
        let read = async {
            while !seen.contains(needle) {
                let Some(chunk) = output.next().await else {
                    panic!("the output ended before {needle:?}: {seen:?}");
                };
                seen.push_str(&String::from_utf8_lossy(&chunk));
            }
        };
        if tokio::time::timeout(WAIT, read).await.is_err() {
            panic!("no {needle:?} in time: {seen:?}");
        }
    }

    /// Reads `output` to its end.
    async fn read_to_end(output: &mut TerminalOutput) {
        tokio::time::timeout(WAIT, async { while output.next().await.is_some() {} })
            .await
            .expect("the output ends");
    }

    /// The command lines in the container, one per line.
    async fn processes(runtime: &PodmanRuntime, id: &ContainerId) -> String {
        sh(runtime, id, "ps -o args").await.1
    }

    /// Waits until the container runs a process whose command line is `command`.
    async fn wait_for_process(runtime: &PodmanRuntime, id: &ContainerId, command: &str) {
        let until = Instant::now() + WAIT;
        while !processes(runtime, id)
            .await
            .lines()
            .any(|line| line.trim() == command)
        {
            assert!(Instant::now() < until, "{command} never started");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Echo, the first size, a resize, Ctrl-C, an exit code, and a command podman cannot run.
    #[tokio::test]
    async fn a_terminal_echoes_resizes_interrupts_and_exits_on_real_podman() {
        with_stack(|runtime, stack| async move {
            let id = running_sleeper(&runtime, &stack).await;
            let TerminalSession {
                mut output,
                mut input,
                handle,
            } = runtime
                .open_terminal(&id, &terminal(&["sh"], None))
                .await
                .unwrap();
            let mut seen = String::new();
            input
                .write(b"echo TERM=$TERM; echo sum-$((40+2))\n")
                .await
                .unwrap();
            read_until(&mut output, &mut seen, "sum-42").await;
            assert!(seen.contains("TERM=xterm-256color"), "{seen:?}");

            input.write(b"stty size\n").await.unwrap();
            read_until(&mut output, &mut seen, "40 100").await;
            handle
                .resize(TerminalSize {
                    cols: 132,
                    rows: 50,
                })
                .await
                .unwrap();
            input.write(b"stty size\n").await.unwrap();
            read_until(&mut output, &mut seen, "50 132").await;

            input
                .write(b"sleep 100; echo not-interrupted\n")
                .await
                .unwrap();
            wait_for_process(&runtime, &id, "sleep 100").await;
            input.write(b"\x03").await.unwrap();
            input.write(b"echo rc=$?\n").await.unwrap();
            read_until(&mut output, &mut seen, "rc=130").await;
            // Only the typed line's echo, never the command's output. The line can be echoed
            // twice: typed while `stty size` still runs, the tty echoes it in cooked mode, and
            // the shell's line editor echoes it again after its prompt.
            assert_eq!(
                seen.matches("not-interrupted").count(),
                seen.matches("echo not-interrupted").count(),
                "{seen:?}"
            );

            input.write(b"exit 7\n").await.unwrap();
            read_to_end(&mut output).await;
            assert_eq!(
                handle.exit().await.unwrap(),
                TerminalExit::Exited { code: 7 }
            );
            assert_eq!(
                handle.exit().await.unwrap(),
                TerminalExit::Exited { code: 7 },
                "the same again"
            );

            let TerminalSession {
                mut output, handle, ..
            } = runtime
                .open_terminal(&id, &terminal(&["no-such-command"], None))
                .await
                .unwrap();
            read_to_end(&mut output).await;
            let exit = handle.exit().await.unwrap();
            let TerminalExit::CannotRun { code: 127, reason } = &exit else {
                panic!("{exit:?}");
            };
            assert!(reason.contains("no-such-command"), "{reason}");

            assert_eq!(exec_sessions(&runtime, &id).await, Vec::<String>::new());
        })
        .await;
    }

    /// `end()` leaves nothing running, for container root and another user, with an idle shell
    /// and with a job in the foreground.
    #[tokio::test]
    async fn ending_a_terminal_leaves_nothing_running_on_real_podman() {
        with_stack(|runtime, stack| async move {
            let id = running_sleeper(&runtime, &stack).await;
            for user in [None, Some("nobody")] {
                for job in [None, Some("sleep 301")] {
                    let case = format!("{user:?} {job:?}");
                    let TerminalSession {
                        mut output,
                        mut input,
                        handle,
                    } = runtime
                        .open_terminal(&id, &terminal(&["sh"], user))
                        .await
                        .unwrap();
                    let mut seen = String::new();
                    input.write(b"id -u\n").await.unwrap();
                    let uid = if user.is_some() { "65534" } else { "\n0" };
                    read_until(&mut output, &mut seen, uid).await;
                    if let Some(job) = job {
                        input.write(format!("{job}\n").as_bytes()).await.unwrap();
                        wait_for_process(&runtime, &id, job).await;
                    }
                    let started = Instant::now();
                    assert_eq!(handle.end().await.unwrap(), TerminalEnding::Ended, "{case}");
                    assert!(
                        started.elapsed() < Duration::from_secs(4),
                        "{case}: HUP was not enough: {:?}",
                        started.elapsed()
                    );
                    read_to_end(&mut output).await;
                    assert_eq!(
                        handle.exit().await.unwrap(),
                        TerminalExit::Exited { code: 129 },
                        "{case}"
                    );
                    let left = processes(&runtime, &id).await;
                    assert_eq!(
                        left.lines().filter(|l| l.trim() == "sh").count(),
                        0,
                        "{case}: {left}"
                    );
                    assert!(!left.contains("sleep 301"), "{case}: {left}");
                }
            }
            assert_eq!(exec_sessions(&runtime, &id).await, Vec::<String>::new());
        })
        .await;
    }

    /// A container stop ends the session's output, and its exit says so.
    #[tokio::test]
    async fn a_container_stop_ends_the_terminal_on_real_podman() {
        with_stack(|runtime, stack| async move {
            let id = running_sleeper(&runtime, &stack).await;
            let TerminalSession {
                mut output,
                mut input,
                handle,
            } = runtime
                .open_terminal(&id, &terminal(&["sh"], None))
                .await
                .unwrap();
            input.write(b"sleep 300\n").await.unwrap();
            wait_for_process(&runtime, &id, "sleep 300").await;
            runtime.stop(&id, Duration::from_secs(1)).await.unwrap();
            read_to_end(&mut output).await;
            assert_eq!(handle.exit().await.unwrap(), TerminalExit::ContainerStopped);
            // Nothing is left to signal.
            assert_eq!(handle.end().await.unwrap(), TerminalEnding::Ended);
            assert!(matches!(
                runtime.open_terminal(&id, &terminal(&["sh"], None)).await,
                Err(RuntimeError::NotRunning { .. })
            ));
        })
        .await;
    }

    /// The `sh` probe: ready as root and as another user, an unknown user told apart, and an
    /// image without `sh` refused.
    #[tokio::test]
    async fn the_sh_probe_tells_its_failures_apart_on_real_podman() {
        with_stack(|runtime, stack| async move {
            let id = running_sleeper(&runtime, &stack).await;
            assert_eq!(runtime.probe_sh(&id, None).await.unwrap(), ShProbe::Ready);
            assert_eq!(
                runtime.probe_sh(&id, Some("nobody")).await.unwrap(),
                ShProbe::Ready
            );
            assert_eq!(
                runtime.probe_sh(&id, Some("1000:1000")).await.unwrap(),
                ShProbe::Ready
            );
            let unknown = runtime.probe_sh(&id, Some("nosuchuser")).await.unwrap();
            assert!(
                matches!(&unknown, ShProbe::UnknownUser { message } if message.contains("nosuchuser")),
                "{unknown:?}"
            );
            // busybox has every applet in /bin; without the `sh` link there is none.
            assert_eq!(sh(&runtime, &id, "rm /bin/sh").await.0, 0);
            let no_sh = runtime.probe_sh(&id, None).await.unwrap();
            assert!(matches!(no_sh, ShProbe::NoSh { .. }), "{no_sh:?}");
            assert_eq!(exec_sessions(&runtime, &id).await, Vec::<String>::new());

            runtime.stop(&id, Duration::from_secs(1)).await.unwrap();
            assert!(matches!(
                runtime.probe_sh(&id, None).await,
                Err(RuntimeError::NotRunning { .. })
            ));
        })
        .await;
    }

    /// The startup sweep finds a session nobody holds any more, and only one with a TTY that
    /// runs, and ends it. A dropped session is ended by its last handle.
    #[tokio::test]
    async fn leftover_and_dropped_terminals_are_ended_on_real_podman() {
        with_stack(|runtime, stack| async move {
            let id = running_sleeper(&runtime, &stack).await;
            let TerminalSession {
                mut output,
                mut input,
                handle,
            } = runtime
                .open_terminal(&id, &terminal(&["sh"], Some("nobody")))
                .await
                .unwrap();
            let mut seen = String::new();
            input.write(b"echo ready\n").await.unwrap();
            read_until(&mut output, &mut seen, "ready\r\n").await;
            input.write(b"sleep 302\n").await.unwrap();
            wait_for_process(&runtime, &id, "sleep 302").await;
            // As a crash would: the connection goes, nothing is ended.
            let exec = handle.id().to_owned();
            drop((output, input));
            std::mem::forget(handle);
            // A finished non-TTY session is listed in `ExecIDs` too, until it is removed.
            assert!(
                runtime
                    .exec(&id, &argv(&["true"]), WAIT)
                    .await
                    .unwrap()
                    .passed()
            );

            let ours: Vec<_> = runtime
                .leftover_terminals()
                .await
                .unwrap()
                .into_iter()
                .filter(|leftover| leftover.container.id == id)
                .collect();
            assert_eq!(ours.len(), 1, "{ours:?}");
            let leftover = &ours[0];
            assert_eq!(leftover.exec, exec);
            assert_eq!(leftover.user.as_deref(), Some("nobody"));
            assert_eq!(leftover.command, ["sh"]);
            assert_eq!(
                leftover
                    .container
                    .labels
                    .get(label::STACK)
                    .map(String::as_str),
                Some(stack.as_ref())
            );
            assert_eq!(
                runtime.end_leftover_terminal(leftover).await.unwrap(),
                TerminalEnding::Ended
            );
            assert!(!processes(&runtime, &id).await.contains("sleep 302"));

            let TerminalSession {
                mut output,
                mut input,
                handle,
            } = runtime
                .open_terminal(&id, &terminal(&["sh"], None))
                .await
                .unwrap();
            let mut seen = String::new();
            input.write(b"echo ready\n").await.unwrap();
            read_until(&mut output, &mut seen, "ready\r\n").await;
            input.write(b"sleep 303\n").await.unwrap();
            wait_for_process(&runtime, &id, "sleep 303").await;
            drop((output, input, handle));
            // The shell's group goes 0.5 s after the job's.
            let until = Instant::now() + WAIT;
            while runtime
                .leftover_terminals()
                .await
                .unwrap()
                .iter()
                .any(|leftover| leftover.container.id == id)
            {
                assert!(Instant::now() < until, "the dropped terminal still runs");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert!(!processes(&runtime, &id).await.contains("sleep 303"));
            assert_eq!(exec_sessions(&runtime, &id).await, Vec::<String>::new());
        })
        .await;
    }

    /// The `postgres` image without `init` runs the postmaster as PID 1. Ending a terminal with
    /// `psql` in the foreground signals psql's group before the shell's, so psql is never
    /// orphaned to the postmaster, which would take its death for a crash.
    #[tokio::test]
    async fn ending_psql_does_not_crash_restart_postgres_on_real_podman() {
        const POSTGRES: &str = "docker.io/library/postgres:19-alpine@sha256:\
                                6b82e2d3451fb17269ec8993e3aaad8e02f8d729c8c207a0a3cb83a3e938b6b8";
        with_stack(|runtime, stack| async move {
            let id = postgres(&runtime, &stack, POSTGRES).await;
            let default_shell = [
                "/bin/sh",
                "-c",
                "command -v bash >/dev/null 2>&1 && exec bash || exec sh",
            ];
            assert_eq!(
                runtime.probe_sh(&id, Some("postgres")).await.unwrap(),
                ShProbe::Ready
            );
            let TerminalSession {
                mut output,
                mut input,
                handle,
            } = runtime
                .open_terminal(&id, &terminal(&default_shell, Some("postgres")))
                .await
                .unwrap();
            let mut seen = String::new();
            input.write(b"psql\n").await.unwrap();
            read_until(&mut output, &mut seen, "postgres=#").await;
            assert_eq!(handle.end().await.unwrap(), TerminalEnding::Ended);
            read_to_end(&mut output).await;
            assert!(
                matches!(handle.exit().await.unwrap(), TerminalExit::Exited { .. }),
                "the container still runs"
            );
            // The postmaster would log the orphan's death at once.
            tokio::time::sleep(Duration::from_secs(2)).await;
            let log: Vec<String> = runtime
                .logs(&id, LogOptions::default())
                .map_ok(|line| line.text)
                .try_collect()
                .await
                .unwrap();
            for crash in [
                "untracked child process",
                "terminating any other active server processes",
            ] {
                assert!(
                    !log.iter().any(|line| line.contains(crash)),
                    "{crash}: {log:#?}"
                );
            }
            let left = processes(&runtime, &id).await;
            assert!(!left.lines().any(|l| l.trim() == "psql"), "{left}");
        })
        .await;
    }

    /// A running `postgres` container without `init`, its postmaster as PID 1 and ready.
    async fn postgres(runtime: &PodmanRuntime, stack: &Name, image: &str) -> ContainerId {
        use crate::runtime::NetworkSpec;
        runtime
            .ensure_network(&NetworkSpec::for_stack(stack))
            .await
            .unwrap();
        let image = image.parse().unwrap();
        runtime.pull_image(&image).await.expect("pull postgres");
        let mut spec = spec_for(stack.as_ref(), "db");
        spec.image = image;
        spec.env = BTreeMap::from([("POSTGRES_PASSWORD".into(), "terminal-test".into())]);
        spec.stop_timeout = Duration::from_secs(1);
        assert!(!spec.init);
        let id = runtime.create_container(&spec).await.unwrap();
        runtime.start(&id).await.unwrap();
        // The entrypoint runs a temporary server first, then execs the postmaster as PID 1.
        let ready = argv(&[
            "sh",
            "-c",
            "pg_isready -q && [ \"$(cat /proc/1/comm)\" = postgres ]",
        ]);
        let until = Instant::now() + Duration::from_secs(120);
        while !runtime.exec(&id, &ready, WAIT).await.unwrap().passed() {
            assert!(Instant::now() < until, "postgres never became ready");
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        id
    }
}
