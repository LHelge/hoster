//! Stop and Start of one service (ADR-0077 §1–§3, §5): the orchestrator against
//! [`FakeRuntime`] and a real (temporary) store, with a "restart" being a fresh orchestrator on
//! both.

use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use super::tests::{FakeProber, Harness, harness};
use super::*;
use crate::config::PortRange;
use crate::routing::Target;
use crate::runtime::{
    ContainerInfo, ContainerState, FakeRuntime, Operation, TerminalExit, TerminalSize, TerminalSpec,
};
use crate::stack::DEFAULT_STOP_TIMEOUT;
use crate::store::{Event, EventKind, EventQuery, Severity};

use DeploymentState as S;

/// worker → api → db, and web on its own; every image third-party, so one apply deploys all.
/// api is routed, with a quick check; db has a `stop_timeout` of its own.
const SHOP: &str = r#"
version = 1
name = "notes"

[services.db]
image = "docker.io/library/postgres:17"
update = "stop-first"
stop_timeout = "3s"

[services.api]
image = "docker.io/acme/api:1"
depends_on = ["db"]

[services.api.health]
interval = "10ms"
start_period = "300ms"

[[services.api.routes]]
host = "shop.example.com"
port = 8080

[services.worker]
image = "docker.io/acme/worker:1"
depends_on = ["api"]

[services.web]
image = "docker.io/acme/web:1"

[[services.web.routes]]
host = "www.shop.example.com"
port = 80
"#;

/// SHOP with a change to web alone, which redeploys it.
fn changed_web() -> String {
    SHOP.replace(
        "image = \"docker.io/acme/web:1\"",
        "image = \"docker.io/acme/web:1\"\nenv = { A = \"1\" }",
    )
}

/// SHOP deployed: every service runs at generation 1.
async fn shop() -> Harness {
    let h = harness().await;
    let applied = h.apply(SHOP).await;
    let first = h.finish(applied.deployment.as_ref().unwrap()).await;
    assert_eq!(first.state, S::Live, "{first:?}");
    h.runtime.take_starts();
    h
}

fn container_of(h: &Harness, service: &str) -> ContainerInfo {
    h.container(&format!("hoster-notes-{service}-g1"))
}

fn runs(h: &Harness, service: &str) -> bool {
    container_of(h, service).state.is_running()
}

async fn marked(h: &Harness) -> Vec<String> {
    h.store
        .stopped_services("notes")
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.service)
        .collect()
}

fn target(routes: &ArcSwap<RouteTable>, host: &str) -> Target {
    routes.load().lookup(host, "/").unwrap().target.clone()
}

fn is_stopped_503(target: &Target) -> bool {
    matches!(target, Target::Unavailable { retry_after: None })
}

/// The events of `kinds`, oldest first.
async fn events(h: &Harness, kinds: &[EventKind]) -> Vec<Event> {
    let mut page = h
        .store
        .event_page(&EventQuery {
            kinds: kinds.iter().copied().collect(),
            limit: EventQuery::MAX,
            ..EventQuery::default()
        })
        .await
        .unwrap()
        .events;
    page.reverse();
    page
}

async fn restart_events(h: &Harness) -> Vec<Event> {
    events(
        h,
        &[
            EventKind::ContainerRestarted,
            EventKind::CrashLoopEntered,
            EventKind::CrashLoopLeft,
            EventKind::HealthChanged,
        ],
    )
    .await
}

async fn service_status(
    orchestrator: &Orchestrator<FakeRuntime>,
    service: &str,
) -> (ServiceStatus, usize) {
    let stack = orchestrator.status().await.unwrap().remove(0);
    let status = stack
        .services
        .iter()
        .find(|s| s.name == service)
        .unwrap()
        .clone();
    (status, stack.stopped)
}

/// hoster starting again on the same store and podman, publishing into `routes`.
fn restarted(h: &Harness, routes: Arc<ArcSwap<RouteTable>>) -> Arc<Orchestrator<FakeRuntime>> {
    Orchestrator::with_prober(
        h.store.clone(),
        Arc::clone(&h.runtime),
        Arc::clone(&h.resolver) as Arc<dyn TagResolver>,
        PortAllocator::new(h.store.clone(), PortRange::try_from(20000..=20015).unwrap()),
        h.secrets.clone(),
        super::tests::settings(Duration::from_millis(20)),
        routes,
        Arc::new(FakeProber::default()),
    )
}

fn octocat() -> Operator {
    Operator::from("octocat")
}

#[tokio::test]
async fn stop_marks_and_stops_the_service_and_its_dependents_dependents_first() {
    let h = shop().await;
    let mut ui = h.orchestrator.subscribe();
    let operator = octocat();
    let outcome = h
        .orchestrator
        .by(&operator)
        .stop_service("notes", "db")
        .await
        .unwrap();
    assert_eq!(outcome.stopped, ["db", "api", "worker"]);

    // Dependents first, each with its own stop timeout; the containers are kept, exited.
    assert_eq!(
        h.runtime.take_stops(),
        [
            ("hoster-notes-worker-g1".to_owned(), DEFAULT_STOP_TIMEOUT),
            ("hoster-notes-api-g1".to_owned(), DEFAULT_STOP_TIMEOUT),
            ("hoster-notes-db-g1".to_owned(), Duration::from_secs(3)),
        ]
    );
    for service in ["db", "api", "worker"] {
        assert_eq!(
            container_of(&h, service).state,
            ContainerState::Exited(Some(0)),
            "{service}"
        );
    }
    assert!(runs(&h, "web"));
    assert_eq!(marked(&h).await, ["api", "db", "worker"]);
    let marks = h.store.stopped_services("notes").await.unwrap();
    assert!(
        marks
            .iter()
            .all(|m| m.stopped_by.as_deref() == Some("octocat"))
    );

    // The routes answer the plain 503; the other service is served as before.
    assert!(is_stopped_503(&target(&h.routes, "shop.example.com")));
    assert!(matches!(
        target(&h.routes, "www.shop.example.com"),
        Target::Loopback(_)
    ));

    // One event naming the operator and the dependents it took along.
    let stopped = events(&h, &[EventKind::ServiceStopped]).await;
    assert_eq!(stopped.len(), 1);
    assert_eq!(
        stopped[0].message,
        "Stopped db of notes and its dependents api, worker"
    );
    let meta = stopped[0].meta.as_deref().unwrap();
    assert!(meta.contains("stopped db, api, worker"), "{meta}");
    assert!(meta.contains("@octocat"), "{meta}");
    assert_eq!(EventTopic::stopped(&stopped[0]), ["db", "api", "worker"]);

    // Status: a neutral state of its own, with since when and by whom, counted per stack.
    let (db, count) = service_status(&h.orchestrator, "db").await;
    assert_eq!(count, 3);
    let ServiceState::Stopped { generation, by, .. } = &db.state else {
        panic!("db is {:?}", db.state);
    };
    assert_eq!((*generation, by.as_deref()), (1, Some("octocat")));
    assert!(!db.is_crash_looping());
    let (web, _) = service_status(&h.orchestrator, "web").await;
    assert!(matches!(web.state, ServiceState::Running { .. }));

    // Open pages are nudged for every service.
    let mut nudged = Vec::new();
    while let Ok(event) = ui.try_recv() {
        if let UiEvent::Service { service, .. } = event {
            nudged.push(service);
        }
    }
    assert_eq!(nudged, ["db", "api", "worker"]);
}

