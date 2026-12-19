//! The operator's controls of one service (ADR-0077, architecture §5.6): Stop until Start,
//! Start, and Restart in place.
//!
//! - **Stop** ([`Orchestrator::stop_service`]) marks the service and every deployed service
//!   that depends on it, transitively (ADR-0077 §2), stopped in the store with one
//!   `service_stopped` event, **before** it touches a container: a crash from there on is
//!   finished by the reconciler, never undone (§5.4). Then their routes answer a plain 503 and
//!   their current containers are stopped, dependents first, each with its service's
//!   `stop_timeout`, and kept, exited. Their reconciler and monitor state is forgotten without
//!   an event: an open crash loop or unhealthy state just ends.
//! - **Start** ([`Orchestrator::start_service`]) is refused while a dependency of the service is
//!   stopped. Otherwise it deletes the mark of that one service, starts its current container,
//!   probes it within its `start_period` while its routes keep the stopped 503, then serves it
//!   whether the check passed or not, and records one `service_started` event with the
//!   outcome. A failed check is reported and nothing rolls back (§3).
//! - **Restart** ([`Orchestrator::restart_service`]) is refused for a stopped service (Start
//!   is the action for it). Otherwise it puts the service in its gap (503 with `Retry-After`),
//!   stops its current container with its `stop_timeout` and starts the same container again,
//!   probes it within its `start_period`, and ends the gap whether the check passed or not
//!   (§4). It is no crash: no restart record, no crash-loop count; the backoff and the
//!   monitor status are reset as by any (re)start, and the monitor leaves the service alone
//!   until the Restart ends. Dependents are not touched. One `service_restarted` event
//!   carries the outcome.
//!
//! Each runs to its end once begun, even when its caller goes away
//! ([`Orchestrator::to_completion`]). All three hold the stack's slot as a reconcile pass does ([`Orchestrator::action_claim`], §5),
//! and take dependencies, `stop_timeout` and checks from the last committed deployment's
//! revision, as the reconciler does. [`Orchestrator::stop_dependents`] and
//! [`Orchestrator::stopped_dependencies`] answer the UI's questions before it asks for either.
//!
//! What else leaves a stopped service alone lives with it: the reconciler's pass
//! (`reconcile`), the health monitor (`monitor`), the routes' stopped overlay (`routes`) and
//! [`Orchestrator::status`].

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use tracing::Instrument;

use super::event_log::OperatorEvents;
use super::{Operator, Orchestrator, OrchestratorError, Result, UiEvent};
use crate::health::{Check, Probes};
use crate::runtime::{ContainerId, ContainerInfo, ContainerRuntime, ServiceGeneration};
use crate::stack::{DEFAULT_STOP_TIMEOUT, Name, Stack};
use crate::store::ServicePointer;

/// The reply to [`Orchestrator::stop_service`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StopOutcome {
    /// The services this call stopped: the one asked for first (unless it was stopped
    /// already), then the services depending on it that were not stopped yet, in dependency
    /// order. Empty when every one of them was stopped already: nothing was done.
    pub stopped: Vec<String>,
}

/// Whether a started (or restarted) service's health check passed within its `start_period`:
/// what [`Orchestrator::start_service`] and [`Orchestrator::restart_service`] report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    Passed,
    /// It did not pass, and why. Nothing was rolled back: the service runs, routed, and is left
    /// to the monitor and the reconciler (ADR-0077 §3).
    Failed(String),
}

impl CheckOutcome {
    /// Why the check did not pass, if it did not.
    pub fn failure(&self) -> Option<&str> {
        match self {
            Self::Passed => None,
            Self::Failed(reason) => Some(reason),
        }
    }
}

/// `its check passed`, or `its check did not pass: <why>`.
impl fmt::Display for CheckOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Passed => f.write_str("its check passed"),
            Self::Failed(reason) => write!(f, "its check did not pass: {reason}"),
        }
    }
}

/// The reply to [`Orchestrator::start_service`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartOutcome {
    /// The service was not stopped; nothing changed.
    NotStopped,
    /// The service's mark is gone and its container was started, with its check's outcome.
    Started(CheckOutcome),
}

