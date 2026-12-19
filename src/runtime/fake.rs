//! [`FakeRuntime`]: an in-memory [`ContainerRuntime`] for deploy-engine and reconciler tests.
//!
//! It models just enough of podman to catch ordering mistakes: containers need their image
//! pulled and their network and volumes present, names are unique, and networks and volumes
//! with containers cannot be removed. Failures are injected per [`Operation`], and every call
//! is recorded. Execs succeed unless scripted otherwise ([`FakeRuntime::script_exec`]), and so do
//! `sh` probes ([`FakeRuntime::script_sh_probe`]). Terminals are [`FakeTerminal`]s the test
//! drives ([`FakeRuntime::terminals`]). Each container holds [`FakeFile`]s for file transfer
//! ([`FakeRuntime::put_file`]).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use futures_util::StreamExt;
use futures_util::stream::{self, BoxStream};
use tokio::sync::{Semaphore, mpsc};

use super::exec::Argv;
use super::{
    ContainerId, ContainerInfo, ContainerRuntime, ContainerSpec, ContainerState, ContainerStats,
    DiskUsage, EngineInfo, ExecOutcome, ExecOutput, ImageId, ImageUsage, LeftoverTerminal, LogLine,
    LogOptions, NetworkSpec, ObjectKind, Operation, RuntimeError, ShProbe, TerminalEnding,
    TerminalSession, TerminalSpec, VolumeSpec, VolumeUsage,
};
use super::{Download, FileName, MountedVolume, TransferPath, Upload, Uploaded};
use crate::stack::PinnedImage;

mod terminal;
mod transfer;

pub use terminal::FakeTerminal;
pub use transfer::{FakeFile, FakeUpload};

/// An in-memory container runtime with failure injection.
#[derive(Debug, Default)]
pub struct FakeRuntime {
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    networks: BTreeMap<String, NetworkSpec>,
    volumes: BTreeMap<String, VolumeSpec>,
    images: BTreeSet<String>,
    containers: BTreeMap<ContainerId, FakeContainer>,
    next_id: u64,
    /// One-shot failures, consumed in order.
    fail_next: HashMap<Operation, VecDeque<RuntimeError>>,
    /// Failures returned on every call until cleared.
    fail_always: HashMap<Operation, RuntimeError>,
    calls: Vec<Operation>,
    /// Pulls of images whose reference contains the pattern wait at the hold.
    holds: Vec<(String, Arc<PullHold>)>,
    /// Removals of images whose reference contains the pattern wait at the hold.
    removal_holds: Vec<(String, Arc<PullHold>)>,
    /// What execs in containers whose name contains the pattern come to, in order; the last
    /// one repeats. The first matching pattern applies.
    exec_scripts: Vec<(String, VecDeque<ExecResult>)>,
    /// Every exec that reached a running container: its name and argv.
    execs: Vec<(String, Vec<String>)>,
    /// The names of the containers started, in order.
    starts: Vec<String>,
    /// The names of the running containers stopped, in order, with the timeout each was given.
    stops: Vec<(String, Duration)>,
    /// The podman version reported; [`FakeRuntime::DEFAULT_VERSION`] unless set.
    version: Option<String>,
    /// The volumes declared by images whose reference contains the pattern.
    image_volumes: Vec<(String, Vec<String>)>,
    /// The storage root reported; [`FakeRuntime::DEFAULT_STORAGE_ROOT`] unless set.
    storage_root: Option<PathBuf>,
    /// What `sh` probes in containers whose name contains the pattern come to; the first
    /// matching pattern applies, and [`ShProbe::Ready`] without one.
    sh_probes: Vec<(String, Result<ShProbe, RuntimeError>)>,
    /// Every probe that reached a running container: its name and the user.
    probes: Vec<(String, Option<String>)>,
    /// Every terminal opened, in order.
    terminals: Vec<FakeTerminal>,
    /// Sessions left by an earlier run ([`FakeRuntime::add_leftover_terminal`]), until ended.
    leftovers: Vec<(ContainerId, String, Option<String>, Vec<String>)>,
    /// The exec ids [`ContainerRuntime::end_leftover_terminal`] ended, in order.
    ended_leftovers: Vec<String>,
    /// The last exec id handed out.
    next_exec: u64,
    /// Every upload that reached a running container, in order.
    uploads: Vec<FakeUpload>,
    /// The size and shared size of pulled images whose reference contains the pattern; the
    /// last matching pattern applies ([`FakeRuntime::set_image_size`]).
    image_sizes: Vec<(String, Option<u64>, Option<u64>)>,
    /// Containers outside the fake that use pulled images whose reference contains the
    /// pattern ([`FakeRuntime::set_image_users`]); the last matching pattern applies.
    image_users: Vec<(String, u32)>,
    /// Images the fake did not pull ([`FakeRuntime::add_image`]), by ID.
    other_images: BTreeMap<ImageId, ImageUsage>,
    /// Volume sizes by name ([`FakeRuntime::set_volume_size`]); 0 bytes unless set.
    volume_sizes: BTreeMap<String, Option<u64>>,
}

/// One scripted exec result.
pub type ExecResult = Result<ExecOutcome, RuntimeError>;

/// A point where pulls (or image removals) wait until the test releases them
/// ([`FakeRuntime::hold_pulls`], [`FakeRuntime::hold_image_removals`]), for tests that
/// interleave concurrent work deterministically.
#[derive(Debug)]
pub struct PullHold {
    /// One permit per pull that reached the hold.
    arrived: Semaphore,
    /// Closed on release.
    open: Semaphore,
}

impl PullHold {
    /// Waits until a pull is waiting at the hold.
    pub async fn reached(&self) {
        self.arrived
            .acquire()
            .await
            .expect("the arrival semaphore is never closed")
            .forget();
    }

    /// Lets every waiting and later pull through.
    pub fn release(&self) {
        self.open.close();
    }

    async fn pass(&self) {
        self.arrived.add_permits(1);
        // Closed means released; a permit is never added.
        let _ = self.open.acquire().await;
    }
}

#[derive(Debug, Clone)]
struct FakeContainer {
    spec: ContainerSpec,
    state: ContainerState,
    /// When it last started running.
    started_at: Option<SystemTime>,
    /// Whether the OOM killer hit its cgroup: sticky for the container's lifetime, as podman's
    /// `State.OOMKilled` (architecture §1.8).
    oom_killed: bool,
    /// What [`ContainerRuntime::stats`] reads while it runs ([`FakeRuntime::set_stats`]).
    stats: ContainerStats,
    logs: Vec<LogLine>,
    /// The streams following the log; each gets every line pushed from now on. They end when
    /// the container stops running, as podman's followed logs do.
    followers: Vec<mpsc::UnboundedSender<LogLine>>,
    /// Its terminals; they end when it stops running or is removed.
    terminals: Vec<FakeTerminal>,
    /// What file transfer finds in it, by path.
    files: BTreeMap<String, FakeFile>,
}

impl FakeContainer {
    /// Sets the state; a container that stops running ends the streams following its log and
    /// its terminals.
    fn set_state(&mut self, state: ContainerState) {
        if state.is_running() && !self.state.is_running() {
            self.started_at = Some(SystemTime::now());
        }
        self.state = state;
        if !state.is_running() {
            self.followers.clear();
            self.stop_terminals();
        }
    }

    fn stop_terminals(&mut self) {
        for terminal in self.terminals.drain(..) {
            terminal.container_stopped();
        }
    }

    /// The container, or [`RuntimeError::NotRunning`] when it is not running.
    fn running(&mut self, id: &ContainerId) -> Result<&mut Self, RuntimeError> {
        if self.state.is_running() {
            Ok(self)
        } else {
            Err(RuntimeError::NotRunning {
                name: id.to_string(),
            })
        }
    }

    fn info(&self, id: &ContainerId) -> ContainerInfo {
        ContainerInfo {
            id: id.clone(),
            name: self.spec.name.clone(),
            labels: self.spec.labels.clone(),
            state: self.state,
            ports: self.spec.ports.iter().copied().map(Into::into).collect(),
            started_at: self.started_at,
            oom_killed: self.oom_killed,
        }
    }
}

impl State {
    /// Records `operation` and returns an injected failure for it, if any.
    fn enter(&mut self, operation: Operation) -> Result<(), RuntimeError> {
        self.calls.push(operation);
        if let Some(err) = self
            .fail_next
            .get_mut(&operation)
            .and_then(VecDeque::pop_front)
        {
            return Err(err);
        }
        match self.fail_always.get(&operation) {
            Some(err) => Err(err.clone()),
            None => Ok(()),
        }
    }

    fn container(&mut self, id: &ContainerId) -> Result<&mut FakeContainer, RuntimeError> {
        self.containers
            .get_mut(id)
            .ok_or_else(|| RuntimeError::NotFound {
                kind: ObjectKind::Container,
                name: id.to_string(),
            })
    }
}