#[tokio::test]
async fn the_reconciler_leaves_stopped_services_exited_across_passes_and_a_restart() {
    let h = shop().await;
    h.orchestrator.stop_service("notes", "api").await.unwrap();
    assert_eq!(marked(&h).await, ["api", "worker"]);
    assert!(runs(&h, "db"));

    // Several passes, far apart: nothing is started, held, or counted as a restart.
    let start = Instant::now();
    for minute in 0..4 {
        let report = h
            .orchestrator
            .reconcile_at(start + Duration::from_secs(60 * minute))
            .await
            .unwrap();
        assert!(report.started.is_empty(), "{report:?}");
        assert!(report.waiting.is_empty(), "{report:?}");
        assert!(report.backing_off.is_empty(), "{report:?}");
        assert_eq!(
            report.kept_stopped,
            ["hoster-notes-api-g1", "hoster-notes-worker-g1"]
        );
    }
    assert!(h.runtime.take_starts().is_empty());
    assert!(!runs(&h, "api") && !runs(&h, "worker"));
    let (api, _) = service_status(&h.orchestrator, "api").await;
    assert_eq!(api.restarts, RestartStats::default());
    assert!(api.waiting_for.is_empty());
    assert!(restart_events(&h).await.is_empty());

    // hoster restarts: recovery leaves them exited, and the restored routes are the 503.
    let routes = Arc::<ArcSwap<RouteTable>>::default();
    let again = restarted(&h, Arc::clone(&routes));
    let report = again.recover().await.unwrap();
    assert!(report.started.is_empty(), "{report:?}");
    assert_eq!(
        report.kept_stopped,
        ["hoster-notes-api-g1", "hoster-notes-worker-g1"]
    );
    again.restore_routes().await.unwrap();
    assert!(is_stopped_503(&target(&routes, "shop.example.com")));
    assert!(matches!(
        target(&routes, "www.shop.example.com"),
        Target::Loopback(_)
    ));
    let report = again.reconcile().await.unwrap();
    assert!(report.started.is_empty(), "{report:?}");
    assert!(!runs(&h, "api") && !runs(&h, "worker"));
    assert!(restart_events(&h).await.is_empty());

    // Start on the restarted hoster serves the routes again.
    let started = again.start_service("notes", "api").await.unwrap();
    assert_eq!(started, StartOutcome::Started(CheckOutcome::Passed));
    assert!(matches!(
        target(&routes, "shop.example.com"),
        Target::Loopback(_)
    ));
}

#[tokio::test]
async fn start_starts_one_service_reports_its_check_and_leaves_dependents_stopped() {
    let h = shop().await;
    h.orchestrator.stop_service("notes", "db").await.unwrap();
    let mut ui = h.orchestrator.subscribe();
    let operator = octocat();
    let acting = h.orchestrator.by(&operator);

    let db = acting.start_service("notes", "db").await.unwrap();
    assert_eq!(db, StartOutcome::Started(CheckOutcome::Passed));
    assert_eq!(h.runtime.take_starts(), ["hoster-notes-db-g1"]);
    assert!(runs(&h, "db") && !runs(&h, "api") && !runs(&h, "worker"));
    assert_eq!(marked(&h).await, ["api", "worker"]);
    // Its dependents stay stopped through a reconcile pass too.
    h.orchestrator.reconcile().await.unwrap();
    assert!(!runs(&h, "api") && !runs(&h, "worker"));
    assert!(is_stopped_503(&target(&h.routes, "shop.example.com")));

    let api = acting.start_service("notes", "api").await.unwrap();
    assert_eq!(api, StartOutcome::Started(CheckOutcome::Passed));
    let Target::Loopback(upstream) = target(&h.routes, "shop.example.com") else {
        panic!("api is not routed");
    };
    assert_eq!(upstream.generation, 1);
    assert!(runs(&h, "api") && !runs(&h, "worker"));
    assert_eq!(marked(&h).await, ["worker"]);

    let started = events(&h, &[EventKind::ServiceStarted]).await;
    assert_eq!(started.len(), 2);
    assert_eq!(started[0].message, "Started db of notes; its check passed");
    assert_eq!(started[0].severity, Severity::Info);
    assert!(started[1].meta.as_deref().unwrap().contains("@octocat"));
    let (status, count) = service_status(&h.orchestrator, "api").await;
    assert!(matches!(status.state, ServiceState::Running { .. }));
    assert_eq!(count, 1);
    let mut nudged = Vec::new();
    while let Ok(event) = ui.try_recv() {
        if let UiEvent::Service { service, .. } = event {
            nudged.push(service);
        }
    }
    assert_eq!(nudged, ["db", "api"]);
    assert!(restart_events(&h).await.is_empty());
}

#[tokio::test]
async fn a_failed_check_after_start_is_reported_and_nothing_rolls_back() {
    let h = shop().await;
    h.orchestrator.stop_service("notes", "api").await.unwrap();
    h.prober.answer(8080, Err("connection refused"));

    let outcome = h.orchestrator.start_service("notes", "api").await.unwrap();
    let StartOutcome::Started(CheckOutcome::Failed(reason)) = &outcome else {
        panic!("{outcome:?}");
    };
    assert!(reason.contains("connection refused"), "{reason}");
    // The mark stays cleared, the container runs and is routed, worker stays stopped.
    assert_eq!(marked(&h).await, ["worker"]);
    assert!(runs(&h, "api"));
    assert!(matches!(
        target(&h.routes, "shop.example.com"),
        Target::Loopback(_)
    ));
    let started = events(&h, &[EventKind::ServiceStarted]).await;
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].severity, Severity::Warning);
    assert!(
        started[0]
            .message
            .starts_with("Started api of notes, but its check did not pass: "),
        "{}",
        started[0].message
    );
    // Left to the reconciler and the monitor as any running service.
    let report = h.orchestrator.reconcile().await.unwrap();
    assert!(report.adopted.contains(&"hoster-notes-api-g1".to_owned()));
}

#[tokio::test]
async fn start_with_a_stopped_dependency_is_refused_naming_it_and_changes_nothing() {
    let h = shop().await;
    h.orchestrator.stop_service("notes", "db").await.unwrap();
    h.runtime.take_starts();

    let err = h
        .orchestrator
        .start_service("notes", "api")
        .await
        .unwrap_err();
    assert!(
        matches!(&err, OrchestratorError::DependencyStopped { service, stopped }
            if service == "api" && stopped == &["db"]),
        "{err:?}"
    );
    assert_eq!(err.to_string(), "db is stopped; start it first");
    let err = h
        .orchestrator
        .start_service("notes", "worker")
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "db, api are stopped; start them first");

    assert_eq!(marked(&h).await, ["api", "db", "worker"]);
    assert!(h.runtime.take_starts().is_empty());
    assert!(is_stopped_503(&target(&h.routes, "shop.example.com")));
    assert!(events(&h, &[EventKind::ServiceStarted]).await.is_empty());

    // What the UI asks before either action.
    assert_eq!(
        h.orchestrator
            .stopped_dependencies("notes", "worker")
            .await
            .unwrap(),
        ["db", "api"]
    );
    assert!(
        h.orchestrator
            .stopped_dependencies("notes", "db")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn stop_dependents_names_what_a_stop_would_take_along() {
    let h = shop().await;
    let dependents = |service: &'static str| {
        let orchestrator = Arc::clone(&h.orchestrator);
        async move {
            orchestrator
                .stop_dependents("notes", service)
                .await
                .unwrap()
        }
    };
    assert_eq!(dependents("db").await, ["api", "worker"]);
    assert_eq!(dependents("api").await, ["worker"]);
    assert!(dependents("worker").await.is_empty());
    assert!(dependents("web").await.is_empty());
    h.orchestrator
        .stop_service("notes", "worker")
        .await
        .unwrap();
    // A dependent stopped already is not taken along again.
    assert_eq!(dependents("db").await, ["api"]);
}

