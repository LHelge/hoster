//! The [`EventLog`] handle (ADR-0055): producers record an event through it, and it tells the
//! open UI pages once the event is stored. The log never depends on a page keeping up.

use std::fmt;
use std::net::IpAddr;
use std::time::{Duration, SystemTime};

use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use super::exits::ExitReason;
use super::{ByteTotal, PruneReport, RemovedImage};
use super::{CANCELLED, STACK_REMOVED, UiEvent};
use crate::acme::DnsMismatch;
use crate::health::{Command, HealthChange, HealthStatus};
use crate::installation::Version;
use crate::runtime::{ImageId, ServiceGeneration};
use crate::secrets::Redactor;
use crate::stack::Name;
use crate::store::{
    Candidate, Deployment, DeploymentId, DeploymentSource, DeploymentState, Event, EventKind,
    EventPage, EventQuery, ImageCheck, NewEvent, Severity, ShortDigest, ShortSha, StackRevision,
    StoppedService, Store, StoreError, Timestamp, UpdateKind,
};

/// Records events in the store and announces them on `ui_events`. Cheap to clone; every
/// producer (orchestrator, reconciler, ACME task, web handlers, update flow) holds one.
#[derive(Debug, Clone)]
pub struct EventLog {
    store: Store,
    ui_events: broadcast::Sender<UiEvent>,
}

impl EventLog {
    /// How long events are kept (ADR-0055 §4).
    pub const RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);
    /// How often the retention sweep runs.
    const SWEEP_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

    pub(super) fn new(store: Store, ui_events: broadcast::Sender<UiEvent>) -> Self {
        Self { store, ui_events }
    }

    /// An event log on `store` without an orchestrator, announcing on `ui_events` (tests of
    /// other producers and readers).
    #[cfg(test)]
    pub(crate) fn detached(store: Store, ui_events: broadcast::Sender<UiEvent>) -> Self {
        Self::new(store, ui_events)
    }

    /// Records `event` and tells the open pages. A failed write is logged at `warn` and
    /// otherwise ignored: the operation the event describes has happened regardless.
    pub async fn record(&self, event: NewEvent) {
        match self.store.record_event(&event).await {
            Ok(event) => self.announce(event),
            Err(err) => tracing::warn!(
                error = format!("{:#}", anyhow::Error::from(err)),
                kind = %event.kind,
                stack = event.stack,
                "cannot record event"
            ),
        }
    }

    /// Tells the open pages about `event`, which a store transaction already recorded.
    pub fn announce(&self, event: Event) {
        // No receiver is not an error: no UI page is open.
        let _ = self.ui_events.send(UiEvent::Event(event));
    }

    /// One page of the events `query` asks for, newest first (see [`Store::event_page`]).
    pub async fn page(&self, query: &EventQuery) -> Result<EventPage, StoreError> {
        self.store.event_page(query).await
    }

    /// Deletes the events older than [`Self::RETENTION`] once now and then daily, until
    /// `cancel` fires. A failed sweep is logged and tried again the next day.
    pub async fn run_retention(self, cancel: CancellationToken) {
        loop {
            let cutoff = Timestamp::now() - Self::RETENTION;
            match self.store.prune_events(cutoff).await {
                Ok(0) => {}
                Ok(deleted) => tracing::info!(deleted, "pruned old events"),
                Err(err) => tracing::warn!(
                    error = format!("{:#}", anyhow::Error::from(err)),
                    "cannot prune old events; trying again tomorrow"
                ),
            }
            tokio::select! {
                () = cancel.cancelled() => break,
                () = tokio::time::sleep(Self::SWEEP_INTERVAL) => {}
            }
        }
        tracing::debug!("event retention stopped");
    }
}

/// The deploy events of one deployment (ADR-0055 §2): a line when it is accepted and one for
/// its outcome, never one per transition (those stay in `deployment_events`). Each links to
/// the deployment's page and carries its source and, for a webhook deploy, the commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DeployEvents {
    id: DeploymentId,
    stack: String,
    source: DeploymentSource,
    /// The commit sha, when the trigger names one (the webhook's OIDC claims).
    sha: Option<String>,
    created_at: Timestamp,
    /// When the deployment was accepted (its move to `Validating`): what its duration is
    /// measured from, so time spent `Queued` behind another deployment does not count.
    accepted_at: Option<Timestamp>,
    /// The earlier deployment a rollback redeploys (ADR-0041).
    rollback_of: Option<DeploymentId>,
}

impl From<&Deployment> for DeployEvents {
    fn from(deployment: &Deployment) -> Self {
        Self {
            id: deployment.id,
            stack: deployment.stack.clone(),
            source: deployment.source,
            sha: deployment.provenance.as_ref().map(|p| p.sha.clone()),
            created_at: deployment.created_at,
            accepted_at: None,
            rollback_of: None,
        }
    }
}

impl DeployEvents {
    /// The events of a deployment that rolls back to `earlier`, if it does.
    pub(super) fn rolling_back(mut self, earlier: Option<DeploymentId>) -> Self {
        self.rollback_of = earlier;
        self
    }

    /// The event a deployment's move to `to` writes, if it writes one: started on accepting
    /// it (`Validating`, with the `services` it deploys and their digests), failed on
    /// `Failed` or `Rejected` (with `reason`), and a warning on `LiveWithWarnings` (with the
    /// cleanup problem). Success is written at the commit point ([`Self::succeeded`]), not by
    /// a transition. The move to `Validating` also marks the moment the deployment was
    /// accepted, which [`Self::succeeded`] measures from.
    pub(super) fn on<'a>(
        &mut self,
        to: DeploymentState,
        reason: Option<&str>,
        services: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Option<NewEvent> {
        match to {
            DeploymentState::Validating => {
                self.accepted_at = Some(Timestamp::now());
                Some(self.started(services))
            }
            DeploymentState::Failed | DeploymentState::Rejected => Some(self.failed(reason)),
            DeploymentState::LiveWithWarnings => Some(self.live_with_warnings(reason)),
            _ => None,
        }
    }

    /// The deployment was accepted, to deploy `services` (name, digest).
    fn started<'a>(&self, services: impl IntoIterator<Item = (&'a str, &'a str)>) -> NewEvent {
        let message = match self.rollback_of {
            Some(earlier) => format!("Rolling back {} to deployment #{earlier}", self.stack),
            None => format!("Deploying {}", self.stack),
        };
        let services: Vec<String> = services
            .into_iter()
            .map(|(service, digest)| format!("{service} {}", ShortDigest(digest)))
            .collect();
        let meta = self.meta(Some(services.join(", ")).filter(|s| !s.is_empty()));
        self.event(EventKind::DeployStarted, Severity::Info, message)
            .meta(meta)
    }

    /// The deployment committed at `now`: a rollback reads as one, with its target. Its
    /// duration runs from when it was accepted, or from its creation if that is not known.
    pub(super) fn succeeded(&self, now: Timestamp) -> NewEvent {
        let since = self.accepted_at.unwrap_or(self.created_at);
        let millis = now.as_millis().saturating_sub(since.as_millis());
        let took = Took(Duration::from_millis(u64::try_from(millis).unwrap_or(0)));
        let (kind, message) = match self.rollback_of {
            Some(earlier) => (
                EventKind::DeployRolledBack,
                format!(
                    "Rolled back {} to deployment #{earlier} in {took}",
                    self.stack
                ),
            ),
            None => (
                EventKind::DeploySucceeded,
                format!("Deployed {} in {took}", self.stack),
            ),
        };
        self.event(kind, Severity::Success, message)
            .meta(self.meta(None))
    }

    /// The deployment is live, but cleaning up the generation it replaced failed because of
    /// `reason`: old containers or ports may be left behind for the operator to deal with.
    fn live_with_warnings(&self, reason: Option<&str>) -> NewEvent {
        let what = self.what();
        let message = match reason {
            Some(reason) => format!("{what} live with warnings: {reason}"),
            None => format!("{what} live with warnings"),
        };
        let kind = match self.rollback_of {
            Some(_) => EventKind::DeployRolledBack,
            None => EventKind::DeploySucceeded,
        };
        self.event(kind, Severity::Warning, message)
            .meta(self.meta(None))
    }

    /// The deployment failed or was rejected because of `reason`. Cancelling it and removing
    /// its stack are things an operator did, so they read as warnings, not errors.
    pub(super) fn failed(&self, reason: Option<&str>) -> NewEvent {
        let what = self.what();
        let (severity, message) = match reason {
            Some(CANCELLED) => (Severity::Warning, format!("{what} cancelled")),
            Some(STACK_REMOVED) => (Severity::Warning, format!("{what} ended: stack removed")),
            Some(reason) => (Severity::Error, format!("{what} failed: {reason}")),
            None => (Severity::Error, format!("{what} failed")),
        };
        self.event(EventKind::DeployFailed, severity, message)
            .meta(self.meta(None))
    }

    /// "Deployment of X", or "Rollback of X to deployment #N".
    fn what(&self) -> String {
        match self.rollback_of {
            Some(earlier) => format!("Rollback of {} to deployment #{earlier}", self.stack),
            None => format!("Deployment of {}", self.stack),
        }
    }

    fn event(&self, kind: EventKind, severity: Severity, message: String) -> NewEvent {
        NewEvent::new(kind, severity, message)
            .stack(&self.stack)
            .subject(format!("/stacks/{}/deployments/{}", self.stack, self.id))
    }

    /// The mono line: the source, the commit if known, then `extra`.
    fn meta(&self, extra: Option<String>) -> String {
        let sha = self.sha.as_deref().map(|sha| ShortSha(sha).to_string());
        [Some(self.source.as_ref().to_owned()), sha, extra]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

/// The container lifecycle events of one service generation (ADR-0055 §2): a reconciler
/// restart, the service entering or leaving crash loop (ADR-0028), and a health change of the
/// live service (ADR-0038). Each links to the service's stack.
#[derive(Debug, Clone, Copy)]
pub(super) struct ServiceEvents<'a>(&'a ServiceGeneration);