/// One service of a stack an action is about, with what the action reads of its stack: the
/// committed definition, the pointers and the stopped marks, read with the slot held.
struct Subject {
    stack: Name,
    service: Name,
    definition: Arc<Stack>,
    pointers: Vec<ServicePointer>,
    marked: BTreeSet<Name>,
}

impl Subject {
    fn pointer(&self, service: &Name) -> Option<&ServicePointer> {
        self.pointers.iter().find(|p| p.service == service.as_ref())
    }

    /// The deployed services depending on this one, transitively, that are not stopped yet:
    /// what a Stop takes along, in dependency order.
    fn dependents(&self) -> Vec<Name> {
        let mut dependents: Vec<Name> = self
            .definition
            .services
            .keys()
            .filter(|s| {
                self.definition
                    .transitive_dependencies(s)
                    .contains(&self.service)
            })
            .filter(|s| self.pointer(s).is_some() && !self.marked.contains(*s))
            .cloned()
            .collect();
        self.definition
            .sort_in_dependency_order(&mut dependents, |s| s);
        dependents
    }

    /// The services this one depends on, transitively, that are stopped: what holds its Start
    /// back, in the order to start them.
    fn stopped_dependencies(&self) -> Vec<Name> {
        let mut stopped: Vec<Name> = self
            .definition
            .transitive_dependencies(&self.service)
            .into_iter()
            .filter(|s| self.marked.contains(*s))
            .cloned()
            .collect();
        self.definition
            .sort_in_dependency_order(&mut stopped, |s| s);
        stopped
    }

    /// `service`'s current generation.
    fn key(&self, service: &Name, generation: u32) -> ServiceGeneration {
        ServiceGeneration {
            stack: self.stack.clone(),
            service: service.clone(),
            generation,
        }
    }
}

impl<R: ContainerRuntime> Orchestrator<R> {
    /// Stops `stack`'s `service` until Start, and with it every deployed service that depends
    /// on it, transitively (ADR-0077 §1, §2; see the module docs). Services stopped already are
    /// left as they are, so the call is idempotent; the outcome says what this call stopped.
    ///
    /// Refused with [`OrchestratorError::StackBusy`] while a deployment of the stack is active
    /// or queued, and with [`OrchestratorError::Removing`] while it is being removed;
    /// [`OrchestratorError::UnknownStack`], [`OrchestratorError::UnknownService`] and
    /// [`OrchestratorError::NotDeployed`] when there is nothing to stop. A container that
    /// cannot be stopped is a runtime error after the others were tried: the marks stand, and
    /// the reconciler's next pass stops it.
    #[tracing::instrument(skip(self))]
    pub async fn stop_service(self: &Arc<Self>, stack: &str, service: &str) -> Result<StopOutcome> {
        self.stop_service_by(stack, service, None).await
    }

    /// [`stop_service`](Self::stop_service), recorded as done by `by`.
    pub(super) async fn stop_service_by(
        self: &Arc<Self>,
        stack: &str,
        service: &str,
        by: Option<&Operator>,
    ) -> Result<StopOutcome> {
        let (this, stack, service, by) = (
            Arc::clone(self),
            stack.to_owned(),
            service.to_owned(),
            by.cloned(),
        );
        Self::to_completion(
            async move { this.stop_service_now(&stack, &service, by.as_ref()).await },
        )
        .await
    }

