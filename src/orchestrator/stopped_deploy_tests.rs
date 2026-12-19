//! Deploys while a service is stopped (ADR-0077 §2, §3): the stopped service's new container
//! is created and committed but never started or probed, the others deploy as always, and a
//! revision that would make a service that is not stopped depend on a stopped one is refused.
//! The orchestrator against [`FakeRuntime`] and a real (temporary) store.

use std::time::Duration;

use super::tests::{NOTES, caller, digest, harness, harness_with, hooked, webhook};
use super::*;
use crate::routing::Target;
use crate::runtime::{ContainerState, Operation};

use DeploymentState as S;

/// NOTES with quick checks on api and web, so a failing check gives up at once.
fn notes() -> String {
    let quick = "interval = \"10ms\"\nstart_period = \"200ms\"\n\n";
    NOTES
        .replace(
            "[services.web]",
            &format!("[services.api.health]\n{quick}[services.web]"),
        )
        .replace(
            "[services.storage]",
            &format!("[services.web.health]\n{quick}[services.storage]"),
        )
}

/// `toml` with `service`'s environment set, so an apply redeploys it.
fn changed(toml: &str, service: &str) -> String {
    let at = format!("[services.{service}]\n");
    assert!(toml.contains(&at), "{service}");
    toml.replace(&at, &format!("{at}env = {{ CHANGED = \"1\" }}\n"))
}

/// `toml` with api depending on web.
fn api_on_web(toml: &str) -> String {
    toml.replace(
        "image = \"ghcr.io/acme/notes-api\"\n",
        "image = \"ghcr.io/acme/notes-api\"\ndepends_on = [\"web\"]\n",
    )
}

/// `notes()` applied and api and web deployed: api g2, web g2, storage g1, all running.
async fn bootstrapped() -> super::tests::Harness {
    let h = harness().await;
    bootstrap(&h, &notes()).await;
    h
}

async fn bootstrap(h: &super::tests::Harness, toml: &str) {
    let applied = h.apply(toml).await;
    assert_eq!(
        h.finish(applied.deployment.as_ref().unwrap()).await.state,
        S::Live
    );
    assert_eq!(
        h.finish(&h.deploy(&[("api", 1), ("web", 1)]).await)
            .await
            .state,
        S::Live
    );
    h.runtime.take_starts();
    h.runtime.take_stops();
    h.prober.take_probes();
}

/// Waits until deployment `id` is in `state`.
async fn reaches(h: &super::tests::Harness, id: DeploymentId, state: DeploymentState) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let deployment = h.store.deployment(id).await.unwrap().unwrap();
            if deployment.state == state {
                return;
            }
            assert!(
                !deployment.state.is_terminal(),
                "ended in {}",
                deployment.state
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("deployment never reached {state}"));
}

fn octocat() -> Operator {
    Operator::from("octocat")
}

async fn stop(h: &super::tests::Harness, service: &str) {
    let operator = octocat();
    h.orchestrator
        .by(&operator)
        .stop_service("notes", service)
        .await
        .unwrap();
    h.runtime.take_stops();
    h.runtime.take_starts();
    h.prober.take_probes();
}

fn target(h: &super::tests::Harness, host: &str, path: &str) -> Option<Target> {
    h.routes
        .load()
        .lookup(host, path)
        .map(|route| route.target.clone())
}

fn web(h: &super::tests::Harness) -> Target {
    target(h, "notes.example.com", "/").expect("web has a route")
}

fn is_stopped_503(target: &Target) -> bool {
    matches!(target, Target::Unavailable { retry_after: None })
}

fn served_generation(target: &Target) -> Option<u32> {
    match target {
        Target::Loopback(upstream) => Some(upstream.generation),
        _ => None,
    }
}

fn probed_port(probes: &[String], port: u16) -> bool {
    let pattern = format!("container port {port} ");
    probes.iter().any(|p| p.contains(&pattern))
}

async fn pointer(h: &super::tests::Harness, service: &str) -> (u32, String) {
    let p = h
        .store
        .services("notes")
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.service == service)
        .unwrap();
    (p.generation, p.digest)
}

async fn marked(h: &super::tests::Harness) -> Vec<String> {
    h.store
        .stopped_services("notes")
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.service)
        .collect()
}