#[allow(
    dead_code,
    reason = "test helpers are used as the deploy engine's tests are written"
)]
impl FakeRuntime {
    /// The podman version a new fake reports: the oldest one with every feature.
    pub const DEFAULT_VERSION: &str = "5.4.2";
    /// The storage root a new fake reports: rootless podman's in the hoster user's home.
    pub const DEFAULT_STORAGE_ROOT: &str = "/home/hoster/.local/share/containers/storage";

    pub fn new() -> Self {
        Self::default()
    }

    /// Makes images whose reference contains `pattern` declare `volumes` (their `VOLUME`s).
    pub fn set_image_volumes(&self, pattern: &str, volumes: &[&str]) {
        let volumes = volumes.iter().map(|v| (*v).to_owned()).collect();
        self.lock()
            .image_volumes
            .push((pattern.to_owned(), volumes));
    }

    /// Makes the fake report `version` as its podman version.
    pub fn set_version(&self, version: &str) {
        self.lock().version = Some(version.to_owned());
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // A panicking test thread must not hide the state from the assertions that follow.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Sets the storage root the engine info reports, e.g. a directory that exists, so its
    /// filesystem can be read.
    pub fn set_storage_root(&self, path: impl Into<PathBuf>) {
        self.lock().storage_root = Some(path.into());
    }

    /// Makes the next call of `operation` fail with `error` (queued after earlier ones).
    pub fn fail_next(&self, operation: Operation, error: RuntimeError) {
        self.lock()
            .fail_next
            .entry(operation)
            .or_default()
            .push_back(error);
    }

    /// Makes every call of `operation` fail with `error` until [`Self::clear_failures`].
    pub fn fail_always(&self, operation: Operation, error: RuntimeError) {
        self.lock().fail_always.insert(operation, error);
    }

    /// Makes every pull of an image whose reference contains `pattern` wait until the returned
    /// hold is released.
    pub fn hold_pulls(&self, pattern: &str) -> Arc<PullHold> {
        let hold = Arc::new(PullHold {
            arrived: Semaphore::new(0),
            open: Semaphore::new(0),
        });
        self.lock()
            .holds
            .push((pattern.to_owned(), Arc::clone(&hold)));
        hold
    }

    /// Makes every removal of an image whose reference contains `pattern` wait, before it
    /// changes anything, until the returned hold is released.
    pub fn hold_image_removals(&self, pattern: &str) -> Arc<PullHold> {
        let hold = Arc::new(PullHold {
            arrived: Semaphore::new(0),
            open: Semaphore::new(0),
        });
        self.lock()
            .removal_holds
            .push((pattern.to_owned(), Arc::clone(&hold)));
        hold
    }

    /// Makes execs in containers whose name contains `pattern` come to `results`, in order,
    /// the last one repeating; replaces an earlier script for the same pattern. Without a
    /// script an exec exits with 0 and no output. A [`ExecOutcome::TimedOut`] is returned only
    /// after the exec's timeout has passed, as podman's would be.
    pub fn script_exec(&self, pattern: &str, results: impl IntoIterator<Item = ExecResult>) {
        let results: VecDeque<_> = results.into_iter().collect();
        assert!(!results.is_empty(), "an exec script needs a result");
        let mut state = self.lock();
        state.exec_scripts.retain(|(p, _)| p != pattern);
        state.exec_scripts.push((pattern.to_owned(), results));
    }

    /// Every exec that reached a running container, in order: its name and argv.
    pub fn execs(&self) -> Vec<(String, Vec<String>)> {
        self.lock().execs.clone()
    }

    pub fn clear_failures(&self) {
        let mut state = self.lock();
        state.fail_next.clear();
        state.fail_always.clear();
    }

    /// Every call made so far, in order (failed ones included).
    pub fn calls(&self) -> Vec<Operation> {
        self.lock().calls.clone()
    }

    pub fn networks(&self) -> Vec<NetworkSpec> {
        self.lock().networks.values().cloned().collect()
    }

    /// Every volume that currently exists.
    pub fn volumes(&self) -> Vec<VolumeSpec> {
        self.lock().volumes.values().cloned().collect()
    }

    /// The names of every volume that currently exists.
    pub fn volume_names(&self) -> Vec<String> {
        self.lock().volumes.keys().cloned().collect()
    }

    pub fn has_image(&self, image: &PinnedImage) -> bool {
        self.lock().images.contains(&image.to_string())
    }

    /// Every image present, by its `registry/repository@digest` reference.
    pub fn images(&self) -> Vec<String> {
        self.lock().images.iter().cloned().collect()
    }

    /// The ID [`ContainerRuntime::disk_usage`] gives the pulled image `image`: a hash of its
    /// reference, so each pulled reference is its own image.
    pub fn image_id(image: &PinnedImage) -> ImageId {
        use sha2::Digest;
        let hash = sha2::Sha256::digest(image.to_string().as_bytes());
        ImageId::from(hash.iter().map(|b| format!("{b:02x}")).collect::<String>())
    }

    /// Makes pulled images whose reference contains `pattern` report `size` and `shared_size`
    /// in [`ContainerRuntime::disk_usage`] (`None`: unknown). Without it both are 0.
    pub fn set_image_size(&self, pattern: &str, size: Option<u64>, shared_size: Option<u64>) {
        self.lock()
            .image_sizes
            .push((pattern.to_owned(), size, shared_size));
    }

    /// Makes `count` containers that the fake does not hold (not hoster's, say) use pulled
    /// images whose reference contains `pattern`, on top of the fake's own containers.
    pub fn set_image_users(&self, pattern: &str, count: u32) {
        self.lock().image_users.push((pattern.to_owned(), count));
    }

    /// Adds an image the fake did not pull, e.g. one pulled by hand or a dangling one, as
    /// [`ContainerRuntime::disk_usage`] reports it (its container count as given); replaces
    /// one with the same ID.
    pub fn add_image(&self, image: ImageUsage) {
        self.lock().other_images.insert(image.id.clone(), image);
    }

    /// Makes the volume `name` report `size` bytes (`None`: unknown) while it exists.
    pub fn set_volume_size(&self, name: &str, size: Option<u64>) {
        self.lock().volume_sizes.insert(name.to_owned(), size);
    }

    /// The names of the containers started so far, in order, forgetting them.
    pub fn take_starts(&self) -> Vec<String> {
        std::mem::take(&mut self.lock().starts)
    }

    /// The names of the running containers stopped so far, in order, with the timeout each
    /// was given, forgetting them.
    pub fn take_stops(&self) -> Vec<(String, Duration)> {
        std::mem::take(&mut self.lock().stops)
    }

    /// Every container, managed or not.
    pub fn containers(&self) -> Vec<ContainerInfo> {
        let state = self.lock();
        state.containers.iter().map(|(id, c)| c.info(id)).collect()
    }

    /// The spec a container was created from.
    pub fn spec(&self, id: &ContainerId) -> Option<ContainerSpec> {
        self.lock().containers.get(id).map(|c| c.spec.clone())
    }

    /// Simulates something happening behind hoster's back, e.g. a crash (`Exited(Some(1))`).
    pub fn set_state(&self, id: &ContainerId, state: ContainerState) {
        if let Some(container) = self.lock().containers.get_mut(id) {
            container.set_state(state);
        }
    }

    /// Simulates the kernel's OOM killer ending a container: it exits with 137 and inspect
    /// reports `OOMKilled` from now on, also after it starts again (as podman's, it is sticky).
    pub fn oom_kill(&self, id: &ContainerId) {
        if let Some(container) = self.lock().containers.get_mut(id) {
            container.set_state(ContainerState::Exited(Some(137)));
            container.oom_killed = true;
        }
    }

    /// Simulates the OOM killer ending a child of a running container: it keeps running, and
    /// inspect reports `OOMKilled` from now on. (Podman reports it only once the container
    /// exits; hoster reads it only then, too.)
    pub fn oom_kill_child(&self, id: &ContainerId) {
        if let Some(container) = self.lock().containers.get_mut(id) {
            container.oom_killed = true;
        }
    }

    /// Sets when a container last started, as if it had been up since `time`.
    pub fn set_started_at(&self, id: &ContainerId, time: SystemTime) {
        if let Some(container) = self.lock().containers.get_mut(id) {
            container.started_at = Some(time);
        }
    }

    /// Sets the counters a container's stats read while it runs; a new container reads zero.
    pub fn set_stats(&self, id: &ContainerId, stats: ContainerStats) {
        if let Some(container) = self.lock().containers.get_mut(id) {
            container.stats = stats;
        }
    }

    /// Appends a line to a container's log, and sends it to the streams following it.
    pub fn push_log(&self, id: &ContainerId, line: LogLine) {
        if let Some(container) = self.lock().containers.get_mut(id) {
            container
                .followers
                .retain(|follower| follower.send(line.clone()).is_ok());
            container.logs.push(line);
        }
    }

    /// Empties a container's log as podman does when it reaches its size cap (ADR-0044):
    /// streams already following it read on.
    pub fn truncate_log(&self, id: &ContainerId) {
        if let Some(container) = self.lock().containers.get_mut(id) {
            container.logs.clear();
        }
    }

    /// How many streams still follow a container's log; a dropped stream no longer counts.
    pub fn log_followers(&self, id: &ContainerId) -> usize {
        let mut state = self.lock();
        let Some(container) = state.containers.get_mut(id) else {
            return 0;
        };
        container.followers.retain(|follower| !follower.is_closed());
        container.followers.len()
    }

    /// Makes `sh` probes in containers whose name contains `pattern` come to `result`;
    /// replaces an earlier script for the same pattern. Without one a probe is
    /// [`ShProbe::Ready`].
    pub fn script_sh_probe(&self, pattern: &str, result: Result<ShProbe, RuntimeError>) {
        let mut state = self.lock();
        state.sh_probes.retain(|(p, _)| p != pattern);
        state.sh_probes.push((pattern.to_owned(), result));
    }

    /// Every `sh` probe that reached a running container, in order: its name and the user.
    pub fn sh_probes(&self) -> Vec<(String, Option<String>)> {
        self.lock().probes.clone()
    }

    /// Every terminal opened so far, in order, running or not.
    pub fn terminals(&self) -> Vec<FakeTerminal> {
        self.lock().terminals.clone()
    }

    /// Adds a session an earlier hoster left running in container `id`, for the startup sweep;
    /// returns its exec id. It is listed while the container runs, until it is ended.
    pub fn add_leftover_terminal(
        &self,
        id: &ContainerId,
        user: Option<&str>,
        command: &[&str],
    ) -> String {
        let mut state = self.lock();
        state.next_exec += 1;
        let exec = format!("leftover-exec-{}", state.next_exec);
        let command = command.iter().map(|&arg| arg.to_owned()).collect();
        state
            .leftovers
            .push((id.clone(), exec.clone(), user.map(str::to_owned), command));
        exec
    }

    /// The exec ids the startup sweep ended, in order.
    pub fn ended_leftovers(&self) -> Vec<String> {
        self.lock().ended_leftovers.clone()
    }
}

impl ContainerRuntime for FakeRuntime {
    async fn ensure_network(&self, network: &NetworkSpec) -> Result<(), RuntimeError> {
        let mut state = self.lock();
        state.enter(Operation::EnsureNetwork)?;
        state
            .networks
            .entry(network.name.clone())
            .or_insert_with(|| network.clone());
        Ok(())
    }

