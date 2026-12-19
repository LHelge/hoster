//! The `Orchestrator` handle (ADR-0050): deploy state machine, per-stack deploy tasks and the
//! reconciler that keeps containers running (ADR-0028).
//!
//! [`Orchestrator`] is the single writer of desired state. Callers (the web UI, the webhook, the
//! poller) hold an `Arc<Orchestrator>` and call its async methods:
//! [`preview`](Orchestrator::preview) and [`apply`](Orchestrator::apply),
//! [`deploy`](Orchestrator::deploy) and [`deploy_webhook`](Orchestrator::deploy_webhook),
//! [`remove`](Orchestrator::remove) (see [`RemoveStack`]),
//! [`rollback`](Orchestrator::rollback), [`cancel`](Orchestrator::cancel),
//! [`status`](Orchestrator::status) and
//! [`deployment`](Orchestrator::deployment), each answering with a typed result. The per-stack deploy slots live in one `std::sync::Mutex`, held only for
//! in-memory work, never across an `.await`.
//!
//! A deployment is driven by a spawned deploy task through the pure state machine of
//! [`machine`] (`(state, event) -> (state, effects)`); the effects are carried out by the
//! interpreter in `engine`: new containers start next to the old ones on fresh ports, are probed
//! with their resolved health checks (ADR-0038), the whole stack swaps in one `RouteTable`
//! publish plus one pointer transaction, and the old upstreams drain on their in-flight
//! counters before they are removed (ADR-0017, ADR-0048, architecture §5).
//!
//! The orchestrator is also the single writer of the proxy's `ArcSwap<RouteTable>` (`routes`,
//! architecture §6.4): desired state lives under the same lock as the slots, and every change
//! (a deployment's commit, a stop-first gap, a removal, the startup restore) rebuilds and
//! publishes the whole table inside that critical section.
//!
//! The reconciler (`reconcile`, ADR-0028) resolves interrupted deployments and adopts, starts
//! or removes containers at startup ([`Orchestrator::recover`]), then keeps the current
//! generation running with backoff ([`Orchestrator::run_reconciler`]).
//!
//! Every container the orchestrator starts gets a log follower, and every one it removes is
//! forgotten by them ([`Orchestrator::connect_logs`], ADR-0067 §1).
//!
//! The health monitor (`monitor`, ADR-0038) keeps probing every live generation
//! ([`Orchestrator::run_health_monitor`]) and reports status changes on `ui_events`
//! ([`Orchestrator::subscribe`]) and in [`Orchestrator::status`].
//!
//! Image garbage collection (`gc`, ADR-0041) keeps each service's current digest and its last
//! three successful ones and prunes the other images hoster pulled once a day
//! ([`Orchestrator::run_garbage_collector`]).
//!
//! The image inventory (`inventory`, ADR-0078) joins podman's disk usage with the `images`
//! table and GC's retention sets into the System page's images and volumes, cached for a minute
//! ([`Orchestrator::image_inventory`]).
//!
//! Certificates (`certs`, ADR-0036): every apply tells the ACME task which hosts to ensure and
//! which to forget ([`Orchestrator::connect_acme`]); the task's events are recorded and relayed
//! on `ui_events` ([`Orchestrator::run_acme_events`], [`Orchestrator::certificates`]).
//!
//! The event log (`event_log`, ADR-0055): producers record deploy outcomes, restarts,
//! certificate outcomes and operator actions through [`EventLog`]
//! ([`Orchestrator::event_log`]), which stores each one and announces it on `ui_events`; its
//! retention task deletes events older than 30 days ([`EventLog::run_retention`]). The admin UI
//! makes its operator actions through [`Orchestrator::by`], so their events name the signed-in
//! handle; hoster's own start, update and rollback are [`HosterEvents`].

#![allow(
    dead_code,
    reason = "the orchestrator is wired into the supervisor and web UI by later tasks"
)]

mod certs;
mod controls;
mod engine;
mod event_log;
mod exits;
mod gc;
mod images;
mod inventory;
pub mod machine;
mod monitor;
mod notes;
mod plan;
mod reconcile;
mod routes;
mod stack_secrets;
mod updates;
mod volumes;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use thiserror::Error;
use tokio::sync::{Notify, RwLock, Semaphore, broadcast};
use tokio_util::sync::CancellationToken;

use crate::health::{ExecSlots, HealthStats, HealthStatus, MonitorSettings, NetworkProber, Prober};
use crate::logs::{LogFollowers, LogSink};
use crate::machine::{Machine, Undelegated};
use crate::ports::{PortAllocator, PortError};
use crate::registry::{RegistryClient, RegistryError, TrackedService};
use crate::routing::{CollisionError, Reserved, RouteClaims, RouteTable};
use crate::runtime::{
    ContainerId, ContainerRuntime, ImageId, NetworkSpec, ObjectKind, PodmanVersion, RuntimeError,
    ServiceGeneration, VolumeMount, label,
};
use crate::secrets::{SecretError, SecretStore, SecretValue};
use crate::stack::{
    AutoUpdate, DeployCaller, Diagnostic, Digest, FieldPath, ImageEdits, ImageRef, Name,
    PinnedImage, SecretRef, SecretUse, Service, Stack, StackError,
};
use crate::store::{
    Attempt, Deployment, DeploymentEvent, DeploymentId, DeploymentLogPage, DeploymentLogQuery,
    DeploymentSource, DeploymentState, DigestSet, ImageCheck, NewDeployment, NewEvent, Provenance,
    StackRevision, Store, StoreError, Timestamp, UpdateKind, WebhookRejection,
};

pub use updates::{StackUpdates, UpdateChoice, UpdateOffer};

use certs::CertHosts;
pub use certs::CertStatus;
pub use controls::{CheckOutcome, StartOutcome, StopOutcome};
use engine::{Run, Target};
use event_log::OperatorEvents;
pub use event_log::{
    EventLog, EventTopic, HosterEvents, NotificationEvents, Operator, RegistryEvents,
    StoppedEvents, UpdateEvents,
};
pub use event_log::{FileEvents, FileSize};
pub use event_log::{TerminalCloseReason, TerminalEvents};
#[cfg_attr(
    not(test),
    expect(
        unused_imports,
        reason = "the UI only displays it; its tests build one"
    )
)]
pub use exits::{ExitReason, MemoryLimit};
pub use gc::GcSettings;
pub use gc::KeepReason;
#[allow(
    unused_imports,
    reason = "named in the inventory's images; the UI reads them through its fields"
)]
pub use gc::Keeper;
#[cfg_attr(
    not(test),
    expect(
        unused_imports,
        reason = "the UI reads it through the prune report; its tests build one"
    )
)]
pub use images::UnremovedImage;
pub use images::{PruneReport, RemovedImage};
use inventory::InventoryCache;
pub use inventory::{ByteTotal, ImageInventory, ImageState, InventoryError, InventoryImage};
#[allow(
    unused_imports,
    reason = "named in the inventory and its totals; the UI reads them through their fields"
)]
pub use inventory::{ServiceName, StorageTotals};
use machine::Event;
pub use notes::NoteKind;
use plan::{Plan, SecretVersions};
pub use plan::{PlanError, StoppedDependency, Wave};
use reconcile::Reconciler;
pub use reconcile::{RestartPolicy, RestartStats};
use routes::Routes;
pub use stack_secrets::{SecretChange, StackSecret};
pub use volumes::{InForce, StackVolume, VolumeDeletion, VolumeStanding};

/// The registry lookups the orchestrator needs: a third-party image's tag resolved to the
/// digest the registry serves for it (ADR-0025), and whether a webhook's digest is in its
/// service's repository (ADR-0042). [`RegistryClient`] in production; tests use a fake.
#[async_trait]
pub trait TagResolver: Send + Sync {
    async fn resolve(&self, image: &ImageRef) -> Result<PinnedImage, RegistryError>;

    /// `Ok` when `image`'s repository holds `digest`; [`RegistryError::NotFound`] when not.
    async fn contains(&self, image: &ImageRef, digest: &Digest) -> Result<(), RegistryError>;
}

#[async_trait]
impl TagResolver for RegistryClient {
    async fn resolve(&self, image: &ImageRef) -> Result<PinnedImage, RegistryError> {
        RegistryClient::resolve(self, image).await
    }

    async fn contains(&self, image: &ImageRef, digest: &Digest) -> Result<(), RegistryError> {
        RegistryClient::contains(self, image, digest).await
    }
}

/// Tunables of the orchestrator.
#[derive(Debug, Clone)]
pub struct Settings {
    /// Hosts no stack may route (the admin host, ADR-0031).
    pub reserved: Reserved,
    /// The health check of a service without routes and without a declared `health` table: a
    /// new container must stay running this long (ADR-0038).
    pub settle: Duration,
    /// How often that check inspects the container.
    pub settle_poll: Duration,
    /// The wait after the swap before the old upstreams' in-flight counters are watched, so a
    /// request that loaded the old `RouteTable` just before is counted (ADR-0035 #2, §5.3).
    pub drain_settle: Duration,
    /// How the reconciler restarts crashed containers (ADR-0028).
    pub restart: RestartPolicy,
    /// How often live services are probed (ADR-0038).
    pub monitor: MonitorSettings,
    /// The `Retry-After` of a stop-first service's routes during its gap (ADR-0048).
    pub gap_retry_after: Duration,
    /// How many image pulls run at once, over every stack (ADR-0040).
    pub pull_limit: usize,
    /// Image retention and how often images are pruned (ADR-0041).
    pub gc: GcSettings,
    /// The host, whose delegated cgroup controllers resource limits need and whose memory and
    /// CPUs they are compared with (ADR-0059 §5).
    pub machine: Machine,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            reserved: Reserved::default(),
            settle: Duration::from_secs(5),
            settle_poll: Duration::from_millis(500),
            drain_settle: Duration::from_secs(1),
            restart: RestartPolicy::default(),
            monitor: MonitorSettings::default(),
            gap_retry_after: Duration::from_secs(5),
            pull_limit: 2,
            gc: GcSettings::default(),
            machine: Machine::local(),
        }
    }
}