impl<'a> From<&'a ServiceGeneration> for ServiceEvents<'a> {
    fn from(generation: &'a ServiceGeneration) -> Self {
        Self(generation)
    }
}

impl ServiceEvents<'_> {
    /// The reconciler restarted the container, which had stopped for `reason` (an OOM kill
    /// named by ADR-0059 §6), on its `attempt`th restart attempt since hoster started (a
    /// failed attempt counts but writes no event, so the numbers can skip).
    pub(super) fn restarted(&self, reason: &ExitReason, attempt: u32) -> NewEvent {
        self.event(
            EventKind::ContainerRestarted,
            Severity::Warning,
            format!("Restarted {}: {reason}", self.name()),
        )
        .meta(format!("{} · attempt {attempt}", self.generation()))
    }

    /// The service restarted `restarts` times within `window`: it is crash looping, and the
    /// reconciler retries it at the maximum backoff.
    pub(super) fn crash_loop_entered(&self, restarts: usize, window: Duration) -> NewEvent {
        self.event(
            EventKind::CrashLoopEntered,
            Severity::Error,
            format!("{} is crash looping", self.name()),
        )
        .meta(format!(
            "{} · {restarts} restarts in {}",
            self.generation(),
            humantime::format_duration(window)
        ))
    }

    /// The service stayed up for a whole crash-loop window: its restart history reset.
    pub(super) fn crash_loop_left(&self) -> NewEvent {
        self.event(
            EventKind::CrashLoopLeft,
            Severity::Success,
            format!("{} stopped crash looping", self.name()),
        )
        .meta(self.generation())
    }

    /// The event a health `change` writes, if it writes one: only a move between healthy and
    /// unhealthy. The first verdict on a healthy service (from `Unknown`) is no change, and
    /// crash looping is written by the reconciler ([`Self::crash_loop_entered`] and
    /// [`Self::crash_loop_left`]), so the moves into it, out of it to `Healthy`, and on to
    /// `Unhealthy` while it recovers are left out.
    pub(super) fn health_changed(&self, change: &HealthChange) -> Option<NewEvent> {
        let (severity, message) = match (change.from, change.to) {
            (HealthStatus::Unknown | HealthStatus::Healthy, HealthStatus::Unhealthy) => {
                (Severity::Warning, format!("{} is unhealthy", self.name()))
            }
            (HealthStatus::Unhealthy, HealthStatus::Healthy) => (
                Severity::Success,
                format!("{} is healthy again", self.name()),
            ),
            _ => return None,
        };
        Some(
            self.event(EventKind::HealthChanged, severity, message)
                .meta(format!("{} · {}", self.generation(), change.detail)),
        )
    }

    /// The first pass after a (re)start that interrupted an unhealthy spell (`change` is from
    /// `Unknown`, which [`Self::health_changed`] leaves out): the service is healthy again.
    pub(super) fn healthy_again(&self, change: &HealthChange) -> NewEvent {
        self.event(
            EventKind::HealthChanged,
            Severity::Success,
            format!("{} is healthy again", self.name()),
        )
        .meta(format!("{} · {}", self.generation(), change.detail))
    }

    /// The reconciler started the container although the `dependencies` it waited for, which
    /// run, have not passed their checks within their grace (ADR-0056 Decision 3): one event
    /// per hold, of the reconciler-restart kind.
    pub(super) fn started_past_hold(&self, dependencies: &[Name]) -> NewEvent {
        let names: Vec<&str> = dependencies.iter().map(AsRef::as_ref).collect();
        let (them, have) = match names.len() {
            1 => ("its check", "has"),
            _ => ("their checks", "have"),
        };
        self.event(
            EventKind::ContainerRestarted,
            Severity::Warning,
            format!(
                "Started {} although {} {have} not passed {them}",
                self.name(),
                names.join(", ")
            ),
        )
        .meta(self.generation())
    }

    fn event(&self, kind: EventKind, severity: Severity, message: String) -> NewEvent {
        let stack = self.0.stack.as_ref();
        NewEvent::new(kind, severity, message)
            .stack(stack)
            .subject(format!("/stacks/{stack}"))
    }

    /// `stack/service`, as the messages name it.
    fn name(&self) -> String {
        format!("{}/{}", self.0.stack, self.0.service)
    }

    fn generation(&self) -> String {
        format!("generation {}", self.0.generation)
    }
}

/// The certificate events of one host (ADR-0055 §2): issued (the host's first certificate),
/// renewed, failed (with the reason and the next retry) and DNS mismatch. Each links to the
/// certificates page and belongs to the stack that routes the host, if one does (the admin
/// host belongs to none).
#[derive(Debug, Clone, Copy)]
pub(super) struct CertEvents<'a> {
    host: &'a str,
    stack: Option<&'a str>,
}

impl<'a> CertEvents<'a> {
    /// The page the events link to.
    const SUBJECT: &'static str = "/certificates";

    /// The events of `host`, routed by `stack`.
    pub(super) fn new(host: &'a str, stack: Option<&'a str>) -> Self {
        Self { host, stack }
    }

    /// A certificate valid until `not_after` was installed; `renewed` when it replaced one.
    pub(super) fn issued(&self, not_after: SystemTime, renewed: bool) -> NewEvent {
        let (kind, message) = if renewed {
            (
                EventKind::CertificateRenewed,
                format!("Renewed the certificate for {}", self.host),
            )
        } else {
            (
                EventKind::CertificateIssued,
                format!("Issued a certificate for {}", self.host),
            )
        };
        self.event(kind, Severity::Success, message).meta(format!(
            "valid until {}",
            humantime::format_rfc3339_seconds(not_after)
        ))
    }

    /// An attempt failed with `error`; the next one is not before `retry_at`.
    pub(super) fn failed(&self, error: &str, retry_at: SystemTime) -> NewEvent {
        self.event(
            EventKind::CertificateFailed,
            Severity::Error,
            format!("Certificate for {} failed: {error}", self.host),
        )
        .meta(format!(
            "next retry {}",
            humantime::format_rfc3339_seconds(retry_at)
        ))
    }

    /// The host's A/AAAA records do not point at hoster; issuance goes ahead (ADR-0051 #2).
    pub(super) fn dns_mismatch(&self, mismatch: &DnsMismatch) -> NewEvent {
        let observed = match mismatch.observed.as_slice() {
            [] => "no A/AAAA records".to_owned(),
            observed => format!("resolves to {}", Addresses(observed)),
        };
        self.event(
            EventKind::DnsMismatch,
            Severity::Warning,
            format!("DNS for {} does not point at this server", self.host),
        )
        .meta(format!(
            "{observed} · expected {}",
            Addresses(&mismatch.expected)
        ))
    }

    fn event(&self, kind: EventKind, severity: Severity, message: String) -> NewEvent {
        let event = NewEvent::new(kind, severity, message).subject(Self::SUBJECT);
        match self.stack {
            Some(stack) => event.stack(stack),
            None => event,
        }
    }
}

/// Who did an operator action, as the event log names them (ADR-0055): the GitHub handle the
/// admin signed in with (ADR-0031). An action without one (a test, a future CLI) is recorded
/// without a "by".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operator(String);

impl From<&str> for Operator {
    fn from(login: &str) -> Self {
        Self(login.to_owned())
    }
}

impl From<String> for Operator {
    fn from(login: String) -> Self {
        Self(login)
    }
}

/// The plain login, without the `@`: what a stopped mark stores (ADR-0077 §1).
impl AsRef<str> for Operator {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// `@login`, as GitHub writes a handle.
impl fmt::Display for Operator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "@{}", self.0)
    }
}

/// The operator events of one stack (ADR-0055 §2): a revision applied, the stack removed (with
/// whether its volumes went too), and a secret of it set or deleted, by name only. Each names
/// the operator who did it, if known, at the end of its meta line.
#[derive(Debug, Clone, Copy)]
pub(super) struct OperatorEvents<'a> {
    stack: &'a str,
    by: Option<&'a Operator>,
}