fn pulls(h: &super::tests::Harness) -> usize {
    h.runtime
        .calls()
        .into_iter()
        .filter(|op| *op == Operation::PullImage)
        .count()
}

#[tokio::test]
async fn a_new_digest_for_a_stopped_service_is_deployed_and_kept_stopped_until_start() {
    let h = bootstrapped().await;
    stop(&h, "web").await;
    let mark = h.store.stopped_services("notes").await.unwrap();

    let outcome = h.deploy(&[("web", 2)]).await;
    let done = h.finish(&outcome).await;
    assert_eq!(done.state, S::Live, "{done:?}");
    assert_eq!(done.skipped, ["web"]);
    assert_eq!(
        h.store.deployment(done.id).await.unwrap().unwrap().skipped,
        ["web"]
    );

    // Committed at the new digest, still marked as of the stop, never started or probed.
    assert_eq!(pointer(&h, "web").await, (3, digest(2)));
    assert_eq!(h.store.stopped_services("notes").await.unwrap(), mark);
    assert_eq!(
        h.container("hoster-notes-web-g3").state,
        ContainerState::Created
    );
    assert!(
        !h.container_names()
            .contains(&"hoster-notes-web-g2".to_owned())
    );
    assert!(h.runtime.take_starts().is_empty());
    assert!(h.runtime.take_stops().is_empty(), "the old one was exited");
    assert!(!probed_port(&h.prober.take_probes(), 80));
    assert!(is_stopped_503(&web(&h)));
    // The other routes are served as before.
    assert_eq!(
        target(&h, "notes.example.com", "/api/x")
            .as_ref()
            .and_then(served_generation),
        Some(2)
    );

    // The deployment says so, once per skipped service; its events keep their kinds.
    let notes = h.notes(done.id).await;
    assert!(
        notes.contains(&(
            S::Starting,
            "creating web without starting it: it is stopped".to_owned()
        )),
        "{notes:?}"
    );
    let kept: Vec<_> = notes
        .iter()
        .filter(|(_, n)| n.starts_with("web: deployed, kept stopped (stopped by @octocat on "))
        .collect();
    assert_eq!(kept.len(), 1, "{notes:?}");
    assert_eq!(kept[0].0, S::CleaningUp);

    let status = h.orchestrator.status().await.unwrap().remove(0);
    let web_status = status.services.iter().find(|s| s.name == "web").unwrap();
    assert!(
        matches!(&web_status.state, ServiceState::Stopped { generation: 3, digest: d, by, .. }
            if *d == digest(2) && by.as_deref() == Some("octocat")),
        "{:?}",
        web_status.state
    );

    // A reconcile pass leaves the created container alone.
    let report = h.orchestrator.reconcile().await.unwrap();
    assert!(report.started.is_empty(), "{report:?}");
    assert!(report.removed.is_empty(), "{report:?}");

    // Start runs the new digest, checked, and routes it.
    let started = h.orchestrator.start_service("notes", "web").await.unwrap();
    assert_eq!(started, StartOutcome::Started(CheckOutcome::Passed));
    assert_eq!(h.runtime.take_starts(), ["hoster-notes-web-g3"]);
    assert!(probed_port(&h.prober.take_probes(), 80));
    assert_eq!(served_generation(&web(&h)), Some(3));
    assert!(marked(&h).await.is_empty());
}

#[tokio::test]
async fn start_after_a_deploy_while_stopped_reports_a_failed_check_and_rolls_nothing_back() {
    let h = bootstrapped().await;
    stop(&h, "web").await;
    let done = h.finish(&h.deploy(&[("web", 2)]).await).await;
    assert_eq!(done.state, S::Live);
    let deployments = h.store.deployments("notes", 100).await.unwrap().len();

    h.prober.answer(80, Err("connection refused"));
    let outcome = h.orchestrator.start_service("notes", "web").await.unwrap();
    let StartOutcome::Started(CheckOutcome::Failed(reason)) = &outcome else {
        panic!("{outcome:?}");
    };
    assert!(reason.contains("connection refused"), "{reason}");
    // The new generation runs and is routed, the mark is gone, and nothing was redeployed.
    assert_eq!(pointer(&h, "web").await, (3, digest(2)));
    assert!(h.container("hoster-notes-web-g3").state.is_running());
    assert_eq!(served_generation(&web(&h)), Some(3));
    assert!(marked(&h).await.is_empty());
    assert_eq!(
        h.store.deployments("notes", 100).await.unwrap().len(),
        deployments
    );
    // Left to the reconciler as any running service.
    let report = h.orchestrator.reconcile().await.unwrap();
    assert!(report.adopted.contains(&"hoster-notes-web-g3".to_owned()));
}