/// Why an orchestrator call was refused.
#[derive(Debug, Error)]
pub enum OrchestratorError {
    #[error("stack {0:?} does not exist")]
    UnknownStack(String),
    #[error("stack has no service {0:?}")]
    UnknownService(String),
    #[error("deployment {0} does not exist for this stack")]
    UnknownDeployment(DeploymentId),
    #[error(transparent)]
    Invalid(#[from] StackError),
    #[error(transparent)]
    Collision(#[from] CollisionError),
    #[error("cannot resolve the image of service {service}: {message}")]
    Resolve { service: String, message: String },
    #[error("service {0} does not use a CI-built image; its digest comes from the stack revision")]
    NotCiBuilt(String),
    #[error("invalid digest for service {service}: {message}")]
    Digest { service: String, message: String },
    /// A webhook may not deploy this stack (ADR-0047): it does not exist, has no `[deploy]`
    /// rule, or the caller does not match it. `reason` is for the admin only.
    #[error("not allowed to deploy stack {stack}: {reason}")]
    Forbidden { stack: String, reason: String },
    #[error("the digest for service {service} is not in its repository {repository}")]
    ForeignDigest { service: String, repository: String },
    #[error("deployment {id} cannot be redeployed: {reason}")]
    NotRedeployable { id: DeploymentId, reason: String },
    /// The stack uses something this host's podman is too old for (ADR-0057 §9).
    #[error("{0}")]
    Unsupported(String),
    /// A resource limit's cgroup controller is not delegated to hoster (ADR-0059 §5).
    #[error(transparent)]
    Undelegated(#[from] Undelegated),
    #[error("stack {0} has an active deployment")]
    StackBusy(String),
    #[error("stack {0} is being removed")]
    Removing(String),
    /// The service has no current pointer: it was never deployed, so there is nothing to stop
    /// or start (ADR-0077 §1).
    #[error("service {service} of stack {stack} has not been deployed")]
    NotDeployed { stack: String, service: String },
    /// Start was refused: these dependencies of `service` are stopped, in the order to start
    /// them (ADR-0077 §2). Nothing changed.
    #[error(
        "{} {} stopped; start {} first",
        .stopped.join(", "),
        if .stopped.len() == 1 { "is" } else { "are" },
        if .stopped.len() == 1 { "it" } else { "them" }
    )]
    DependencyStopped {
        service: String,
        stopped: Vec<String>,
    },
    /// A revision in which a service that is not stopped would depend on a stopped one
    /// (ADR-0077 §2): refused at apply, its preview and a rollback, and in `Validating`.
    #[error(transparent)]
    StoppedDependency(StoppedDependency),
    /// An operator's action did not finish: hoster is shutting down (its task was cancelled).
    #[error("the action was cancelled: {0}")]
    Cancelled(String),
    /// Restart was refused: the service is stopped, and Start is the action for it (ADR-0077
    /// §4). Nothing changed.
    #[error("service {service} is stopped; start it instead")]
    ServiceStopped { service: String },
    /// The service's current generation has no container to start; a redeploy recreates it.
    #[error(
        "the current generation of service {service} has no container; redeploy it to recreate it"
    )]
    NoContainer { service: String },
    #[error("deployment {id} cannot be cancelled: it is {state}")]
    NotCancellable {
        id: DeploymentId,
        state: DeploymentState,
    },
    #[error(
        "stack {stack} is at revision {active} now, not revision {expected}; review the change again"
    )]
    RevisionChanged {
        stack: String,
        expected: u32,
        active: u32,
    },
    #[error("deleting the volumes of stack {stack} needs the stack's name typed as confirmation")]
    VolumeConfirmation { stack: String },
    /// Deleting one kept volume was refused: its podman name was not typed (ADR-0077 §7).
    #[error("deleting volume {volume} needs its name typed as confirmation")]
    VolumeNameConfirmation { volume: String },
    /// No revision of the stack declares the volume: it is not the stack's to delete.
    #[error("no revision of stack {stack} declares a volume {volume}")]
    UnknownVolume { stack: String, volume: String },
    /// The volume is declared by a revision in force, so it is not deleted on its own
    /// (ADR-0077 §7).
    #[error("volume {volume} is declared by {revision}; deploy a revision without it first")]
    VolumeInForce { volume: String, revision: InForce },
    /// podman does not have the volume labelled for the stack (ADR-0063): it is another
    /// stack's, or hoster did not label it.
    #[error(
        "volume {volume} is not labelled for stack {stack} ({}), so hoster does not delete it",
        .owner.as_ref().map_or_else(
            || "hoster did not label it".to_owned(),
            |owner| format!("it belongs to stack {owner}")
        )
    )]
    ForeignVolume {
        stack: String,
        volume: String,
        owner: Option<String>,
    },
    /// The volume was not deleted: a container, running or not, mounts it, and hoster never
    /// forces a delete (ADR-0077 §7). `containers` are their names, as far as podman said.
    #[error(
        "volume {volume} is in use by {}; it is not deleted while a container mounts it",
        if .containers.is_empty() {
            "a container".to_owned()
        } else {
            format!("container {}", .containers.join(", "))
        }
    )]
    VolumeInUse {
        volume: String,
        containers: Vec<String>,
    },
    /// Removing images from the System page waits while a deployment, reconcile pass or stack
    /// removal runs, as image garbage collection does (ADR-0078 §3, §4). Nothing was removed.
    #[error("a deployment is in progress; images are not removed until it finishes")]
    ImagesBusy,
    /// podman's store has no image by that ID (removed since the page was read).
    #[error("podman's store has no image {0}")]
    UnknownImage(String),
    /// A service's retention set names the image: removing it would make a rollback depend on
    /// the registry (ADR-0078 §2). Nothing was removed.
    #[error(
        "image {image} is kept by {} for a rollback, so hoster does not remove it",
        .keepers.join(", ")
    )]
    ImageKept { image: String, keepers: Vec<String> },
    /// A container, running or not, uses the image; hoster never forces a removal (ADR-0078
    /// §3). `users` names them as far as known: services, or podman's container IDs.
    #[error(
        "image {image} is in use{}; it is not removed while a container uses it",
        if .users.is_empty() { String::new() } else { format!(" by {}", .users.join(", ")) }
    )]
    ImageInUse { image: String, users: Vec<String> },
    /// The images in podman's store could not be read, so nothing was removed.
    #[error(transparent)]
    Inventory(#[from] InventoryError),
    #[error(
        "no {} update of {} is on offer any more: the stack changed since the last check, or the \
         update was applied",
        .0.kind,
        .0.service
    )]
    NoUpdate(UpdateChoice),
    #[error("cannot update the stack file: {0}")]
    Edit(String),
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
    #[error(transparent)]
    Secret(#[from] SecretError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Ports(#[from] PortError),
}

impl From<PlanError> for OrchestratorError {
    fn from(err: PlanError) -> Self {
        match err {
            PlanError::UnknownService(service) => Self::UnknownService(service),
            PlanError::Digest { service, message } => Self::Digest { service, message },
            PlanError::StoppedDependency(edge) => Self::StoppedDependency(edge),
        }
    }
}

type Result<T, E = OrchestratorError> = std::result::Result<T, E>;

/// The reply to a deploy request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeployOutcome {
    pub deployment: DeploymentId,
    /// `Noop` (nothing to do), `Queued` (another deployment is active) or the state the
    /// started deployment had when the call returned.
    pub state: DeploymentState,
}

/// A deploy request from the webhook (ADR-0042, ADR-0047), with its verified caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookDeploy {
    pub stack: String,
    /// Service → digest; CI-built services only, each digest from the service's repository.
    pub images: DigestSet,
    /// Checked against the stack's `[deploy]` rule.
    pub caller: DeployCaller,
    /// Recorded on the deployment.
    pub provenance: Provenance,
}

/// A read of one deployment from CI (ADR-0070), with its verified caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookRead {
    pub stack: String,
    pub deployment: DeploymentId,
    /// Checked against the stack's `[deploy]` rule.
    pub caller: DeployCaller,
    /// The token's `repository` and `run_id`: only a deployment this run started is shown.
    pub repository: String,
    pub run_id: String,
}

impl WebhookRead {
    /// Whether `deployment` is one this read may see: the stack's, started by the webhook from
    /// the same workflow run.
    fn may_see(&self, deployment: &Deployment) -> bool {
        deployment.stack == self.stack
            && deployment.provenance.as_ref().is_some_and(|provenance| {
                provenance.repository == self.repository && provenance.run_id == self.run_id
            })
    }
}

/// The reply to [`Orchestrator::apply`].
#[derive(Debug, Clone)]
pub struct ApplyOutcome {
    /// The new active revision.
    pub revision: StackRevision,
    pub warnings: Vec<Diagnostic>,
    /// Services whose (digest, config hash) changes, or that leave the stack.
    pub changed: Vec<String>,
    /// The `source = apply` deployment, unless nothing changes (ADR-0049).
    pub deployment: Option<DeployOutcome>,
}

/// The reply to [`Orchestrator::preview`]: what applying a stack file would do.
#[derive(Debug, Clone)]
pub struct ApplyPreview {
    /// The stack the file defines.
    pub stack: String,
    /// The stack's active revision, which the file would replace; `None` for a new stack.
    pub current: Option<StackRevision>,
    pub warnings: Vec<Diagnostic>,
    /// The digest every third-party image resolves to, next to the active revision's.
    pub pins: Vec<PinChange>,
    /// Services the apply would redeploy: their (digest, config hash) changes, or they leave
    /// the stack.
    pub changed: Vec<String>,
    /// The order the redeploy starts them in (ADR-0056 Decision 2).
    pub start_order: Vec<Wave>,
    /// The changed services the redeploy would deploy without starting them, because the
    /// operator stopped them (ADR-0077 §3), in name order. They are in no start wave.
    pub kept_stopped: Vec<String>,
}

/// The reply to [`Orchestrator::update_preview`]: what applying some updates would do.
#[derive(Debug, Clone)]
pub struct UpdatePreview {
    pub preview: ApplyPreview,
    /// The active revision the updates are made to, which the confirmation names.
    pub revision: StackRevision,
    /// Its stack file with the updates made.
    pub file: String,
}

/// The reply to [`Orchestrator::check_file`]: what the local checks find in a stack file, each
/// problem with the line it is on where it has one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckReport {
    /// Problems that stop the file from being applied.
    pub errors: Vec<Diagnostic>,
    /// Problems that let it apply but probably aren't what was meant, or that will fail its
    /// deployment until they are fixed, such as a secret that is not set yet.
    pub warnings: Vec<Diagnostic>,
}

/// A third-party service's pinned digest (ADR-0025), before and after an apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinChange {
    pub service: String,
    /// The active revision's digest; `None` when the service is new.
    pub before: Option<String>,
    pub after: String,
}

/// A stack file that passed the apply checks.
struct Prepared {
    definition: Arc<Stack>,
    images: DigestSet,
    warnings: Vec<Diagnostic>,
    changed: Vec<String>,
    /// The plan, for the preview's start order.
    plan: Plan,
    noop: bool,
}

/// What open UI pages are told about (architecture §3.3 #5). A receiver that lags just
/// re-renders from [`Orchestrator::status`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiEvent {
    /// A live service's health status changed (ADR-0038).
    Health {
        stack: String,
        service: String,
        generation: u32,
        from: HealthStatus,
        to: HealthStatus,
        /// The probe result (or reconciler verdict) behind the change.
        detail: String,
    },
    /// The ACME task issued a certificate, failed to, or found a host's DNS not pointing here
    /// (architecture §3.3 #2).
    Certificate(crate::acme::AcmeEvent),
    /// A deployment moved to `state`, or logged a note in it (deploy progress for the
    /// deployment pages). Pages re-read the deployment from [`Orchestrator::deployment`].
    Deployment {
        stack: String,
        id: DeploymentId,
        state: DeploymentState,
    },
    /// An event was recorded in the event log (ADR-0055); pages showing the feed append it.
    Event(crate::store::Event),
    /// The update checker recorded new results for `stack`'s services (ADR-0061); pages
    /// showing its updates re-read them from the store.
    Updates { stack: String },
    /// The operator stopped or started `stack`'s `service` (ADR-0077); pages showing its state
    /// re-read it from [`Orchestrator::status`].
    Service { stack: String, service: String },
}

/// How many `ui_events` a slow receiver may fall behind before it lags.
const UI_EVENTS_CAPACITY: usize = 256;

/// Why a deployment ended when its stack was removed under it.
const STACK_REMOVED: &str = "stack removed";

/// Why a cancelled deployment failed: its `error`, which the UI shows as "cancelled".
pub const CANCELLED: &str = "cancelled";

/// A request to remove a stack (ADR-0030).
///
/// Named volumes are kept unless `delete_volumes` is set, and deleting them needs an explicit
/// confirmation: the stack's name, typed again by the caller (the UI asks for it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveStack {
    pub stack: String,
    pub delete_volumes: bool,
    /// Must equal `stack` when `delete_volumes` is set.
    pub confirmation: Option<String>,
}

impl RemoveStack {
    /// Removes `stack` and keeps its volumes.
    pub fn keeping_volumes(stack: impl Into<String>) -> Self {
        Self {
            stack: stack.into(),
            delete_volumes: false,
            confirmation: None,
        }
    }

    /// Removes `stack` and deletes its volumes; `confirmation` must be the stack's name.
    pub fn deleting_volumes(stack: impl Into<String>, confirmation: impl Into<String>) -> Self {
        Self {
            stack: stack.into(),
            delete_volumes: true,
            confirmation: Some(confirmation.into()),
        }
    }

    /// Refuses a volume deletion without the right confirmation, before anything is touched.
    fn check(&self) -> Result<()> {
        if self.delete_volumes && self.confirmation.as_deref() != Some(self.stack.as_str()) {
            return Err(OrchestratorError::VolumeConfirmation {
                stack: self.stack.clone(),
            });
        }
        Ok(())
    }
}

/// The reply to [`Orchestrator::remove`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveOutcome {
    /// How many containers were removed.
    pub containers: usize,
    /// The named volumes deleted; empty unless the request asked for it (ADR-0030).
    pub volumes: Vec<String>,
}

/// The operator actions of an [`Orchestrator`], done by one [`Operator`]
/// ([`Orchestrator::by`]): each behaves like the orchestrator method of the same name and
/// names the operator in the event it records (ADR-0055).
pub struct Acting<'a, R> {
    orchestrator: &'a Arc<Orchestrator<R>>,
    operator: &'a Operator,
}