#[tokio::test]
async fn stop_and_start_are_idempotent() {
    let h = shop().await;
    h.orchestrator.stop_service("notes", "api").await.unwrap();
    h.runtime.take_stops();

    let again = h.orchestrator.stop_service("notes", "api").await.unwrap();
    assert!(again.stopped.is_empty());
    assert!(h.runtime.take_stops().is_empty());
    assert_eq!(events(&h, &[EventKind::ServiceStopped]).await.len(), 1);

    // Stopping db now takes along only what is not stopped yet, and keeps the earlier marks.
    let before = h.store.stopped_services("notes").await.unwrap();
    let db = h.orchestrator.stop_service("notes", "db").await.unwrap();
    assert_eq!(db.stopped, ["db"]);
    let after = h.store.stopped_services("notes").await.unwrap();
    for mark in &before {
        assert!(after.contains(mark), "{mark:?} kept");
    }
    let stopped = events(&h, &[EventKind::ServiceStopped]).await;
    assert_eq!(stopped[1].message, "Stopped db of notes");
    assert_eq!(EventTopic::stopped(&stopped[1]), ["db"]);

    // Start of a running service does nothing.
    assert_eq!(
        h.orchestrator.start_service("notes", "web").await.unwrap(),
        StartOutcome::NotStopped
    );
    h.orchestrator.start_service("notes", "db").await.unwrap();
    assert_eq!(
        h.orchestrator.start_service("notes", "db").await.unwrap(),
        StartOutcome::NotStopped
    );
    assert_eq!(events(&h, &[EventKind::ServiceStarted]).await.len(), 1);
}

#[tokio::test]
async fn unknown_never_deployed_and_containerless_services_get_typed_errors() {
    let h = harness().await;
    // `ci` is CI-built and never got a digest: it has no pointer.
    let with_ci = format!("{SHOP}\n[services.ci]\nimage = \"ghcr.io/acme/notes-ci\"\n");
    let applied = h.apply(&with_ci).await;
    h.finish(applied.deployment.as_ref().unwrap()).await;

    let o = &h.orchestrator;
    assert!(matches!(
        o.stop_service("ghost", "db").await,
        Err(OrchestratorError::UnknownStack(stack)) if stack == "ghost"
    ));
    assert!(matches!(
        o.start_service("ghost", "db").await,
        Err(OrchestratorError::UnknownStack(_))
    ));
    assert!(matches!(
        o.stop_service("notes", "nope").await,
        Err(OrchestratorError::UnknownService(service)) if service == "nope"
    ));
    assert!(matches!(
        o.start_service("notes", "nope").await,
        Err(OrchestratorError::UnknownService(_))
    ));
    assert!(matches!(
        o.stop_service("notes", "ci").await,
        Err(OrchestratorError::NotDeployed { service, .. }) if service == "ci"
    ));
    assert!(matches!(
        o.start_service("notes", "ci").await,
        Err(OrchestratorError::NotDeployed { .. })
    ));
    assert!(matches!(
        o.stop_dependents("notes", "ci").await,
        Err(OrchestratorError::NotDeployed { .. })
    ));
    assert!(marked(&h).await.is_empty());

    // A stopped service whose current container is gone cannot be started.
    o.stop_service("notes", "worker").await.unwrap();
    let worker = h.container("hoster-notes-worker-g1");
    h.runtime.remove(&worker.id).await.unwrap();
    assert!(matches!(
        o.start_service("notes", "worker").await,
        Err(OrchestratorError::NoContainer { service }) if service == "worker"
    ));
    assert_eq!(marked(&h).await, ["worker"]);
}

#[tokio::test]
async fn each_action_is_refused_while_a_deployment_is_active_or_the_stack_is_removed() {
    let h = shop().await;
    h.orchestrator
        .stop_service("notes", "worker")
        .await
        .unwrap();
    let hold = h.runtime.hold_pulls("acme/web");
    let applied = h.apply(&changed_web()).await;
    hold.reached().await;

    assert!(matches!(
        h.orchestrator.stop_service("notes", "db").await,
        Err(OrchestratorError::StackBusy(stack)) if stack == "notes"
    ));
    assert!(matches!(
        h.orchestrator.start_service("notes", "worker").await,
        Err(OrchestratorError::StackBusy(_))
    ));
    assert_eq!(marked(&h).await, ["worker"]);

    hold.release();
    let deployed = h.finish(applied.deployment.as_ref().unwrap()).await;
    assert_eq!(deployed.state, S::Live, "{deployed:?}");

    // While the stack is being removed, both are refused as removing.
    h.orchestrator
        .lock()
        .slots
        .entry("notes".into())
        .or_default()
        .removing = true;
    assert!(matches!(
        h.orchestrator.stop_service("notes", "db").await,
        Err(OrchestratorError::Removing(_))
    ));
    assert!(matches!(
        h.orchestrator.start_service("notes", "worker").await,
        Err(OrchestratorError::Removing(_))
    ));
    h.orchestrator
        .lock()
        .slots
        .get_mut("notes")
        .unwrap()
        .removing = false;
    assert_eq!(marked(&h).await, ["worker"]);
}

#[tokio::test]
async fn a_removal_ends_the_probe_of_a_start_and_takes_the_marks_along() {
    let h = shop().await;
    h.orchestrator.stop_service("notes", "api").await.unwrap();
    h.prober.hold(8080);
    let start = tokio::spawn({
        let orchestrator = Arc::clone(&h.orchestrator);
        async move { orchestrator.start_service("notes", "api").await }
    });
    h.prober.probed(8080).await;
    let removed = tokio::time::timeout(
        Duration::from_secs(10),
        h.orchestrator.remove(RemoveStack::keeping_volumes("notes")),
    )
    .await
    .expect("the removal does not wait for the probe")
    .unwrap();
    assert_eq!(removed.containers, 4);
    assert_eq!(
        start.await.unwrap().unwrap(),
        StartOutcome::Started(CheckOutcome::Failed("stack removed".into()))
    );
    assert!(marked(&h).await.is_empty());
    h.prober.release(8080);
}