impl<'a> OperatorEvents<'a> {
    /// The events of `stack`, done by `by`.
    pub(super) fn new(stack: &'a str, by: Option<&'a Operator>) -> Self {
        Self { stack, by }
    }

    /// `revision` was applied as the stack's active one.
    pub(super) fn applied(&self, revision: &StackRevision) -> NewEvent {
        self.event(
            EventKind::StackApplied,
            Severity::Info,
            format!("Applied revision {} of {}", revision.revision, self.stack),
        )
        .subject(format!("/stacks/{}", self.stack))
        .meta(self.meta([
            format!("revision {}", revision.revision),
            ShortDigest(revision.hash.as_ref()).to_string(),
        ]))
    }

    /// The stack was removed; `volumes` are the named volumes deleted with it, if the removal
    /// asked for that. The stack's page is gone, so the event links to its event history.
    pub(super) fn removed(&self, delete_volumes: bool, volumes: &[String]) -> NewEvent {
        let (severity, message, detail) = match (delete_volumes, volumes) {
            (false, _) => (
                Severity::Info,
                format!("Removed {}; its volumes were kept", self.stack),
                "volumes kept".to_owned(),
            ),
            (true, []) => (
                Severity::Info,
                format!("Removed {}", self.stack),
                "no volumes".to_owned(),
            ),
            (true, volumes) => (
                Severity::Warning,
                format!("Removed {} and deleted its volumes", self.stack),
                format!("volumes deleted: {}", volumes.join(", ")),
            ),
        };
        self.event(EventKind::StackRemoved, severity, message)
            .subject(self.history())
            .meta(self.meta([detail]))
    }

    /// The kept volumes of the stack, removed earlier, were deleted (ADR-0030's separate
    /// action), or `None` when it had none left to delete. Like the removal, it links to the
    /// stack's event history.
    pub(super) fn volumes_deleted(&self, volumes: &[String]) -> Option<NewEvent> {
        (!volumes.is_empty()).then(|| {
            self.event(
                EventKind::StackRemoved,
                Severity::Warning,
                format!("Deleted the kept volumes of {}", self.stack),
            )
            .subject(self.history())
            .meta(self.meta([format!("volumes deleted: {}", volumes.join(", "))]))
        })
    }

    /// `service` was stopped until Start, and with it `dependents`, the services that depend
    /// on it and were not stopped yet (ADR-0077 §1, §2). The meta line lists every service the
    /// stop marked, `service` first, in the form [`EventTopic::stopped`] reads back.
    pub(super) fn service_stopped(&self, service: &str, dependents: &[String]) -> NewEvent {
        let message = match dependents {
            [] => format!("Stopped {service} of {}", self.stack),
            dependents => format!(
                "Stopped {service} of {} and its dependents {}",
                self.stack,
                dependents.join(", ")
            ),
        };
        let stopped = [service]
            .into_iter()
            .chain(dependents.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(", ");
        self.event(EventKind::ServiceStopped, Severity::Info, message)
            .subject(self.page())
            .meta(self.meta([format!("{STOPPED_PREFIX}{stopped}")]))
    }

    /// The stopped `service` was started (ADR-0077 §3); `failed` is why its check did not pass
    /// within `start_period`, `None` when it passed. A failed check is a warning.
    pub(super) fn service_started(&self, service: &str, failed: Option<&str>) -> NewEvent {
        self.checked(EventKind::ServiceStarted, "Started", service, failed)
    }

    /// `service` was restarted in place (ADR-0077 §4); `failed` is why its check did not pass
    /// within `start_period`, `None` when it passed. A failed check is a warning.
    pub(super) fn service_restarted(&self, service: &str, failed: Option<&str>) -> NewEvent {
        self.checked(EventKind::ServiceRestarted, "Restarted", service, failed)
    }

    fn checked(
        &self,
        kind: EventKind,
        verb: &str,
        service: &str,
        failed: Option<&str>,
    ) -> NewEvent {
        let (severity, message, outcome) = match failed {
            None => (
                Severity::Info,
                format!("{verb} {service} of {}; its check passed", self.stack),
                "check passed",
            ),
            Some(reason) => (
                Severity::Warning,
                format!(
                    "{verb} {service} of {}, but its check did not pass: {reason}",
                    self.stack
                ),
                "check failed",
            ),
        };
        self.event(kind, severity, message)
            .subject(self.page())
            .meta(self.meta([outcome.to_owned()]))
    }

    /// The kept volume `volume` (its podman name) of the stack was deleted on its own
    /// (ADR-0077 §7). Deleting the kept volumes of a removed stack is
    /// [`volumes_deleted`](Self::volumes_deleted).
    pub(super) fn volume_deleted(&self, volume: &str) -> NewEvent {
        self.event(
            EventKind::VolumeDeleted,
            Severity::Warning,
            format!("Deleted the volume {volume} of {}", self.stack),
        )
        .subject(self.page())
        .meta(self.meta([format!("volume {volume}")]))
    }

    /// The stack's secret `name` was set; `replaced` when it existed before. Never the value.
    pub(super) fn secret_set(&self, name: &str, replaced: bool) -> NewEvent {
        let verb = if replaced { "Replaced" } else { "Set" };
        self.secret(EventKind::SecretSet, format!("{verb} the secret {name}"))
    }

    /// The stack's secret `name` was deleted.
    pub(super) fn secret_deleted(&self, name: &str) -> NewEvent {
        self.secret(
            EventKind::SecretDeleted,
            format!("Deleted the secret {name}"),
        )
    }

    fn secret(&self, kind: EventKind, what: String) -> NewEvent {
        self.event(kind, Severity::Info, format!("{what} of {}", self.stack))
            .subject(format!("/stacks/{}/environment", self.stack))
            .meta(self.meta([format!("scope {}", self.stack)]))
    }

    fn event(&self, kind: EventKind, severity: Severity, message: String) -> NewEvent {
        NewEvent::new(kind, severity, message).stack(self.stack)
    }

    /// The stack's page.
    fn page(&self) -> String {
        format!("/stacks/{}", self.stack)
    }

    /// The Events page filtered to the stack (the web layer's `EventsPage::url`): the one
    /// page about it that outlives its removal.
    fn history(&self) -> String {
        format!("/activity?stack={}", self.stack)
    }

    /// `parts`, then who did it, as one mono line.
    fn meta(&self, parts: impl IntoIterator<Item = String>) -> String {
        parts
            .into_iter()
            .chain(self.by.map(|by| format!("by {by}")))
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

/// The events of one registry credential of Settings → Registries (ADR-0025): set, replaced
/// or deleted. A credential is a secret in the same store as a stack's (ADR-0029), so these
/// are secret events, but of no stack; they name the host, never the username or token, and
/// link to the registries page.
#[derive(Debug, Clone, Copy)]
pub struct RegistryEvents<'a> {
    host: &'a str,
    by: Option<&'a Operator>,
}

impl<'a> RegistryEvents<'a> {
    /// The page the events link to.
    const SUBJECT: &'static str = "/settings/registries";

    /// The events of the credential for `host`, done by `by`.
    pub fn new(host: &'a str, by: Option<&'a Operator>) -> Self {
        Self { host, by }
    }

    /// The credential was stored; `replaced` when one existed before.
    pub fn set(&self, replaced: bool) -> NewEvent {
        let verb = if replaced { "Replaced" } else { "Set" };
        self.event(
            EventKind::SecretSet,
            format!("{verb} the registry credential for {}", self.host),
        )
    }

    /// The credential was deleted.
    pub fn deleted(&self) -> NewEvent {
        self.event(
            EventKind::SecretDeleted,
            format!("Deleted the registry credential for {}", self.host),
        )
    }

    fn event(&self, kind: EventKind, message: String) -> NewEvent {
        let by = self.by.map(|by| format!(" · by {by}")).unwrap_or_default();
        NewEvent::new(kind, Severity::Info, message)
            .subject(Self::SUBJECT)
            .meta(format!("scope registry{by}"))
    }
}

/// The events of hoster itself (ADR-0055 §2): it started, it updated itself, or it rolled
/// back to its previous version (ADR-0052). They belong to no stack and link to the System
/// page; the meta line holds the versions.
#[derive(Debug, Clone, Copy)]
pub struct HosterEvents;

impl HosterEvents {
    /// The page the events link to.
    const SUBJECT: &'static str = "/system";

    /// hoster `version` started (once per process start).
    pub fn started(version: &Version) -> NewEvent {
        NewEvent::new(
            EventKind::HosterStarted,
            Severity::Info,
            format!("hoster {version} started"),
        )
        .subject(Self::SUBJECT)
        .meta(version.to_string())
    }

    /// `current` switched from `from` to `to`, done `by` the operator who asked for it from the
    /// System page, if any; the restart that follows runs `to`.
    pub fn updated(from: &Version, to: &Version, by: Option<&Operator>) -> NewEvent {
        let by = by.map(|by| format!(" · by {by}")).unwrap_or_default();
        NewEvent::new(
            EventKind::HosterUpdated,
            Severity::Success,
            format!("Updated hoster to {to}"),
        )
        .subject(Self::SUBJECT)
        .meta(format!("{from} → {to}{by}"))
    }

    /// `hoster rollback` returns from `from` to the previous version `to`.
    pub fn rolled_back(from: &Version, to: &Version) -> NewEvent {
        NewEvent::new(
            EventKind::HosterRolledBack,
            Severity::Warning,
            format!("Rolled hoster back to {to}"),
        )
        .subject(Self::SUBJECT)
        .meta(format!("{from} → {to}"))
    }
}

/// The events of removing images from the System page (ADR-0078 §6): one image removed, or
/// podman refusing to remove it, and one "Prune unused". They belong to no stack and link to
/// the System page's images section; the meta line holds the bytes freed and who did it.
#[derive(Debug, Clone, Copy)]
pub(super) struct ImageEvents<'a> {
    by: Option<&'a Operator>,
}

impl<'a> ImageEvents<'a> {
    /// The page the events link to.
    const SUBJECT: &'static str = "/system#storage";
    /// How many images a prune's meta line names before it counts the rest.
    const NAMED: usize = 10;

