//! The fake runtime's terminals: a [`FakeTerminal`] stands for one session, and the test drives
//! it (output, the command's exit, how an end goes) and reads what the code under test did
//! (input, resizes, ends).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use bytes::Bytes;
use futures_util::future::BoxFuture;
use futures_util::{FutureExt, StreamExt, stream};
use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc, watch};

use super::super::terminal::{Control, TerminalOutput};
use super::super::{
    ContainerId, Operation, RuntimeError, TerminalEnding, TerminalExit, TerminalHandle,
    TerminalInput, TerminalSession, TerminalSize, TerminalSpec,
};

/// One terminal session of the [`FakeRuntime`](super::FakeRuntime); clones are the same session.
///
/// It echoes its input to its output until [`Self::set_echo`] turns that off. It ends when the
/// test scripts the command's exit ([`Self::exit_with`]), when its container stops or is removed
/// ([`TerminalExit::ContainerStopped`]), or when the code under test ends it (exit 129, unless
/// [`Self::script_ending`] says otherwise), also when the code under test drops its last
/// handle without reading the exit, as podman's would. Its output then ends and its exit
/// resolves.
#[derive(Debug, Clone)]
pub struct FakeTerminal(Arc<Inner>);

#[derive(Debug)]
struct Inner {
    exec: String,
    container: ContainerId,
    spec: TerminalSpec,
    state: Mutex<State>,
    exit: watch::Sender<Option<TerminalExit>>,
}

#[derive(Debug)]
struct State {
    /// Closed once the session has ended.
    output: Option<mpsc::UnboundedSender<Bytes>>,
    input: Vec<u8>,
    echo: bool,
    resizes: Vec<TerminalSize>,
    ends: usize,
    /// What the next end does; [`TerminalEnding::Ended`] ends the session.
    ending: TerminalEnding,
}

impl FakeTerminal {
    /// The exit code a terminal ended by `end()` reports: `SIGHUP`'s.
    pub const HANGUP_CODE: i64 = 129;

    /// A running session and its parts for the code under test.
    pub(super) fn open(
        exec: String,
        container: ContainerId,
        spec: TerminalSpec,
    ) -> (Self, TerminalSession) {
        let (output_tx, mut output_rx) = mpsc::unbounded_channel::<Bytes>();
        let terminal = Self(Arc::new(Inner {
            exec,
            container,
            spec,
            state: Mutex::new(State {
                output: Some(output_tx),
                input: Vec::new(),
                echo: true,
                resizes: Vec::new(),
                ends: 0,
                ending: TerminalEnding::Ended,
            }),
            exit: watch::channel(None).0,
        }));
        let (writer, mut reader) = tokio::io::duplex(64 * 1024);
        let typed = terminal.clone();
        tokio::spawn(async move {
            let mut buffer = [0; 4096];
            while let Ok(n @ 1..) = reader.read(&mut buffer).await {
                typed.typed(&buffer[..n]);
            }
        });
        let output = stream::poll_fn(move |cx| output_rx.poll_recv(cx)).boxed();
        let session = TerminalSession {
            output: TerminalOutput::new(output),
            input: TerminalInput::new(Box::pin(writer)),
            handle: TerminalHandle::new(Arc::new(FakeHandle {
                terminal: terminal.clone(),
                exit_read: AtomicBool::new(false),
            })),
        };
        (terminal, session)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn typed(&self, bytes: &[u8]) {
        let mut state = self.lock();
        state.input.extend_from_slice(bytes);
        if state.echo
            && let Some(output) = &state.output
        {
            let _ = output.send(Bytes::copy_from_slice(bytes));
        }
    }

    /// The exec session's id.
    pub fn exec(&self) -> &str {
        &self.0.exec
    }

    /// The container it runs in.
    pub fn container(&self) -> &ContainerId {
        &self.0.container
    }

    /// What it was opened with.
    pub fn spec(&self) -> &TerminalSpec {
        &self.0.spec
    }

    /// Everything written to its input so far.
    pub fn input(&self) -> Vec<u8> {
        self.lock().input.clone()
    }

    /// Whether input is echoed to the output (it is unless turned off).
    pub fn set_echo(&self, echo: bool) {
        self.lock().echo = echo;
    }

    /// Writes `bytes` to the output, as the command would; nothing once it has ended.
    pub fn push_output(&self, bytes: &[u8]) {
        if let Some(output) = &self.lock().output {
            let _ = output.send(Bytes::copy_from_slice(bytes));
        }
    }

    /// The resizes asked for, in order (the first size is in [`Self::spec`]).
    pub fn resizes(&self) -> Vec<TerminalSize> {
        self.lock().resizes.clone()
    }

    /// How often `end()` was called.
    pub fn end_calls(&self) -> usize {
        self.lock().ends
    }

    /// Whether `end()` was called.
    pub fn was_ended(&self) -> bool {
        self.end_calls() > 0
    }

    /// Makes the next `end()` return `ending`: [`TerminalEnding::Ended`] ends the session with
    /// [`Self::HANGUP_CODE`], the others leave it running (as when the container is stopping, or
    /// the process ignores the signals).
    pub fn script_ending(&self, ending: TerminalEnding) {
        self.lock().ending = ending;
    }

    /// Whether the session still runs.
    pub fn is_running(&self) -> bool {
        self.0.exit.borrow().is_none()
    }

    /// Ends the session as `exit` says: the output ends and the exit resolves. A session that
    /// has ended already keeps its first exit.
    pub fn exit_with(&self, exit: TerminalExit) {
        let mut state = self.lock();
        if !self.is_running() {
            return;
        }
        state.output = None;
        self.0.exit.send_replace(Some(exit));
    }

    /// The container stopped under the session.
    pub(super) fn container_stopped(&self) {
        self.exit_with(TerminalExit::ContainerStopped);
    }

    /// `end()`: what [`Self::script_ending`] said, ending the session for
    /// [`TerminalEnding::Ended`]; [`TerminalEnding::Ended`] without a signal once it has ended.
    pub(super) fn end(&self) -> TerminalEnding {
        let ending = {
            let mut state = self.lock();
            state.ends += 1;
            state.ending
        };
        if !self.is_running() {
            return TerminalEnding::Ended;
        }
        if ending == TerminalEnding::Ended {
            self.exit_with(TerminalExit::Exited {
                code: Self::HANGUP_CODE,
            });
        }
        ending
    }
}

impl Control for FakeTerminal {
    fn id(&self) -> &str {
        self.exec()
    }