#[tokio::test]
async fn a_deployment_submitted_during_an_action_waits_for_it_then_runs() {
    let h = shop().await;
    h.orchestrator.stop_service("notes", "api").await.unwrap();
    // api's check is held: the Start holds the stack's slot meanwhile.
    h.prober.hold(8080);
    let start = tokio::spawn({
        let orchestrator = Arc::clone(&h.orchestrator);
        async move { orchestrator.start_service("notes", "api").await }
    });
    h.prober.probed(8080).await;
    // The routes keep the stopped 503 while the probe runs.
    assert!(is_stopped_503(&target(&h.routes, "shop.example.com")));
    // The mark is gone already.
    assert_eq!(marked(&h).await, ["worker"]);

    // Another action waits for the first.
    let stop = tokio::spawn({
        let orchestrator = Arc::clone(&h.orchestrator);
        async move { orchestrator.stop_service("notes", "db").await }
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!stop.is_finished());

    let applied = h.apply(&changed_web()).await;
    let queued = applied.deployment.clone().unwrap();
    assert_eq!(queued.state, S::Queued);
    // An action asked for while a deployment is queued is refused at once.
    assert!(matches!(
        h.orchestrator.start_service("notes", "worker").await,
        Err(OrchestratorError::StackBusy(_))
    ));

    h.prober.release(8080);
    let started = start.await.unwrap().unwrap();
    assert_eq!(started, StartOutcome::Started(CheckOutcome::Passed));
    // The deployment got the slot first, so the waiting action is refused.
    assert!(matches!(
        stop.await.unwrap(),
        Err(OrchestratorError::StackBusy(_))
    ));
    let deployed = h.finish(&queued).await;
    assert_eq!(deployed.state, S::Live, "{deployed:?}");
    assert!(runs(&h, "db"));
}

#[tokio::test]
async fn a_crash_between_the_mark_and_the_stop_is_finished_by_the_next_pass() {
    let h = shop().await;
    // What a Stop that crashed after its transaction leaves: marks, containers running.
    let event = event_log::OperatorEvents::new("notes", None)
        .service_stopped("db", &["api".into(), "worker".into()]);
    h.store
        .mark_stopped_recorded(
            "notes",
            &["db".into(), "api".into(), "worker".into()],
            None,
            &event,
        )
        .await
        .unwrap();
    assert!(runs(&h, "db"));

    let again = restarted(&h, Arc::default());
    let report = again.recover().await.unwrap();
    assert_eq!(
        report.stopped,
        [
            "hoster-notes-api-g1",
            "hoster-notes-db-g1",
            "hoster-notes-worker-g1"
        ]
    );
    let order: Vec<String> = h.runtime.take_stops().into_iter().map(|(n, _)| n).collect();
    assert_eq!(
        order,
        [
            "hoster-notes-worker-g1",
            "hoster-notes-api-g1",
            "hoster-notes-db-g1"
        ]
    );
    assert!(!runs(&h, "db") && !runs(&h, "api") && !runs(&h, "worker"));

    // A `podman start` by hand is stopped again by the next pass, without a restart record.
    let api = container_of(&h, "api");
    h.runtime.start(&api.id).await.unwrap();
    let report = again.reconcile().await.unwrap();
    assert_eq!(report.stopped, ["hoster-notes-api-g1"]);
    assert!(!runs(&h, "api"));
    let report = again.reconcile().await.unwrap();
    assert!(report.stopped.is_empty() && report.started.is_empty());
    assert!(restart_events(&h).await.is_empty());
    let (api, _) = service_status(&again, "api").await;
    assert_eq!(api.restarts, RestartStats::default());
}

#[tokio::test]
async fn a_stop_ends_a_crash_loop_without_a_restart_record_or_event() {
    let h = shop().await;
    let web = container_of(&h, "web");
    // web keeps crashing and is restarted into a crash loop.
    let start = Instant::now();
    for n in 0..5 {
        h.runtime
            .set_state(&web.id, ContainerState::Exited(Some(1)));
        h.orchestrator
            .reconcile_at(start + Duration::from_secs(60 * n))
            .await
            .unwrap();
    }
    let (before, _) = service_status(&h.orchestrator, "web").await;
    assert_eq!(before.restarts.restarts, 5);
    assert!(before.restarts.crash_looping);
    let restarted = restart_events(&h).await.len();

    h.orchestrator.stop_service("notes", "web").await.unwrap();
    let (after, _) = service_status(&h.orchestrator, "web").await;
    assert_eq!(after.restarts, RestartStats::default());
    for minute in 6..10 {
        h.orchestrator
            .reconcile_at(start + Duration::from_secs(60 * minute))
            .await
            .unwrap();
    }
    assert_eq!(restart_events(&h).await.len(), restarted);
    assert!(!runs(&h, "web"));
}

#[tokio::test]
async fn a_running_service_whose_dependency_is_marked_by_hand_is_held() {
    let h = shop().await;
    // Only db is marked (by hand), and api has exited: the gate holds api for db.
    let event = event_log::OperatorEvents::new("notes", None).service_stopped("db", &[]);
    h.store
        .mark_stopped_recorded("notes", &["db".into()], None, &event)
        .await
        .unwrap();
    let api = container_of(&h, "api");
    h.runtime
        .set_state(&api.id, ContainerState::Exited(Some(1)));
    let report = h.orchestrator.reconcile().await.unwrap();
    assert_eq!(report.stopped, ["hoster-notes-db-g1"]);
    assert!(report.waiting.contains(&"hoster-notes-api-g1".to_owned()));
    assert!(!runs(&h, "api"));
    let (status, _) = service_status(&h.orchestrator, "api").await;
    assert_eq!(status.waiting_for, ["db"]);
}

#[tokio::test]
async fn the_health_monitor_leaves_a_stopped_service_alone() {
    let h = shop().await;
    let start = Instant::now();
    h.orchestrator.monitor_at(start).await.unwrap();
    // api turns unhealthy, then is stopped.
    h.prober.answer(8080, Err("HTTP 500"));
    let mut at = start;
    for _ in 0..10 {
        at += Duration::from_secs(30);
        h.orchestrator.monitor_at(at).await.unwrap();
    }
    let (api, _) = service_status(&h.orchestrator, "api").await;
    assert_eq!(api.health.status, HealthStatus::Unhealthy);
    let changed = events(&h, &[EventKind::HealthChanged]).await.len();

    h.orchestrator.stop_service("notes", "api").await.unwrap();
    h.prober.take_probes();
    let mut ui = h.orchestrator.subscribe();
    for _ in 0..10 {
        at += Duration::from_secs(30);
        let changes = h.orchestrator.monitor_at(at).await.unwrap();
        assert!(
            !changes.iter().any(
                |c| matches!(c, UiEvent::Health { service, .. } if service == "api" || service == "worker")
            ),
            "{changes:?}"
        );
    }
    assert!(
        !h.prober
            .take_probes()
            .iter()
            .any(|p| p.contains("container port 8080 ")),
        "api is not probed"
    );
    assert_eq!(events(&h, &[EventKind::HealthChanged]).await.len(), changed);
    while let Ok(event) = ui.try_recv() {
        assert!(
            !matches!(&event, UiEvent::Health { service, .. } if service == "api"),
            "{event:?}"
        );
    }
    let (api, _) = service_status(&h.orchestrator, "api").await;
    assert_eq!(api.health.status, HealthStatus::Unknown);
}

/// A monitor pass whose probes were in flight when the service was marked stopped (a Stop
/// between its marks and its container stop, or a crash there) records nothing for it, even
/// when the probe failed because the container was going down.
#[tokio::test]
async fn a_monitor_pass_in_flight_during_a_stop_writes_no_health_change() {
    let h = harness().await;
    let quick = SHOP.replace(
        "start_period = \"300ms\"",
        "start_period = \"300ms\"\nhealthy_after = 1",
    );
    let applied = h.apply(&quick).await;
    h.finish(applied.deployment.as_ref().unwrap()).await;
    let start = Instant::now();
    h.orchestrator.monitor_at(start).await.unwrap();
    let (api, _) = service_status(&h.orchestrator, "api").await;
    assert_eq!(api.health.status, HealthStatus::Healthy);
    let changed = events(&h, &[EventKind::HealthChanged]).await.len();

    // The next pass probes api and is held there; the probe will fail.
    h.prober.hold(8080);
    h.prober.answer(8080, Err("connection refused"));
    let pass = tokio::spawn({
        let orchestrator = Arc::clone(&h.orchestrator);
        async move {
            orchestrator
                .monitor_at(start + Duration::from_secs(30))
                .await
        }
    });
    h.prober.probed(8080).await;
    // Meanwhile api (and worker) are marked stopped, their containers still running.
    let event =
        event_log::OperatorEvents::new("notes", None).service_stopped("api", &["worker".into()]);
    h.store
        .mark_stopped_recorded("notes", &["api".into(), "worker".into()], None, &event)
        .await
        .unwrap();
    h.prober.release(8080);
    let changes = pass.await.unwrap().unwrap();
    assert!(
        !changes
            .iter()
            .any(|c| matches!(c, UiEvent::Health { service, .. } if service == "api")),
        "{changes:?}"
    );
    assert_eq!(events(&h, &[EventKind::HealthChanged]).await.len(), changed);
    let (api, _) = service_status(&h.orchestrator, "api").await;
    assert_eq!(api.health.status, HealthStatus::Unknown);
}

#[tokio::test]
async fn an_open_terminal_ends_with_container_stopped() {
    let h = shop().await;
    let worker = container_of(&h, "worker");
    let session = h
        .runtime
        .open_terminal(
            &worker.id,
            &TerminalSpec {
                argv: vec!["sh".into()],
                user: None,
                size: TerminalSize { cols: 80, rows: 24 },
            },
        )
        .await
        .unwrap();
    h.orchestrator.stop_service("notes", "db").await.unwrap();
    assert_eq!(
        session.handle.exit().await.unwrap(),
        TerminalExit::ContainerStopped
    );
}

/// Stop and Start against a real rootless podman: a two-service stack whose api depends on db.
/// Run with `TEST_HOSTER_PODMAN=1 cargo test`.
#[tokio::test]
async fn stop_and_start_on_real_podman() {
    use futures_util::FutureExt;

    use crate::registry::Anonymous;
    use crate::runtime::{ContainerRuntime, PodmanRuntime, PodmanSocket};

    if !std::env::var("TEST_HOSTER_PODMAN").is_ok_and(|v| v == "1") {
        eprintln!("skipped: set TEST_HOSTER_PODMAN=1 to stop and start on rootless podman");
        return;
    }
    const STACK: &str = r#"
version = 1
name = "hosterstop"

[services.db]
image = "docker.io/library/busybox:1.37"
command = ["sleep", "3600"]
stop_timeout = "1s"

[services.api]
image = "docker.io/library/busybox:1.37"
command = ["httpd", "-f", "-p", "8080"]
depends_on = ["db"]
stop_timeout = "1s"

[services.api.health]
tcp = { port = 8080 }

[[services.api.routes]]
host = "stop.hoster.test"
port = 8080
"#;
    let dir = tempfile::TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("state")).await.unwrap();
    let socket = std::env::var_os("HOSTER_PODMAN_SOCKET").map(std::path::PathBuf::from);
    let runtime = Arc::new(
        PodmanRuntime::connect(&PodmanSocket::from_env(socket.as_deref()))
            .await
            .expect("connect to rootless podman"),
    );
    let orchestrator = Orchestrator::new(
        store.clone(),
        Arc::clone(&runtime),
        Arc::new(crate::registry::RegistryClient::new(Arc::new(Anonymous)).unwrap()),
        PortAllocator::new(store.clone(), PortRange::try_from(28040..=28055).unwrap()),
        SecretStore::new(store.clone(), &crate::secrets::SecretKey::generate()),
        Settings {
            settle: Duration::from_secs(1),
            ..Settings::default()
        },
        Arc::default(),
    );
    let running = |name: &'static str| {
        let runtime = Arc::clone(&runtime);
        async move {
            let container = runtime
                .list_managed()
                .await
                .unwrap()
                .into_iter()
                .find(|c| c.name == name)
                .unwrap_or_else(|| panic!("no container {name}"));
            container.state.is_running()
        }
    };

    let applied = orchestrator.apply(STACK).await.unwrap();
    let deployed = orchestrator
        .wait(applied.deployment.unwrap().deployment)
        .await
        .unwrap();
    let result = async {
        assert_eq!(deployed.state, S::Live, "{deployed:?}");
        let stopped = orchestrator.stop_service("hosterstop", "db").await.unwrap();
        assert_eq!(stopped.stopped, ["db", "api"]);
        assert!(!running("hoster-hosterstop-db-g1").await);
        assert!(!running("hoster-hosterstop-api-g1").await);

        let report = orchestrator.reconcile().await.unwrap();
        assert!(report.started.is_empty(), "{report:?}");
        assert!(!running("hoster-hosterstop-db-g1").await);
        assert!(!running("hoster-hosterstop-api-g1").await);

        let started = orchestrator
            .start_service("hosterstop", "db")
            .await
            .unwrap();
        assert_eq!(started, StartOutcome::Started(CheckOutcome::Passed));
        assert!(running("hoster-hosterstop-db-g1").await);
        assert!(!running("hoster-hosterstop-api-g1").await);

        let started = orchestrator
            .start_service("hosterstop", "api")
            .await
            .unwrap();
        assert_eq!(started, StartOutcome::Started(CheckOutcome::Passed));
        assert!(running("hoster-hosterstop-api-g1").await);
    };
    // Clean up whatever the checks say, then report them.
    let checked = std::panic::AssertUnwindSafe(result).catch_unwind().await;
    orchestrator
        .remove(RemoveStack::deleting_volumes("hosterstop", "hosterstop"))
        .await
        .unwrap();
    if let Err(panic) = checked {
        std::panic::resume_unwind(panic);
    }
}