impl<R: ContainerRuntime> Acting<'_, R> {
    /// See [`Orchestrator::apply`].
    pub async fn apply(&self, toml: &str) -> Result<ApplyOutcome> {
        self.orchestrator.apply_by(toml, Some(self.operator)).await
    }

    /// See [`Orchestrator::reresolve`].
    pub async fn reresolve(&self, stack: &str, expected: u32) -> Result<Option<ApplyOutcome>> {
        self.orchestrator
            .reresolve_by(stack, expected, Some(self.operator))
            .await
    }

    /// See [`Orchestrator::update`].
    pub async fn update(
        &self,
        stack: &str,
        choices: &[UpdateChoice],
        expected: u32,
    ) -> Result<ApplyOutcome> {
        self.orchestrator
            .update_by(stack, choices, expected, Some(self.operator))
            .await
    }

    /// See [`Orchestrator::remove`].
    pub async fn remove(&self, request: RemoveStack) -> Result<RemoveOutcome> {
        self.orchestrator
            .remove_by(request, Some(self.operator))
            .await
    }

    /// See [`Orchestrator::delete_volume`].
    pub async fn delete_volume(
        &self,
        stack: &str,
        volume: &str,
        confirmation: &str,
    ) -> Result<VolumeDeletion> {
        self.orchestrator
            .delete_volume_by(stack, volume, confirmation, Some(self.operator))
            .await
    }

    /// See [`Orchestrator::remove_image`].
    pub async fn remove_image(&self, id: &ImageId) -> Result<RemovedImage> {
        self.orchestrator
            .remove_image_by(id, Some(self.operator))
            .await
    }

    /// See [`Orchestrator::prune_images`].
    pub async fn prune_images(&self) -> Result<PruneReport> {
        self.orchestrator.prune_images_by(Some(self.operator)).await
    }

    /// See [`Orchestrator::set_secret`].
    pub async fn set_secret(
        &self,
        stack: &str,
        name: &str,
        value: &SecretValue,
    ) -> Result<SecretChange> {
        self.orchestrator
            .set_secret_by(stack, name, value, Some(self.operator))
            .await
    }

    /// See [`Orchestrator::delete_secret`].
    pub async fn delete_secret(&self, stack: &str, name: &str) -> Result<SecretChange> {
        self.orchestrator
            .delete_secret_by(stack, name, Some(self.operator))
            .await
    }

    /// See [`Orchestrator::stop_service`].
    pub async fn stop_service(&self, stack: &str, service: &str) -> Result<StopOutcome> {
        self.orchestrator
            .stop_service_by(stack, service, Some(self.operator))
            .await
    }

    /// See [`Orchestrator::start_service`].
    pub async fn start_service(&self, stack: &str, service: &str) -> Result<StartOutcome> {
        self.orchestrator
            .start_service_by(stack, service, Some(self.operator))
            .await
    }

    /// See [`Orchestrator::restart_service`].
    pub async fn restart_service(&self, stack: &str, service: &str) -> Result<CheckOutcome> {
        self.orchestrator
            .restart_service_by(stack, service, Some(self.operator))
            .await
    }
}

/// One stack as [`Orchestrator::status`] reports it.
#[derive(Debug, Clone)]
pub struct StackStatus {
    pub name: String,
    /// The active revision.
    pub revision: StackRevision,
    /// The revision of the last committed deployment when it is not the active one (after a
    /// failed or rejected deploy, or while one runs): outside a deployment the reconciler and
    /// the monitor take dependencies and checks from it (ADR-0056 Decision 3). `None` when the
    /// active revision is the one, or nothing was committed yet.
    pub committed: Option<StackRevision>,
    pub services: Vec<ServiceStatus>,
    /// The deployment running now, with its state.
    pub active: Option<(DeploymentId, DeploymentState)>,
    /// The deployment waiting for the active one (ADR-0040).
    pub queued: Option<DeploymentId>,
    /// The most recent deployment.
    pub last: Option<Deployment>,
    /// "revision N: deploy failed: …" when the latest deployment of the active revision failed
    /// (ADR-0049).
    pub flag: Option<String>,
    /// How many of its services the operator stopped ("N stopped", ADR-0077 §6): a neutral
    /// state, neither a problem nor a flag.
    pub stopped: usize,
    /// The latest refused webhook attempts, newest first (ADR-0047).
    pub rejections: Vec<WebhookRejection>,
}

impl StackStatus {
    /// The services the operator stopped (ADR-0077 §1), in the order of
    /// [`services`](Self::services).
    pub fn stopped_services(&self) -> Vec<String> {
        self.services
            .iter()
            .filter(|s| matches!(s.state, ServiceState::Stopped { .. }))
            .map(|s| s.name.clone())
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceStatus {
    pub name: String,
    /// The image reference as the stack file writes it.
    pub image: String,
    /// Whether the image is built in CI, so its digest comes from deploys (webhook, poller or
    /// a manual deploy) rather than from the stack revision.
    pub ci_built: bool,
    pub state: ServiceState,
    /// How often the reconciler restarted the running generation, and whether it is crash
    /// looping (ADR-0028).
    pub restarts: RestartStats,
    /// The running generation's liveness and probe statistics (ADR-0038, ADR-0045).
    pub health: HealthStats,
    /// The `depends_on` services the reconciler waits for before it starts the stopped
    /// container ("waiting for db", ADR-0056); empty when it waits for nothing.
    pub waiting_for: Vec<String>,
}

impl ServiceStatus {
    /// Whether the service runs and keeps crashing: the reconciler counts too many restarts
    /// (ADR-0028), or liveness reports it crash looping (ADR-0038).
    pub fn is_crash_looping(&self) -> bool {
        matches!(self.state, ServiceState::Running { .. })
            && (self.restarts.crash_looping || self.health.status == HealthStatus::CrashLooping)
    }
}

/// What one service runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceState {
    Running {
        generation: u32,
        digest: String,
    },
    /// Stopped by the operator until Start (ADR-0077 §1): its current generation's container
    /// is kept, exited (or created and never started, after a deploy while it was stopped). A
    /// neutral state of its own, not a problem (§6).
    Stopped {
        generation: u32,
        digest: String,
        /// When it was stopped.
        since: Timestamp,
        /// The GitHub login of the operator who stopped it, if the action had one.
        by: Option<String>,
    },
    /// A CI-built service that has never received a digest (no webhook yet).
    AwaitingFirstDigest,
    /// Has a digest but no deployment of it went live yet.
    NotDeployed,
}

/// The orchestrator. Construct once, share as `Arc<Orchestrator<R>>`.
pub struct Orchestrator<R> {
    store: Store,
    runtime: Arc<R>,
    resolver: Arc<dyn TagResolver>,
    ports: PortAllocator,
    /// App secrets, injected at container create (ADR-0029).
    secrets: SecretStore,
    settings: Settings,
    /// Desired state and the deploy slots, behind the one lock (ADR-0050).
    state: Mutex<State>,
    /// Signalled whenever a deployment leaves its stack's slot.
    finished: Notify,
    /// Signalled when a stack's removal starts or a deployment is cancelled, so the deploy
    /// task stops waiting and aborts.
    interrupt: Notify,
    /// Signalled when a container passes its check for the first time since its (re)start,
    /// so the reconcile loop starts the services waiting for it (ADR-0056).
    reconcile_wake: Notify,
    /// Bounds the image pulls running at once, over every stack (ADR-0040).
    pulls: Semaphore,
    /// Orders image pulls against image removal (ADR-0041): a deployment holds it shared while
    /// it pulls, garbage collection exclusively while it removes one image.
    images: RwLock<()>,
    /// Restart histories and warnings of the reconciler (ADR-0028).
    reconciler: Mutex<Reconciler>,
    /// Liveness of the live generations (ADR-0038).
    watchlist: Mutex<monitor::Watchlist>,
    /// Carries out the health probes, of deployments and of the health monitor.
    prober: Arc<dyn Prober>,
    /// Keeps exec probes of one container apart and counts its abandoned ones (ADR-0056).
    execs: ExecSlots,
    /// Status changes for open UI pages (architecture §3.3 #5).
    ui_events: broadcast::Sender<UiEvent>,
    /// Records events and announces them on `ui_events` (ADR-0055).
    events: EventLog,
    /// The container log followers (ADR-0067 §1), once connected.
    logs: OnceLock<LogFollowers<R>>,
    /// The image inventory of the System page, cached (ADR-0078 §7).
    inventory: InventoryCache,
}

/// What the orchestrator's lock guards: only in-memory data, never held across an `.await`.
struct State {
    /// The deploy slot of each stack.
    slots: BTreeMap<String, Slot>,
    /// Desired state and the `RouteTable` published from it (architecture §6.4).
    routes: Routes,
    /// The routed hosts the ACME task is told about, and their certificate status.
    certs: CertHosts,
}

/// The deploy slot of one stack (ADR-0040): one active deployment, one pending.
#[derive(Default)]
struct Slot {
    active: Option<(DeploymentId, DeploymentState)>,
    pending: Option<Run>,
    /// The stack is being removed: the active deployment aborts and nothing new is accepted.
    removing: bool,
    /// A reconcile pass (ADR-0028), or an operator's Stop, Start or Restart of one service
    /// (ADR-0077 §5), is working on the stack's containers. It only takes a slot with no active
    /// deployment, and a deployment submitted meanwhile waits as the pending one, so the two
    /// never touch the same containers at once.
    reconciling: bool,
    /// The service an operator's Restart holds the slot for (ADR-0077 §4): the health monitor
    /// leaves it alone until the Restart ends, so the container's gap is no failed probe.
    /// Cleared with the claim.
    restarting: Option<Name>,
    /// The active deployment asked to be cancelled (ADR-0040); it aborts before `Switching`.
    cancelled: Option<DeploymentId>,
}

/// Why a deployment must stop before its commit point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Interruption {
    /// The stack is being removed.
    Removal,
    /// The deployment was cancelled.
    Cancel,
}

impl fmt::Display for Interruption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Removal => STACK_REMOVED,
            Self::Cancel => CANCELLED,
        })
    }
}

impl Slot {
    /// Whether deployment `id` must stop before its commit point, and why.
    fn interruption(&self, id: DeploymentId) -> Option<Interruption> {
        if self.removing {
            Some(Interruption::Removal)
        } else if self.cancelled == Some(id) {
            Some(Interruption::Cancel)
        } else {
            None
        }
    }

    /// Makes the pending deployment the active one, if the slot is free for it.
    fn promote_pending(&mut self) -> Option<Run> {
        if self.active.is_some() || self.reconciling || self.removing {
            return None;
        }
        let next = self.pending.take()?;
        self.active = Some((next.id(), DeploymentState::Queued));
        Some(next)
    }
}

/// A stack's slot held by a reconcile pass ([`Orchestrator::reconcile_claim`]) or a service
/// action ([`Orchestrator::action_claim`]). Dropping it
/// frees the slot and starts the deployment that was submitted meanwhile, if any.
pub(super) struct ReconcileClaim<'a, R: ContainerRuntime> {
    orchestrator: &'a Arc<Orchestrator<R>>,
    stack: String,
}

impl<R: ContainerRuntime> ReconcileClaim<'_, R> {
    /// Notes that the claim is held for a Restart of `service` (ADR-0077 §4), until it is
    /// dropped: the health monitor leaves the service alone meanwhile.
    fn restarting(&self, service: &Name) {
        if let Some(slot) = self.orchestrator.lock().slots.get_mut(&self.stack) {
            slot.restarting = Some(service.clone());
        }
    }
}

impl<R: ContainerRuntime> Drop for ReconcileClaim<'_, R> {
    fn drop(&mut self) {
        let next = {
            let mut state = self.orchestrator.lock();
            state.slots.get_mut(&self.stack).and_then(|slot| {
                slot.reconciling = false;
                slot.restarting = None;
                slot.promote_pending()
            })
        };
        self.orchestrator.finished.notify_waiters();
        if let Some(next) = next {
            tokio::spawn(Arc::clone(self.orchestrator).drive(next, Event::Dequeued));
        }
    }
}

/// Clears a stack's `removing` mark when [`Orchestrator::remove`] returns, also on an error. A
/// finished removal has dropped the slot already.
struct Removal<'a, R: ContainerRuntime> {
    orchestrator: &'a Orchestrator<R>,
    stack: &'a str,
}

impl<R: ContainerRuntime> Drop for Removal<'_, R> {
    fn drop(&mut self) {
        let mut state = self.orchestrator.lock();
        if let Some(slot) = state.slots.get_mut(self.stack) {
            slot.removing = false;
        }
    }
}

/// Whether a submitted deployment got the stack's slot.
enum Claim {
    Free,
    Busy,
    /// The stack is being removed.
    Removing,
}

/// Where [`Orchestrator::enqueue`] put a queued deployment.
enum Enqueued {
    /// The slot was free after all; the run is now active and handed back to be driven.
    Active(Run),
    /// The run is the stack's pending deployment; carries the pending one it replaced.
    Pending(Option<Run>),
    /// The stack is being removed; the run is handed back to be ended.
    Removing(Run),
}

impl<R: ContainerRuntime> Orchestrator<R> {
    /// How many refused webhook attempts [`status`](Self::status) reports per stack.
    const SHOWN_REJECTIONS: u32 = 10;

    pub fn new(
        store: Store,
        runtime: Arc<R>,
        resolver: Arc<dyn TagResolver>,
        ports: PortAllocator,
        secrets: SecretStore,
        settings: Settings,
        routes: Arc<ArcSwap<RouteTable>>,
    ) -> Arc<Self> {
        Self::with_prober(
            store,
            runtime,
            resolver,
            ports,
            secrets,
            settings,
            routes,
            Arc::new(NetworkProber),
        )
    }