#[tokio::test]
async fn an_applied_config_change_to_stopped_services_opens_no_gap_and_starts_nothing() {
    let h = bootstrapped().await;
    // storage is stop-first: stopped, it is not replaced behind a gap.
    stop(&h, "storage").await;
    stop(&h, "web").await;
    let applied = h
        .apply(&changed(&changed(&notes(), "storage"), "web"))
        .await;
    assert_eq!(applied.changed, ["storage", "web"]);
    let done = h.finish(applied.deployment.as_ref().unwrap()).await;
    assert_eq!(done.state, S::Live, "{done:?}");
    assert_eq!(done.skipped, ["storage", "web"]);
    assert!(!h.states(done.id).await.contains(&S::Aborting));
    assert!(h.runtime.take_starts().is_empty());
    assert!(h.runtime.take_stops().is_empty());
    assert!(h.prober.take_probes().is_empty());
    assert!(
        !h.notes(done.id)
            .await
            .iter()
            .any(|(_, n)| n.starts_with("replacing ")),
        "no replacement"
    );
    for (service, generation) in [("storage", 3), ("web", 3)] {
        let container = h.container(&format!("hoster-notes-{service}-g{generation}"));
        assert_eq!(container.state, ContainerState::Created, "{service}");
        assert_eq!(pointer(&h, service).await.0, generation);
    }
    assert_eq!(
        h.container_names(),
        [
            "hoster-notes-api-g2",
            "hoster-notes-storage-g3",
            "hoster-notes-web-g3"
        ]
    );
    assert!(is_stopped_503(
        &target(&h, "s3.notes.example.com", "/").unwrap()
    ));
    assert_eq!(marked(&h).await, ["storage", "web"]);
    // The new config is what Start runs.
    h.orchestrator
        .start_service("notes", "storage")
        .await
        .unwrap();
    assert_eq!(h.runtime.take_starts(), ["hoster-notes-storage-g3"]);
    assert!(
        h.spec_of("hoster-notes-storage-g3")
            .env
            .contains_key("CHANGED")
    );
}

#[tokio::test]
async fn a_rollback_never_starts_a_stopped_service() {
    let h = bootstrapped().await;
    let good = h.store.deployments("notes", 1).await.unwrap().remove(0);
    assert_eq!(
        h.finish(&h.deploy(&[("web", 2)]).await).await.state,
        S::Live
    );
    stop(&h, "web").await;

    let outcome = h.orchestrator.rollback("notes", good.id).await.unwrap();
    let rolled = h.finish(&outcome).await;
    assert_eq!(rolled.state, S::Live, "{rolled:?}");
    assert_eq!(rolled.skipped, ["web"]);
    assert_eq!(pointer(&h, "web").await, (4, digest(1)));
    assert_eq!(
        h.container("hoster-notes-web-g4").state,
        ContainerState::Created
    );
    assert!(h.runtime.take_starts().is_empty());
    assert!(is_stopped_503(&web(&h)));
    assert_eq!(marked(&h).await, ["web"]);
}

#[tokio::test]
async fn a_webhook_deploy_to_a_stopped_service_keeps_it_stopped() {
    let h = harness().await;
    bootstrap(&h, &hooked()).await;
    stop(&h, "web").await;
    let outcome = h
        .orchestrator
        .deploy_webhook(webhook(
            "notes",
            &[("api", 2), ("web", 2)],
            caller(42, "refs/tags/v1.4.2"),
        ))
        .await
        .unwrap();
    let done = h.finish(&outcome).await;
    assert_eq!(done.state, S::Live, "{done:?}");
    assert_eq!(done.skipped, ["web"]);
    assert_eq!(h.runtime.take_starts(), ["hoster-notes-api-g3"]);
    assert_eq!(
        h.container("hoster-notes-web-g3").state,
        ContainerState::Created
    );
    // A deployment that skips nothing says so.
    let again = h
        .orchestrator
        .deploy_webhook(webhook(
            "notes",
            &[("api", 3)],
            caller(42, "refs/tags/v1.4.2"),
        ))
        .await
        .unwrap();
    let again = h.finish(&again).await;
    assert_eq!(again.state, S::Live);
    assert!(again.skipped.is_empty());
}