    /// [`stop_service_by`](Self::stop_service_by), cancelled with the caller's future.
    async fn stop_service_now(
        self: &Arc<Self>,
        stack: &str,
        service: &str,
        by: Option<&Operator>,
    ) -> Result<StopOutcome> {
        self.known_stack(stack).await?;
        let _claim = self.action_claim(stack).await?;
        let subject = self.subject(stack, service).await?;
        let services: Vec<Name> = (!subject.marked.contains(&subject.service))
            .then(|| subject.service.clone())
            .into_iter()
            .chain(subject.dependents())
            .collect();
        let Some((first, dependents)) = services.split_first() else {
            tracing::info!(stack, service, "already stopped, with its dependents");
            return Ok(StopOutcome::default());
        };
        let names: Vec<String> = services.iter().map(ToString::to_string).collect();
        let event = OperatorEvents::new(stack, by).service_stopped(
            first.as_ref(),
            &dependents
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
        );
        // The marks come first: from here on a crash is finished by the reconciler.
        let recorded = self
            .store
            .mark_stopped_recorded(stack, &names, by.map(AsRef::as_ref), &event)
            .await?;
        self.events.announce(recorded);
        // Forgotten before any container stops, so no probe result or restart lands on them;
        // a monitor pass already probing reads the marks again before it records a result.
        for service in &services {
            if let Some(pointer) = subject.pointer(service) {
                self.forget_service(&subject.key(service, pointer.generation));
            }
        }
        self.lock().routes.stop(&subject.stack, &services);
        tracing::info!(stack, services = ?names, "stopping services until Start");

        let containers = self.runtime.list_managed().await?;
        let current: Vec<(ServiceGeneration, ContainerInfo)> = services
            .iter()
            .filter_map(|s| {
                let key = subject.key(s, subject.pointer(s)?.generation);
                let container = containers
                    .iter()
                    .find(|c| ServiceGeneration::try_from(*c).as_ref() == Ok(&key))?;
                Some((key, container.clone()))
            })
            .collect();
        let failed = self.stop_current(&subject.definition, current).await;
        for service in &services {
            self.emit(UiEvent::Service {
                stack: stack.to_owned(),
                service: service.to_string(),
            });
        }
        if let Some(err) = failed.into_iter().next() {
            return Err(err);
        }
        Ok(StopOutcome { stopped: names })
    }

    /// Starts `stack`'s stopped `service` again (ADR-0077 §2, §3; see the module docs): its
    /// current container, health-checked within its `start_period`. Its dependents stay
    /// stopped. A service that is not stopped is left alone ([`StartOutcome::NotStopped`]).
    ///
    /// Refused, with nothing changed, with [`OrchestratorError::DependencyStopped`] while a
    /// dependency of the service is stopped, and with [`OrchestratorError::NoContainer`] when
    /// its current generation has no container; otherwise as
    /// [`stop_service`](Self::stop_service). A check that does not pass is an outcome, not an
    /// error.
    #[tracing::instrument(skip(self))]
    pub async fn start_service(
        self: &Arc<Self>,
        stack: &str,
        service: &str,
    ) -> Result<StartOutcome> {
        self.start_service_by(stack, service, None).await
    }

    /// [`start_service`](Self::start_service), recorded as done by `by`.
    pub(super) async fn start_service_by(
        self: &Arc<Self>,
        stack: &str,
        service: &str,
        by: Option<&Operator>,
    ) -> Result<StartOutcome> {
        let (this, stack, service, by) = (
            Arc::clone(self),
            stack.to_owned(),
            service.to_owned(),
            by.cloned(),
        );
        Self::to_completion(
            async move { this.start_service_now(&stack, &service, by.as_ref()).await },
        )
        .await
    }

    /// [`start_service_by`](Self::start_service_by), cancelled with the caller's future.
    async fn start_service_now(
        self: &Arc<Self>,
        stack: &str,
        service: &str,
        by: Option<&Operator>,
    ) -> Result<StartOutcome> {
        self.known_stack(stack).await?;
        let _claim = self.action_claim(stack).await?;
        let subject = self.subject(stack, service).await?;
        if !subject.marked.contains(&subject.service) {
            return Ok(StartOutcome::NotStopped);
        }
        let stopped = subject.stopped_dependencies();
        if !stopped.is_empty() {
            return Err(OrchestratorError::DependencyStopped {
                service: service.to_owned(),
                stopped: stopped.iter().map(ToString::to_string).collect(),
            });
        }
        let pointer = subject
            .pointer(&subject.service)
            .expect("the subject has a pointer");
        let key = subject.key(&subject.service, pointer.generation);
        let container = self.current_container(&key).await?;

        // The mark goes first: a crash from here on leaves the service to the reconciler.
        self.store.clear_stopped(stack, service).await?;
        self.forget_service(&key);
        tracing::info!(stack, service, container = %container.name, "starting a stopped service");
        self.before_start(&container.id).await;
        let outcome = match self.runtime.start(&container.id).await {
            Ok(()) => {
                self.follow_logs(&container.id);
                let check =
                    self.check_for(&subject.definition.services[&key.service], &pointer.ports);
                match check {
                    Ok(check) => self.probe_started(&key, &container.id, check).await,
                    Err(err) => CheckOutcome::Failed(err.to_string()),
                }
            }
            Err(err) => CheckOutcome::Failed(format!("cannot start {}: {err}", container.name)),
        };
        // Routed again, passed or not: a failed check is reported, not rolled back.
        self.lock().routes.start(&subject.stack, &subject.service);
        match &outcome {
            CheckOutcome::Passed => tracing::info!(stack, service, "started; its check passed"),
            CheckOutcome::Failed(reason) => {
                tracing::warn!(
                    stack,
                    service,
                    reason,
                    "started, but its check did not pass"
                );
            }
        }
        self.events
            .record(OperatorEvents::new(stack, by).service_started(service, outcome.failure()))
            .await;
        self.emit(UiEvent::Service {
            stack: stack.to_owned(),
            service: service.to_owned(),
        });
        Ok(StartOutcome::Started(outcome))
    }