    /// [`Self::new`] with deployments and the health monitor probing through `prober`.
    #[expect(
        clippy::too_many_arguments,
        reason = "the orchestrator's collaborators, each injected for tests"
    )]
    pub fn with_prober(
        store: Store,
        runtime: Arc<R>,
        resolver: Arc<dyn TagResolver>,
        ports: PortAllocator,
        secrets: SecretStore,
        settings: Settings,
        routes: Arc<ArcSwap<RouteTable>>,
        prober: Arc<dyn Prober>,
    ) -> Arc<Self> {
        let routes = Routes::new(routes, settings.reserved.clone(), settings.gap_retry_after);
        let pulls = Semaphore::new(settings.pull_limit.max(1));
        let ui_events = broadcast::channel(UI_EVENTS_CAPACITY).0;
        let events = EventLog::new(store.clone(), ui_events.clone());
        Arc::new(Self {
            store,
            runtime,
            resolver,
            ports,
            secrets,
            settings,
            state: Mutex::new(State {
                slots: BTreeMap::new(),
                routes,
                certs: CertHosts::default(),
            }),
            finished: Notify::new(),
            interrupt: Notify::new(),
            reconcile_wake: Notify::new(),
            pulls,
            images: RwLock::new(()),
            reconciler: Mutex::default(),
            watchlist: Mutex::default(),
            prober,
            execs: ExecSlots::default(),
            ui_events,
            events,
            logs: OnceLock::new(),
            inventory: InventoryCache::default(),
        })
    }

    /// Follows the logs of every container started from now on into `sink`, until `stop`
    /// fires (ADR-0067 §1). Connect before [`recover`](Self::recover), which follows every
    /// managed container podman has, so lines written while hoster was down are read too. Returns the registry, for the supervisor to stop before the
    /// recorder; connecting twice returns the first.
    pub fn connect_logs(&self, sink: LogSink, stop: CancellationToken) -> LogFollowers<R> {
        self.logs
            .get_or_init(|| LogFollowers::new(Arc::clone(&self.runtime), sink, stop))
            .clone()
    }

    /// Container `id` was just started: follow its log.
    fn follow_logs(&self, id: &ContainerId) {
        if let Some(logs) = self.logs.get() {
            logs.follow(id);
        }
    }

    /// Container `id` was just removed: its log follower forgets it, and the image inventory
    /// is read again, since an image it used may be unused now (ADR-0078 §7).
    fn container_removed(&self, id: &ContainerId) {
        if let Some(logs) = self.logs.get() {
            logs.forget(id);
        }
        self.forget_image_inventory();
    }

    /// Container `id` was just stopped and is about to be removed: let its follower read what
    /// it printed last.
    async fn drain_logs(&self, id: &ContainerId) {
        if let Some(logs) = self.logs.get() {
            logs.drained(id).await;
        }
    }

    /// Checks a stack file the way [`apply`](Self::apply) would, without storing or deploying
    /// anything (ADR-0027, ADR-0049): validates it, checks its routes, resolves third-party
    /// tags (ADR-0025) and lists the services an apply would redeploy. The UI shows this as the
    /// diff the admin confirms. The apply itself resolves the tags again.
    #[tracing::instrument(skip_all)]
    pub async fn preview(&self, toml: &str) -> Result<ApplyPreview> {
        let prepared = self.prepare(toml).await?;
        let stack = prepared.definition.name.to_string();
        let current = self.store.latest_revision(&stack).await?;
        let before = match &current {
            Some(revision) => self.store.revision_images(revision.id).await?,
            None => DigestSet::new(),
        };
        let pins = prepared
            .images
            .iter()
            .map(|(service, digest)| PinChange {
                service: service.clone(),
                before: before.get(service).cloned(),
                after: digest.clone(),
            })
            .collect();
        Ok(ApplyPreview {
            stack,
            current,
            warnings: prepared.warnings,
            pins,
            changed: prepared.changed,
            start_order: prepared.plan.start_order(),
            kept_stopped: prepared
                .plan
                .kept_stopped()
                .map(ToString::to_string)
                .collect(),
        })
    }

    /// Checks a stack file with what hoster knows locally, for the editor's diagnostics while
    /// the admin types (ADR-0060). It runs the checks of [`preview`](Self::preview) that need no
    /// network: validation, a removal in progress, route collisions and the reserved admin host
    /// (ADR-0012), the podman version config files need (ADR-0057 §9), and resource limits
    /// against the delegated cgroup controllers and the host's size (ADR-0059 §5). Tags are not
    /// resolved and nothing is stored. A secret the file references but that is not set yet is
    /// a warning, not an error: a new stack's secrets can only be set once it exists, and the
    /// deployment checks them again in `Validating`.
    #[tracing::instrument(skip_all)]
    pub async fn check_file(&self, toml: &str) -> Result<CheckReport> {
        let parsed = match Stack::parse(toml) {
            Ok(parsed) => parsed,
            Err(invalid) => {
                return Ok(CheckReport {
                    errors: invalid.diagnostics().to_vec(),
                    warnings: Vec::new(),
                });
            }
        };
        let stack = &parsed.stack;
        let at = |path: FieldPath, message: String| Diagnostic {
            location: path.locate(toml),
            path,
            message,
        };
        let root = FieldPath::default();
        let services = root.key("services");

        let mut errors = Vec::new();
        if self.is_removing(stack.name.as_ref()) {
            let removing = OrchestratorError::Removing(stack.name.to_string());
            errors.push(at(root.key("name"), removing.to_string()));
        }
        match self.check_routes(stack).await {
            Ok(()) => {}
            Err(OrchestratorError::Collision(collisions)) => errors.extend(
                collisions
                    .collisions
                    .iter()
                    .map(|collision| at(collision.path(stack), collision.to_string())),
            ),
            Err(err) => return Err(err),
        }
        if let Err(message) = self.check_engine(stack) {
            let with_files = stack.services.iter().find(|(_, s)| !s.files.is_empty());
            let path = with_files.map_or_else(
                || services.clone(),
                |(name, _)| services.key(name.as_ref()).key("files"),
            );
            errors.push(at(path, message));
        }
        let stopped = self.marked(stack.name.as_ref()).await?;
        errors.extend(
            StoppedDependency::find(stack, &stopped)
                .into_iter()
                .map(|edge| {
                    let path = services.key(edge.service.as_ref()).key("depends_on");
                    at(path, edge.to_string())
                }),
        );
        if let Err(undelegated) = self.settings.machine.check_limits(stack) {
            let message = undelegated.to_string();
            errors.extend(undelegated.uses().into_iter().map(|(name, limit)| {
                let path = services
                    .key(name.as_ref())
                    .key("limits")
                    .key(limit.as_ref());
                at(path, message.clone())
            }));
        }

        let mut warnings = parsed.warnings;
        warnings.extend(self.limit_warnings(stack, toml));
        for (name, service) in &stack.services {
            let service_path = services.key(name.as_ref());
            for SecretRef { secret, usage } in service.secret_refs() {
                if self.secrets.version(secret).await?.is_some() {
                    continue;
                }
                let path = match usage {
                    SecretUse::Env(var) => service_path.key("secrets").key(var),
                    SecretUse::File(file) => {
                        service_path.key("files").key(file.as_ref()).key("secret")
                    }
                };
                warnings.push(at(
                    path,
                    format!(
                        "secret `{secret}` (for {usage}) is not set; set it on the stack's \
                         environment tab, or its deployment fails"
                    ),
                ));
            }
        }
        errors.sort_by_key(|d| d.location);
        warnings.sort_by_key(|d| d.location);
        Ok(CheckReport { errors, warnings })
    }

    /// Receives the [`UiEvent`]s sent from now on.
    pub fn subscribe(&self) -> broadcast::Receiver<UiEvent> {
        self.ui_events.subscribe()
    }

    /// The event log (ADR-0055), for the producers outside the orchestrator and the pages
    /// that show it.
    pub fn event_log(&self) -> EventLog {
        self.events.clone()
    }

    /// Tells the open UI pages that the update checker recorded new results for `stack`
    /// (ADR-0061).
    pub fn announce_updates(&self, stack: &str) {
        self.emit(UiEvent::Updates {
            stack: stack.to_owned(),
        });
    }

    /// Sends `event` to the open UI pages, if there are any.
    fn emit(&self, event: UiEvent) {
        // No receiver is not an error: no UI page is open.
        let _ = self.ui_events.send(event);
    }

    /// Persists a deployment's move to `to` (see [`Store::transition`]) and tells the open UI
    /// pages about it. Every transition the orchestrator makes goes through here. `event`, the
    /// deploy event the move writes to the event log (ADR-0055), if any, is stored in the
    /// same transaction.
    async fn persist(
        &self,
        stack: &str,
        id: DeploymentId,
        to: DeploymentState,
        message: Option<&str>,
        event: Option<NewEvent>,
    ) -> std::result::Result<(), StoreError> {
        let recorded = match &event {
            Some(event) => Some(
                self.store
                    .transition_recorded(id, to, message, event)
                    .await?,
            ),
            None => {
                self.store.transition(id, to, message).await?;
                None
            }
        };
        self.emit(UiEvent::Deployment {
            stack: stack.to_owned(),
            id,
            state: to,
        });
        if let Some(event) = recorded {
            self.events.announce(event);
        }
        Ok(())
    }

    /// Logs a note on a deployment in `state` (see [`Store::note`]) and tells the open UI
    /// pages about it.
    async fn note(
        &self,
        stack: &str,
        id: DeploymentId,
        state: DeploymentState,
        message: &str,
    ) -> std::result::Result<(), StoreError> {
        self.store.note(id, state, message).await?;
        self.emit(UiEvent::Deployment {
            stack: stack.to_owned(),
            id,
            state,
        });
        Ok(())
    }

    /// Applies a stack file (ADR-0027, ADR-0049): validates it, checks its routes against the
    /// other stacks, resolves third-party tags to digests (ADR-0025), stores it as the active
    /// revision and redeploys every service whose (digest, config hash) changes.
    #[tracing::instrument(skip_all)]
    pub async fn apply(self: &Arc<Self>, toml: &str) -> Result<ApplyOutcome> {
        self.apply_by(toml, None).await
    }

    /// [`apply`](Self::apply), recorded in the event log as done by `by`.
    async fn apply_by(self: &Arc<Self>, toml: &str, by: Option<&Operator>) -> Result<ApplyOutcome> {
        let prepared = self.prepare(toml).await?;
        self.store_and_redeploy(toml, prepared, by, DeploymentSource::Apply)
            .await
    }

    /// The operator actions (apply, re-resolve, remove, secrets), recorded in the event log as
    /// done by `operator` (ADR-0055): what the admin UI calls, with the signed-in handle.
    pub fn by<'a>(self: &'a Arc<Self>, operator: &'a Operator) -> Acting<'a, R> {
        Acting {
            orchestrator: self,
            operator,
        }
    }

    /// What "re-resolve tags" (ADR-0025) would do for `stack`: its active revision previewed
    /// again, so every third-party tag is resolved afresh. The diff is in the pins.
    #[tracing::instrument(skip(self))]
    pub async fn reresolve_preview(&self, stack: &str) -> Result<ApplyPreview> {
        let revision = self.active_revision(stack).await?;
        self.preview(&revision.toml).await
    }

    /// The updates on offer for `stack`'s active revision (ADR-0061 §9): what the update
    /// checker found, without what is stale.
    pub async fn stack_updates(&self, stack: &str) -> Result<StackUpdates> {
        let revision = self.active_revision(stack).await?;
        let rows = self
            .store
            .image_updates()
            .await?
            .into_iter()
            .filter(|row| row.stack == stack)
            .collect();
        self.updates_of(&revision, rows).await
    }

    /// The updates on offer for every stack that has any or whose check failed, by name.
    pub async fn all_updates(&self) -> Result<BTreeMap<String, StackUpdates>> {
        let mut rows: BTreeMap<String, Vec<_>> = BTreeMap::new();
        for row in self.store.image_updates().await? {
            rows.entry(row.stack.clone()).or_default().push(row);
        }
        let mut all = BTreeMap::new();
        for (stack, rows) in rows {
            let Some(revision) = self.store.latest_revision(&stack).await? else {
                continue;
            };
            let updates = self.updates_of(&revision, rows).await?;
            if !updates.offers.is_empty() || !updates.errors.is_empty() {
                all.insert(stack, updates);
            }
        }
        Ok(all)
    }

    async fn updates_of(
        &self,
        revision: &StackRevision,
        rows: Vec<crate::store::ServiceUpdates>,
    ) -> Result<StackUpdates> {
        let definition: Stack = revision.toml.parse()?;
        let pins = self.store.revision_images(revision.id).await?;
        Ok(StackUpdates::new(&definition, &pins, rows))
    }

    /// The active revision of `stack` and its stack file with the updates `choices` select
    /// made (ADR-0061 §9): a new version rewrites the image's tag, keeping the file as written
    /// otherwise, and its digest too when the file pins one; a moved tag rewrites a pinned
    /// digest and leaves an unpinned tag to be resolved again when the file is applied.
    async fn updated_file(
        &self,
        stack: &str,
        choices: &[UpdateChoice],
    ) -> Result<(StackRevision, String)> {
        let revision = self.active_revision(stack).await?;
        let rows = self
            .store
            .image_updates()
            .await?
            .into_iter()
            .filter(|row| row.stack == stack)
            .collect();
        let updates = self.updates_of(&revision, rows).await?;
        let chosen = updates
            .chosen(choices)
            .map_err(OrchestratorError::NoUpdate)?;
        let definition: Stack = revision.toml.parse()?;
        let mut edits = ImageEdits::default();
        for (service, offer) in chosen {
            let name: Name = service
                .parse()
                .map_err(|_| OrchestratorError::UnknownService(service.to_owned()))?;
            let written = &definition
                .services
                .get(&name)
                .ok_or_else(|| OrchestratorError::UnknownService(service.to_owned()))?
                .image;
            let resolve_error = |message: String| OrchestratorError::Resolve {
                service: service.to_owned(),
                message,
            };
            let image = match (offer.kind, written.digest(), &offer.digest) {
                (UpdateKind::Digest, None, _) => continue,
                (UpdateKind::Digest, Some(_), Some(digest)) => {
                    ImageRef::from(written.clone().pin(digest.clone()))
                }
                (UpdateKind::Digest, Some(_), None) => continue,
                (_, pinned, _) => {
                    let tagged = written.clone().with_tag(&offer.to).map_err(resolve_error)?;
                    if pinned.is_some() {
                        // `repo:tag@sha256:…` stays pinned: to the new tag's digest.
                        let resolved = self
                            .resolver
                            .resolve(&tagged)
                            .await
                            .map_err(|e| resolve_error(e.to_string()))?;
                        ImageRef::from(resolved)
                    } else {
                        tagged
                    }
                }
            };
            edits.set(service, image);
        }
        let toml = edits
            .apply(&revision.toml)
            .map_err(OrchestratorError::Edit)?;
        Ok((revision, toml))
    }

    /// Applies, for every stack, the updates its services' `auto_update` policies allow
    /// (ADR-0061 §10): one new revision and one `AutoUpdate` deployment per stack, never a
    /// major. A group moves only under the strictest policy of its members. Each target is tried
    /// once: one tried before (and failed, rolled back or edited away since) waits for a newer
    /// one. A stack that is deploying, has a deployment queued or is being removed is left for
    /// the next pass. A stack that fails is logged and the others go on. Returns the applies.
    pub async fn auto_update(self: &Arc<Self>) -> Result<Vec<ApplyOutcome>> {
        let mut applied = Vec::new();
        for (stack, updates) in self.all_updates().await? {
            if self.is_occupied(&stack) {
                tracing::debug!(stack, "auto-update skipped: the stack is busy");
                continue;
            }
            match self.auto_update_stack(&stack, &updates).await {
                Ok(Some(outcome)) => applied.push(outcome),
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(stack, error = %err, "auto-update failed");
                }
            }
        }
        Ok(applied)
    }

    async fn auto_update_stack(
        self: &Arc<Self>,
        stack: &str,
        updates: &StackUpdates,
    ) -> Result<Option<ApplyOutcome>> {
        let revision = self.active_revision(stack).await?;
        let definition: Stack = revision.toml.parse()?;
        let policy = |service: &str| {
            service
                .parse::<Name>()
                .ok()
                .and_then(|name| definition.services.get(&name))
                .map_or(AutoUpdate::Off, |s| s.auto_update)
        };
        let tried = self.store.auto_update_attempts(stack).await?;
        let choices: Vec<UpdateChoice> = updates
            .offers
            .iter()
            .filter(|offer| {
                let strictest = offer
                    .services
                    .iter()
                    .map(|s| policy(s))
                    .min()
                    .unwrap_or(AutoUpdate::Off);
                strictest.allows(offer.kind)
            })
            .filter(|offer| {
                let target = Attempt {
                    tag: offer.to.clone(),
                    digest: offer.digest.clone(),
                };
                !offer.services.iter().any(|s| tried.get(s) == Some(&target))
            })
            .map(UpdateOffer::choice)
            .collect();
        if choices.is_empty() {
            return Ok(None);
        }
        let chosen = updates
            .chosen(&choices)
            .map_err(OrchestratorError::NoUpdate)?;
        let attempts = chosen
            .iter()
            .map(|(service, offer)| {
                let attempt = Attempt {
                    tag: offer.to.clone(),
                    digest: offer.digest.clone(),
                };
                ((*service).to_owned(), attempt)
            })
            .collect();
        // Recorded first: a target that fails in any way is not tried again.
        self.store
            .record_auto_update_attempts(stack, &attempts)
            .await?;
        tracing::info!(stack, updates = ?choices, "auto-updating");
        let outcome = self
            .update_as(
                stack,
                &choices,
                revision.revision,
                None,
                DeploymentSource::AutoUpdate,
            )
            .await?;
        Ok(Some(outcome))
    }

    /// What applying the updates `choices` select to `stack` would do (ADR-0061 §9).
    pub async fn update_preview(
        &self,
        stack: &str,
        choices: &[UpdateChoice],
    ) -> Result<UpdatePreview> {
        let (revision, file) = self.updated_file(stack, choices).await?;
        Ok(UpdatePreview {
            preview: self.preview(&file).await?,
            revision,
            file,
        })
    }

    /// Applies the updates `choices` select to `stack`'s revision `expected` as a new revision
    /// and redeploys what changes, like any apply (ADR-0061 §9, ADR-0049). A stack that moved
    /// on since `expected`, or an update no longer on offer, is refused.
    pub async fn update(
        self: &Arc<Self>,
        stack: &str,
        choices: &[UpdateChoice],
        expected: u32,
    ) -> Result<ApplyOutcome> {
        self.update_by(stack, choices, expected, None).await
    }

    async fn update_by(
        self: &Arc<Self>,
        stack: &str,
        choices: &[UpdateChoice],
        expected: u32,
        by: Option<&Operator>,
    ) -> Result<ApplyOutcome> {
        self.update_as(stack, choices, expected, by, DeploymentSource::Apply)
            .await
    }

    /// [`update_by`](Self::update_by), deployed as from `source`.
    async fn update_as(
        self: &Arc<Self>,
        stack: &str,
        choices: &[UpdateChoice],
        expected: u32,
        by: Option<&Operator>,
        source: DeploymentSource,
    ) -> Result<ApplyOutcome> {
        let changed = |active: u32| OrchestratorError::RevisionChanged {
            stack: stack.to_owned(),
            expected,
            active,
        };
        let (revision, toml) = self.updated_file(stack, choices).await?;
        if revision.revision != expected {
            return Err(changed(revision.revision));
        }
        // Resolving asks the registries: look again afterwards, as re-resolve does.
        let prepared = self.prepare(&toml).await?;
        let latest = self.active_revision(stack).await?;
        if latest.revision != expected {
            return Err(changed(latest.revision));
        }
        self.store_and_redeploy(&toml, prepared, by, source).await
    }

    /// "Re-resolve tags" (ADR-0025, ADR-0049): resolves the third-party tags of `stack`'s
    /// active revision again and, if any digest changed, applies the result as a new revision
    /// and redeploys what changes, like any apply. `expected` is the revision the admin
    /// reviewed; a stack that moved on since is refused. `None` when every digest is unchanged:
    /// no revision is created and nothing redeploys.
    #[tracing::instrument(skip(self))]
    pub async fn reresolve(
        self: &Arc<Self>,
        stack: &str,
        expected: u32,
    ) -> Result<Option<ApplyOutcome>> {
        self.reresolve_by(stack, expected, None).await
    }

    /// [`reresolve`](Self::reresolve), recorded in the event log as done by `by`.
    async fn reresolve_by(
        self: &Arc<Self>,
        stack: &str,
        expected: u32,
        by: Option<&Operator>,
    ) -> Result<Option<ApplyOutcome>> {
        let revision = self.active_revision(stack).await?;
        let changed = |active: u32| OrchestratorError::RevisionChanged {
            stack: stack.to_owned(),
            expected,
            active,
        };
        if revision.revision != expected {
            return Err(changed(revision.revision));
        }
        // Resolving asks the registries and can take a while: look again afterwards, so an
        // apply that landed meanwhile is not reverted by re-storing the older file.
        let prepared = self.prepare(&revision.toml).await?;
        let latest = self.active_revision(stack).await?;
        if latest.revision != expected {
            return Err(changed(latest.revision));
        }
        if prepared.images == self.store.revision_images(revision.id).await? {
            return Ok(None);
        }
        self.store_and_redeploy(&revision.toml, prepared, by, DeploymentSource::Apply)
            .await
            .map(Some)
    }

    /// The active revision of `stack`, which must not be removed.
    async fn active_revision(&self, stack: &str) -> Result<StackRevision> {
        let unknown = || OrchestratorError::UnknownStack(stack.to_owned());
        if self.store.stack(stack).await?.is_none() {
            return Err(unknown());
        }
        self.store.latest_revision(stack).await?.ok_or_else(unknown)
    }

    /// Stores a prepared stack file as the active revision and redeploys what changes. The
    /// revision's applied event (done `by`, ADR-0055) is stored with it.
    async fn store_and_redeploy(
        self: &Arc<Self>,
        toml: &str,
        prepared: Prepared,
        by: Option<&Operator>,
        source: DeploymentSource,
    ) -> Result<ApplyOutcome> {
        let Prepared {
            definition,
            images,
            warnings,
            changed,
            noop,
            ..
        } = prepared;
        let name = definition.name.to_string();
        let (revision, event) = self
            .store
            .add_pinned_revision_recorded(&name, toml, &images, |revision| {
                OperatorEvents::new(&name, by).applied(revision)
            })
            .await?;
        tracing::info!(stack = %name, revision = revision.revision, "applied stack revision");
        self.events.announce(event);
        // Certificates are requested now, before any image is deployed (ADR-0036).
        self.lock().certs.apply(&definition);
        let deployment = if noop && !self.is_busy(&name) {
            None
        } else {
            let target = Target::new(definition, revision.clone(), images, DigestSet::new());
            Some(self.submit(target, source, None).await?)
        };
        Ok(ApplyOutcome {
            revision,
            warnings,
            changed,
            deployment,
        })
    }

    /// The checks an apply runs before it stores anything, and the plan they lead to.
    async fn prepare(&self, toml: &str) -> Result<Prepared> {
        let parsed = Stack::parse(toml)?;
        let definition = Arc::new(parsed.stack);
        if self.is_removing(definition.name.as_ref()) {
            return Err(OrchestratorError::Removing(definition.name.to_string()));
        }
        self.check_routes(&definition).await?;
        self.check_host(&definition)?;
        // Before any tag is resolved: no running or new service may depend on a stopped one
        // (ADR-0077 §2).
        let stopped = self.marked(definition.name.as_ref()).await?;
        if let Some(edge) = StoppedDependency::find(&definition, &stopped)
            .into_iter()
            .next()
        {
            return Err(OrchestratorError::StoppedDependency(edge));
        }
        let mut warnings = parsed.warnings;
        warnings.extend(self.limit_warnings(&definition, toml));
        warnings.sort_by_key(|d| d.location);
        let images = self.resolve_images(&definition).await?;
        let running = self.store.services(definition.name.as_ref()).await?;
        let secrets = self.secret_versions(&definition).await?;
        let plan = Plan::new(&definition, &images, &DigestSet::new(), &running, &secrets)?
            .keeping_stopped(&definition, &stopped)?;
        let changed = plan
            .changes
            .iter()
            .map(|c| c.service.to_string())
            .chain(plan.removed.iter().map(|p| p.service.clone()))
            .collect();
        let noop = plan.is_noop();
        Ok(Prepared {
            definition,
            images,
            warnings,
            changed,
            plan,
            noop,
        })
    }

    /// Deploys `images` (service → digest, CI-built services only) to the stack's active
    /// revision. Services left out keep their digest. A target that already runs is a `Noop`.
    #[tracing::instrument(skip(self, images))]
    pub async fn deploy(
        self: &Arc<Self>,
        stack: &str,
        images: DigestSet,
        source: DeploymentSource,
    ) -> Result<DeployOutcome> {
        let revision = self
            .store
            .latest_revision(stack)
            .await?
            .ok_or_else(|| OrchestratorError::UnknownStack(stack.to_owned()))?;
        let definition: Arc<Stack> = Arc::new(revision.toml.parse()?);
        Self::deployable(&definition, &images)?;
        let pins = self.store.revision_images(revision.id).await?;
        self.submit(
            Target::new(definition, revision, pins, images),
            source,
            None,
        )
        .await
    }

    /// Every service whose active revision sets `track` (ADR-0043), with the tracked tag on its
    /// image and the digest it runs, `None` when it has never run. Only CI-built images are
    /// tracked; the stack validation already refuses `track` on anything else.
    pub async fn tracked(&self) -> Result<Vec<TrackedService>> {
        let mut tracked = Vec::new();
        for stack in self.store.stacks().await? {
            let Some(revision) = self.store.latest_revision(&stack.name).await? else {
                continue;
            };
            let definition: Stack = revision.toml.parse()?;
            let running: BTreeMap<String, String> = self
                .store
                .services(&stack.name)
                .await?
                .into_iter()
                .map(|pointer| (pointer.service, pointer.digest))
                .collect();
            for (name, service) in &definition.services {
                let Some(tag) = &service.track else { continue };
                if !service.image.is_ci_built() {
                    continue;
                }
                let image = service.image.clone().with_tag(tag).map_err(|message| {
                    OrchestratorError::Resolve {
                        service: name.to_string(),
                        message,
                    }
                })?;
                let running = running
                    .get(name.as_ref())
                    .map(|digest| digest.parse::<Digest>())
                    .transpose()
                    .map_err(|message| OrchestratorError::Digest {
                        service: name.to_string(),
                        message,
                    })?;
                tracked.push(TrackedService {
                    stack: stack.name.clone(),
                    service: name.to_string(),
                    image,
                    running,
                });
            }
        }
        Ok(tracked)
    }

    /// Every service whose active revision names a third-party image with a tag (ADR-0061
    /// §1), with the digest the revision pins for it: what the update checker checks. CI-built
    /// and digest-only images are left out, and so is a service the revision pins no digest
    /// for.
    pub async fn checkable(&self) -> Result<Vec<ImageCheck>> {
        let mut checkable = Vec::new();
        for stack in self.store.stacks().await? {
            let Some(revision) = self.store.latest_revision(&stack.name).await? else {
                continue;
            };
            let definition: Stack = revision.toml.parse()?;
            let pins = self.store.revision_images(revision.id).await?;
            for (name, service) in &definition.services {
                if service.image.is_ci_built() || service.image.tag().is_none() {
                    continue;
                }
                let Some(digest) = pins.get(name.as_ref()) else {
                    continue;
                };
                let digest =
                    digest
                        .parse::<Digest>()
                        .map_err(|message| OrchestratorError::Digest {
                            service: name.to_string(),
                            message,
                        })?;
                checkable.push(ImageCheck {
                    stack: stack.name.clone(),
                    service: name.to_string(),
                    image: service.image.clone(),
                    digest,
                });
            }
        }
        Ok(checkable)
    }

    /// A deploy from the webhook (ADR-0042, ADR-0047): the caller must match the stack's
    /// `[deploy]` rule, and every digest must be in its service's repository. Otherwise like
    /// [`deploy`](Self::deploy), with the provenance recorded on the deployment.
    ///
    /// An unknown stack is [`Forbidden`](OrchestratorError::Forbidden) too, so the answer does
    /// not tell anyone with a GitHub token which stacks exist.
    #[tracing::instrument(skip_all, fields(stack = %request.stack))]
    pub async fn deploy_webhook(self: &Arc<Self>, request: WebhookDeploy) -> Result<DeployOutcome> {
        let (revision, definition) = self.webhook_rule(&request.stack, &request.caller).await?;
        Self::deployable(&definition, &request.images)?;
        for (service, digest) in &request.images {
            let image = &definition
                .services
                .iter()
                .find(|(name, _)| name.as_ref() == service)
                .ok_or_else(|| OrchestratorError::UnknownService(service.clone()))?
                .1
                .image;
            let digest: Digest = digest
                .parse()
                .map_err(|message| OrchestratorError::Digest {
                    service: service.clone(),
                    message,
                })?;
            match self.resolver.contains(image, &digest).await {
                Ok(()) => {}
                Err(RegistryError::NotFound { .. }) => {
                    return Err(OrchestratorError::ForeignDigest {
                        service: service.clone(),
                        repository: format!("{}/{}", image.registry(), image.repository()),
                    });
                }
                Err(err) => {
                    return Err(OrchestratorError::Resolve {
                        service: service.clone(),
                        message: err.to_string(),
                    });
                }
            }
        }
        let pins = self.store.revision_images(revision.id).await?;
        let target = Target::new(definition, revision, pins, request.images);
        self.submit(target, DeploymentSource::Webhook, Some(request.provenance))
            .await
    }

    /// A deployment as CI may read it (ADR-0070): the caller must match the stack's `[deploy]`
    /// rule as for a deploy, and the deployment must be one the caller's workflow run started.
    /// Any other id, the stack's or not, is an [`UnknownDeployment`](OrchestratorError::UnknownDeployment).
    pub async fn webhook_deployment(&self, read: &WebhookRead) -> Result<Deployment> {
        self.webhook_rule(&read.stack, &read.caller).await?;
        self.store
            .deployment(read.deployment)
            .await?
            .filter(|deployment| read.may_see(deployment))
            .ok_or(OrchestratorError::UnknownDeployment(read.deployment))
    }

    /// The current revision of `stack` and its definition, if `caller` passes its `[deploy]`
    /// rule. An unknown stack and one without a rule are [`Forbidden`](OrchestratorError::Forbidden)
    /// like a failed rule, so no answer tells a caller which stacks exist.
    async fn webhook_rule(
        &self,
        stack: &str,
        caller: &DeployCaller,
    ) -> Result<(StackRevision, Arc<Stack>)> {
        let forbidden = |reason: String| OrchestratorError::Forbidden {
            stack: stack.to_owned(),
            reason,
        };
        let revision = match self.store.stack(stack).await? {
            Some(_) => self.store.latest_revision(stack).await?,
            None => None,
        }
        .ok_or_else(|| forbidden("the stack does not exist".into()))?;
        let definition: Arc<Stack> = Arc::new(revision.toml.parse()?);
        definition
            .deploy
            .as_ref()
            .ok_or_else(|| forbidden("the stack file has no [deploy] section".into()))?
            .check(caller)
            .map_err(|denied| forbidden(denied.to_string()))?;
        Ok((revision, definition))
    }

    /// Records a refused webhook attempt for the stack page (ADR-0047). Attempts on stacks
    /// hoster does not know are dropped.
    pub async fn record_rejection(&self, rejection: &WebhookRejection) -> Result<()> {
        self.store.record_rejection(rejection).await?;
        Ok(())
    }

    /// Checks that every service of `images` exists, is CI-built and gets a valid digest.
    fn deployable(definition: &Stack, images: &DigestSet) -> Result<()> {
        for (service, digest) in images {
            let image = definition
                .services
                .iter()
                .find(|(n, _)| n.as_ref() == service)
                .map(|(_, s)| &s.image)
                .ok_or_else(|| OrchestratorError::UnknownService(service.clone()))?;
            if !image.is_ci_built() {
                return Err(OrchestratorError::NotCiBuilt(service.clone()));
            }
            digest
                .parse::<Digest>()
                .map_err(|message| OrchestratorError::Digest {
                    service: service.clone(),
                    message,
                })?;
        }
        Ok(())
    }

    /// Redeploys an earlier successful deployment: its digest set and its stack revision
    /// (ADR-0041). An older revision becomes the active one again as a new revision.
    #[tracing::instrument(skip(self))]
    pub async fn rollback(
        self: &Arc<Self>,
        stack: &str,
        deployment: DeploymentId,
    ) -> Result<DeployOutcome> {
        // A removed stack keeps its history, but rolling back must not revive it.
        if self.store.stack(stack).await?.is_none() {
            return Err(OrchestratorError::UnknownStack(stack.to_owned()));
        }
        let earlier = self
            .store
            .deployment(deployment)
            .await?
            .filter(|d| d.stack == stack)
            .ok_or(OrchestratorError::UnknownDeployment(deployment))?;
        let refuse = |reason: &str| OrchestratorError::NotRedeployable {
            id: deployment,
            reason: reason.to_owned(),
        };
        if !earlier.state.is_redeployable() {
            return Err(refuse("it never went live"));
        }
        let old = match earlier.revision {
            Some(id) => self.store.revision(id).await?,
            None => None,
        }
        .ok_or_else(|| refuse("its stack revision is gone"))?;
        let pins = self.store.revision_images(old.id).await?;
        // No running or new service may depend on a stopped one (ADR-0077 §2): refused before
        // anything is stored; `Validating` checks again.
        let old_definition: Stack = old.toml.parse()?;
        let stopped = self.marked(stack).await?;
        if let Some(edge) = StoppedDependency::find(&old_definition, &stopped)
            .into_iter()
            .next()
        {
            return Err(OrchestratorError::StoppedDependency(edge));
        }
        let latest = self.store.latest_revision(stack).await?;
        let revision = match latest {
            Some(latest) if latest.id == old.id => latest,
            _ => {
                // The old revision becomes the active one again, so it must pass the same
                // checks as an apply: another stack may have claimed its routes since.
                self.check_routes(&old_definition).await?;
                self.store
                    .add_pinned_revision(stack, &old.toml, &pins)
                    .await?
            }
        };
        let definition: Arc<Stack> = Arc::new(revision.toml.parse()?);
        // The old revision is the active one again, so its hosts are ensured and the ones only
        // the newer revision routed are forgotten, exactly as at apply (ADR-0036).
        self.lock().certs.apply(&definition);
        let target =
            Target::new(definition, revision, pins, earlier.target).rolling_back(earlier.id);
        self.submit(target, DeploymentSource::Rollback, None).await
    }

    /// Removes a stack (ADR-0030): aborts its active deployment and drops its queued one, then
    /// removes its containers, its network, its service pointers and port reservations. The
    /// revisions and deployment history are kept. Named volumes are kept too, unless the
    /// request asks to delete them and carries the stack's name as confirmation.
    ///
    /// Deleting the volumes is also the separate action ADR-0030 describes: asked for a stack
    /// that was removed earlier with its volumes kept, it deletes just those volumes.
    #[tracing::instrument(skip(self), fields(stack = %request.stack))]
    pub async fn remove(self: &Arc<Self>, request: RemoveStack) -> Result<RemoveOutcome> {
        self.remove_by(request, None).await
    }

    /// [`remove`](Self::remove), recorded in the event log as done by `by`. The removal event
    /// is stored with the removal itself; the stack has no foreign key in the event log, so its
    /// events outlive it (ADR-0055).
    async fn remove_by(
        self: &Arc<Self>,
        request: RemoveStack,
        by: Option<&Operator>,
    ) -> Result<RemoveOutcome> {
        request.check()?;
        let stack = request.stack.as_str();
        let unknown = || OrchestratorError::UnknownStack(stack.to_owned());
        let name: Name = stack.parse().map_err(|_| unknown())?;
        if self.store.stack(stack).await?.is_none() {
            if request.delete_volumes && !self.store.revisions(stack).await?.is_empty() {
                return self.remove_leftover_volumes(&name, by).await;
            }
            return Err(unknown());
        }
        let (active, pending) = {
            let mut state = self.lock();
            let slot = state.slots.entry(stack.to_owned()).or_default();
            if slot.removing {
                return Err(OrchestratorError::Removing(stack.to_owned()));
            }
            slot.removing = true;
            (slot.active.map(|(id, _)| id), slot.pending.take())
        };
        let _removing = Removal {
            orchestrator: self,
            stack,
        };
        // Wake a service action probing in the stack's slot, so it lets go of it now.
        self.interrupt.notify_waiters();
        self.reconciled(stack).await;
        // Wake a deploy task waiting in a health check or a pull, so it aborts now.
        self.interrupt.notify_waiters();
        if let Some(pending) = pending {
            self.persist(
                stack,
                pending.id(),
                DeploymentState::Superseded,
                Some(STACK_REMOVED),
                None,
            )
            .await?;
            self.finished.notify_waiters();
        }
        if let Some(active) = active {
            tracing::info!(stack, deployment = %active, "aborting the active deployment");
            let ended = self.wait(active).await?;
            tracing::info!(stack, deployment = %active, state = %ended.state, "deployment ended");
        }
        // Every container labelled with the stack, including leftovers of interrupted deploys.
        let containers: Vec<_> = self
            .runtime
            .list_managed()
            .await?
            .into_iter()
            .filter(|c| c.labels.get(label::STACK).is_some_and(|s| s == stack))
            .collect();
        for container in &containers {
            self.runtime.remove(&container.id).await?;
            self.container_removed(&container.id);
        }
        match self
            .runtime
            .remove_network(&NetworkSpec::for_stack(&name).name)
            .await
        {
            Err(RuntimeError::NotFound {
                kind: ObjectKind::Network,
                ..
            })
            | Ok(()) => {}
            Err(err) => return Err(err.into()),
        }
        let volumes = if request.delete_volumes {
            self.remove_volumes(&name).await?
        } else {
            Vec::new()
        };
        let event = OperatorEvents::new(stack, by).removed(request.delete_volumes, &volumes);
        if let Some(event) = self.store.remove_stack_recorded(stack, &event).await? {
            self.events.announce(event);
        }
        {
            // The routes go with the slot, in one critical section.
            let mut state = self.lock();
            state.slots.remove(stack);
            state.routes.remove(&name);
            state.certs.remove(stack);
        }
        tracing::info!(
            stack,
            containers = containers.len(),
            volumes = volumes.len(),
            "removed stack"
        );
        Ok(RemoveOutcome {
            containers: containers.len(),
            volumes,
        })
    }

    /// Deletes the kept volumes of a stack that is removed already. The stack's slot is marked
    /// as being removed meanwhile, so an apply cannot start a deployment that mounts them.
    async fn remove_leftover_volumes(
        &self,
        stack: &Name,
        by: Option<&Operator>,
    ) -> Result<RemoveOutcome> {
        {
            let mut state = self.lock();
            let slot = state.slots.entry(stack.to_string()).or_default();
            if slot.removing {
                return Err(OrchestratorError::Removing(stack.to_string()));
            }
            if slot.active.is_some() {
                // Applied again since the check: the stack is live, its volumes are in use.
                return Err(OrchestratorError::StackBusy(stack.to_string()));
            }
            slot.removing = true;
        }
        let _removing = Removal {
            orchestrator: self,
            stack: stack.as_ref(),
        };
        self.reconciled(stack.as_ref()).await;
        let volumes = self.remove_volumes(stack).await?;
        tracing::info!(%stack, volumes = volumes.len(), "deleted the volumes of a removed stack");
        if let Some(event) = OperatorEvents::new(stack.as_ref(), by).volumes_deleted(&volumes) {
            self.events.record(event).await;
        }
        Ok(RemoveOutcome {
            containers: 0,
            volumes,
        })
    }

    /// The podman names of every named volume any revision of `stack` declared
    /// (`hoster-<stack>-<volume>`, ADR-0030): the volumes removing it with `delete_volumes`
    /// deletes. A stored revision that no longer parses is skipped with a warning.
    pub async fn volumes(&self, stack: &str) -> Result<BTreeSet<String>> {
        let mut names = BTreeSet::new();
        for revision in self.store.revisions(stack).await? {
            let definition = match revision.toml.parse::<Stack>() {
                Ok(definition) => definition,
                Err(err) => {
                    tracing::warn!(%stack, revision = revision.revision, %err, "stored revision no longer parses; its volumes are not known");
                    continue;
                }
            };
            names.extend(VolumeMount::of(&definition).map(|(_, mount)| mount.volume().to_owned()));
        }
        Ok(names)
    }

    /// Deletes every named volume any revision of the stack declared ([`Self::volumes`]). A
    /// volume that was never created is skipped. Returns the deleted names.
    async fn remove_volumes(&self, stack: &Name) -> Result<Vec<String>> {
        let names = self.volumes(stack.as_ref()).await?;
        let mut removed = Vec::new();
        for volume in names {
            match self.runtime.remove_volume(&volume).await {
                Ok(()) => {
                    tracing::info!(%stack, volume, "deleted volume");
                    self.forget_image_inventory();
                    removed.push(volume);
                }
                Err(RuntimeError::NotFound {
                    kind: ObjectKind::Volume,
                    ..
                }) => {}
                Err(err) => return Err(err.into()),
            }
        }
        Ok(removed)
    }

    /// Cancels `stack`'s active deployment `id` (ADR-0040). Allowed before `Switching` only:
    /// the deployment stops at its next step, or wakes from the pull or health check it waits
    /// in, and goes through `Aborting`, which puts the stack back as it was, to `Failed`. Use
    /// [`wait`](Self::wait) to follow it to its end. A queued deployment, or one that reached
    /// `Switching` or ended, cannot be cancelled.
    #[tracing::instrument(skip(self))]
    pub async fn cancel(&self, stack: &str, id: DeploymentId) -> Result<()> {
        let deployment = self
            .store
            .deployment(id)
            .await?
            .filter(|d| d.stack == stack)
            .ok_or(OrchestratorError::UnknownDeployment(id))?;
        {
            let mut state = self.lock();
            let slot = state.slots.get_mut(stack);
            if slot.as_ref().is_some_and(|s| s.removing) {
                return Err(OrchestratorError::Removing(stack.to_owned()));
            }
            // The slot's state is the live one; the record may lag behind it by a step.
            let refuse = |state| OrchestratorError::NotCancellable { id, state };
            match slot {
                Some(slot) => match slot.active {
                    Some((active, state)) if active == id => {
                        if !state.is_cancellable() {
                            return Err(refuse(state));
                        }
                        slot.cancelled = Some(id);
                    }
                    _ => return Err(refuse(deployment.state)),
                },
                None => return Err(refuse(deployment.state)),
            }
        }
        tracing::info!(stack, deployment = %id, "cancelling the deployment");
        self.interrupt.notify_waiters();
        Ok(())
    }

    /// How many stacks there are: one query, for the navigation's count.
    pub async fn stack_count(&self) -> Result<usize> {
        Ok(self.store.stacks().await?.len())
    }

    /// Every stack with its active revision, services and deployments.
    pub async fn status(&self) -> Result<Vec<StackStatus>> {
        let mut out = Vec::new();
        for stack in self.store.stacks().await? {
            let Some(revision) = self.store.latest_revision(&stack.name).await? else {
                continue;
            };
            let pointers = self.store.services(&stack.name).await?;
            let marks = self.store.stopped_services(&stack.name).await?;
            let pins = self.store.revision_images(revision.id).await?;
            let services = match revision.toml.parse::<Stack>() {
                Ok(definition) => definition
                    .services
                    .iter()
                    .map(|(name, service)| {
                        let pointer = pointers.iter().find(|p| p.service == name.as_ref());
                        let restarts = pointer
                            .map(|p| self.restart_stats(&stack.name, &p.service, p.generation))
                            .unwrap_or_default();
                        let health = pointer
                            .map(|p| self.health_stats(&stack.name, &p.service, p.generation))
                            .unwrap_or_default();
                        let waiting_for = pointer
                            .map(|p| self.waiting_for(&stack.name, &p.service, p.generation))
                            .unwrap_or_default();
                        let mark = marks.iter().find(|m| m.service == name.as_ref());
                        let state = match (pointer, mark) {
                            (Some(p), Some(mark)) => ServiceState::Stopped {
                                generation: p.generation,
                                digest: p.digest.clone(),
                                since: mark.stopped_at,
                                by: mark.stopped_by.clone(),
                            },
                            (Some(p), None) => ServiceState::Running {
                                generation: p.generation,
                                digest: p.digest.clone(),
                            },
                            (None, _)
                                if service.image.is_ci_built()
                                    && !pins.contains_key(name.as_ref()) =>
                            {
                                ServiceState::AwaitingFirstDigest
                            }
                            (None, _) => ServiceState::NotDeployed,
                        };
                        ServiceStatus {
                            name: name.to_string(),
                            image: service.image.to_string(),
                            ci_built: service.image.is_ci_built(),
                            state,
                            restarts,
                            health,
                            waiting_for,
                        }
                    })
                    .collect(),
                Err(_) => Vec::new(),
            };
            let stopped = services
                .iter()
                .filter(|s| matches!(s.state, ServiceState::Stopped { .. }))
                .count();
            let last = self.store.deployments(&stack.name, 1).await?.pop();
            let flag = last
                .as_ref()
                .filter(|d| {
                    matches!(d.state, DeploymentState::Failed | DeploymentState::Rejected)
                        && d.revision == Some(revision.id)
                })
                .map(|d| {
                    format!(
                        "revision {}: deploy failed: {}",
                        revision.revision,
                        d.error.as_deref().unwrap_or("unknown error")
                    )
                });
            let (active, queued) = {
                let state = self.lock();
                let slot = state.slots.get(&stack.name);
                (
                    slot.and_then(|s| s.active),
                    slot.and_then(|s| s.pending.as_ref().map(Run::id)),
                )
            };
            let rejections = self
                .store
                .rejections(&stack.name, Self::SHOWN_REJECTIONS)
                .await?;
            let committed = self
                .committed_revision(&stack.name)
                .await?
                .filter(|committed| committed.id != revision.id);
            out.push(StackStatus {
                rejections,
                name: stack.name,
                committed,
                revision,
                services,
                active,
                queued,
                last,
                flag,
                stopped,
            });
        }
        Ok(out)
    }

    /// The newest `limit` deployments of `stack`, newest first: its deployment history.
    pub async fn history(&self, stack: &str, limit: u32) -> Result<Vec<Deployment>> {
        if self.store.stack(stack).await?.is_none() {
            return Err(OrchestratorError::UnknownStack(stack.to_owned()));
        }
        Ok(self.store.deployments(stack, limit).await?)
    }

    /// One page of a stack's deploy log: its deployment events over a time range, across its
    /// deployments (the stack logs tab's `deploy` source).
    pub async fn deployment_log(&self, query: &DeploymentLogQuery) -> Result<DeploymentLogPage> {
        Ok(self.store.deployment_log(query).await?)
    }

    /// The newest deployment of `stack` that went live, the one redeploying its last good
    /// state rolls back to (ADR-0041); `None` when none ever did.
    pub async fn latest_live(&self, stack: &str) -> Result<Option<Deployment>> {
        if self.store.stack(stack).await?.is_none() {
            return Err(OrchestratorError::UnknownStack(stack.to_owned()));
        }
        Ok(self.store.latest_live_deployment(stack).await?)
    }

    /// Deployment `id` of `stack`, with its state transitions in order.
    pub async fn deployment(
        &self,
        stack: &str,
        id: DeploymentId,
    ) -> Result<(Deployment, Vec<DeploymentEvent>)> {
        let deployment = self
            .store
            .deployment(id)
            .await?
            .filter(|d| d.stack == stack)
            .ok_or(OrchestratorError::UnknownDeployment(id))?;
        let events = self.store.events(id).await?;
        Ok((deployment, events))
    }

    /// Waits until `id` is over (a terminal state, or halted) and returns it.
    pub async fn wait(&self, id: DeploymentId) -> Result<Deployment> {
        loop {
            let mut notified = pin!(self.finished.notified());
            notified.as_mut().enable();
            let deployment = self
                .store
                .deployment(id)
                .await?
                .ok_or(OrchestratorError::UnknownDeployment(id))?;
            if deployment.state.is_terminal() {
                return Ok(deployment);
            }
            if !self.holds(&deployment.stack, id) {
                // It may have ended and let go of its slot since the record was read, which
                // would make this copy a state it has already left. The slot is let go after
                // the last state is stored, so a second read is what it ended as.
                return self
                    .store
                    .deployment(id)
                    .await?
                    .ok_or(OrchestratorError::UnknownDeployment(id));
            }
            notified.await;
        }
    }

    // -----------------------------------------------------------------------------------------
    // Deploy slots
    // -----------------------------------------------------------------------------------------

    fn lock(&self) -> MutexGuard<'_, State> {
        // The state is plain data, changed only in short non-awaiting sections; a panic cannot
        // leave it half-updated.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn reconciler(&self) -> MutexGuard<'_, Reconciler> {
        // Restart histories are plain data; a panic cannot leave them half-updated.
        self.reconciler
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn watchlist(&self) -> MutexGuard<'_, monitor::Watchlist> {
        // Liveness records are plain data; a panic cannot leave them half-updated.
        self.watchlist
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `stack` has a deployment running or queued, or is being removed.
    fn is_occupied(&self, stack: &str) -> bool {
        self.lock()
            .slots
            .get(stack)
            .is_some_and(|s| s.active.is_some() || s.pending.is_some() || s.removing)
    }

    fn is_busy(&self, stack: &str) -> bool {
        self.lock()
            .slots
            .get(stack)
            .is_some_and(|s| s.active.is_some())
    }

    /// Takes `stack`'s slot for a reconcile pass, unless a deployment or a removal holds it.
    pub(super) fn reconcile_claim<'a>(
        self: &'a Arc<Self>,
        stack: &str,
    ) -> Option<ReconcileClaim<'a, R>> {
        let mut state = self.lock();
        let slot = state.slots.entry(stack.to_owned()).or_default();
        if slot.active.is_some() || slot.removing || slot.reconciling {
            return None;
        }
        slot.reconciling = true;
        Some(ReconcileClaim {
            orchestrator: self,
            stack: stack.to_owned(),
        })
    }

    /// Whether an operator's Restart of `key`'s service is under way (ADR-0077 §4).
    fn is_restarting(&self, key: &ServiceGeneration) -> bool {
        self.lock()
            .slots
            .get(key.stack.as_ref())
            .is_some_and(|s| s.restarting.as_ref() == Some(&key.service))
    }

    /// Takes `stack`'s slot for an operator's service action (Stop, Start, Restart, ADR-0077 §5), as a
    /// reconcile pass does: refused with [`OrchestratorError::StackBusy`] while a deployment of
    /// the stack is active or queued, and with [`OrchestratorError::Removing`] while it is
    /// being removed. Waits while a reconcile pass or another service action holds it. A
    /// deployment submitted while the claim is held waits as the pending one and runs when it
    /// is dropped.
    pub(super) async fn action_claim<'a>(
        self: &'a Arc<Self>,
        stack: &str,
    ) -> Result<ReconcileClaim<'a, R>> {
        loop {
            let mut notified = pin!(self.finished.notified());
            notified.as_mut().enable();
            {
                let mut state = self.lock();
                let slot = state.slots.entry(stack.to_owned()).or_default();
                if slot.removing {
                    return Err(OrchestratorError::Removing(stack.to_owned()));
                }
                if slot.active.is_some() || slot.pending.is_some() {
                    return Err(OrchestratorError::StackBusy(stack.to_owned()));
                }
                if !slot.reconciling {
                    slot.reconciling = true;
                    return Ok(ReconcileClaim {
                        orchestrator: self,
                        stack: stack.to_owned(),
                    });
                }
            }
            notified.await;
        }
    }

    /// Waits until no reconcile pass holds `stack`. Called once the stack is marked as being
    /// removed, so no new pass can take it.
    async fn reconciled(&self, stack: &str) {
        loop {
            let mut notified = pin!(self.finished.notified());
            notified.as_mut().enable();
            if !self.lock().slots.get(stack).is_some_and(|s| s.reconciling) {
                return;
            }
            notified.await;
        }
    }

    /// Whether the stack's removal has started.
    fn is_removing(&self, stack: &str) -> bool {
        self.lock().slots.get(stack).is_some_and(|s| s.removing)
    }

    /// Whether deployment `id` of `stack` must stop before its commit point, and why.
    fn interruption(&self, stack: &str, id: DeploymentId) -> Option<Interruption> {
        self.lock().slots.get(stack)?.interruption(id)
    }

    /// Whether `id` is the active or pending deployment of `stack`.
    fn holds(&self, stack: &str, id: DeploymentId) -> bool {
        self.lock().slots.get(stack).is_some_and(|s| {
            s.active.is_some_and(|(a, _)| a == id)
                || s.pending.as_ref().is_some_and(|p| p.id() == id)
        })
    }

    /// Takes the stack's slot for `id` if it is free.
    fn claim(&self, stack: &str, id: DeploymentId, state: DeploymentState) -> Claim {
        let mut guard = self.lock();
        let slot = guard.slots.entry(stack.to_owned()).or_default();
        if slot.removing {
            Claim::Removing
        } else if slot.active.is_some() || slot.reconciling {
            Claim::Busy
        } else {
            slot.active = Some((id, state));
            Claim::Free
        }
    }

    /// Under one lock: takes the stack's slot for `run` if it is free by now, or makes `run` the
    /// pending deployment. Both must happen in the same critical section, or the active
    /// deployment could end between the check and the insert and leave `run` pending forever
    /// behind nothing.
    fn enqueue(&self, stack: &str, run: Run) -> Enqueued {
        let mut state = self.lock();
        let slot = state.slots.entry(stack.to_owned()).or_default();
        if slot.removing {
            Enqueued::Removing(run)
        } else if slot.active.is_none() && !slot.reconciling {
            slot.active = Some((run.id(), run.state()));
            Enqueued::Active(run)
        } else {
            Enqueued::Pending(slot.pending.replace(run))
        }
    }

    /// Records a new deployment, then runs its idempotency check right away if the stack is
    /// free, or queues it behind the active one (ADR-0040).
    async fn submit(
        self: &Arc<Self>,
        target: Target,
        source: DeploymentSource,
        provenance: Option<Provenance>,
    ) -> Result<DeployOutcome> {
        let stack = target.stack().to_string();
        if self.is_removing(&stack) {
            return Err(OrchestratorError::Removing(stack));
        }
        let running = self.store.services(&stack).await?;
        let secrets = self.secret_versions(target.definition()).await?;
        let digests = target.plan(&running, &secrets)?.target();
        let record = self
            .store
            .create_deployment(&NewDeployment {
                stack: stack.clone(),
                revision: Some(target.revision_id()),
                source,
                target: digests,
                provenance,
            })
            .await?;
        let id = record.id;
        let mut run = Run::new(target, record);
        let first = match self.claim(&stack, id, DeploymentState::Received) {
            Claim::Free => self.check_running(&mut run).await,
            Claim::Removing => {
                // The removal started after the check above.
                // Never accepted, so not a deploy event: it never started.
                self.persist(
                    &stack,
                    id,
                    DeploymentState::Rejected,
                    Some(STACK_REMOVED),
                    None,
                )
                .await?;
                return Err(OrchestratorError::Removing(stack));
            }
            Claim::Busy => {
                // Persist `Queued` before the run can be dequeued, then look again: the active
                // deployment may have ended meanwhile.
                self.step(&mut run, Event::Busy).await;
                match self.enqueue(&stack, run) {
                    Enqueued::Active(active) => {
                        run = active;
                        Event::Dequeued
                    }
                    Enqueued::Removing(_) => {
                        self.persist(
                            &stack,
                            id,
                            DeploymentState::Superseded,
                            Some(STACK_REMOVED),
                            None,
                        )
                        .await?;
                        self.finished.notify_waiters();
                        return Err(OrchestratorError::Removing(stack));
                    }
                    Enqueued::Pending(superseded) => {
                        if let Some(mut old) = superseded {
                            self.step(&mut old, Event::Superseded).await;
                            self.finished.notify_waiters();
                        }
                        return Ok(DeployOutcome {
                            deployment: id,
                            state: DeploymentState::Queued,
                        });
                    }
                }
            }
        };
        if first == Event::Unchanged {
            // Finish inline so the caller gets the `Noop` answer.
            let this = Arc::clone(self);
            this.drive(run, first).await;
            return Ok(DeployOutcome {
                deployment: id,
                state: DeploymentState::Noop,
            });
        }
        let state = run.state();
        tokio::spawn(Arc::clone(self).drive(run, first));
        Ok(DeployOutcome {
            deployment: id,
            state,
        })
    }

    /// Frees the stack's slot after `id` and starts the pending deployment, if any.
    fn release(self: &Arc<Self>, stack: &str, id: DeploymentId) {
        let next = {
            let mut state = self.lock();
            if let Ok(name) = stack.parse::<Name>() {
                // A deployment ends with no gap open; one left by a failed run closes here.
                state.routes.close_gaps(&name);
            }
            let slot = state.slots.entry(stack.to_owned()).or_default();
            if slot.active.is_some_and(|(a, _)| a == id) {
                slot.active = None;
                slot.cancelled = None;
                let next = slot.pending.take();
                if let Some(next) = &next {
                    slot.active = Some((next.id(), DeploymentState::Queued));
                }
                next
            } else {
                None
            }
        };
        self.finished.notify_waiters();
        if let Some(next) = next {
            tokio::spawn(Arc::clone(self).drive(next, Event::Dequeued));
        }
    }

    // -----------------------------------------------------------------------------------------
    // Apply helpers
    // -----------------------------------------------------------------------------------------

    /// Checks `candidate`'s routes against every other stack's active revision (ADR-0012).
    async fn check_routes(&self, candidate: &Stack) -> Result<()> {
        let others = self.other_stacks(&candidate.name).await?;
        RouteClaims::check(candidate, &others, &self.settings.reserved)?;
        Ok(())
    }

    /// The definitions of every stack except `name` whose routes are claimed: each one's active
    /// revision, and the definition its routes are served from now, if that is an older one
    /// (a route stays owned until the deployment that drops it commits).
    async fn other_stacks(&self, name: &Name) -> Result<Vec<Stack>> {
        let mut others = Vec::new();
        for stack in self.store.stacks().await? {
            if stack.name == name.as_ref() {
                continue;
            }
            if let Some(revision) = self.store.latest_revision(&stack.name).await? {
                match revision.toml.parse::<Stack>() {
                    Ok(other) => others.push(other),
                    Err(err) => {
                        tracing::warn!(stack = %stack.name, %err, "stored revision no longer parses")
                    }
                }
            }
        }
        let state = self.lock();
        let served = state
            .routes
            .definitions()
            .filter(|served| served.name != *name && !others.contains(served))
            .cloned()
            .collect::<Vec<_>>();
        others.extend(served);
        Ok(others)
    }

    /// Whether this host's podman can run `stack`: config files need podman 5.4 (ADR-0057 §9).
    /// Checked at apply and again in `Validating`, since podman can change under a stored
    fn check_host(&self, definition: &Stack) -> Result<()> {
        self.check_engine(definition)
            .map_err(OrchestratorError::Unsupported)?;
        self.settings.machine.check_limits(definition)?;
        Ok(())
    }

    /// revision. A stack without `files` runs on any podman hoster connects to.
    fn check_engine(&self, stack: &Stack) -> std::result::Result<(), String> {
        if stack.services.values().all(|s| s.files.is_empty()) {
            return Ok(());
        }
        PodmanVersion::CONFIG_FILES.require(&self.runtime.version(), "config files (`files`)")
    }

    /// The limits of `stack` larger than this host (ADR-0059 §5), as warnings at their keys in
    /// `toml`.
    fn limit_warnings(&self, stack: &Stack, toml: &str) -> Vec<Diagnostic> {
        let services = FieldPath::default().key("services");
        self.settings
            .machine
            .limit_warnings(stack)
            .into_iter()
            .map(|warning| {
                let path = services
                    .key(warning.service.as_ref())
                    .key("limits")
                    .key(warning.limit.as_ref());
                Diagnostic {
                    location: path.locate(toml),
                    path,
                    message: warning.message,
                }
            })
            .collect()
    }

    /// The current versions of every secret `stack` references; unset ones are left out.
    async fn secret_versions(&self, stack: &Stack) -> Result<SecretVersions> {
        let mut versions = SecretVersions::new();
        let references = stack.services.values().flat_map(Service::secret_refs);
        for name in references.map(|reference| reference.secret) {
            if versions.contains_key(name) {
                continue;
            }
            if let Some(version) = self.secrets.version(name).await? {
                versions.insert(name.to_owned(), version);
            }
        }
        Ok(versions)
    }

    /// Pins every third-party image: a digest in the file is kept, a tag is resolved
    /// (ADR-0025). CI-built images get their digest from the deploy.
    async fn resolve_images(&self, stack: &Stack) -> Result<DigestSet> {
        let mut pins = DigestSet::new();
        for (name, service) in &stack.services {
            if service.image.is_ci_built() {
                continue;
            }
            let digest = match service.image.digest() {
                Some(digest) => digest.clone(),
                None => self
                    .resolver
                    .resolve(&service.image)
                    .await
                    .map_err(|err| OrchestratorError::Resolve {
                        service: name.to_string(),
                        message: err.to_string(),
                    })?
                    .digest()
                    .clone(),
            };
            pins.insert(name.to_string(), digest.to_string());
        }
        Ok(pins)
    }
}

#[cfg(test)]
mod controls_tests;
#[cfg(test)]
mod deploy_events_tests;
#[cfg(test)]
mod gc_tests;
#[cfg(test)]
mod images_tests;
#[cfg(test)]
mod inventory_tests;
#[cfg(test)]
mod monitor_tests;
#[cfg(test)]
mod operator_events_tests;
#[cfg(test)]
mod poller_tests;
#[cfg(test)]
mod queue_tests;
#[cfg(test)]
mod reconcile_tests;
#[cfg(test)]
mod routes_tests;
#[cfg(test)]
mod stack_secrets_tests;
#[cfg(test)]
mod stopped_deploy_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod updates_tests;
#[cfg(test)]
mod volumes_tests;
#[cfg(test)]
mod zero_downtime_tests;