#[tokio::test]
async fn a_mixed_deployment_deploys_the_running_services_with_zero_downtime() {
    let h = harness_with(Duration::from_millis(200)).await;
    bootstrap(&h, &notes()).await;
    stop(&h, "web").await;
    h.prober.hold(9000);
    // One deployment: web stopped, api running start-first, storage running stop-first.
    let applied = h
        .apply(&changed(
            &changed(&changed(&notes(), "api"), "web"),
            "storage",
        ))
        .await;
    assert_eq!(applied.changed, ["api", "storage", "web"]);
    let id = applied.deployment.as_ref().unwrap().deployment;

    // While storage is in its gap, api's old generation still serves and web stays stopped.
    reaches(&h, id, S::Replacing).await;
    h.prober.probed(9000).await;
    assert_eq!(
        target(&h, "notes.example.com", "/api/x")
            .as_ref()
            .and_then(served_generation),
        Some(2)
    );
    assert!(matches!(
        target(&h, "s3.notes.example.com", "/").unwrap(),
        Target::Unavailable {
            retry_after: Some(_)
        }
    ));
    assert!(is_stopped_503(&web(&h)));
    h.prober.release(9000);

    let done = h.finish(applied.deployment.as_ref().unwrap()).await;
    assert_eq!(done.state, S::Live, "{done:?}");
    assert_eq!(done.skipped, ["web"]);
    let mut starts = h.runtime.take_starts();
    starts.sort();
    assert_eq!(starts, ["hoster-notes-api-g3", "hoster-notes-storage-g3"]);
    // Only storage's old container was stopped by the deployment, behind its gap.
    let stops: Vec<String> = h.runtime.take_stops().into_iter().map(|s| s.0).collect();
    assert_eq!(stops, ["hoster-notes-storage-g1", "hoster-notes-api-g2"]);
    assert_eq!(
        target(&h, "notes.example.com", "/api/x")
            .as_ref()
            .and_then(served_generation),
        Some(3)
    );
    assert_eq!(
        target(&h, "s3.notes.example.com", "/")
            .as_ref()
            .and_then(served_generation),
        Some(3)
    );
    assert!(is_stopped_503(&web(&h)));
    assert_eq!(
        h.container("hoster-notes-web-g3").state,
        ContainerState::Created
    );
    assert_eq!(
        h.container_names(),
        [
            "hoster-notes-api-g3",
            "hoster-notes-storage-g3",
            "hoster-notes-web-g3"
        ]
    );
}

#[tokio::test]
async fn an_abort_leaves_a_stopped_service_stopped_at_its_old_pointer() {
    let h = bootstrapped().await;
    stop(&h, "web").await;
    h.prober.answer(8080, Err("connection refused"));
    let done = h.finish(&h.deploy(&[("api", 2), ("web", 2)]).await).await;
    assert_eq!(done.state, S::Failed, "{done:?}");

    assert_eq!(pointer(&h, "web").await, (2, digest(1)));
    assert_eq!(marked(&h).await, ["web"]);
    assert_eq!(
        h.container("hoster-notes-web-g2").state,
        ContainerState::Exited(Some(0))
    );
    assert!(
        !h.container_names()
            .contains(&"hoster-notes-web-g3".to_owned())
    );
    assert_eq!(h.runtime.take_starts(), ["hoster-notes-api-g3"]);
    assert!(is_stopped_503(&web(&h)));
}

#[tokio::test]
async fn a_target_a_stopped_service_already_has_is_a_noop() {
    let h = bootstrapped().await;
    stop(&h, "web").await;
    assert_eq!(h.deploy(&[("web", 1)]).await.state, S::Noop);
    assert_eq!(
        h.finish(&h.deploy(&[("web", 2)]).await).await.state,
        S::Live
    );
    assert_eq!(h.deploy(&[("web", 2)]).await.state, S::Noop);
    // And re-applying the active revision deploys nothing.
    let applied = h.apply(&notes()).await;
    assert!(applied.deployment.is_none());
    assert!(h.runtime.take_starts().is_empty());
}