fn is_gap_503(target: &Target) -> bool {
    matches!(
        target,
        Target::Unavailable {
            retry_after: Some(_)
        }
    )
}

/// The stops and starts of the runtime so far, in order.
fn stops_and_starts(h: &Harness) -> Vec<Operation> {
    h.runtime
        .calls()
        .into_iter()
        .filter(|op| matches!(op, Operation::Stop | Operation::Start))
        .collect()
}

#[tokio::test]
async fn restart_stops_and_starts_the_same_container_under_the_gap() {
    let h = shop().await;
    let before = container_of(&h, "api");
    let calls = stops_and_starts(&h).len();
    // Its check is held, so the gap can be looked at between the start and the end.
    h.prober.hold(8080);
    let operator = octocat();
    let restart = tokio::spawn({
        let orchestrator = Arc::clone(&h.orchestrator);
        let operator = operator.clone();
        async move {
            orchestrator
                .by(&operator)
                .restart_service("notes", "api")
                .await
        }
    });
    h.prober.probed(8080).await;
    assert!(is_gap_503(&target(&h.routes, "shop.example.com")));
    assert!(matches!(
        target(&h.routes, "www.shop.example.com"),
        Target::Loopback(_)
    ));
    // The container was stopped with its timeout, then started again.
    assert_eq!(
        stops_and_starts(&h)[calls..],
        [Operation::Stop, Operation::Start]
    );
    assert_eq!(
        h.runtime.take_stops(),
        [("hoster-notes-api-g1".to_owned(), DEFAULT_STOP_TIMEOUT)]
    );
    assert_eq!(h.runtime.take_starts(), ["hoster-notes-api-g1"]);
    h.prober.release(8080);
    assert_eq!(restart.await.unwrap().unwrap(), CheckOutcome::Passed);

    // The same container of the same generation, started anew, routed again.
    let after = container_of(&h, "api");
    assert_eq!(after.id, before.id);
    assert!(after.state.is_running());
    assert_ne!(after.started_at, before.started_at);
    let Target::Loopback(upstream) = target(&h.routes, "shop.example.com") else {
        panic!("api is not routed");
    };
    assert_eq!(upstream.generation, 1);
    assert_eq!(h.store.services("notes").await.unwrap().len(), 4);

    // Its dependent and its dependency were not touched.
    assert!(runs(&h, "worker") && runs(&h, "db"));
    assert!(h.runtime.take_stops().is_empty());
    assert!(h.runtime.take_starts().is_empty());

    let restarted = events(&h, &[EventKind::ServiceRestarted]).await;
    assert_eq!(restarted.len(), 1);
    assert_eq!(
        restarted[0].message,
        "Restarted api of notes; its check passed"
    );
    assert_eq!(restarted[0].severity, Severity::Info);
    let meta = restarted[0].meta.as_deref().unwrap();
    assert!(
        meta.contains("@octocat") && meta.contains("check passed"),
        "{meta}"
    );
    assert!(restart_events(&h).await.is_empty());
}