    async fn ensure_volume(&self, volume: &VolumeSpec) -> Result<(), RuntimeError> {
        let mut state = self.lock();
        state.enter(Operation::EnsureVolume)?;
        match state.volumes.get(&volume.name) {
            Some(existing) => volume.check_existing(&existing.labels),
            None => {
                state.volumes.insert(volume.name.clone(), volume.clone());
                Ok(())
            }
        }
    }

    async fn remove_network(&self, name: &str) -> Result<(), RuntimeError> {
        let mut state = self.lock();
        state.enter(Operation::RemoveNetwork)?;
        if !state.networks.contains_key(name) {
            return Err(RuntimeError::NotFound {
                kind: ObjectKind::Network,
                name: name.to_owned(),
            });
        }
        if state.containers.values().any(|c| c.spec.network == name) {
            return Err(RuntimeError::InUse {
                kind: ObjectKind::Network,
                name: name.to_owned(),
                users: Vec::new(),
            });
        }
        state.networks.remove(name);
        Ok(())
    }

    async fn list_managed_networks(&self) -> Result<Vec<NetworkSpec>, RuntimeError> {
        let mut state = self.lock();
        state.enter(Operation::ListNetworks)?;
        Ok(state
            .networks
            .values()
            .filter(|n| n.is_managed())
            .cloned()
            .collect())
    }

    async fn pull_image(&self, image: &PinnedImage) -> Result<(), RuntimeError> {
        let reference = image.to_string();
        let hold = self
            .lock()
            .holds
            .iter()
            .find(|(pattern, _)| reference.contains(pattern.as_str()))
            .map(|(_, hold)| Arc::clone(hold));
        if let Some(hold) = hold {
            hold.pass().await;
        }
        let mut state = self.lock();
        state.enter(Operation::PullImage)?;
        state.images.insert(image.to_string());
        Ok(())
    }

    async fn remove_image(&self, image: &PinnedImage) -> Result<(), RuntimeError> {
        let reference = image.to_string();
        let hold = self
            .lock()
            .removal_holds
            .iter()
            .find(|(pattern, _)| reference.contains(pattern.as_str()))
            .map(|(_, hold)| Arc::clone(hold));
        if let Some(hold) = hold {
            hold.pass().await;
        }
        let mut state = self.lock();
        state.enter(Operation::RemoveImage)?;
        if !state.images.contains(&reference) {
            return Err(RuntimeError::NotFound {
                kind: ObjectKind::Image,
                name: reference,
            });
        }
        if state
            .containers
            .values()
            .any(|c| c.spec.image.to_string() == reference)
        {
            return Err(RuntimeError::InUse {
                kind: ObjectKind::Image,
                name: reference,
                users: Vec::new(),
            });
        }
        state.images.remove(&reference);
        Ok(())
    }

    /// A pulled image by [`FakeRuntime::image_id`] or one from [`FakeRuntime::add_image`].
    /// In use, like podman, while the fake's containers or
    /// [`FakeRuntime::set_image_users`] (for a pulled image), or its container count (for an
    /// added one) say a container uses it.
    async fn remove_image_by_id(&self, id: &ImageId) -> Result<(), RuntimeError> {
        let mut state = self.lock();
        state.enter(Operation::RemoveImage)?;
        let in_use = || RuntimeError::InUse {
            kind: ObjectKind::Image,
            name: id.to_string(),
            users: Vec::new(),
        };
        if let Some(other) = state.other_images.get(id) {
            if other.containers.is_some_and(|n| n > 0) {
                return Err(in_use());
            }
            state.other_images.remove(id);
            return Ok(());
        }
        let Some(reference) = state
            .images
            .iter()
            .find(|reference| {
                reference
                    .parse::<PinnedImage>()
                    .is_ok_and(|image| Self::image_id(&image) == *id)
            })
            .cloned()
        else {
            return Err(RuntimeError::NotFound {
                kind: ObjectKind::Image,
                name: id.to_string(),
            });
        };
        let used_here = state
            .containers
            .values()
            .any(|c| c.spec.image.to_string() == reference);
        let used_elsewhere = state
            .image_users
            .iter()
            .rev()
            .find(|(pattern, _)| reference.contains(pattern.as_str()))
            .is_some_and(|(_, count)| *count > 0);
        if used_here || used_elsewhere {
            return Err(in_use());
        }
        state.images.remove(&reference);
        Ok(())
    }

    async fn image_volumes(&self, image: &PinnedImage) -> Result<Vec<String>, RuntimeError> {
        let mut state = self.lock();
        state.enter(Operation::ImageVolumes)?;
        let reference = image.to_string();
        if !state.images.contains(&reference) {
            return Err(RuntimeError::NotFound {
                kind: ObjectKind::Image,
                name: reference,
            });
        }
        Ok(state
            .image_volumes
            .iter()
            .filter(|(pattern, _)| reference.contains(pattern.as_str()))
            .flat_map(|(_, volumes)| volumes.iter().cloned())
            .collect())
    }

    /// Like podman, a failed upload (`fail_next(Operation::UploadFiles, …)`) leaves no
    /// container behind.
    async fn create_container(&self, spec: &ContainerSpec) -> Result<ContainerId, RuntimeError> {
        let mut state = self.lock();
        state.enter(Operation::CreateContainer)?;
        let image = spec.image.to_string();
        if !state.images.contains(&image) {
            return Err(RuntimeError::NotFound {
                kind: ObjectKind::Image,
                name: image,
            });
        }
        if !state.networks.contains_key(&spec.network) {
            return Err(RuntimeError::NotFound {
                kind: ObjectKind::Network,
                name: spec.network.clone(),
            });
        }
        if let Some(missing) = spec
            .volumes
            .iter()
            .find(|v| !state.volumes.contains_key(v.volume()))
        {
            return Err(RuntimeError::NotFound {
                kind: ObjectKind::Volume,
                name: missing.volume().to_owned(),
            });
        }
        if state.containers.values().any(|c| c.spec.name == spec.name) {
            return Err(RuntimeError::Conflict {
                kind: ObjectKind::Container,
                name: spec.name.clone(),
            });
        }
        if !spec.files.is_empty() {
            state.enter(Operation::UploadFiles)?;
        }
        state.next_id += 1;
        let id = ContainerId::from(format!("{:064x}", state.next_id));
        state.containers.insert(
            id.clone(),
            FakeContainer {
                spec: spec.clone(),
                state: ContainerState::Created,
                started_at: None,
                oom_killed: false,
                stats: ContainerStats::default(),
                logs: Vec::new(),
                followers: Vec::new(),
                terminals: Vec::new(),
                files: BTreeMap::new(),
            },
        );
        Ok(id)
    }