    /// Restarts `stack`'s `service` in place (ADR-0077 §4; see the module docs): the same
    /// container of the same generation is stopped with the service's `stop_timeout` and
    /// started again, while its routes answer 503 with `Retry-After`, then health-checked
    /// within its `start_period`. Returns the check's outcome; one that did not pass is
    /// reported, not rolled back, and the gap ends all the same.
    ///
    /// Refused, with nothing changed, with [`OrchestratorError::ServiceStopped`] for a stopped
    /// service and with [`OrchestratorError::NoContainer`] when its current generation has no
    /// container; otherwise as [`stop_service`](Self::stop_service). A container that will not
    /// stop is a runtime error, after the gap ended; one that will not start again is a check
    /// that did not pass.
    #[tracing::instrument(skip(self))]
    pub async fn restart_service(
        self: &Arc<Self>,
        stack: &str,
        service: &str,
    ) -> Result<CheckOutcome> {
        self.restart_service_by(stack, service, None).await
    }

    /// [`restart_service`](Self::restart_service), recorded as done by `by`.
    pub(super) async fn restart_service_by(
        self: &Arc<Self>,
        stack: &str,
        service: &str,
        by: Option<&Operator>,
    ) -> Result<CheckOutcome> {
        let (this, stack, service, by) = (
            Arc::clone(self),
            stack.to_owned(),
            service.to_owned(),
            by.cloned(),
        );
        Self::to_completion(async move {
            this.restart_service_now(&stack, &service, by.as_ref())
                .await
        })
        .await
    }

    /// [`restart_service_by`](Self::restart_service_by), cancelled with the caller's future.
    async fn restart_service_now(
        self: &Arc<Self>,
        stack: &str,
        service: &str,
        by: Option<&Operator>,
    ) -> Result<CheckOutcome> {
        self.known_stack(stack).await?;
        let claim = self.action_claim(stack).await?;
        let subject = self.subject(stack, service).await?;
        if subject.marked.contains(&subject.service) {
            return Err(OrchestratorError::ServiceStopped {
                service: service.to_owned(),
            });
        }
        let pointer = subject
            .pointer(&subject.service)
            .expect("the subject has a pointer");
        let key = subject.key(&subject.service, pointer.generation);
        let container = self.current_container(&key).await?;
        let definition = &subject.definition.services[&key.service];

        // The monitor leaves the service alone from here on, so a probe of the stopped
        // container is no failure; the routes answer as in a stop-first gap.
        claim.restarting(&key.service);
        self.lock()
            .routes
            .open_gap(&subject.stack, &subject.service);
        tracing::info!(stack, service, container = %container.name, "restarting a service in place");
        if container.state.is_running()
            && let Err(err) = self
                .runtime
                .stop(&container.id, definition.stop_timeout)
                .await
        {
            tracing::warn!(
                stack, service, container = %container.name, %err,
                "cannot stop the container to restart it"
            );
            self.lock()
                .routes
                .close_gap(&subject.stack, &subject.service);
            return Err(err.into());
        }
        self.before_start(&container.id).await;
        let outcome = match self.runtime.start(&container.id).await {
            Ok(()) => {
                self.follow_logs(&container.id);
                // A (re)start, not a crash: the backoff and the status start again, and nothing
                // counts toward a crash loop (ADR-0056, ADR-0077 §4).
                let now = tokio::time::Instant::now();
                self.reset_backoff(&key, now);
                self.restarted(&key, now);
                match self.check_for(definition, &pointer.ports) {
                    Ok(check) => self.probe_started(&key, &container.id, check).await,
                    Err(err) => CheckOutcome::Failed(err.to_string()),
                }
            }
            Err(err) => CheckOutcome::Failed(format!("cannot start {}: {err}", container.name)),
        };
        // Served again, passed or not: a 503 with `Retry-After` must not last.
        self.lock()
            .routes
            .close_gap(&subject.stack, &subject.service);
        match &outcome {
            CheckOutcome::Passed => tracing::info!(stack, service, "restarted; its check passed"),
            CheckOutcome::Failed(reason) => {
                tracing::warn!(
                    stack,
                    service,
                    reason,
                    "restarted, but its check did not pass"
                );
            }
        }
        self.events
            .record(OperatorEvents::new(stack, by).service_restarted(service, outcome.failure()))
            .await;
        self.emit(UiEvent::Service {
            stack: stack.to_owned(),
            service: service.to_owned(),
        });
        Ok(outcome)
    }