    /// The events of removals done by `by`.
    pub(super) fn new(by: Option<&'a Operator>) -> Self {
        Self { by }
    }

    /// The image `id` was removed.
    pub(super) fn removed(&self, id: &ImageId, image: &RemovedImage) -> NewEvent {
        NewEvent::new(
            EventKind::ImageRemoved,
            Severity::Info,
            format!("Removed the image {}", image.name),
        )
        .subject(Self::SUBJECT)
        .meta(self.meta([
            format!("{} freed", Freed([image.freed].into_iter().collect())),
            format!("id {}", ShortDigest(id.as_ref())),
        ]))
    }

    /// podman did not remove the image `name`, for `reason`.
    pub(super) fn not_removed(&self, name: &str, reason: &str) -> NewEvent {
        NewEvent::new(
            EventKind::ImageRemoved,
            Severity::Warning,
            format!("Could not remove the image {name}"),
        )
        .subject(Self::SUBJECT)
        .meta(self.meta([reason.to_owned()]))
    }

    /// "Prune unused" did `report`.
    pub(super) fn pruned(&self, report: &PruneReport) -> NewEvent {
        let removed = report.removed.len();
        let images = |n: usize| if n == 1 { "image" } else { "images" };
        let mut message = format!(
            "Pruned {removed} unused {}, freeing {}",
            images(removed),
            Freed(report.freed())
        );
        if !report.failed.is_empty() {
            let failed = report.failed.len();
            message.push_str(&format!(
                "; {failed} {} could not be removed",
                images(failed)
            ));
        }
        if report.deferred {
            message.push_str("; the rest waits for a deployment to finish");
        }
        let severity = if report.failed.is_empty() {
            Severity::Info
        } else {
            Severity::Warning
        };
        let mut parts = Vec::new();
        if !report.removed.is_empty() {
            let names: Vec<&str> = report.removed.iter().map(|i| i.name.as_str()).collect();
            parts.push(format!("removed {}", Self::list(&names)));
        }
        if !report.failed.is_empty() {
            let failed: Vec<String> = report
                .failed
                .iter()
                .map(|i| format!("{} ({})", i.name, i.reason))
                .collect();
            let failed: Vec<&str> = failed.iter().map(String::as_str).collect();
            parts.push(format!("failed {}", Self::list(&failed)));
        }
        NewEvent::new(EventKind::ImagesPruned, severity, message)
            .subject(Self::SUBJECT)
            .meta(self.meta(parts))
    }

    /// The first [`Self::NAMED`] of `names`, and how many more.
    fn list(names: &[&str]) -> String {
        let mut text = names
            .iter()
            .take(Self::NAMED)
            .copied()
            .collect::<Vec<_>>()
            .join(", ");
        if names.len() > Self::NAMED {
            text.push_str(&format!(" and {} more", names.len() - Self::NAMED));
        }
        text
    }

    /// `parts`, then who did it.
    fn meta(&self, parts: impl IntoIterator<Item = String>) -> String {
        parts
            .into_iter()
            .chain(self.by.map(|by| format!("by {by}")))
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

/// Bytes freed: `1.2 GiB`, `≥ 1.2 GiB` when some sizes were unknown.
struct Freed(ByteTotal);

impl fmt::Display for Freed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.0.complete {
            f.write_str("≥ ")?;
        }
        FileSize(self.0.bytes).fmt(f)
    }
}

/// The events of notifications (ADR-0058 §9): a mail that could not be delivered, with the
/// provider's reason. It belongs to no stack, links to Settings → Notifications and is never
/// mailed itself.
#[derive(Debug, Clone, Copy)]
pub struct NotificationEvents;

impl NotificationEvents {
    /// The page the events link to.
    const SUBJECT: &'static str = "/settings/notifications";

    /// A notification mail was dropped because of `reason`, the delivery error as
    /// `notify::DeliveryError` writes it (it never holds the key).
    pub fn failed(reason: &str) -> NewEvent {
        NewEvent::new(
            EventKind::NotificationFailed,
            Severity::Warning,
            "A notification mail could not be delivered",
        )
        .subject(Self::SUBJECT)
        .meta(reason)
    }

    /// The API key of the mail provider `provider` (its label) was stored by `by`; `replaced`
    /// when one existed before. A secret event: it names the provider, never the key.
    pub fn key_set(provider: &str, replaced: bool, by: Option<&Operator>) -> NewEvent {
        let verb = if replaced { "Replaced" } else { "Set" };
        Self::key_event(
            EventKind::SecretSet,
            format!("{verb} the {provider} API key for notifications"),
            by,
        )
    }

    /// The API key of `provider` was deleted by `by`, with the notification settings.
    pub fn key_deleted(provider: &str, by: Option<&Operator>) -> NewEvent {
        Self::key_event(
            EventKind::SecretDeleted,
            format!("Deleted the {provider} API key for notifications"),
            by,
        )
    }

    fn key_event(kind: EventKind, message: String, by: Option<&Operator>) -> NewEvent {
        let by = by.map(|by| format!(" · by {by}")).unwrap_or_default();
        NewEvent::new(kind, Severity::Info, message)
            .subject(Self::SUBJECT)
            .meta(format!("scope notifications{by}"))
    }
}

/// How a `service_stopped` event's meta line starts: the services the stop marked follow.
const STOPPED_PREFIX: &str = "stopped ";

/// The reminder of a service still stopped 24 hours after its stop (ADR-0077 §6), which the
/// notifier records with the mark's `reminded_at` and mails. A warning in the stack, linking to
/// its page.
#[derive(Debug, Clone, Copy)]
pub struct StoppedEvents;

impl StoppedEvents {
    /// `mark` has been stopped for 24 hours: `shop: api has been stopped for 24 hours (stopped
    /// by @lhelge)`.
    pub fn still_stopped(mark: &StoppedService) -> NewEvent {
        let by = mark.stopped_by.as_deref().map(Operator::from);
        let message = format!(
            "{}: {} has been stopped for 24 hours",
            mark.stack, mark.service
        );
        let event = match &by {
            Some(by) => NewEvent::new(
                EventKind::ServiceStillStopped,
                Severity::Warning,
                format!("{message} (stopped by {by})"),
            )
            .meta(format!("by {by}")),
            None => NewEvent::new(EventKind::ServiceStillStopped, Severity::Warning, message),
        };
        event
            .stack(&mark.stack)
            .subject(format!("/stacks/{}", mark.stack))
    }
}

/// The events of the update checker (ADR-0061 §8): it found an update of a third-party
/// image. Info, linked to the stack's page, never mailed.
#[derive(Debug, Clone, Copy)]
pub struct UpdateEvents;

impl UpdateEvents {
    /// `candidate` was found for `check`'s service.
    pub fn available(check: &ImageCheck, candidate: &Candidate) -> NewEvent {
        let repository = format!("{}/{}", check.image.registry(), check.image.repository());
        let tag = check.image.tag().unwrap_or_default();
        let (message, meta) = match candidate.kind {
            UpdateKind::Digest => (
                format!("{} has a new image for {repository}:{tag}", check.service),
                format!(
                    "{} → {}",
                    ShortDigest(check.digest.as_ref()),
                    candidate
                        .digest
                        .as_ref()
                        .map(|d| ShortDigest(d.as_ref()).to_string())
                        .unwrap_or_default()
                ),
            ),
            kind => (
                format!(
                    "{} has a {kind} update: {repository}:{}",
                    check.service, candidate.tag
                ),
                format!("{tag} → {}", candidate.tag),
            ),
        };
        NewEvent::new(EventKind::UpdateAvailable, Severity::Info, message)
            .stack(check.stack.as_str())
            .subject(format!("/stacks/{}", check.stack))
            .meta(meta)
    }
}

/// Why a terminal session ended (ADR-0076 §5), as its `terminal_closed` event names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalCloseReason {
    /// The command exited by itself.
    Exited,
    /// The operator closed the tab, or the connection dropped or missed its pings.
    Disconnected,
    /// The operator ended it from the System page's list of open sessions.
    EndedFromSystemPage,
    /// The container stopped, crashed or was removed, and no newer generation of the service
    /// is running.
    ContainerStopped,
    /// The container went away and `generation`, a newer generation of the service, runs.
    ReplacedBy { generation: u32 },
    /// No input and no output for the idle timeout.
    Idle,
    /// The operator's login session was signed out, revoked or expired.
    SignedOut,
    /// hoster stopped (shutdown or self-update).
    HosterStopping,
    /// The startup sweep ended a session the previous hoster process left running.
    HosterRestarted,
    /// Something failed, or the session limit was lowered; the text says what.
    Error(String),
}