    async fn start(&self, id: &ContainerId) -> Result<(), RuntimeError> {
        let mut state = self.lock();
        state.enter(Operation::Start)?;
        let container = state.container(id)?;
        container.set_state(ContainerState::Running);
        let name = container.spec.name.clone();
        state.starts.push(name);
        Ok(())
    }

    async fn stop(&self, id: &ContainerId, timeout: Duration) -> Result<(), RuntimeError> {
        let mut state = self.lock();
        state.enter(Operation::Stop)?;
        let container = state.container(id)?;
        if container.state.is_running() {
            container.set_state(ContainerState::Exited(Some(0)));
            let name = container.spec.name.clone();
            state.stops.push((name, timeout));
        }
        Ok(())
    }

    async fn remove(&self, id: &ContainerId) -> Result<(), RuntimeError> {
        let mut state = self.lock();
        state.enter(Operation::Remove)?;
        state.container(id)?.stop_terminals();
        state.containers.remove(id);
        Ok(())
    }

    async fn remove_volume(&self, name: &str) -> Result<(), RuntimeError> {
        let mut state = self.lock();
        state.enter(Operation::RemoveVolume)?;
        if !state.volumes.contains_key(name) {
            return Err(RuntimeError::NotFound {
                kind: ObjectKind::Volume,
                name: name.to_owned(),
            });
        }
        let users: Vec<String> = state
            .containers
            .iter()
            .filter(|(_, c)| c.spec.volumes.iter().any(|v| v.volume() == name))
            .map(|(id, _)| id.to_string())
            .collect();
        if !users.is_empty() {
            return Err(RuntimeError::InUse {
                kind: ObjectKind::Volume,
                name: name.to_owned(),
                users,
            });
        }
        state.volumes.remove(name);
        Ok(())
    }

    async fn inspect_volume(&self, name: &str) -> Result<VolumeSpec, RuntimeError> {
        let mut state = self.lock();
        state.enter(Operation::InspectVolume)?;
        state
            .volumes
            .get(name)
            .cloned()
            .ok_or_else(|| RuntimeError::NotFound {
                kind: ObjectKind::Volume,
                name: name.to_owned(),
            })
    }

    async fn inspect(&self, id: &ContainerId) -> Result<ContainerInfo, RuntimeError> {
        let mut state = self.lock();
        state.enter(Operation::Inspect)?;
        Ok(state.container(id)?.info(id))
    }

    /// The counters set with [`FakeRuntime::set_stats`] (zero until then) while the container
    /// runs; `None` when it does not or is gone, as podman.
    async fn stats(&self, id: &ContainerId) -> Result<Option<ContainerStats>, RuntimeError> {
        let mut state = self.lock();
        state.enter(Operation::Stats)?;
        Ok(state
            .containers
            .get(id)
            .filter(|container| container.state.is_running())
            .map(|container| container.stats))
    }

    /// Runs nothing: the argv must not be empty and the container must exist and be running,
    /// and the result is the next one scripted for it (exit 0 without a script).
    async fn exec(
        &self,
        id: &ContainerId,
        argv: &[String],
        timeout: Duration,
    ) -> Result<ExecOutcome, RuntimeError> {
        Argv::try_from(argv)?;
        let result = {
            let mut state = self.lock();
            state.enter(Operation::Exec)?;
            let container = state.container(id)?;
            let name = container.spec.name.clone();
            if !container.state.is_running() {
                return Err(RuntimeError::NotRunning {
                    name: id.to_string(),
                });
            }
            state.execs.push((name.clone(), argv.to_vec()));
            let script = state
                .exec_scripts
                .iter_mut()
                .find(|(pattern, _)| name.contains(pattern.as_str()))
                .map(|(_, results)| results);
            match script {
                Some(results) if results.len() > 1 => results.pop_front().expect("not empty"),
                Some(results) => results.front().cloned().expect("not empty"),
                None => Ok(ExecOutcome::Exited {
                    code: 0,
                    output: ExecOutput::default(),
                }),
            }
        };
        if matches!(result, Ok(ExecOutcome::TimedOut { .. })) {
            tokio::time::sleep(timeout).await;
        }
        result
    }

    /// Runs nothing: the container must exist and be running, and the result is the one
    /// scripted for it ([`ShProbe::Ready`] without a script). Counts as an exec for failure
    /// injection.
    async fn probe_sh(
        &self,
        id: &ContainerId,
        user: Option<&str>,
    ) -> Result<ShProbe, RuntimeError> {
        let mut state = self.lock();
        state.enter(Operation::Exec)?;
        let name = state.container(id)?.running(id)?.spec.name.clone();
        state.probes.push((name.clone(), user.map(str::to_owned)));
        state
            .sh_probes
            .iter()
            .find(|(pattern, _)| name.contains(pattern.as_str()))
            .map_or(Ok(ShProbe::Ready), |(_, result)| result.clone())
    }

    /// A [`FakeTerminal`] in the running container: the argv must not be empty.
    async fn open_terminal(
        &self,
        id: &ContainerId,
        spec: &TerminalSpec,
    ) -> Result<TerminalSession, RuntimeError> {
        Argv::try_from(&spec.argv[..])?;
        let mut state = self.lock();
        state.enter(Operation::Terminal)?;
        state.container(id)?.running(id)?;
        state.next_exec += 1;
        let exec = format!("terminal-exec-{}", state.next_exec);
        let (terminal, session) = FakeTerminal::open(exec, id.clone(), spec.clone());
        state.container(id)?.terminals.push(terminal.clone());
        state.terminals.push(terminal);
        Ok(session)
    }

    /// The leftovers added in running managed containers, and every terminal of this fake that
    /// still runs, as podman would list a session opened since.
    async fn leftover_terminals(&self) -> Result<Vec<LeftoverTerminal>, RuntimeError> {
        let mut state = self.lock();
        state.enter(Operation::Terminal)?;
        let running = |id: &ContainerId| {
            state
                .containers
                .get(id)
                .map(|c| c.info(id))
                .filter(|info| info.state.is_running() && info.is_managed())
        };
        let added = state
            .leftovers
            .iter()
            .filter_map(|(id, exec, user, command)| {
                Some(LeftoverTerminal {
                    container: running(id)?,
                    exec: exec.clone(),
                    user: user.clone(),
                    command: command.clone(),
                })
            });
        let open = state
            .terminals
            .iter()
            .filter(|terminal| terminal.is_running())
            .filter_map(|terminal| {
                Some(LeftoverTerminal {
                    container: running(terminal.container())?,
                    exec: terminal.exec().to_owned(),
                    user: terminal.spec().user.clone(),
                    command: terminal.spec().argv.clone(),
                })
            });
        Ok(added.chain(open).collect())
    }

    /// Records the id and ends it: a leftover is gone afterwards, a [`FakeTerminal`] ends as
    /// its `end()` would. [`TerminalEnding::ContainerGone`] when the container no longer runs.
    async fn end_leftover_terminal(
        &self,
        terminal: &LeftoverTerminal,
    ) -> Result<TerminalEnding, RuntimeError> {
        let mut state = self.lock();
        state.enter(Operation::Terminal)?;
        state.ended_leftovers.push(terminal.exec.clone());
        let id = &terminal.container.id;
        if !state
            .containers
            .get(id)
            .is_some_and(|container| container.state.is_running())
        {
            return Ok(TerminalEnding::ContainerGone);
        }
        state
            .leftovers
            .retain(|(_, exec, ..)| *exec != terminal.exec);
        let open = state
            .terminals
            .iter()
            .find(|open| open.exec() == terminal.exec)
            .cloned();
        drop(state);
        Ok(open.map_or(TerminalEnding::Ended, |open| open.end()))
    }

    /// The file at `path` as [`FakeRuntime::put_file`] or an upload left it, refused as podman
    /// would refuse it.
    async fn download(
        &self,
        id: &ContainerId,
        path: &TransferPath,
    ) -> Result<Download, RuntimeError> {
        self.download_file(id, path)
    }

    /// Checks as podman's does, then reads the source into the container's table.
    async fn upload(&self, id: &ContainerId, upload: &Upload) -> Result<Uploaded, RuntimeError> {
        self.upload_file(id, upload).await
    }

    async fn check_upload(
        &self,
        id: &ContainerId,
        dir: &TransferPath,
        name: &FileName,
        overwrite: bool,
    ) -> Result<(), RuntimeError> {
        self.check_upload_target(id, dir, name, overwrite)
    }