#[tokio::test]
async fn a_revision_that_drops_a_stopped_service_removes_its_container_and_mark() {
    let h = bootstrapped().await;
    stop(&h, "web").await;
    let without_web = notes()
        .replace(
            "[services.web.health]\ninterval = \"10ms\"\nstart_period = \"200ms\"\n\n",
            "",
        )
        .replace(
        "[services.web]\nimage = \"ghcr.io/acme/notes-web\"\n\n[[services.web.routes]]\nhost = \"notes.example.com\"\nport = 80\n",
        "",
    );
    assert!(!without_web.contains("services.web"));
    let applied = h.apply(&without_web).await;
    assert_eq!(applied.changed, ["web"]);
    let done = h.finish(applied.deployment.as_ref().unwrap()).await;
    assert_eq!(done.state, S::Live, "{done:?}");
    assert!(done.skipped.is_empty());
    assert_eq!(
        h.container_names(),
        ["hoster-notes-api-g2", "hoster-notes-storage-g1"]
    );
    assert!(marked(&h).await.is_empty());
    assert!(target(&h, "notes.example.com", "/").is_none());
}

#[tokio::test]
async fn an_apply_that_makes_a_running_service_depend_on_a_stopped_one_is_refused() {
    let h = bootstrapped().await;
    stop(&h, "web").await;
    let revisions = h.store.latest_revision("notes").await.unwrap().unwrap();
    let pulled = pulls(&h);
    let file = changed(&api_on_web(&notes()), "api");
    let expected = "api depends on web, which is stopped; start web or apply without the edge";

    for err in [
        h.orchestrator.preview(&file).await.unwrap_err(),
        h.orchestrator.apply(&file).await.unwrap_err(),
    ] {
        assert!(
            matches!(&err, OrchestratorError::StoppedDependency(edge)
                if edge.service.as_ref() == "api" && edge.dependency.as_ref() == "web"),
            "{err:?}"
        );
        assert_eq!(err.to_string(), expected);
    }
    // The editor's check says so at the edge.
    let report = h.orchestrator.check_file(&file).await.unwrap();
    assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
    assert_eq!(report.errors[0].message, expected);
    assert_eq!(report.errors[0].path.to_string(), "services.api.depends_on");
    // Nothing stored or pulled.
    assert_eq!(
        h.store.latest_revision("notes").await.unwrap().unwrap().id,
        revisions.id
    );
    assert_eq!(pulls(&h), pulled);

    // A new service is not stopped either; a stopped one may depend on a stopped one.
    let new = notes().replace(
        "[services.storage]",
        "[services.extra]\nimage = \"docker.io/acme/extra:1\"\ndepends_on = [\"web\"]\n\n\
         [services.storage]",
    );
    assert!(matches!(
        h.orchestrator.apply(&new).await,
        Err(OrchestratorError::StoppedDependency(edge)) if edge.service.as_ref() == "extra"
    ));
    stop(&h, "api").await;
    let both = h.apply(&api_on_web(&notes())).await;
    assert!(
        both.deployment.is_none(),
        "depends_on alone changes nothing"
    );
    // Once web is started again, the edge is fine.
    h.orchestrator.start_service("notes", "web").await.unwrap();
    h.orchestrator.start_service("notes", "api").await.unwrap();
    h.apply(&file).await;
}

#[tokio::test]
async fn a_rollback_to_a_revision_with_an_edge_to_a_stopped_service_is_refused() {
    let h = bootstrapped().await;
    // Revision 2: api depends on web, deployed while web runs.
    let applied = h.apply(&changed(&api_on_web(&notes()), "api")).await;
    let with_edge = h.finish(applied.deployment.as_ref().unwrap()).await;
    assert_eq!(with_edge.state, S::Live);
    // Revision 3: without the edge.
    let applied = h.apply(&notes()).await;
    assert_eq!(
        h.finish(applied.deployment.as_ref().unwrap()).await.state,
        S::Live
    );
    stop(&h, "web").await;
    assert_eq!(marked(&h).await, ["web"], "api does not depend on web now");
    let deployments = h.store.deployments("notes", 100).await.unwrap().len();
    let pulled = pulls(&h);

    let err = h
        .orchestrator
        .rollback("notes", with_edge.id)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "api depends on web, which is stopped; start web or apply without the edge"
    );
    assert_eq!(
        h.store
            .latest_revision("notes")
            .await
            .unwrap()
            .unwrap()
            .revision,
        3
    );
    assert_eq!(
        h.store.deployments("notes", 100).await.unwrap().len(),
        deployments
    );
    assert_eq!(pulls(&h), pulled);
}