#[tokio::test]
async fn a_failed_check_after_restart_is_reported_and_ends_the_gap() {
    let h = shop().await;
    h.prober.answer(8080, Err("connection refused"));
    let outcome = h
        .orchestrator
        .restart_service("notes", "api")
        .await
        .unwrap();
    let CheckOutcome::Failed(reason) = &outcome else {
        panic!("{outcome:?}");
    };
    assert!(reason.contains("connection refused"), "{reason}");
    // Nothing rolled back: the container runs, routed, with no 503 left behind.
    assert!(runs(&h, "api") && runs(&h, "worker"));
    assert!(matches!(
        target(&h.routes, "shop.example.com"),
        Target::Loopback(_)
    ));
    let restarted = events(&h, &[EventKind::ServiceRestarted]).await;
    assert_eq!(restarted.len(), 1);
    assert_eq!(restarted[0].severity, Severity::Warning);
    assert!(
        restarted[0]
            .message
            .starts_with("Restarted api of notes, but its check did not pass: "),
        "{}",
        restarted[0].message
    );
    assert!(
        restarted[0]
            .meta
            .as_deref()
            .unwrap()
            .contains("check failed")
    );
    // Left to the reconciler as any running service.
    let report = h.orchestrator.reconcile().await.unwrap();
    assert!(report.adopted.contains(&"hoster-notes-api-g1".to_owned()));
    assert!(restart_events(&h).await.is_empty());
}

#[tokio::test]
async fn operator_restarts_are_no_crashes() {
    let h = shop().await;
    for _ in 0..5 {
        let outcome = h
            .orchestrator
            .restart_service("notes", "api")
            .await
            .unwrap();
        assert_eq!(outcome, CheckOutcome::Passed);
    }
    assert_eq!(h.runtime.take_starts().len(), 5);
    let (api, _) = service_status(&h.orchestrator, "api").await;
    assert_eq!(api.restarts, RestartStats::default());
    assert!(!api.is_crash_looping());
    let report = h.orchestrator.reconcile().await.unwrap();
    assert!(report.started.is_empty(), "{report:?}");
    assert!(restart_events(&h).await.is_empty());
    assert_eq!(events(&h, &[EventKind::ServiceRestarted]).await.len(), 5);
}