    /// From the container spec's volumes.
    async fn volume_at(
        &self,
        id: &ContainerId,
        path: &TransferPath,
    ) -> Result<Option<MountedVolume>, RuntimeError> {
        self.volume_of(id, path)
    }

    fn version(&self) -> String {
        let version = self.lock().version.clone();
        version.unwrap_or_else(|| Self::DEFAULT_VERSION.to_owned())
    }

    /// podman 5.4.2 unless [`FakeRuntime::set_version`] says otherwise, rootless, on cgroups
    /// v2 with systemd, with its storage in the hoster user's home unless
    /// [`FakeRuntime::set_storage_root`] says otherwise.
    async fn engine(&self) -> Result<EngineInfo, RuntimeError> {
        let mut state = self.lock();
        state.enter(Operation::Engine)?;
        Ok(EngineInfo {
            version: Some(
                state
                    .version
                    .clone()
                    .unwrap_or_else(|| Self::DEFAULT_VERSION.to_owned()),
            ),
            rootless: Some(true),
            cgroup_version: Some("2".into()),
            cgroup_driver: Some("systemd".into()),
            storage_root: Some(
                state
                    .storage_root
                    .clone()
                    .unwrap_or_else(|| Self::DEFAULT_STORAGE_ROOT.into()),
            ),
        })
    }

    /// Every pulled image ([`FakeRuntime::image_id`], by its digest reference, untagged, created
    /// at an unknown time; sizes from [`FakeRuntime::set_image_size`], users counted from the
    /// fake's containers and [`FakeRuntime::set_image_users`]), every image from
    /// [`FakeRuntime::add_image`], and every volume with its size.
    async fn disk_usage(&self) -> Result<DiskUsage, RuntimeError> {
        let mut state = self.lock();
        state.enter(Operation::DiskUsage)?;
        let mut images = state.other_images.clone();
        for reference in &state.images {
            let image: PinnedImage = reference.parse().expect("pulled by a pinned reference");
            let (size, shared_size) = state
                .image_sizes
                .iter()
                .rev()
                .find(|(pattern, ..)| reference.contains(pattern.as_str()))
                .map_or((Some(0), Some(0)), |(_, size, shared)| (*size, *shared));
            let own = state
                .containers
                .values()
                .filter(|c| c.spec.image.to_string() == *reference)
                .count();
            let others = state
                .image_users
                .iter()
                .rev()
                .find(|(pattern, _)| reference.contains(pattern.as_str()))
                .map_or(0, |(_, count)| *count);
            let id = Self::image_id(&image);
            images.insert(
                id.clone(),
                ImageUsage {
                    id,
                    repo_tags: Vec::new(),
                    repo_digests: vec![format!(
                        "{}/{}@{}",
                        image.registry(),
                        image.repository(),
                        image.digest()
                    )],
                    size,
                    shared_size,
                    created: None,
                    containers: Some(u32::try_from(own).unwrap_or(u32::MAX) + others),
                },
            );
        }
        let volumes = state
            .volumes
            .values()
            .map(|volume| VolumeUsage {
                name: volume.name.clone(),
                labels: volume.labels.clone(),
                size: state
                    .volume_sizes
                    .get(&volume.name)
                    .copied()
                    .unwrap_or(Some(0)),
            })
            .collect();
        Ok(DiskUsage {
            images: images.into_values().collect(),
            volumes,
        })
    }

    async fn list_managed(&self) -> Result<Vec<ContainerInfo>, RuntimeError> {
        let mut state = self.lock();
        state.enter(Operation::ListManaged)?;
        Ok(state
            .containers
            .iter()
            // As podman's list endpoint, which never says whether the OOM killer ended it.
            .map(|(id, c)| ContainerInfo {
                oom_killed: false,
                ..c.info(id)
            })
            .filter(ContainerInfo::is_managed)
            .collect())
    }

    /// Yields the lines pushed so far (`since` and `tail` applied, `since` to the whole second
    /// as podman does). With `follow`, a running container's stream then yields every line
    /// pushed until the container stops running or the stream is dropped.
    fn logs(
        &self,
        id: &ContainerId,
        options: LogOptions,
    ) -> BoxStream<'static, Result<LogLine, RuntimeError>> {
        let mut state = self.lock();
        let found = state.enter(Operation::Logs).and_then(|()| {
            let container = state.container(id)?;
            let follower = (options.follow && container.state.is_running()).then(|| {
                let (tx, rx) = mpsc::unbounded_channel();
                container.followers.push(tx);
                rx
            });
            Ok((container.logs.clone(), follower))
        });
        let (mut lines, follower) = match found {
            Ok(found) => found,
            Err(err) => return stream::once(async move { Err(err) }).boxed(),
        };
        if let Some(since) = options.since {
            let second = since
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let since = std::time::UNIX_EPOCH + Duration::from_secs(second);
            lines.retain(|line| line.time.is_none_or(|time| time >= since));
        }
        let skip = options
            .tail
            .map_or(0, |tail| lines.len().saturating_sub(tail));
        let existing = stream::iter(lines.into_iter().skip(skip).map(Ok));
        match follower {
            Some(rx) => existing
                .chain(stream::unfold(rx, |mut rx| async move {
                    rx.recv().await.map(|line| (Ok(line), rx))
                }))
                .boxed(),
            None => existing.boxed(),
        }
    }
}

#[cfg(test)]
mod tests {
    use futures_util::TryStreamExt;

    use super::super::{
        Labels, LogStream, PortBinding, PublishedPort, RunningExec, TerminalExit, TransferRefusal,
        label,
    };
    use super::*;

    fn image() -> PinnedImage {
        "ghcr.io/me/notes@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
            .parse()
            .unwrap()
    }

    fn network() -> NetworkSpec {
        NetworkSpec {
            name: "hoster-notes".into(),
            labels: Labels::from([(label::MANAGED.into(), "true".into())]),
        }
    }

    fn spec(name: &str) -> ContainerSpec {
        ContainerSpec {
            name: name.into(),
            image: image(),
            command: None,
            entrypoint: None,
            env: BTreeMap::new(),
            secrets: BTreeMap::new(),
            labels: Labels::from([
                (label::MANAGED.into(), "true".into()),
                (label::STACK.into(), "notes".into()),
            ]),
            network: "hoster-notes".into(),
            network_alias: "web".into(),
            ports: vec![PortBinding {
                container_port: 8080,
                host_port: 20000,
            }],
            volumes: Vec::new(),
            files: Vec::new(),
            user: None,
            read_only: false,
            stop_timeout: Duration::from_secs(10),
            shm_size: None,
            tmpfs: BTreeMap::new(),
            init: false,
            limits: crate::stack::Limits::default(),
        }
    }

    /// A runtime with the network and image in place.
    async fn ready() -> FakeRuntime {
        let runtime = FakeRuntime::new();
        runtime.ensure_network(&network()).await.unwrap();
        runtime.pull_image(&image()).await.unwrap();
        runtime
    }