#[tokio::test]
async fn validating_rejects_a_deployment_whose_revision_has_an_edge_to_a_stopped_service() {
    let h = bootstrapped().await;
    // `depends_on` alone redeploys nothing, so the revision with the edge is active while the
    // committed one has none; web is stopped without taking api along.
    let applied = h.apply(&api_on_web(&notes())).await;
    assert!(applied.deployment.is_none());
    stop(&h, "web").await;
    assert_eq!(marked(&h).await, ["web"]);
    let pulled = pulls(&h);

    let done = h.finish(&h.deploy(&[("api", 2)]).await).await;
    assert_eq!(done.state, S::Rejected, "{done:?}");
    assert_eq!(
        done.error.as_deref(),
        Some("api depends on web, which is stopped; start web or apply without the edge")
    );
    assert_eq!(pulls(&h), pulled);
    assert_eq!(pointer(&h, "api").await, (2, digest(1)));
}

/// A deploy while stopped against a real rootless podman: the new digest's container is created
/// and not started, and Start runs it healthy with the old one gone. Run with
/// `TEST_HOSTER_PODMAN=1 cargo test`.
#[tokio::test]
async fn a_deploy_while_stopped_on_real_podman() {
    use futures_util::FutureExt;

    use crate::config::PortRange;
    use crate::registry::{Anonymous, RegistryClient};
    use crate::runtime::{ContainerRuntime, PodmanRuntime, PodmanSocket};
    use crate::secrets::{SecretKey, SecretStore};
    use crate::store::Store;

    if !std::env::var("TEST_HOSTER_PODMAN").is_ok_and(|v| v == "1") {
        eprintln!("skipped: set TEST_HOSTER_PODMAN=1 to deploy to a stopped service on podman");
        return;
    }
    const STACK: &str = r#"
version = 1
name = "hosterkeep"

[services.api]
image = "ghcr.io/containerd/busybox"
command = ["httpd", "-f", "-p", "8080"]
stop_timeout = "1s"

[services.api.health]
tcp = { port = 8080 }

[[services.api.routes]]
host = "keep.hoster.test"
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
    let registry = Arc::new(RegistryClient::new(Arc::new(Anonymous)).unwrap());
    let resolve = |tag: &'static str| {
        let registry = Arc::clone(&registry);
        async move {
            registry
                .resolve(&format!("ghcr.io/containerd/busybox:{tag}").parse().unwrap())
                .await
                .unwrap()
                .digest()
                .to_string()
        }
    };
    let (first, second) = (resolve("1.36").await, resolve("1.32").await);
    assert_ne!(first, second);
    let orchestrator = Orchestrator::new(
        store.clone(),
        Arc::clone(&runtime),
        registry,
        PortAllocator::new(store.clone(), PortRange::try_from(28060..=28075).unwrap()),
        SecretStore::new(store.clone(), &SecretKey::generate()),
        Settings {
            settle: Duration::from_secs(1),
            ..Settings::default()
        },
        Arc::default(),
    );
    let deploy = |digest: String| {
        let orchestrator = Arc::clone(&orchestrator);
        async move {
            let outcome = orchestrator
                .deploy(
                    "hosterkeep",
                    DigestSet::from([("api".into(), digest)]),
                    DeploymentSource::Manual,
                )
                .await
                .unwrap();
            orchestrator.wait(outcome.deployment).await.unwrap()
        }
    };
    let containers = || {
        let runtime = Arc::clone(&runtime);
        async move {
            let mut containers: Vec<(String, bool)> = runtime
                .list_managed()
                .await
                .unwrap()
                .into_iter()
                .filter(|c| c.name.starts_with("hoster-hosterkeep-"))
                .map(|c| (c.name, c.state.is_running()))
                .collect();
            containers.sort();
            containers
        }
    };

    orchestrator.apply(STACK).await.unwrap();
    let result = async {
        let deployed = deploy(first.clone()).await;
        assert_eq!(deployed.state, S::Live, "{deployed:?}");
        let g = deployed.generation.unwrap();
        orchestrator
            .stop_service("hosterkeep", "api")
            .await
            .unwrap();

        let kept = deploy(second.clone()).await;
        assert_eq!(kept.state, S::Live, "{kept:?}");
        assert_eq!(kept.skipped, ["api"]);
        let new = kept.generation.unwrap();
        assert_eq!(
            containers().await,
            [(format!("hoster-hosterkeep-api-g{new}"), false)],
            "no container of api runs, and the old one (g{g}) is gone"
        );

        let started = orchestrator
            .start_service("hosterkeep", "api")
            .await
            .unwrap();
        assert_eq!(started, StartOutcome::Started(CheckOutcome::Passed));
        assert_eq!(
            containers().await,
            [(format!("hoster-hosterkeep-api-g{new}"), true)]
        );
        let pointer = store.services("hosterkeep").await.unwrap().remove(0);
        assert_eq!((pointer.generation, pointer.digest), (new, second.clone()));
    };
    // Clean up whatever the checks say, then report them.
    let checked = std::panic::AssertUnwindSafe(result).catch_unwind().await;
    orchestrator
        .remove(RemoveStack::deleting_volumes("hosterkeep", "hosterkeep"))
        .await
        .unwrap();
    if let Err(panic) = checked {
        std::panic::resume_unwind(panic);
    }
}