#[tokio::test]
async fn restart_starts_a_crash_looping_service_now_and_resets_its_backoff() {
    let h = shop().await;
    let web = container_of(&h, "web");
    // web keeps crashing and is restarted into a crash loop, then sits exited in backoff.
    let start = Instant::now();
    for n in 0..5 {
        h.runtime
            .set_state(&web.id, ContainerState::Exited(Some(1)));
        h.orchestrator
            .reconcile_at(start + Duration::from_secs(60 * n))
            .await
            .unwrap();
    }
    h.runtime
        .set_state(&web.id, ContainerState::Exited(Some(1)));
    let later = start + Duration::from_secs(60 * 4 + 1);
    let report = h.orchestrator.reconcile_at(later).await.unwrap();
    assert_eq!(report.backing_off, ["hoster-notes-web-g1"]);
    let restarted = restart_events(&h).await.len();
    h.runtime.take_starts();
    h.runtime.take_stops();

    let outcome = h
        .orchestrator
        .restart_service("notes", "web")
        .await
        .unwrap();
    assert_eq!(outcome, CheckOutcome::Passed);
    // Started now; there was nothing to stop.
    assert_eq!(h.runtime.take_starts(), ["hoster-notes-web-g1"]);
    assert!(h.runtime.take_stops().is_empty());
    assert!(runs(&h, "web"));
    // Not counted: the history is as the reconciler left it.
    let (status, _) = service_status(&h.orchestrator, "web").await;
    assert_eq!(status.restarts.restarts, 5);
    assert_eq!(restart_events(&h).await.len(), restarted);

    // The backoff is reset: a crash right after is restarted at once, not held back.
    h.runtime
        .set_state(&web.id, ContainerState::Exited(Some(1)));
    let report = h
        .orchestrator
        .reconcile_at(later + Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(report.started, ["hoster-notes-web-g1"]);
    assert!(report.backing_off.is_empty(), "{report:?}");
}

#[tokio::test]
async fn restart_resets_the_monitor_status() {
    let h = shop().await;
    let start = Instant::now();
    h.orchestrator.monitor_at(start).await.unwrap();
    h.prober.answer(8080, Err("HTTP 500"));
    let mut at = start;
    for _ in 0..10 {
        at += Duration::from_secs(30);
        h.orchestrator.monitor_at(at).await.unwrap();
    }
    let (api, _) = service_status(&h.orchestrator, "api").await;
    assert_eq!(api.health.status, HealthStatus::Unhealthy);

    h.prober.answer(8080, Ok("HTTP 200"));
    let outcome = h
        .orchestrator
        .restart_service("notes", "api")
        .await
        .unwrap();
    assert_eq!(outcome, CheckOutcome::Passed);
    let (api, _) = service_status(&h.orchestrator, "api").await;
    assert_eq!(api.health.status, HealthStatus::Unknown);
}

#[tokio::test]
async fn restart_is_refused_for_stopped_unknown_and_containerless_services_and_a_busy_stack() {
    let h = harness().await;
    let with_ci = format!("{SHOP}\n[services.ci]\nimage = \"ghcr.io/acme/notes-ci\"\n");
    let applied = h.apply(&with_ci).await;
    h.finish(applied.deployment.as_ref().unwrap()).await;
    h.runtime.take_starts();
    let o = &h.orchestrator;

    o.stop_service("notes", "worker").await.unwrap();
    let err = o.restart_service("notes", "worker").await.unwrap_err();
    assert!(
        matches!(&err, OrchestratorError::ServiceStopped { service } if service == "worker"),
        "{err:?}"
    );
    assert_eq!(
        err.to_string(),
        "service worker is stopped; start it instead"
    );
    assert!(matches!(
        o.restart_service("ghost", "api").await,
        Err(OrchestratorError::UnknownStack(_))
    ));
    assert!(matches!(
        o.restart_service("notes", "nope").await,
        Err(OrchestratorError::UnknownService(service)) if service == "nope"
    ));
    assert!(matches!(
        o.restart_service("notes", "ci").await,
        Err(OrchestratorError::NotDeployed { .. })
    ));
    // While a deployment of the stack is active.
    let hold = h.runtime.hold_pulls("acme/web");
    let changed = with_ci.replace(
        "image = \"docker.io/acme/web:1\"",
        "image = \"docker.io/acme/web:1\"\nenv = { A = \"1\" }",
    );
    let applied = h.apply(&changed).await;
    hold.reached().await;
    assert!(matches!(
        o.restart_service("notes", "db").await,
        Err(OrchestratorError::StackBusy(stack)) if stack == "notes"
    ));
    hold.release();
    let deployed = h.finish(applied.deployment.as_ref().unwrap()).await;
    assert_eq!(deployed.state, S::Live, "{deployed:?}");

    // A current generation without its container.
    let api = h.container("hoster-notes-api-g1");
    h.runtime.stop(&api.id, Duration::ZERO).await.unwrap();
    h.runtime.remove(&api.id).await.unwrap();
    assert!(matches!(
        o.restart_service("notes", "api").await,
        Err(OrchestratorError::NoContainer { service }) if service == "api"
    ));

    assert!(h.runtime.take_starts().iter().all(|s| !s.contains("-db-")));
    assert!(events(&h, &[EventKind::ServiceRestarted]).await.is_empty());
}

#[tokio::test]
async fn a_deployment_submitted_during_a_restart_waits_for_it_then_runs() {
    let h = shop().await;
    h.prober.hold(8080);
    let restart = tokio::spawn({
        let orchestrator = Arc::clone(&h.orchestrator);
        async move { orchestrator.restart_service("notes", "api").await }
    });
    h.prober.probed(8080).await;
    let applied = h.apply(&changed_web()).await;
    let queued = applied.deployment.clone().unwrap();
    assert_eq!(queued.state, S::Queued);
    tokio::time::sleep(Duration::from_millis(30)).await;
    let (waiting, _) = h
        .orchestrator
        .deployment("notes", queued.deployment)
        .await
        .unwrap();
    assert_eq!(waiting.state, S::Queued);
    assert!(matches!(
        h.orchestrator.restart_service("notes", "web").await,
        Err(OrchestratorError::StackBusy(_))
    ));

    h.prober.release(8080);
    assert_eq!(restart.await.unwrap().unwrap(), CheckOutcome::Passed);
    let deployed = h.finish(&queued).await;
    assert_eq!(deployed.state, S::Live, "{deployed:?}");
    assert!(runs(&h, "api"));
}

/// SHOP with api's check out of its grace at once and healthy after one pass, deployed and
/// seen healthy by a first monitor pass at the returned instant.
async fn quick_and_healthy() -> (Harness, Instant) {
    let h = harness().await;
    let quick = SHOP.replace(
        "start_period = \"300ms\"",
        "start_period = \"300ms\"\nhealthy_after = 1",
    );
    let applied = h.apply(&quick).await;
    h.finish(applied.deployment.as_ref().unwrap()).await;
    let start = Instant::now();
    h.orchestrator.monitor_at(start).await.unwrap();
    let (api, _) = service_status(&h.orchestrator, "api").await;
    assert_eq!(api.health.status, HealthStatus::Healthy);
    (h, start)
}

/// A monitor pass that runs while a Restart is under way does not probe the service: a
/// container in its gap is no failed check.
#[tokio::test]
async fn a_monitor_pass_during_a_restart_leaves_the_service_alone() {
    let (h, start) = quick_and_healthy().await;
    let changed = events(&h, &[EventKind::HealthChanged]).await.len();
    h.prober.hold(8080);
    h.prober.answer(8080, Err("connection refused"));
    let restart = tokio::spawn({
        let orchestrator = Arc::clone(&h.orchestrator);
        async move { orchestrator.restart_service("notes", "api").await }
    });
    h.prober.probed(8080).await;

    // Far past the check's grace: a failure the pass recorded would be a health change.
    let pass = tokio::spawn({
        let orchestrator = Arc::clone(&h.orchestrator);
        async move {
            orchestrator
                .monitor_at(start + Duration::from_secs(30))
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.prober.release(8080);
    let changes = pass.await.unwrap().unwrap();
    assert!(
        !changes.iter().any(
            |c| matches!(c, UiEvent::Health { service, to, .. } if service == "api" && *to == HealthStatus::Unhealthy)
        ),
        "{changes:?}"
    );
    assert!(matches!(
        restart.await.unwrap().unwrap(),
        CheckOutcome::Failed(_)
    ));
    assert_eq!(events(&h, &[EventKind::HealthChanged]).await.len(), changed);
    let (api, _) = service_status(&h.orchestrator, "api").await;
    assert_eq!(api.health.status, HealthStatus::Unknown);
}

/// A monitor pass whose probe was in flight when a Restart began records nothing for the
/// service, even when the probe failed in the gap.
#[tokio::test]
async fn a_monitor_pass_in_flight_during_a_restart_writes_no_health_change() {
    let (h, start) = quick_and_healthy().await;
    let changed = events(&h, &[EventKind::HealthChanged]).await.len();
    h.prober.hold(8080);
    h.prober.answer(8080, Err("connection refused"));
    let pass = tokio::spawn({
        let orchestrator = Arc::clone(&h.orchestrator);
        async move {
            orchestrator
                .monitor_at(start + Duration::from_secs(30))
                .await
        }
    });
    h.prober.probed(8080).await;
    let restart = tokio::spawn({
        let orchestrator = Arc::clone(&h.orchestrator);
        async move { orchestrator.restart_service("notes", "api").await }
    });
    // The Restart's own probe is held too.
    h.prober.probed_times(8080, 2).await;
    h.prober.release(8080);
    let changes = pass.await.unwrap().unwrap();
    assert!(
        !changes
            .iter()
            .any(|c| matches!(c, UiEvent::Health { service, .. } if service == "api")),
        "{changes:?}"
    );
    assert!(matches!(
        restart.await.unwrap().unwrap(),
        CheckOutcome::Failed(_)
    ));
    assert_eq!(events(&h, &[EventKind::HealthChanged]).await.len(), changed);
    let (api, _) = service_status(&h.orchestrator, "api").await;
    assert_eq!(api.health.status, HealthStatus::Unknown);
}

#[tokio::test]
async fn an_open_terminal_ends_with_container_stopped_on_restart() {
    let h = shop().await;
    let api = container_of(&h, "api");
    let session = h
        .runtime
        .open_terminal(
            &api.id,
            &TerminalSpec {
                argv: vec!["sh".into()],
                user: None,
                size: TerminalSize { cols: 80, rows: 24 },
            },
        )
        .await
        .unwrap();
    h.orchestrator
        .restart_service("notes", "api")
        .await
        .unwrap();
    assert_eq!(
        session.handle.exit().await.unwrap(),
        TerminalExit::ContainerStopped
    );
}

/// Waits until `done` holds, polling.
async fn eventually(what: &str, mut done: impl AsyncFnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !done().await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what} within 10 s"));
}

/// The caller of a Stop goes away right after it began: the Stop finishes all the same.
#[tokio::test]
async fn a_stop_whose_caller_goes_away_finishes() {
    let h = shop().await;
    let stop = h.orchestrator.stop_service("notes", "api");
    // Polled once, then dropped, as axum drops a handler whose client disconnected.
    assert!(
        tokio::time::timeout(Duration::ZERO, stop).await.is_err(),
        "the Stop was not under way when dropped"
    );
    eventually("api and worker stopped", async || {
        !runs(&h, "api") && !runs(&h, "worker")
    })
    .await;
    assert_eq!(marked(&h).await, ["api", "worker"]);
    assert!(is_stopped_503(&target(&h.routes, "shop.example.com")));
}

/// The caller of a Start goes away during its probe: the Start finishes and serves the
/// service, rather than leaving the stopped 503 up.
#[tokio::test]
async fn a_start_whose_caller_goes_away_finishes() {
    let h = shop().await;
    h.orchestrator.stop_service("notes", "api").await.unwrap();
    h.prober.hold(8080);
    let start = tokio::spawn({
        let orchestrator = Arc::clone(&h.orchestrator);
        async move { orchestrator.start_service("notes", "api").await }
    });
    h.prober.probed(8080).await;
    start.abort();
    assert!(start.await.unwrap_err().is_cancelled());
    h.prober.release(8080);
    eventually("the Start recorded", async || {
        !events(&h, &[EventKind::ServiceStarted]).await.is_empty()
    })
    .await;
    assert!(matches!(
        target(&h.routes, "shop.example.com"),
        Target::Loopback(_)
    ));
    assert!(runs(&h, "api"));
    assert_eq!(marked(&h).await, ["worker"]);
}

/// The caller of a Restart goes away in the gap: the Restart finishes and ends the gap, so
/// the 503 with `Retry-After` does not last.
#[tokio::test]
async fn a_restart_whose_caller_goes_away_finishes_and_ends_the_gap() {
    let h = shop().await;
    h.prober.hold(8080);
    let restart = tokio::spawn({
        let orchestrator = Arc::clone(&h.orchestrator);
        async move { orchestrator.restart_service("notes", "api").await }
    });
    h.prober.probed(8080).await;
    assert!(is_gap_503(&target(&h.routes, "shop.example.com")));
    restart.abort();
    assert!(restart.await.unwrap_err().is_cancelled());
    h.prober.release(8080);
    eventually("the Restart recorded", async || {
        !events(&h, &[EventKind::ServiceRestarted]).await.is_empty()
    })
    .await;
    assert!(matches!(
        target(&h.routes, "shop.example.com"),
        Target::Loopback(_)
    ));
    assert!(runs(&h, "api"));
    // The slot is free again: another action runs.
    assert_eq!(
        h.orchestrator
            .restart_service("notes", "api")
            .await
            .unwrap(),
        CheckOutcome::Passed
    );
}

/// Restart against a real rootless podman: the same container runs again, started anew, and
/// its route answers 503 with `Retry-After` in the gap. Run with `TEST_HOSTER_PODMAN=1 cargo
/// test`.
#[tokio::test]
async fn restart_on_real_podman() {
    use futures_util::FutureExt;

    use crate::registry::Anonymous;
    use crate::runtime::{ContainerRuntime, PodmanRuntime, PodmanSocket};

    if !std::env::var("TEST_HOSTER_PODMAN").is_ok_and(|v| v == "1") {
        eprintln!("skipped: set TEST_HOSTER_PODMAN=1 to restart on rootless podman");
        return;
    }
    // busybox's httpd as PID 1 ignores SIGTERM, so the stop takes its `stop_timeout`: a gap
    // long enough to look at.
    const STACK: &str = r#"
version = 1
name = "hosterrestart"

[services.api]
image = "docker.io/library/busybox:1.37"
command = ["httpd", "-f", "-p", "8080"]
stop_timeout = "2s"

[services.api.health]
tcp = { port = 8080 }

[[services.api.routes]]
host = "restart.hoster.test"
port = 8080
"#;
    const NAME: &str = "hoster-hosterrestart-api-g1";
    let dir = tempfile::TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("state")).await.unwrap();
    let socket = std::env::var_os("HOSTER_PODMAN_SOCKET").map(std::path::PathBuf::from);
    let runtime = Arc::new(
        PodmanRuntime::connect(&PodmanSocket::from_env(socket.as_deref()))
            .await
            .expect("connect to rootless podman"),
    );
    let routes = Arc::<ArcSwap<RouteTable>>::default();
    let orchestrator = Orchestrator::new(
        store.clone(),
        Arc::clone(&runtime),
        Arc::new(crate::registry::RegistryClient::new(Arc::new(Anonymous)).unwrap()),
        PortAllocator::new(store.clone(), PortRange::try_from(28060..=28075).unwrap()),
        SecretStore::new(store.clone(), &crate::secrets::SecretKey::generate()),
        Settings::default(),
        Arc::clone(&routes),
    );
    let inspect = || {
        let runtime = Arc::clone(&runtime);
        async move {
            let container = runtime
                .list_managed()
                .await
                .unwrap()
                .into_iter()
                .find(|c| c.name == NAME)
                .unwrap_or_else(|| panic!("no container {NAME}"));
            runtime.inspect(&container.id).await.unwrap()
        }
    };

    let applied = orchestrator.apply(STACK).await.unwrap();
    let deployed = orchestrator
        .wait(applied.deployment.unwrap().deployment)
        .await
        .unwrap();
    let result = async {
        assert_eq!(deployed.state, S::Live, "{deployed:?}");
        let before = inspect().await;
        assert!(before.state.is_running());
        assert!(matches!(
            target(&routes, "restart.hoster.test"),
            Target::Loopback(_)
        ));

        let restart = tokio::spawn({
            let orchestrator = Arc::clone(&orchestrator);
            async move { orchestrator.restart_service("hosterrestart", "api").await }
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            while !is_gap_503(&target(&routes, "restart.hoster.test")) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the route answers 503 with Retry-After in the gap");
        assert_eq!(restart.await.unwrap().unwrap(), CheckOutcome::Passed);

        let after = inspect().await;
        assert_eq!(after.id, before.id);
        assert!(after.state.is_running());
        assert!(
            after.started_at > before.started_at,
            "{:?} after {:?}",
            after.started_at,
            before.started_at
        );
        assert!(matches!(
            target(&routes, "restart.hoster.test"),
            Target::Loopback(_)
        ));
    };
    // Clean up whatever the checks say, then report them.
    let checked = std::panic::AssertUnwindSafe(result).catch_unwind().await;
    orchestrator
        .remove(RemoveStack::deleting_volumes(
            "hosterrestart",
            "hosterrestart",
        ))
        .await
        .unwrap();
    if let Err(panic) = checked {
        std::panic::resume_unwind(panic);
    }
}