    fn resize(&self, size: TerminalSize) -> BoxFuture<'_, Result<(), RuntimeError>> {
        let result = if self.is_running() {
            self.lock().resizes.push(size);
            Ok(())
        } else {
            Err(RuntimeError::Api {
                operation: Operation::Terminal,
                message: format!("exec {} is not running", self.exec()),
            })
        };
        async move { result }.boxed()
    }

    fn end(&self) -> BoxFuture<'_, Result<TerminalEnding, RuntimeError>> {
        let ending = FakeTerminal::end(self);
        async move { Ok(ending) }.boxed()
    }

    fn exit(&self) -> BoxFuture<'_, Result<TerminalExit, RuntimeError>> {
        let mut exit = self.0.exit.subscribe();
        async move {
            let exit = exit
                .wait_for(Option::is_some)
                .await
                .expect("the sender lives as long as the session");
            Ok(exit.clone().expect("waited for it"))
        }
        .boxed()
    }
}

/// The [`Control`] behind the fake's [`TerminalHandle`]: as podman's, it ends a session that
/// still runs when its last handle goes without the exit having been read.
#[derive(Debug)]
struct FakeHandle {
    terminal: FakeTerminal,
    exit_read: AtomicBool,
}

impl Control for FakeHandle {
    fn id(&self) -> &str {
        self.terminal.exec()
    }

    fn resize(&self, size: TerminalSize) -> BoxFuture<'_, Result<(), RuntimeError>> {
        Control::resize(&self.terminal, size)
    }

    fn end(&self) -> BoxFuture<'_, Result<TerminalEnding, RuntimeError>> {
        Control::end(&self.terminal)
    }

    fn exit(&self) -> BoxFuture<'_, Result<TerminalExit, RuntimeError>> {
        async {
            let exit = Control::exit(&self.terminal).await;
            self.exit_read.store(true, Ordering::Relaxed);
            exit
        }
        .boxed()
    }
}

impl Drop for FakeHandle {
    fn drop(&mut self) {
        if !self.exit_read.load(Ordering::Relaxed) && self.terminal.is_running() {
            self.terminal.end();
        }
    }
}