/// `notes()` with a CI-built worker depending on api, `api_update` being api's update order.
fn with_worker(api_update: &str) -> String {
    notes().replace(
        "image = \"ghcr.io/acme/notes-api\"\n",
        &format!("image = \"ghcr.io/acme/notes-api\"\nupdate = \"{api_update}\"\n"),
    ) + "\n[services.worker]\nimage = \"ghcr.io/acme/notes-worker\"\ndepends_on = [\"api\"]\n"
}

/// A new digest for api while worker, which depends on it, is stopped: the deployment ends
/// `Live` and serves the new api, and worker stays stopped, neither started nor skipped.
async fn a_new_digest_under_a_stopped_dependent(api_update: &str) {
    let h = harness().await;
    let applied = h.apply(&with_worker(api_update)).await;
    if let Some(deployment) = applied.deployment.as_ref() {
        assert_eq!(h.finish(deployment).await.state, S::Live);
    }
    let all = h.deploy(&[("api", 1), ("web", 1), ("worker", 1)]).await;
    assert_eq!(h.finish(&all).await.state, S::Live);
    stop(&h, "worker").await;
    assert_eq!(marked(&h).await, ["worker"]);
    let (worker_generation, _) = pointer(&h, "worker").await;

    let outcome = h.deploy(&[("api", 3)]).await;
    let done = h.finish(&outcome).await;
    assert_eq!(done.state, S::Live, "{done:?}");
    assert!(done.skipped.is_empty(), "{done:?}");

    let (api_generation, api_digest) = pointer(&h, "api").await;
    assert_eq!(api_digest, digest(3));
    assert_eq!(
        target(&h, "notes.example.com", "/api/x")
            .as_ref()
            .and_then(served_generation),
        Some(api_generation)
    );
    let starts = h.runtime.take_starts();
    assert!(starts.iter().all(|s| !s.contains("worker")), "{starts:?}");
    assert_eq!(pointer(&h, "worker").await.0, worker_generation);
    assert!(
        !h.container(&format!("hoster-notes-worker-g{worker_generation}"))
            .state
            .is_running()
    );
    assert_eq!(marked(&h).await, ["worker"]);
    let report = h.orchestrator.reconcile().await.unwrap();
    assert!(report.started.is_empty(), "{report:?}");
}

#[tokio::test]
async fn a_start_first_service_deploys_while_its_dependent_is_stopped() {
    a_new_digest_under_a_stopped_dependent("start-first").await;
}

#[tokio::test]
async fn a_stop_first_service_deploys_while_its_dependent_is_stopped() {
    a_new_digest_under_a_stopped_dependent("stop-first").await;
}