    #[tokio::test]
    async fn container_lifecycle() {
        let runtime = ready().await;
        let id = runtime
            .create_container(&spec("hoster-notes-web-g1"))
            .await
            .unwrap();
        assert_eq!(
            runtime.inspect(&id).await.unwrap().state,
            ContainerState::Created
        );
        runtime.start(&id).await.unwrap();
        let info = runtime.inspect(&id).await.unwrap();
        assert_eq!(info.state, ContainerState::Running);
        assert_eq!(info.name, "hoster-notes-web-g1");
        assert_eq!(
            info.ports,
            spec("x")
                .ports
                .into_iter()
                .map(PublishedPort::from)
                .collect::<Vec<_>>()
        );
        assert!(info.ports.iter().all(PublishedPort::is_loopback));

        runtime.stop(&id, Duration::from_secs(1)).await.unwrap();
        assert_eq!(
            runtime.inspect(&id).await.unwrap().state,
            ContainerState::Exited(Some(0))
        );
        runtime.remove(&id).await.unwrap();
        assert!(matches!(
            runtime.inspect(&id).await,
            Err(RuntimeError::NotFound {
                kind: ObjectKind::Container,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn ensure_network_is_idempotent() {
        let runtime = FakeRuntime::new();
        runtime.ensure_network(&network()).await.unwrap();
        runtime.ensure_network(&network()).await.unwrap();
        assert_eq!(runtime.networks(), vec![network()]);
    }

    #[tokio::test]
    async fn create_requires_image_and_network() {
        let runtime = FakeRuntime::new();
        let err = runtime.create_container(&spec("a")).await.unwrap_err();
        assert!(matches!(
            err,
            RuntimeError::NotFound {
                kind: ObjectKind::Image,
                ..
            }
        ));
        runtime.pull_image(&image()).await.unwrap();
        assert!(runtime.has_image(&image()));
        let err = runtime.create_container(&spec("a")).await.unwrap_err();
        assert!(matches!(
            err,
            RuntimeError::NotFound {
                kind: ObjectKind::Network,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn disk_usage_lists_pulled_and_added_images_and_volumes() {
        let runtime = ready().await;
        runtime.create_container(&spec("a")).await.unwrap();
        runtime.set_image_size("ghcr.io/me/notes", Some(5_000), Some(1_000));
        runtime.set_image_users("notes", 2);
        let stray = ImageUsage {
            id: ImageId::from("sha256:0000aaaa"),
            repo_tags: vec!["docker.io/library/alpine:3.20".into()],
            repo_digests: Vec::new(),
            size: None,
            shared_size: None,
            created: Some(SystemTime::UNIX_EPOCH),
            containers: Some(0),
        };
        runtime.add_image(stray.clone());
        let volume = VolumeSpec {
            name: "hoster-notes-data".into(),
            labels: Labels::from([(label::STACK.into(), "notes".into())]),
        };
        runtime.ensure_volume(&volume).await.unwrap();
        let empty = VolumeSpec {
            name: "empty".into(),
            labels: Labels::new(),
        };
        runtime.ensure_volume(&empty).await.unwrap();
        runtime.set_volume_size("hoster-notes-data", None);

        let usage = runtime.disk_usage().await.unwrap();
        let pulled = ImageUsage {
            id: FakeRuntime::image_id(&image()),
            repo_tags: Vec::new(),
            repo_digests: vec![image().to_string()],
            size: Some(5_000),
            shared_size: Some(1_000),
            created: None,
            containers: Some(3),
        };
        assert_eq!(usage.images, vec![stray, pulled]);
        assert_eq!(
            usage.volumes,
            vec![
                VolumeUsage {
                    name: "empty".into(),
                    labels: Labels::new(),
                    size: Some(0),
                },
                VolumeUsage {
                    name: "hoster-notes-data".into(),
                    labels: volume.labels.clone(),
                    size: None,
                },
            ]
        );

        runtime.fail_next(
            Operation::DiskUsage,
            RuntimeError::Api {
                operation: Operation::DiskUsage,
                message: "boom".into(),
            },
        );
        assert!(runtime.disk_usage().await.is_err());
    }

    #[tokio::test]
    async fn duplicate_names_conflict() {
        let runtime = ready().await;
        runtime.create_container(&spec("a")).await.unwrap();
        let err = runtime.create_container(&spec("a")).await.unwrap_err();
        assert_eq!(
            err,
            RuntimeError::Conflict {
                kind: ObjectKind::Container,
                name: "a".into()
            }
        );
    }

    #[tokio::test]
    async fn network_in_use_cannot_be_removed() {
        let runtime = ready().await;
        let id = runtime.create_container(&spec("a")).await.unwrap();
        assert!(matches!(
            runtime.remove_network("hoster-notes").await,
            Err(RuntimeError::InUse { .. })
        ));
        runtime.remove(&id).await.unwrap();
        runtime.remove_network("hoster-notes").await.unwrap();
        assert!(runtime.networks().is_empty());
        assert!(matches!(
            runtime.remove_network("hoster-notes").await,
            Err(RuntimeError::NotFound { .. })
        ));
    }

    #[tokio::test]
    async fn list_managed_filters_by_label() {
        let runtime = ready().await;
        let managed = runtime.create_container(&spec("a")).await.unwrap();
        let mut foreign = spec("b");
        foreign.labels.clear();
        runtime.create_container(&foreign).await.unwrap();
        let listed = runtime.list_managed().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, managed);
        assert_eq!(runtime.containers().len(), 2);
    }

    #[tokio::test]
    async fn injected_failures() {
        let runtime = ready().await;
        let boom = RuntimeError::Api {
            operation: Operation::CreateContainer,
            message: "boom".into(),
        };
        runtime.fail_next(Operation::CreateContainer, boom.clone());
        assert_eq!(
            runtime.create_container(&spec("a")).await,
            Err(boom.clone())
        );
        // One-shot: the next call goes through, and the failed one left nothing behind.
        let id = runtime.create_container(&spec("a")).await.unwrap();

        runtime.fail_always(Operation::Start, boom.clone());
        assert_eq!(runtime.start(&id).await, Err(boom.clone()));
        assert_eq!(runtime.start(&id).await, Err(boom));
        runtime.clear_failures();
        runtime.start(&id).await.unwrap();

        assert_eq!(
            runtime.calls(),
            vec![
                Operation::EnsureNetwork,
                Operation::PullImage,
                Operation::CreateContainer,
                Operation::CreateContainer,
                Operation::Start,
                Operation::Start,
                Operation::Start,
            ]
        );
    }

    #[tokio::test]
    async fn crash_is_visible_to_inspect() {
        let runtime = ready().await;
        let id = runtime.create_container(&spec("a")).await.unwrap();
        assert_eq!(runtime.inspect(&id).await.unwrap().started_at, None);
        runtime.start(&id).await.unwrap();
        let started = runtime.inspect(&id).await.unwrap().started_at;
        assert!(started.is_some(), "starting sets the start time");
        runtime.set_state(&id, ContainerState::Exited(Some(137)));
        let crashed = runtime.inspect(&id).await.unwrap();
        assert_eq!(crashed.state, ContainerState::Exited(Some(137)));
        assert_eq!(crashed.started_at, started, "the last start is kept");
        assert_eq!(runtime.spec(&id), Some(spec("a")));
    }

    #[tokio::test]
    async fn stats_are_read_while_running() {
        let runtime = ready().await;
        let id = runtime.create_container(&spec("a")).await.unwrap();
        assert_eq!(runtime.stats(&id).await.unwrap(), None, "created");
        runtime.start(&id).await.unwrap();
        assert_eq!(
            runtime.stats(&id).await.unwrap(),
            Some(ContainerStats::default())
        );
        let stats = ContainerStats {
            cpu_time: Duration::from_millis(1500),
            memory: 64 << 20,
        };
        runtime.set_stats(&id, stats);
        assert_eq!(runtime.stats(&id).await.unwrap(), Some(stats));
        runtime.set_state(&id, ContainerState::Exited(Some(0)));
        assert_eq!(runtime.stats(&id).await.unwrap(), None, "exited");
        runtime.remove(&id).await.unwrap();
        assert_eq!(runtime.stats(&id).await.unwrap(), None, "gone");
        runtime.fail_next(
            Operation::Stats,
            RuntimeError::Unsupported {
                operation: Operation::Stats,
            },
        );
        assert!(runtime.stats(&id).await.is_err());
    }

    #[tokio::test]
    async fn logs_honour_tail_and_report_missing_containers() {
        let runtime = ready().await;
        let id = runtime.create_container(&spec("a")).await.unwrap();
        for text in ["one", "two", "three"] {
            runtime.push_log(
                &id,
                LogLine {
                    stream: LogStream::Stdout,
                    time: None,
                    text: text.into(),
                },
            );
        }
        let all: Vec<_> = runtime
            .logs(&id, LogOptions::default())
            .try_collect()
            .await
            .unwrap();
        assert_eq!(all.len(), 3);
        let tail: Vec<_> = runtime
            .logs(
                &id,
                LogOptions {
                    tail: Some(2),
                    ..LogOptions::default()
                },
            )
            .map_ok(|line| line.text)
            .try_collect()
            .await
            .unwrap();
        assert_eq!(tail, ["two", "three"]);

        let missing = ContainerId::from("nope".to_owned());
        let result: Result<Vec<_>, _> = runtime
            .logs(&missing, LogOptions::default())
            .try_collect()
            .await;
        assert!(matches!(result, Err(RuntimeError::NotFound { .. })));
    }

    #[tokio::test]
    async fn followed_logs_stream_new_lines_until_stopped_or_dropped() {
        let runtime = ready().await;
        let id = runtime.create_container(&spec("a")).await.unwrap();
        runtime.start(&id).await.unwrap();
        let line = |text: &str| LogLine {
            stream: LogStream::Stderr,
            time: None,
            text: text.into(),
        };
        runtime.push_log(&id, line("before"));
        let follow = LogOptions {
            follow: true,
            ..LogOptions::default()
        };
        let mut stream = runtime.logs(&id, follow);
        assert_eq!(stream.next().await, Some(Ok(line("before"))));
        runtime.push_log(&id, line("after"));
        assert_eq!(stream.next().await, Some(Ok(line("after"))));
        assert_eq!(runtime.log_followers(&id), 1);
        drop(stream);
        assert_eq!(runtime.log_followers(&id), 0);

        let mut stream = runtime.logs(&id, follow);
        assert_eq!(stream.next().await.unwrap().unwrap().text, "before");
        runtime.stop(&id, Duration::ZERO).await.unwrap();
        assert_eq!(stream.next().await.unwrap().unwrap().text, "after");
        assert_eq!(stream.next().await, None, "stopping ends the stream");
    }

    #[tokio::test(start_paused = true)]
    async fn execs_follow_their_script() {
        let runtime = ready().await;
        let web = runtime
            .create_container(&spec("hoster-notes-web-g1"))
            .await
            .unwrap();
        let db = runtime
            .create_container(&spec("hoster-notes-db-g1"))
            .await
            .unwrap();
        let argv = vec!["pg_isready".to_owned()];
        let timeout = Duration::from_secs(5);
        assert_eq!(
            runtime.exec(&db, &argv, timeout).await.unwrap_err(),
            RuntimeError::NotRunning {
                name: db.to_string()
            },
            "a created container is not running"
        );
        runtime.start(&web).await.unwrap();
        runtime.start(&db).await.unwrap();
        let (running, guard) = RunningExec::new();
        runtime.script_exec(
            "-db-",
            [
                Ok(ExecOutcome::finished(1, "no response\n".into())),
                Ok(ExecOutcome::TimedOut {
                    output: ExecOutput::default(),
                    exec: running,
                }),
                Ok(ExecOutcome::finished(0, "accepting connections\n".into())),
            ],
        );
        // Unscripted containers pass.
        assert!(runtime.exec(&web, &argv, timeout).await.unwrap().passed());
        let failed = runtime.exec(&db, &argv, timeout).await.unwrap();
        assert!(
            matches!(failed, ExecOutcome::Exited { code: 1, .. }),
            "{failed:?}"
        );
        assert_eq!(failed.output().as_ref(), "no response\n");
        let before = tokio::time::Instant::now();
        let ExecOutcome::TimedOut { exec, .. } = runtime.exec(&db, &argv, timeout).await.unwrap()
        else {
            panic!("the second result times out");
        };
        assert_eq!(before.elapsed(), timeout, "a timeout takes the timeout");
        assert!(exec.is_running());
        drop(guard);
        assert!(!exec.is_running());
        // The last result repeats.
        for _ in 0..2 {
            assert!(runtime.exec(&db, &argv, timeout).await.unwrap().passed());
        }
        assert_eq!(runtime.execs().len(), 5);
        assert_eq!(
            runtime.execs()[1],
            ("hoster-notes-db-g1".to_owned(), argv.clone())
        );

        // Refused like podman's: an empty argv before anything else.
        assert!(matches!(
            runtime.exec(&db, &[], timeout).await,
            Err(RuntimeError::Api {
                operation: Operation::Exec,
                ..
            })
        ));
        assert_eq!(
            runtime.execs().len(),
            5,
            "an empty argv reaches no container"
        );

        runtime.fail_next(
            Operation::Exec,
            RuntimeError::NotRunning { name: "x".into() },
        );
        assert!(runtime.exec(&db, &argv, timeout).await.is_err());
        let missing = ContainerId::from("nope".to_owned());
        assert!(matches!(
            runtime.exec(&missing, &argv, timeout).await,
            Err(RuntimeError::NotFound { .. })
        ));
    }

    #[tokio::test]
    async fn logs_since_keep_the_whole_starting_second() {
        let runtime = ready().await;
        let id = runtime.create_container(&spec("a")).await.unwrap();
        let at = |secs: u64, millis: u64| {
            std::time::UNIX_EPOCH + Duration::from_secs(secs) + Duration::from_millis(millis)
        };
        for (text, time) in [
            ("old", at(99, 900)),
            ("same", at(100, 100)),
            ("new", at(101, 0)),
        ] {
            runtime.push_log(
                &id,
                LogLine {
                    stream: LogStream::Stdout,
                    time: Some(time),
                    text: text.into(),
                },
            );
        }
        let texts: Vec<_> = runtime
            .logs(
                &id,
                LogOptions {
                    since: Some(at(100, 500)),
                    ..LogOptions::default()
                },
            )
            .map_ok(|line| line.text)
            .try_collect()
            .await
            .unwrap();
        assert_eq!(texts, ["same", "new"]);
    }

    fn terminal_spec(argv: &[&str], user: Option<&str>) -> TerminalSpec {
        TerminalSpec {
            argv: argv.iter().map(|&a| a.to_owned()).collect(),
            user: user.map(str::to_owned),
            size: super::super::TerminalSize { cols: 80, rows: 24 },
        }
    }

    #[tokio::test]
    async fn sh_probes_follow_their_script() {
        let runtime = ready().await;
        let web = runtime
            .create_container(&spec("hoster-notes-web-g1"))
            .await
            .unwrap();
        assert!(matches!(
            runtime.probe_sh(&web, None).await,
            Err(RuntimeError::NotRunning { .. })
        ));
        runtime.start(&web).await.unwrap();
        assert_eq!(runtime.probe_sh(&web, None).await.unwrap(), ShProbe::Ready);
        let no_sh = ShProbe::NoSh {
            reason: "crun: executable file `sh` not found".into(),
        };
        runtime.script_sh_probe("-web-", Ok(no_sh.clone()));
        assert_eq!(
            runtime.probe_sh(&web, Some("postgres")).await.unwrap(),
            no_sh
        );
        assert_eq!(
            runtime.sh_probes(),
            [
                ("hoster-notes-web-g1".to_owned(), None),
                (
                    "hoster-notes-web-g1".to_owned(),
                    Some("postgres".to_owned())
                )
            ]
        );
        let missing = ContainerId::from("nope".to_owned());
        assert!(matches!(
            runtime.probe_sh(&missing, None).await,
            Err(RuntimeError::NotFound { .. })
        ));
    }

    #[tokio::test]
    async fn a_fake_terminal_echoes_resizes_and_exits_as_scripted() {
        let runtime = ready().await;
        let web = runtime
            .create_container(&spec("hoster-notes-web-g1"))
            .await
            .unwrap();
        assert!(matches!(
            runtime
                .open_terminal(&web, &terminal_spec(&["sh"], None))
                .await,
            Err(RuntimeError::NotRunning { .. })
        ));
        runtime.start(&web).await.unwrap();
        assert!(matches!(
            runtime.open_terminal(&web, &terminal_spec(&[], None)).await,
            Err(RuntimeError::Api { .. })
        ));
        let TerminalSession {
            mut output,
            mut input,
            handle,
        } = runtime
            .open_terminal(&web, &terminal_spec(&["sh"], Some("app")))
            .await
            .unwrap();
        let [terminal] = &runtime.terminals()[..] else {
            panic!("one terminal");
        };
        assert_eq!(terminal.exec(), handle.id());
        assert_eq!(terminal.container(), &web);
        assert_eq!(terminal.spec().user.as_deref(), Some("app"));

        input.write(b"ls\r").await.unwrap();
        assert_eq!(output.next().await.unwrap(), &b"ls\r"[..]);
        assert_eq!(terminal.input(), b"ls\r");
        terminal.push_output(b"file\r\n");
        assert_eq!(output.next().await.unwrap(), &b"file\r\n"[..]);
        terminal.set_echo(false);
        input.write(b"x").await.unwrap();
        terminal.push_output(b"y");
        assert_eq!(output.next().await.unwrap(), &b"y"[..], "no echo");

        let size = super::super::TerminalSize {
            cols: 120,
            rows: 40,
        };
        handle.resize(size).await.unwrap();
        assert_eq!(terminal.resizes(), [size]);

        terminal.exit_with(TerminalExit::Exited { code: 3 });
        assert_eq!(output.next().await, None);
        assert_eq!(
            handle.exit().await.unwrap(),
            TerminalExit::Exited { code: 3 }
        );
        assert!(handle.resize(size).await.is_err());
        // Ending an ended session signals nothing and changes nothing.
        assert_eq!(handle.end().await.unwrap(), TerminalEnding::Ended);
        assert_eq!(
            handle.exit().await.unwrap(),
            TerminalExit::Exited { code: 3 }
        );
        assert_eq!(terminal.end_calls(), 1);
    }

    #[tokio::test]
    async fn a_fake_terminal_ends_when_ended_or_when_its_container_stops() {
        let runtime = ready().await;
        let web = runtime
            .create_container(&spec("hoster-notes-web-g1"))
            .await
            .unwrap();
        runtime.start(&web).await.unwrap();
        let sh = terminal_spec(&["sh"], None);
        let open = || runtime.open_terminal(&web, &sh);

        let session = open().await.unwrap();
        let terminal = runtime.terminals().pop().unwrap();
        assert!(!terminal.was_ended());
        assert_eq!(session.handle.end().await.unwrap(), TerminalEnding::Ended);
        assert!(terminal.was_ended() && !terminal.is_running());
        assert_eq!(
            session.handle.exit().await.unwrap(),
            TerminalExit::Exited {
                code: FakeTerminal::HANGUP_CODE
            }
        );

        let mut session = open().await.unwrap();
        let terminal = runtime.terminals().pop().unwrap();
        terminal.script_ending(TerminalEnding::ContainerGone);
        assert_eq!(
            session.handle.end().await.unwrap(),
            TerminalEnding::ContainerGone
        );
        assert!(terminal.is_running(), "left to the container's stop");
        let waiting = tokio::spawn({
            let handle = session.handle.clone();
            async move { handle.exit().await }
        });
        runtime.stop(&web, Duration::from_secs(1)).await.unwrap();
        assert_eq!(session.output.next().await, None);
        assert_eq!(
            waiting.await.unwrap().unwrap(),
            TerminalExit::ContainerStopped
        );

        runtime.start(&web).await.unwrap();
        // A session whose last handle goes without its exit read is ended, as on podman.
        let session = open().await.unwrap();
        let terminal = runtime.terminals().pop().unwrap();
        let clone = session.handle.clone();
        drop(session);
        assert!(!terminal.was_ended(), "a clone still holds it");
        drop(clone);
        assert!(terminal.was_ended() && !terminal.is_running());
        // One whose exit was read is left alone.
        let session = open().await.unwrap();
        let terminal = runtime.terminals().pop().unwrap();
        terminal.exit_with(TerminalExit::Exited { code: 0 });
        session.handle.exit().await.unwrap();
        drop(session);
        assert!(!terminal.was_ended());

        let session = open().await.unwrap();
        runtime.remove(&web).await.unwrap();
        assert_eq!(
            session.handle.exit().await.unwrap(),
            TerminalExit::ContainerStopped
        );
    }

    #[tokio::test]
    async fn the_fake_sweep_lists_leftovers_and_open_terminals_and_ends_them() {
        let runtime = ready().await;
        let web = runtime
            .create_container(&spec("hoster-notes-web-g1"))
            .await
            .unwrap();
        let db = runtime
            .create_container(&spec("hoster-notes-db-g1"))
            .await
            .unwrap();
        runtime.start(&web).await.unwrap();
        let left = runtime.add_leftover_terminal(&web, Some("postgres"), &["psql"]);
        // Not listed while its container is not running.
        runtime.add_leftover_terminal(&db, None, &["sh"]);
        let session = runtime
            .open_terminal(&web, &terminal_spec(&["bash"], None))
            .await
            .unwrap();

        let leftovers = runtime.leftover_terminals().await.unwrap();
        let listed: Vec<_> = leftovers
            .iter()
            .map(|l| (l.exec.as_str(), l.user.as_deref(), l.command.clone()))
            .collect();
        assert_eq!(
            listed,
            [
                (left.as_str(), Some("postgres"), vec!["psql".to_owned()]),
                (session.handle.id(), None, vec!["bash".to_owned()]),
            ]
        );
        assert_eq!(leftovers[0].container.id, web);

        for leftover in &leftovers {
            assert_eq!(
                runtime.end_leftover_terminal(leftover).await.unwrap(),
                TerminalEnding::Ended
            );
        }
        assert_eq!(
            runtime.ended_leftovers(),
            [left.clone(), session.handle.id().to_owned()]
        );
        assert!(runtime.terminals()[0].was_ended());
        assert!(runtime.leftover_terminals().await.unwrap().is_empty());

        let again = runtime.add_leftover_terminal(&web, None, &["sh"]);
        let leftover = runtime.leftover_terminals().await.unwrap().remove(0);
        runtime.stop(&web, Duration::from_secs(1)).await.unwrap();
        assert_eq!(
            runtime.end_leftover_terminal(&leftover).await.unwrap(),
            TerminalEnding::ContainerGone
        );
        assert_eq!(runtime.ended_leftovers().last(), Some(&again));

        runtime.fail_next(
            Operation::Terminal,
            RuntimeError::Unsupported {
                operation: Operation::Terminal,
            },
        );
        assert!(runtime.leftover_terminals().await.is_err());
    }

    /// The fake's file transfer: a large generated download read in chunks, each refusal, an
    /// upload with and without overwrite, a broken download, the volume hint and injection.
    #[tokio::test]
    async fn file_transfer() {
        let runtime = ready().await;
        let mut web = spec("notes-web-1");
        let data =
            super::super::VolumeMount::named(&"notes".parse().unwrap(), "data", "/data").unwrap();
        runtime.ensure_volume(data.spec()).await.unwrap();
        web.volumes = vec![data];
        let web = runtime.create_container(&web).await.unwrap();
        let path = |p: &str| p.parse::<TransferPath>().unwrap();

        runtime.put_file(&web, "/data/big.bin", FakeFile::Generated { size: 3 << 20 });
        assert!(matches!(
            runtime.download(&web, &path("/data/big.bin")).await,
            Err(RuntimeError::NotRunning { .. })
        ));
        runtime.start(&web).await.unwrap();
        let download = runtime
            .download(&web, &path("/data/big.bin"))
            .await
            .unwrap();
        assert_eq!(
            (download.name.as_str(), download.size),
            ("big.bin", 3 << 20)
        );
        let mut read = 0u64;
        let mut body = download.body;
        while let Some(chunk) = body.next().await {
            let chunk = chunk.unwrap();
            assert!(chunk.len() <= FakeFile::CHUNK);
            assert_eq!(chunk[0], FakeFile::generated_byte(read));
            read += chunk.len() as u64;
        }
        assert_eq!(read, 3 << 20);

        runtime.put_file(&web, "/dev/null", FakeFile::Special);
        let refused = |path: &str| {
            RuntimeError::Transfer(match path {
                "/data" => TransferRefusal::Directory { path: path.into() },
                "/dev/null" => TransferRefusal::NotRegular { path: path.into() },
                _ => TransferRefusal::Missing { path: path.into() },
            })
        };
        for p in ["/data", "/dev/null", "/nope"] {
            assert_eq!(
                runtime.download(&web, &path(p)).await.unwrap_err(),
                refused(p)
            );
        }

        runtime.put_file(
            &web,
            "/data/cut.bin",
            FakeFile::Broken {
                size: 1000,
                after: 300,
            },
        );
        let mut body = runtime
            .download(&web, &path("/data/cut.bin"))
            .await
            .unwrap()
            .body;
        let mut read = 0;
        let err = loop {
            match body.next().await.expect("an error before the end") {
                Ok(chunk) => read += chunk.len(),
                Err(err) => break err,
            }
        };
        assert_eq!(read, 300);
        assert!(matches!(
            err,
            RuntimeError::Api {
                operation: Operation::Transfer,
                ..
            }
        ));

        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("spool");
        std::fs::write(&source, b"select 1;").unwrap();
        let upload = |dir: &str, name: &str, overwrite| Upload {
            source: source.clone(),
            dir: path(dir),
            name: name.parse().unwrap(),
            overwrite,
        };
        let uploaded = runtime
            .upload(&web, &upload("/data/new", "dump.sql", false))
            .await;
        assert_eq!(
            uploaded.unwrap(),
            Uploaded {
                path: path("/data/new/dump.sql"),
                size: 9,
                replaced: false
            }
        );
        assert_eq!(
            runtime.file(&web, "/data/new/dump.sql"),
            Some(FakeFile::Content("select 1;".into()))
        );
        assert_eq!(
            runtime
                .upload(&web, &upload("/data/new", "dump.sql", false))
                .await
                .unwrap_err(),
            RuntimeError::Transfer(TransferRefusal::Exists {
                path: "/data/new/dump.sql".into()
            })
        );
        assert!(
            runtime
                .upload(&web, &upload("/data/new", "dump.sql", true))
                .await
                .unwrap()
                .replaced
        );
        assert_eq!(
            runtime
                .upload(&web, &upload("/data/big.bin", "x", false))
                .await
                .unwrap_err(),
            RuntimeError::Transfer(TransferRefusal::NotDirectory {
                path: "/data/big.bin".into()
            })
        );
        assert_eq!(
            runtime
                .upload(&web, &upload("/", "data", true))
                .await
                .unwrap_err(),
            RuntimeError::Transfer(TransferRefusal::Directory {
                path: "/data".into()
            })
        );
        let uploads: Vec<_> = runtime
            .uploads()
            .iter()
            .map(|u| (u.size, u.replaced))
            .collect();
        assert_eq!(
            uploads,
            [(9, false), (0, false), (9, true), (0, false), (0, false)]
        );

        let volume = runtime
            .volume_at(&web, &path("/data/new/dump.sql"))
            .await
            .unwrap();
        assert_eq!(volume.map(|v| v.name).as_deref(), Some("hoster-notes-data"));
        assert_eq!(
            runtime.volume_at(&web, &path("/tmp/x")).await.unwrap(),
            None
        );

        runtime.fail_next(
            Operation::Transfer,
            RuntimeError::NotRunning {
                name: "notes-web-1".into(),
            },
        );
        assert!(
            runtime
                .download(&web, &path("/data/big.bin"))
                .await
                .is_err()
        );
        assert!(runtime.download(&web, &path("/data/big.bin")).await.is_ok());
    }
}