impl TerminalCloseReason {
    /// How the event reads: `warning` for an error and for a session hoster lost track of.
    fn severity(&self) -> Severity {
        match self {
            Self::Error(_) | Self::HosterRestarted => Severity::Warning,
            _ => Severity::Info,
        }
    }
}

/// The reason as ADR-0076 §5's table writes it, e.g. `replaced by g8`.
impl fmt::Display for TerminalCloseReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exited => f.write_str("exited"),
            Self::Disconnected => f.write_str("disconnected"),
            Self::EndedFromSystemPage => f.write_str("ended from the System page"),
            Self::ContainerStopped => f.write_str("container stopped"),
            Self::ReplacedBy { generation } => write!(f, "replaced by g{generation}"),
            Self::Idle => f.write_str("idle"),
            Self::SignedOut => f.write_str("signed out"),
            Self::HosterStopping => f.write_str("hoster stopping"),
            Self::HosterRestarted => f.write_str("hoster restarted"),
            Self::Error(error) => write!(f, "error: {error}"),
        }
    }
}

/// The audit events of one terminal session (ADR-0076 §7): opened and closed. They belong to
/// the service's stack and link to its page. They record who, where, the command (redacted)
/// and how it ended, never anything typed or shown, and the notifier mails none of them.
#[derive(Debug, Clone, Copy)]
pub struct TerminalEvents<'a> {
    generation: &'a ServiceGeneration,
    /// The session's short id, which ties its two events together.
    session: &'a str,
    by: Option<&'a Operator>,
}

impl<'a> TerminalEvents<'a> {
    /// The events of the session `session` (its short id) in a container of `generation`,
    /// opened by `by`. The startup sweep's sessions have no `by`: only the lost session knew it.
    pub fn new(
        generation: &'a ServiceGeneration,
        session: &'a str,
        by: Option<&'a Operator>,
    ) -> Self {
        Self {
            generation,
            session,
            by,
        }
    }

    /// The session opened in `container` (its name) as `user` (`None`: the container's own
    /// user), running `command`. The command is shown escaped and joined, with the values
    /// `redactor` knows (the stack's secrets) taken out.
    pub fn opened(
        &self,
        container: &str,
        user: Option<&str>,
        command: &[String],
        redactor: &Redactor,
    ) -> NewEvent {
        let lead = match self.by {
            Some(by) => format!("{by} opened a terminal"),
            None => "A terminal was opened".to_owned(),
        };
        let user = user.map(|user| format!(" as {user}")).unwrap_or_default();
        let args: Vec<String> = command
            .iter()
            .map(|arg| redactor.redact(arg).into_owned())
            .collect();
        let command = Command(&args).to_string();
        let command = redactor.redact(&command);
        self.event(
            EventKind::TerminalOpened,
            Severity::Info,
            format!("{lead} in {}{user}: {command}", self.place()),
        )
        .meta(format!("{} · {container}", self.session))
    }

    /// The session ended `after` it opened, for `reason`, with the command's `exit_code` when
    /// exec inspect reported one. The reason's text goes through `redactor` as the command
    /// does: an error may echo the command line.
    pub fn closed(
        &self,
        after: Duration,
        exit_code: Option<i64>,
        reason: &TerminalCloseReason,
        redactor: &Redactor,
    ) -> NewEvent {
        let reason_text = redactor.redact(&reason.to_string()).into_owned();
        let ending = match (reason, exit_code) {
            (TerminalCloseReason::Exited, Some(code)) => format!("exited {code}"),
            _ => reason_text.clone(),
        };
        let meta = [Some(self.session.to_owned())]
            .into_iter()
            .chain([
                exit_code.map(|code| format!("exit {code}")),
                Some(reason_text),
                self.by.map(|by| format!("by {by}")),
            ])
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
        self.event(
            EventKind::TerminalClosed,
            reason.severity(),
            format!(
                "Terminal in {} closed after {}: {ending}",
                self.place(),
                Seconds(after)
            ),
        )
        .meta(meta)
    }

    /// `db (g7)`, as the messages name the session's container.
    fn place(&self) -> String {
        Place(self.generation).to_string()
    }

    fn event(&self, kind: EventKind, severity: Severity, message: String) -> NewEvent {
        ServiceEvents::from(self.generation).event(kind, severity, message)
    }
}

/// The audit events of single-file transfers with a container (ADR-0076 §7, §8): downloaded
/// and uploaded, with the path and size. Like [`TerminalEvents`], they belong to the service's
/// stack, link to its page and are never mailed.
#[derive(Debug, Clone, Copy)]
pub struct FileEvents<'a> {
    generation: &'a ServiceGeneration,
    /// The container's name.
    container: &'a str,
    by: Option<&'a Operator>,
}

impl<'a> FileEvents<'a> {
    /// The transfers of `by` with `container` (its name), of `generation`.
    pub fn new(
        generation: &'a ServiceGeneration,
        container: &'a str,
        by: Option<&'a Operator>,
    ) -> Self {
        Self {
            generation,
            container,
            by,
        }
    }

    /// `path`, of `size` bytes, was read out of the container.
    pub fn downloaded(&self, path: &str, size: u64) -> NewEvent {
        self.event(
            EventKind::FileDownloaded,
            ["downloaded", "Downloaded"],
            path,
            size,
            "from",
        )
    }

    /// `path`, of `size` bytes, was written into the container.
    pub fn uploaded(&self, path: &str, size: u64) -> NewEvent {
        self.event(
            EventKind::FileUploaded,
            ["uploaded", "Uploaded"],
            path,
            size,
            "to",
        )
    }

    /// `verb` is the past tense after a name, then at the start of a sentence.
    fn event(
        &self,
        kind: EventKind,
        [verb, sentence]: [&str; 2],
        path: &str,
        size: u64,
        to: &str,
    ) -> NewEvent {
        let message = match self.by {
            Some(by) => format!("{by} {verb} {path}"),
            None => format!("{sentence} {path}"),
        };
        ServiceEvents::from(self.generation)
            .event(
                kind,
                Severity::Info,
                format!(
                    "{message} ({}) {to} {}",
                    FileSize(size),
                    Place(self.generation)
                ),
            )
            .meta(format!("{size} bytes · {}", self.container))
    }
}

/// A service generation as the terminal and file events name it: `db (g7)`. The stack is the
/// event's own column.
struct Place<'a>(&'a ServiceGeneration);

impl fmt::Display for Place<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (g{})", self.0.service, self.0.generation)
    }
}

/// A duration in whole seconds: `12m 4s`.
struct Seconds(Duration);

impl fmt::Display for Seconds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        humantime::format_duration(Duration::from_secs(self.0.as_secs())).fmt(f)
    }
}

/// A file's size: bytes below one KiB, else KiB, MiB or GiB with one decimal (`1.2 GiB`).
pub struct FileSize(u64);

impl From<u64> for FileSize {
    fn from(bytes: u64) -> Self {
        Self(bytes)
    }
}

impl fmt::Display for FileSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const UNITS: [&str; 3] = ["KiB", "MiB", "GiB"];
        if self.0 < 1024 {
            return write!(f, "{} B", self.0);
        }
        #[expect(clippy::cast_precision_loss, reason = "shown with one decimal")]
        let mut size = self.0 as f64 / 1024.0;
        let mut unit = UNITS[0];
        for next in &UNITS[1..] {
            if size < 1024.0 {
                break;
            }
            size /= 1024.0;
            unit = next;
        }
        write!(f, "{size:.1} {unit}")
    }
}

/// What a service or certificate event is about, beyond its stack and the page it links to:
/// the service (`stack/service`) of a crash-loop or health event, the host of a certificate
/// event. Several services share their stack's page and every host the certificates page, so
/// the notifier keys its open problems by this (ADR-0058 §8).
///
/// It is read back from the message, which [`ServiceEvents`] and [`CertEvents`] write: the
/// service name is the message's first word, the host the word after the first ` for `. Names
/// and hosts hold no spaces. The tests pin the round trip.
#[derive(Debug, Clone, Copy)]
pub struct EventTopic;