    /// Runs an operator's action to its end even when the caller's future is dropped (the
    /// browser went away, so axum dropped the handler): a Stop, Start or Restart cancelled
    /// half-way would leave marks without stopped containers, a stopped overlay or a gap's 503
    /// with `Retry-After` with nothing to end it, or a container stopped for the reconciler to
    /// count as a crash. A panic in the action is the caller's panic.
    pub(super) async fn to_completion<T: Send + 'static>(
        action: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        match tokio::spawn(action.in_current_span()).await {
            Ok(result) => result,
            Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
            // Only a runtime shutting down cancels the task; nothing waits for the answer then.
            Err(err) => Err(OrchestratorError::Cancelled(err.to_string())),
        }
    }

    /// The deployed services that depend on `stack`'s `service`, transitively, and are not
    /// stopped yet, in dependency order: what [`stop_service`](Self::stop_service) would stop
    /// along with it, for the confirmation to name. Errors as `stop_service` does for an
    /// unknown or never-deployed service.
    pub async fn stop_dependents(&self, stack: &str, service: &str) -> Result<Vec<String>> {
        self.known_stack(stack).await?;
        let subject = self.subject(stack, service).await?;
        Ok(subject
            .dependents()
            .iter()
            .map(ToString::to_string)
            .collect())
    }

    /// The stopped services `stack`'s `service` depends on, transitively, in the order to start
    /// them: empty when [`start_service`](Self::start_service) may start it, otherwise what its
    /// [`OrchestratorError::DependencyStopped`] would name.
    pub async fn stopped_dependencies(&self, stack: &str, service: &str) -> Result<Vec<String>> {
        self.known_stack(stack).await?;
        let subject = self.subject(stack, service).await?;
        Ok(subject
            .stopped_dependencies()
            .iter()
            .map(ToString::to_string)
            .collect())
    }

    /// The services of `stack` the operator stopped: those with a stopped mark (ADR-0077 §1).
    pub(super) async fn marked(&self, stack: &str) -> Result<BTreeSet<Name>> {
        Ok(self
            .store
            .stopped_services(stack)
            .await?
            .into_iter()
            .filter_map(|mark| mark.service.parse().ok())
            .collect())
    }

    /// `key`'s container, or [`OrchestratorError::NoContainer`].
    async fn current_container(&self, key: &ServiceGeneration) -> Result<ContainerInfo> {
        self.runtime
            .list_managed()
            .await?
            .into_iter()
            .find(|c| ServiceGeneration::try_from(c).as_ref() == Ok(key))
            .ok_or_else(|| OrchestratorError::NoContainer {
                service: key.service.to_string(),
            })
    }

    /// Refuses a stack that does not exist, before its slot is taken.
    async fn known_stack(&self, stack: &str) -> Result<()> {
        if self.store.stack(stack).await?.is_none() {
            return Err(OrchestratorError::UnknownStack(stack.to_owned()));
        }
        Ok(())
    }

    /// What an action on `stack`'s `service` reads, or why there is nothing to act on.
    async fn subject(&self, stack: &str, service: &str) -> Result<Subject> {
        let unknown_stack = || OrchestratorError::UnknownStack(stack.to_owned());
        let unknown_service = || OrchestratorError::UnknownService(service.to_owned());
        let stack_name: Name = stack.parse().map_err(|_| unknown_stack())?;
        let service_name: Name = service.parse().map_err(|_| unknown_service())?;
        let pointers = self.store.services(stack).await?;
        let definition = self.committed_definition(stack).await?;
        if !pointers.iter().any(|p| p.service == service) {
            let applied = self.applied_definition(stack).await?;
            let declared = [&definition, &applied]
                .into_iter()
                .flatten()
                .any(|d| d.services.contains_key(&service_name));
            return Err(if declared {
                OrchestratorError::NotDeployed {
                    stack: stack.to_owned(),
                    service: service.to_owned(),
                }
            } else {
                unknown_service()
            });
        }
        let definition = definition
            .filter(|d| d.services.contains_key(&service_name))
            .ok_or_else(unknown_service)?;
        let marked = self.marked(stack).await?;
        Ok(Subject {
            stack: stack_name,
            service: service_name,
            definition,
            pointers,
            marked,
        })
    }

    /// Stops the running containers among `current`, dependents first (reverse dependency
    /// order of `definition`, name as tie-break), each with its service's `stop_timeout`. The
    /// containers are kept. Every one is tried; returns the errors of those that would not
    /// stop. Used by Stop, and by the reconciler for a stopped service found running.
    pub(super) async fn stop_current(
        &self,
        definition: &Stack,
        mut current: Vec<(ServiceGeneration, ContainerInfo)>,
    ) -> Vec<OrchestratorError> {
        definition.sort_in_dependency_order(&mut current, |(key, _)| &key.service);
        let mut failed = Vec::new();
        for (key, container) in current.iter().rev() {
            if !container.state.is_running() {
                continue;
            }
            let timeout = definition
                .services
                .get(&key.service)
                .map_or(DEFAULT_STOP_TIMEOUT, |s| s.stop_timeout);
            tracing::info!(
                stack = %key.stack, service = %key.service, generation = key.generation,
                container = %container.name, ?timeout, "stopping the container of a stopped service"
            );
            if let Err(err) = self.runtime.stop(&container.id, timeout).await {
                tracing::warn!(
                    stack = %key.stack, service = %key.service, container = %container.name, %err,
                    "cannot stop the container of a stopped service; the reconciler retries"
                );
                failed.push(err.into());
            }
        }
        failed
    }

    /// Probes `key`'s just (re)started container `id` with `check` until it passes or fails
    /// (within its `start_period`, as a deployment's probe), or until the stack's removal
    /// starts. Its results go to hoster's log only: there is no deployment to record them in.
    pub(super) async fn probe_started(
        &self,
        key: &ServiceGeneration,
        id: &ContainerId,
        check: Check,
    ) -> CheckOutcome {
        tracing::info!(stack = %key.stack, service = %key.service, %check, "checking the started service");
        let probes = Probes::new(&*self.runtime, &*self.prober, &self.execs);
        tokio::select! {
            result = check.run(&probes, id, &()) => match result {
                Ok(()) => CheckOutcome::Passed,
                Err(err) => CheckOutcome::Failed(err.to_string()),
            },
            () = self.removal_of(key.stack.as_ref()) => {
                CheckOutcome::Failed(super::STACK_REMOVED.to_owned())
            }
        }
    }

    /// Returns once `stack`'s removal has started.
    async fn removal_of(&self, stack: &str) {
        loop {
            let mut notified = std::pin::pin!(self.interrupt.notified());
            notified.as_mut().enable();
            if self.is_removing(stack) {
                return;
            }
            notified.await;
        }
    }

    /// Forgets what the reconciler and the monitor know of `key`: its restart history, holds
    /// and liveness, without an event. Stop and Start call it; an open crash loop or unhealthy
    /// state just ends, and the status starts again from `Unknown`.
    pub(super) fn forget_service(&self, key: &ServiceGeneration) {
        self.forget_restarts(key);
        self.watchlist().remove(key);
    }
}