impl EventTopic {
    /// The service or host `event` is about, if it is a crash-loop, health or certificate
    /// event whose message names one.
    pub fn of(event: &Event) -> Option<&str> {
        let message = event.message.as_str();
        let word = match event.kind {
            EventKind::CrashLoopEntered | EventKind::CrashLoopLeft | EventKind::HealthChanged => {
                message.split(' ').next().filter(|name| name.contains('/'))
            }
            EventKind::CertificateIssued
            | EventKind::CertificateRenewed
            | EventKind::CertificateFailed
            | EventKind::DnsMismatch => message
                .split_once(" for ")
                .and_then(|(_, rest)| rest.split(' ').next()),
            _ => None,
        };
        word.filter(|word| !word.is_empty())
    }

    /// The services a `service_stopped` event says the stop marked, the one the operator
    /// stopped first and then its dependents, read from its meta line; empty for any other
    /// event. Service names hold no `,`, space or `·`.
    pub fn stopped(event: &Event) -> Vec<&str> {
        if event.kind != EventKind::ServiceStopped {
            return Vec::new();
        }
        event
            .meta
            .as_deref()
            .and_then(|meta| meta.split(" · ").next())
            .and_then(|first| first.strip_prefix(STOPPED_PREFIX))
            .map(|services| services.split(", ").filter(|s| !s.is_empty()).collect())
            .unwrap_or_default()
    }
}

/// Addresses as a comma-separated list, or "none".
struct Addresses<'a>(&'a [IpAddr]);

impl fmt::Display for Addresses<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            return f.write_str("none");
        }
        for (i, address) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            address.fmt(f)?;
        }
        Ok(())
    }
}

/// How long a deployment took: whole seconds, or milliseconds under one.
struct Took(Duration);

impl fmt::Display for Took {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let rounded = if self.0 < Duration::from_secs(1) {
            Duration::from_millis(self.0.subsec_millis().into())
        } else {
            Duration::from_secs(self.0.as_secs())
        };
        humantime::format_duration(rounded).fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::secrets::SecretValue;
    use crate::store::{EventId, EventKind, Severity};

    async fn log() -> (TempDir, EventLog, broadcast::Receiver<UiEvent>) {
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).await.unwrap();
        let (tx, rx) = broadcast::channel(16);
        (dir, EventLog::new(store, tx), rx)
    }

    fn webhook_deploy(created_at: Timestamp) -> DeployEvents {
        DeployEvents {
            id: DeploymentId::from(7),
            stack: "notes".into(),
            source: DeploymentSource::Webhook,
            sha: Some("0f3c5e1a9d2b7c4e8f6a1b3d5c7e9f0a2b4c6d8e".into()),
            created_at,
            accepted_at: None,
            rollback_of: None,
        }
    }

    #[test]
    fn the_meta_holds_the_source_and_the_short_sha() {
        let event = webhook_deploy(Timestamp::now()).failed(None);
        assert_eq!(event.meta.as_deref(), Some("webhook · 0f3c5e1"));
    }

    #[test]
    fn success_is_timed_from_acceptance_not_from_queueing() {
        let now = Timestamp::now();
        let mut events = webhook_deploy(now - Duration::from_secs(600));
        events.on(DeploymentState::Validating, None, []);
        let succeeded = events.succeeded(events.accepted_at.unwrap() + Duration::from_secs(20));
        assert_eq!(succeeded.message, "Deployed notes in 20s");
    }

    #[test]
    fn success_without_acceptance_is_timed_from_creation() {
        let now = Timestamp::now();
        let events = webhook_deploy(now);
        let succeeded = events.succeeded(now + Duration::from_secs(90));
        assert_eq!(succeeded.message, "Deployed notes in 1m 30s");
    }

    /// `event` as the store returns it.
    fn stored(event: NewEvent) -> Event {
        Event {
            id: crate::store::EventId::from(1),
            at: Timestamp::now(),
            kind: event.kind,
            severity: event.severity,
            stack: event.stack,
            subject: event.subject,
            message: event.message,
            meta: event.meta,
        }
    }

    #[test]
    fn the_topic_of_a_service_event_is_its_service() {
        let generation = ServiceGeneration {
            stack: "notes".parse().unwrap(),
            service: "web".parse().unwrap(),
            generation: 3,
        };
        let service = ServiceEvents::from(&generation);
        let unhealthy = HealthChange {
            from: HealthStatus::Healthy,
            to: HealthStatus::Unhealthy,
            detail: "GET /healthz: 503 for 30s".into(),
        };
        let healthy = HealthChange {
            from: HealthStatus::Unhealthy,
            to: HealthStatus::Healthy,
            detail: "GET /healthz: 200".into(),
        };
        for event in [
            service.crash_loop_entered(5, Duration::from_secs(600)),
            service.crash_loop_left(),
            service.health_changed(&unhealthy).unwrap(),
            service.health_changed(&healthy).unwrap(),
            service.healthy_again(&healthy),
        ] {
            assert_eq!(EventTopic::of(&stored(event)), Some("notes/web"));
        }
        // A restart is not keyed by the notifier.
        let restarted = stored(service.started_past_hold(&["db".parse().unwrap()]));
        assert_eq!(EventTopic::of(&restarted), None);
    }

    /// ADR-0059 §6: the message carries the exit reason, OOM kills named; the meta is as before.
    #[test]
    fn a_restart_names_the_exit_reason() {
        use super::super::exits::MemoryLimit;
        use crate::runtime::ContainerState;
        use crate::stack::ByteSize;

        let generation = ServiceGeneration {
            stack: "notes".parse().unwrap(),
            service: "api".parse().unwrap(),
            generation: 2,
        };
        let service = ServiceEvents::from(&generation);
        let limit = MemoryLimit(Some(ByteSize::mebibytes(512)));
        for (reason, message) in [
            (
                ExitReason::Exit(ContainerState::Exited(Some(1))),
                "Restarted notes/api: exit 1",
            ),
            (
                ExitReason::OomKilled(limit),
                "Restarted notes/api: OOM-killed (limit 512MiB)",
            ),
            (
                ExitReason::AfterOomKill {
                    state: ContainerState::Exited(Some(0)),
                    limit: MemoryLimit(None),
                },
                "Restarted notes/api: exited 0 after an OOM kill (no memory limit)",
            ),
        ] {
            let event = service.restarted(&reason, 3);
            assert_eq!(event.kind, EventKind::ContainerRestarted);
            assert_eq!(event.severity, Severity::Warning);
            assert_eq!(event.message, message);
            assert_eq!(event.meta.as_deref(), Some("generation 2 · attempt 3"));
        }
    }

    #[test]
    fn the_topic_of_a_certificate_event_is_its_host() {
        let events = CertEvents::new("app.example.com", Some("notes"));
        let mismatch = DnsMismatch {
            host: "app.example.com".into(),
            observed: vec![],
            expected: vec!["203.0.113.7".parse().unwrap()],
        };
        for event in [
            events.issued(SystemTime::now(), false),
            events.issued(SystemTime::now(), true),
            events.failed(
                "order for app.example.com failed: rate limited",
                SystemTime::now(),
            ),
            events.dns_mismatch(&mismatch),
        ] {
            assert_eq!(EventTopic::of(&stored(event)), Some("app.example.com"));
        }
    }

    #[test]
    fn other_events_have_no_topic() {
        let started = stored(HosterEvents::started(&"0.3.0".parse().unwrap()));
        assert_eq!(EventTopic::of(&started), None);
        let deploy = stored(webhook_deploy(Timestamp::now()).failed(Some("for real")));
        assert_eq!(EventTopic::of(&deploy), None);
    }

    #[test]
    fn hoster_events_name_their_versions_and_link_to_the_system_page() {
        let started = HosterEvents::started(&"0.3.0".parse().unwrap());
        assert_eq!(started.kind, EventKind::HosterStarted);
        assert_eq!(started.message, "hoster v0.3.0 started");
        assert_eq!(started.meta.as_deref(), Some("v0.3.0"));
        assert_eq!(started.stack, None);
        assert_eq!(started.subject.as_deref(), Some("/system"));
        let (from, to) = ("0.2.0".parse().unwrap(), "0.3.0".parse().unwrap());
        let updated = HosterEvents::updated(&from, &to, None);
        assert_eq!(updated.message, "Updated hoster to v0.3.0");
        assert_eq!(updated.meta.as_deref(), Some("v0.2.0 → v0.3.0"));
        let by = Operator::from("octocat");
        let updated = HosterEvents::updated(&from, &to, Some(&by));
        assert_eq!(
            updated.meta.as_deref(),
            Some("v0.2.0 → v0.3.0 · by @octocat")
        );
        let rolled_back = HosterEvents::rolled_back(&to, &from);
        assert_eq!(rolled_back.severity, Severity::Warning);
        assert_eq!(rolled_back.message, "Rolled hoster back to v0.2.0");
        assert_eq!(rolled_back.meta.as_deref(), Some("v0.3.0 → v0.2.0"));
    }

    #[test]
    fn a_failed_notification_is_a_warning_with_the_reason_linking_to_its_settings() {
        let reason = "Resend answered 403 Forbidden (validation_error): domain not verified";
        let failed = NotificationEvents::failed(reason);
        assert_eq!(failed.kind, EventKind::NotificationFailed);
        assert_eq!(failed.severity, Severity::Warning);
        assert_eq!(failed.stack, None);
        assert_eq!(failed.subject.as_deref(), Some("/settings/notifications"));
        assert_eq!(failed.meta.as_deref(), Some(reason));
    }

    #[test]
    fn removal_events_link_to_the_stack_history_not_its_gone_page() {
        let by = Operator::from("octocat");
        let events = OperatorEvents::new("notes", Some(&by));
        for event in [
            events.removed(false, &[]),
            events.removed(true, &["notes_data".into()]),
            events.volumes_deleted(&["notes_data".into()]).unwrap(),
        ] {
            assert_eq!(event.kind, EventKind::StackRemoved);
            assert_eq!(event.subject.as_deref(), Some("/activity?stack=notes"));
        }
    }

    #[test]
    fn an_operator_reads_as_a_github_handle() {
        assert_eq!(Operator::from("octocat").to_string(), "@octocat");
    }

    #[test]
    fn registry_events_name_the_host_and_belong_to_no_stack() {
        let by = Operator::from("octocat");
        let set = RegistryEvents::new("ghcr.io", Some(&by)).set(false);
        assert_eq!(set.kind, EventKind::SecretSet);
        assert_eq!(set.message, "Set the registry credential for ghcr.io");
        assert_eq!(set.stack, None);
        assert_eq!(set.subject.as_deref(), Some("/settings/registries"));
        assert_eq!(set.meta.as_deref(), Some("scope registry · by @octocat"));
        let replaced = RegistryEvents::new("ghcr.io", None).set(true);
        assert_eq!(
            replaced.message,
            "Replaced the registry credential for ghcr.io"
        );
        assert_eq!(replaced.meta.as_deref(), Some("scope registry"));
        let deleted = RegistryEvents::new("ghcr.io", Some(&by)).deleted();
        assert_eq!(deleted.kind, EventKind::SecretDeleted);
        assert_eq!(
            deleted.message,
            "Deleted the registry credential for ghcr.io"
        );
    }

    #[tokio::test]
    async fn recorded_events_are_stored_then_announced() {
        let (_dir, log, mut rx) = log().await;
        log.record(
            NewEvent::new(EventKind::StackApplied, Severity::Info, "applied notes").stack("notes"),
        )
        .await;
        let UiEvent::Event(announced) = rx.try_recv().unwrap() else {
            panic!("not an event");
        };
        assert_eq!(announced.kind, EventKind::StackApplied);
        let page = log.page(&EventQuery::default()).await.unwrap();
        assert_eq!(page.events, [announced]);
    }

    #[tokio::test]
    async fn a_failed_write_is_not_announced_and_does_not_fail_the_caller() {
        let (_dir, log, mut rx) = log().await;
        log.store.close().await;
        log.record(NewEvent::new(
            EventKind::HosterStarted,
            Severity::Info,
            "started",
        ))
        .await;
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn retention_prunes_at_startup_and_stops_on_cancel() {
        let (_dir, log, _rx) = log().await;
        let old = NewEvent::new(EventKind::HosterStarted, Severity::Info, "long ago");
        let day = Duration::from_secs(24 * 60 * 60);
        let now = Timestamp::now();
        log.store
            .record_event_at(&old, now - EventLog::RETENTION - day)
            .await
            .unwrap();
        let kept = log
            .store
            .record_event_at(&old, now - EventLog::RETENTION + day)
            .await
            .unwrap();

        let cancel = CancellationToken::new();
        let task = tokio::spawn(log.clone().run_retention(cancel.clone()));
        let pruned = async {
            loop {
                let page = log.page(&EventQuery::default()).await.unwrap();
                if page.events.len() == 1 {
                    return page.events;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let events = tokio::time::timeout(Duration::from_secs(5), pruned)
            .await
            .expect("the startup sweep prunes the old event");
        assert_eq!(events, [kept]);
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("cancel stops the retention task")
            .unwrap();
    }

    fn db() -> ServiceGeneration {
        ServiceGeneration {
            stack: "shop".parse().unwrap(),
            service: "db".parse().unwrap(),
            generation: 7,
        }
    }

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|&arg| arg.to_owned()).collect()
    }

    #[test]
    fn an_opened_terminal_names_who_where_as_whom_and_the_command() {
        let generation = db();
        let by = Operator::from("lhelge");
        let events = TerminalEvents::new(&generation, "a1b2c3d4", Some(&by));
        let event = events.opened(
            "hoster-shop-db-g7",
            Some("postgres"),
            &argv(&["bash"]),
            &Redactor::default(),
        );
        assert_eq!(event.kind, EventKind::TerminalOpened);
        assert_eq!(event.severity, Severity::Info);
        assert_eq!(event.stack.as_deref(), Some("shop"));
        assert_eq!(event.subject.as_deref(), Some("/stacks/shop"));
        assert_eq!(
            event.message,
            "@lhelge opened a terminal in db (g7) as postgres: bash"
        );
        assert_eq!(event.meta.as_deref(), Some("a1b2c3d4 · hoster-shop-db-g7"));

        // The container's own user, and a command whose arguments need quoting.
        let event = events.opened(
            "hoster-shop-db-g7",
            None,
            &argv(&["psql", "-c", "select 1", ""]),
            &Redactor::default(),
        );
        assert_eq!(
            event.message,
            r#"@lhelge opened a terminal in db (g7): psql -c "select 1" """#
        );
    }

    #[test]
    fn the_command_of_a_terminal_is_redacted_for_the_stacks_secrets() {
        let generation = db();
        let by = Operator::from("lhelge");
        let secrets = [
            SecretValue::from("hunter22"),
            SecretValue::from("pw\"1"),
            SecretValue::from("abc"),
        ];
        let redactor = Redactor::default().redacting(&secrets);
        let event = TerminalEvents::new(&generation, "a1b2c3d4", Some(&by)).opened(
            "hoster-shop-db-g7",
            Some("postgres"),
            &argv(&[
                "psql",
                "postgres://app:hunter22@db/app",
                "--password=pw\"1",
                "abc",
            ]),
            &redactor,
        );
        // Each argument is redacted before it is quoted, so a secret that needs escaping is
        // still found; one under four characters is not redacted.
        assert_eq!(
            event.message,
            "@lhelge opened a terminal in db (g7) as postgres: \
             psql postgres://app:<redacted>@db/app --password=<redacted> abc"
        );
        assert!(!event.message.contains("hunter22"));
    }

    #[test]
    fn a_closed_terminal_says_how_long_it_ran_and_why_it_ended() {
        let generation = db();
        let by = Operator::from("lhelge");
        let events = TerminalEvents::new(&generation, "a1b2c3d4", Some(&by));
        let after = Duration::from_millis(12 * 60_000 + 4_700);
        let none = Redactor::default();

        let exited = events.closed(after, Some(0), &TerminalCloseReason::Exited, &none);
        assert_eq!(exited.kind, EventKind::TerminalClosed);
        assert_eq!(exited.severity, Severity::Info);
        assert_eq!(exited.stack.as_deref(), Some("shop"));
        assert_eq!(exited.subject.as_deref(), Some("/stacks/shop"));
        assert_eq!(
            exited.message,
            "Terminal in db (g7) closed after 12m 4s: exited 0"
        );
        assert_eq!(
            exited.meta.as_deref(),
            Some("a1b2c3d4 · exit 0 · exited · by @lhelge")
        );

        let hung_up = events.closed(after, Some(129), &TerminalCloseReason::Disconnected, &none);
        assert_eq!(
            hung_up.message,
            "Terminal in db (g7) closed after 12m 4s: disconnected"
        );
        assert_eq!(
            hung_up.meta.as_deref(),
            Some("a1b2c3d4 · exit 129 · disconnected · by @lhelge")
        );

        let replaced = events.closed(
            Duration::from_millis(300),
            None,
            &TerminalCloseReason::ReplacedBy { generation: 8 },
            &none,
        );
        assert_eq!(
            replaced.message,
            "Terminal in db (g7) closed after 0s: replaced by g8"
        );
        assert_eq!(
            replaced.meta.as_deref(),
            Some("a1b2c3d4 · replaced by g8 · by @lhelge")
        );
    }

    #[test]
    fn an_error_reason_is_redacted_like_the_command() {
        let generation = db();
        let secrets = [SecretValue::from("hunter22")];
        let redactor = Redactor::default().redacting(&secrets);
        let failed = TerminalEvents::new(&generation, "a1b2c3d4", None).closed(
            Duration::from_secs(2),
            None,
            &TerminalCloseReason::Error("cannot run psql postgres://app:hunter22@db".into()),
            &redactor,
        );
        assert_eq!(failed.severity, Severity::Warning);
        assert_eq!(
            failed.message,
            "Terminal in db (g7) closed after 2s: error: cannot run psql postgres://app:<redacted>@db"
        );
        assert_eq!(
            failed.meta.as_deref(),
            Some("a1b2c3d4 · error: cannot run psql postgres://app:<redacted>@db")
        );
    }

    #[test]
    fn the_startup_sweeps_close_names_no_one_and_is_a_warning() {
        let generation = db();
        let swept = TerminalEvents::new(&generation, "a1b2c3d4", None).closed(
            Duration::from_secs(3_725),
            Some(129),
            &TerminalCloseReason::HosterRestarted,
            &Redactor::default(),
        );
        assert_eq!(swept.severity, Severity::Warning);
        assert_eq!(
            swept.message,
            "Terminal in db (g7) closed after 1h 2m 5s: hoster restarted"
        );
        assert_eq!(
            swept.meta.as_deref(),
            Some("a1b2c3d4 · exit 129 · hoster restarted")
        );
    }

    #[test]
    fn close_reasons_read_as_the_adr_writes_them_and_only_errors_and_restarts_warn() {
        use TerminalCloseReason as R;
        let reasons = [
            (R::Exited, "exited", Severity::Info),
            (R::Disconnected, "disconnected", Severity::Info),
            (
                R::EndedFromSystemPage,
                "ended from the System page",
                Severity::Info,
            ),
            (R::ContainerStopped, "container stopped", Severity::Info),
            (
                R::ReplacedBy { generation: 8 },
                "replaced by g8",
                Severity::Info,
            ),
            (R::Idle, "idle", Severity::Info),
            (R::SignedOut, "signed out", Severity::Info),
            (R::HosterStopping, "hoster stopping", Severity::Info),
            (R::HosterRestarted, "hoster restarted", Severity::Warning),
            (
                R::Error("no first frame within 10s".into()),
                "error: no first frame within 10s",
                Severity::Warning,
            ),
        ];
        let generation = db();
        let events = TerminalEvents::new(&generation, "a1b2c3d4", None);
        for (reason, text, severity) in reasons {
            assert_eq!(reason.to_string(), text);
            let event = events.closed(Duration::from_secs(1), None, &reason, &Redactor::default());
            assert_eq!(event.severity, severity, "{text}");
            assert!(event.message.ends_with(&format!(": {text}")), "{text}");
        }
    }

    #[test]
    fn file_transfers_name_the_path_size_and_container() {
        let generation = db();
        let by = Operator::from("lhelge");
        let files = FileEvents::new(&generation, "hoster-shop-db-g7", Some(&by));
        let size = 1_288_490_189; // 1.2 GiB
        let down = files.downloaded("/tmp/b3.dump", size);
        assert_eq!(down.kind, EventKind::FileDownloaded);
        assert_eq!(down.severity, Severity::Info);
        assert_eq!(down.stack.as_deref(), Some("shop"));
        assert_eq!(down.subject.as_deref(), Some("/stacks/shop"));
        assert_eq!(
            down.message,
            "@lhelge downloaded /tmp/b3.dump (1.2 GiB) from db (g7)"
        );
        assert_eq!(
            down.meta.as_deref(),
            Some("1288490189 bytes · hoster-shop-db-g7")
        );

        let up = files.uploaded("/var/lib/postgresql/b3.dump", 2_560);
        assert_eq!(up.kind, EventKind::FileUploaded);
        assert_eq!(up.severity, Severity::Info);
        assert_eq!(
            up.message,
            "@lhelge uploaded /var/lib/postgresql/b3.dump (2.5 KiB) to db (g7)"
        );

        let anonymous = FileEvents::new(&generation, "hoster-shop-db-g7", None);
        assert_eq!(
            anonymous.uploaded("/tmp/a", 12).message,
            "Uploaded /tmp/a (12 B) to db (g7)"
        );
    }

    #[test]
    fn file_sizes_pick_their_unit() {
        for (bytes, text) in [
            (0, "0 B"),
            (1023, "1023 B"),
            (1024, "1.0 KiB"),
            (5 * 1024 * 1024, "5.0 MiB"),
            (4 * 1024 * 1024 * 1024, "4.0 GiB"),
            (3 * 1024_u64.pow(4), "3072.0 GiB"),
        ] {
            assert_eq!(FileSize(bytes).to_string(), text);
        }
    }

    fn recorded(event: NewEvent) -> Event {
        Event {
            id: EventId::from(1),
            at: Timestamp::from_millis(0),
            kind: event.kind,
            severity: event.severity,
            stack: event.stack,
            subject: event.subject,
            message: event.message,
            meta: event.meta,
        }
    }

    #[test]
    fn a_stop_names_the_operator_and_lists_every_service_it_marked() {
        let by = Operator::from("octocat");
        let events = OperatorEvents::new("shop", Some(&by));
        let stopped = events.service_stopped("db", &["api".into(), "worker".into()]);
        assert_eq!(stopped.kind, EventKind::ServiceStopped);
        assert_eq!(stopped.severity, Severity::Info);
        assert_eq!(stopped.stack.as_deref(), Some("shop"));
        assert_eq!(stopped.subject.as_deref(), Some("/stacks/shop"));
        assert_eq!(
            stopped.message,
            "Stopped db of shop and its dependents api, worker"
        );
        assert_eq!(
            stopped.meta.as_deref(),
            Some("stopped db, api, worker · by @octocat")
        );
        assert_eq!(
            EventTopic::stopped(&recorded(stopped)),
            ["db", "api", "worker"]
        );

        let alone = OperatorEvents::new("shop", None).service_stopped("db", &[]);
        assert_eq!(alone.message, "Stopped db of shop");
        assert_eq!(alone.meta.as_deref(), Some("stopped db"));
        assert_eq!(EventTopic::stopped(&recorded(alone)), ["db"]);
        // Only a stop event lists stopped services.
        let applied = NewEvent::new(EventKind::StackApplied, Severity::Info, "x")
            .meta("stopped db · by @octocat");
        assert!(EventTopic::stopped(&recorded(applied)).is_empty());
    }

    #[test]
    fn start_and_restart_report_their_check_and_warn_when_it_did_not_pass() {
        let by = Operator::from("octocat");
        let events = OperatorEvents::new("shop", Some(&by));
        let started = events.service_started("api", None);
        assert_eq!(started.kind, EventKind::ServiceStarted);
        assert_eq!(started.severity, Severity::Info);
        assert_eq!(started.message, "Started api of shop; its check passed");
        assert_eq!(started.meta.as_deref(), Some("check passed · by @octocat"));
        assert_eq!(started.subject.as_deref(), Some("/stacks/shop"));
        let restarted = events.service_restarted("api", Some("exit 1 from pg_isready"));
        assert_eq!(restarted.kind, EventKind::ServiceRestarted);
        assert_eq!(restarted.severity, Severity::Warning);
        assert_eq!(
            restarted.message,
            "Restarted api of shop, but its check did not pass: exit 1 from pg_isready"
        );
        assert_eq!(
            restarted.meta.as_deref(),
            Some("check failed · by @octocat")
        );
        // Neither is a crash-loop or health topic.
        assert_eq!(EventTopic::of(&recorded(restarted)), None);
    }

    #[test]
    fn a_deleted_volume_is_a_warning_naming_it() {
        let by = Operator::from("octocat");
        let deleted = OperatorEvents::new("shop", Some(&by)).volume_deleted("hoster-shop-pgdata");
        assert_eq!(deleted.kind, EventKind::VolumeDeleted);
        assert_eq!(deleted.severity, Severity::Warning);
        assert_eq!(
            deleted.message,
            "Deleted the volume hoster-shop-pgdata of shop"
        );
        assert_eq!(
            deleted.meta.as_deref(),
            Some("volume hoster-shop-pgdata · by @octocat")
        );
        assert_eq!(deleted.subject.as_deref(), Some("/stacks/shop"));
    }

    #[test]
    fn the_stopped_reminder_is_a_warning_naming_who_stopped_it() {
        let mut mark = StoppedService {
            stack: "shop".into(),
            service: "api".into(),
            stopped_at: Timestamp::from_millis(0),
            stopped_by: Some("octocat".into()),
            reminded_at: None,
        };
        let reminder = StoppedEvents::still_stopped(&mark);
        assert_eq!(reminder.kind, EventKind::ServiceStillStopped);
        assert_eq!(reminder.severity, Severity::Warning);
        assert_eq!(reminder.stack.as_deref(), Some("shop"));
        assert_eq!(reminder.subject.as_deref(), Some("/stacks/shop"));
        assert_eq!(
            reminder.message,
            "shop: api has been stopped for 24 hours (stopped by @octocat)"
        );
        assert_eq!(reminder.meta.as_deref(), Some("by @octocat"));
        mark.stopped_by = None;
        let reminder = StoppedEvents::still_stopped(&mark);
        assert_eq!(reminder.message, "shop: api has been stopped for 24 hours");
        assert_eq!(reminder.meta, None);
    }
}
