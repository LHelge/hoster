//! Deleting one kept volume of a live stack (ADR-0077 §7): the orchestrator against
//! [`FakeRuntime`] and a real (temporary) store.

use std::sync::LazyLock;
use std::time::Duration;

use super::tests::{NOTES, harness, harness_with};
use super::*;
use crate::runtime::{ContainerSpec, Labels, Operation, VolumeSpec};
use crate::store::{Event, EventKind, EventQuery, Severity};

use DeploymentState as S;

/// The operator the tests act as.
static OCTOCAT: LazyLock<Operator> = LazyLock::new(|| Operator::from("octocat"));

/// The kept volume of the tests: revision 1's storage mounts it, revision 2 no longer does.
const OLD: &str = "hoster-notes-old";

/// NOTES with storage mounting a second volume, `old`.
fn with_old() -> String {
    NOTES.replace("data = \"/data\"\n", "data = \"/data\"\nold = \"/old\"\n")
}

/// Revision 1 ([`with_old`]) deployed, then revision 2 (NOTES) deployed: `old` is kept.
/// Returns the spec of revision 1's storage container, which mounted it.
async fn kept() -> (tests::Harness, ContainerSpec) {
    let h = harness().await;
    let first = h.apply(&with_old()).await;
    assert_eq!(
        h.finish(first.deployment.as_ref().unwrap()).await.state,
        S::Live
    );
    let storage = h
        .runtime
        .containers()
        .into_iter()
        .find(|c| c.name.starts_with("hoster-notes-storage-"))
        .unwrap();
    let spec = h.runtime.spec(&storage.id).unwrap();
    let second = h.apply(NOTES).await;
    assert_eq!(
        h.finish(second.deployment.as_ref().unwrap()).await.state,
        S::Live
    );
    assert!(h.runtime.volume_names().contains(&OLD.to_owned()));
    (h, spec)
}

impl tests::Harness {
    /// The `volume_deleted` events, oldest first.
    async fn volume_events(&self) -> Vec<Event> {
        let query = EventQuery {
            kinds: [EventKind::VolumeDeleted].into(),
            limit: EventQuery::MAX,
            ..EventQuery::default()
        };
        let mut events = self.store.event_page(&query).await.unwrap().events;
        events.reverse();
        events
    }

    /// Replaces volume `name` by one with `labels`, as if restored by hand or another stack's.
    async fn relabel(&self, name: &str, labels: Labels) {
        self.runtime.remove_volume(name).await.unwrap();
        self.runtime
            .ensure_volume(&VolumeSpec {
                name: name.to_owned(),
                labels,
            })
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_kept_volume_is_deleted_with_an_event_naming_the_operator() {
    let (h, _) = kept().await;
    assert_eq!(
        h.orchestrator.stack_volumes("notes").await.unwrap(),
        [
            StackVolume {
                name: "hoster-notes-data".into(),
                standing: VolumeStanding::InForce(InForce::Active(2)),
            },
            StackVolume {
                name: OLD.into(),
                standing: VolumeStanding::Kept,
            },
        ]
    );

    let deleted = h
        .orchestrator
        .by(&OCTOCAT)
        .delete_volume("notes", OLD, OLD)
        .await
        .unwrap();
    assert_eq!(deleted, VolumeDeletion::Deleted);
    assert_eq!(h.runtime.volume_names(), ["hoster-notes-data"]);
    let [event] = h.volume_events().await.try_into().unwrap();
    assert_eq!(event.severity, Severity::Warning);
    assert_eq!(event.stack.as_deref(), Some("notes"));
    assert_eq!(
        event.message,
        "Deleted the volume hoster-notes-old of notes"
    );
    let meta = event.meta.unwrap();
    assert!(meta.contains("volume hoster-notes-old"), "{meta}");
    assert!(meta.contains("@octocat"), "{meta}");

    // A kept volume that is gone is no longer listed, and deleting it again is no error.
    assert_eq!(
        h.orchestrator.stack_volumes("notes").await.unwrap().len(),
        1
    );
    assert_eq!(
        h.orchestrator
            .by(&OCTOCAT)
            .delete_volume("notes", OLD, OLD)
            .await
            .unwrap(),
        VolumeDeletion::AlreadyGone
    );
    assert_eq!(
        h.volume_events().await.len(),
        1,
        "no event for a volume already gone"
    );
}

#[tokio::test]
async fn a_volume_that_is_not_kept_or_not_the_stacks_is_refused_and_kept() {
    let (h, _) = kept().await;
    let o = &h.orchestrator;
    let all = h.runtime.volume_names();

    assert!(matches!(
        o.delete_volume("notes", OLD, "hoster-notes-ol").await,
        Err(OrchestratorError::VolumeNameConfirmation { volume }) if volume == OLD
    ));
    assert!(matches!(
        o.delete_volume("notes", "hoster-notes-data", "hoster-notes-data")
            .await,
        Err(OrchestratorError::VolumeInForce {
            revision: InForce::Active(2),
            ..
        })
    ));
    // Another stack's volume, and a name no revision declared.
    h.runtime
        .ensure_volume(&VolumeSpec::for_stack(
            &"other".parse().unwrap(),
            &"data".parse().unwrap(),
        ))
        .await
        .unwrap();
    for name in ["hoster-other-data", "hoster-notes-nope", "postgres"] {
        assert!(
            matches!(
                o.delete_volume("notes", name, name).await,
                Err(OrchestratorError::UnknownVolume { .. })
            ),
            "{name}"
        );
    }
    assert!(matches!(
        o.delete_volume("ghost", OLD, OLD).await,
        Err(OrchestratorError::UnknownStack(_))
    ));

    // Declared by an earlier revision, but not labelled for the stack.
    h.relabel(OLD, Labels::new()).await;
    assert!(matches!(
        o.delete_volume("notes", OLD, OLD).await,
        Err(OrchestratorError::ForeignVolume { owner: None, .. })
    ));
    h.relabel(
        OLD,
        Labels::from([(label::STACK.into(), "notes-old".into())]),
    )
    .await;
    assert!(matches!(
        o.delete_volume("notes", OLD, OLD).await,
        Err(OrchestratorError::ForeignVolume { owner: Some(owner), .. }) if owner == "notes-old"
    ));
    assert_eq!(
        o.stack_volumes("notes").await.unwrap()[1].standing,
        VolumeStanding::NotLabelled {
            owner: Some("notes-old".into())
        }
    );

    let mut expected = all;
    expected.push("hoster-other-data".into());
    expected.sort();
    assert_eq!(h.runtime.volume_names(), expected, "nothing was deleted");
    assert!(h.volume_events().await.is_empty());
}

#[tokio::test]
async fn a_volume_of_the_last_committed_revision_is_refused_after_a_failed_deploy() {
    let h = harness().await;
    let first = h.apply(&with_old()).await;
    assert_eq!(
        h.finish(first.deployment.as_ref().unwrap()).await.state,
        S::Live
    );
    h.runtime.fail_next(
        Operation::CreateContainer,
        RuntimeError::Api {
            operation: Operation::CreateContainer,
            message: "boom".into(),
        },
    );
    let second = h.apply(NOTES).await;
    assert_eq!(
        h.finish(second.deployment.as_ref().unwrap()).await.state,
        S::Failed
    );

    // The active revision 2 no longer declares it, but revision 1's containers still run.
    assert_eq!(
        h.orchestrator.stack_volumes("notes").await.unwrap()[1],
        StackVolume {
            name: OLD.into(),
            standing: VolumeStanding::InForce(InForce::Committed(1)),
        }
    );
    assert!(matches!(
        h.orchestrator.delete_volume("notes", OLD, OLD).await,
        Err(OrchestratorError::VolumeInForce {
            revision: InForce::Committed(1),
            ..
        })
    ));
    assert!(h.runtime.volume_names().contains(&OLD.to_owned()));
}

#[tokio::test]
async fn a_revision_in_force_that_no_longer_parses_lists_the_volumes_but_deletes_none() {
    let (h, _) = kept().await;
    // As if a newer hoster had applied it: the active revision 2 no longer parses.
    let url = format!("sqlite://{}", h.store.path().display());
    let db = sqlx::SqlitePool::connect(&url).await.unwrap();
    sqlx::query("UPDATE stack_revisions SET toml = 'version = 99' WHERE revision = 2")
        .execute(&db)
        .await
        .unwrap();
    db.close().await;

    let unknown = VolumeStanding::Unknown { revision: 2 };
    assert_eq!(
        h.orchestrator.stack_volumes("notes").await.unwrap(),
        [
            StackVolume {
                name: "hoster-notes-data".into(),
                standing: unknown.clone(),
            },
            StackVolume {
                name: OLD.into(),
                standing: unknown,
            },
        ]
    );
    let refused = h.orchestrator.delete_volume("notes", OLD, OLD).await;
    assert!(
        matches!(&refused, Err(OrchestratorError::Unsupported(why)) if why.contains("revision 2")),
        "{refused:?}"
    );
    assert!(h.runtime.volume_names().contains(&OLD.to_owned()));
}

#[tokio::test]
async fn a_volume_in_use_is_refused_naming_the_container_and_never_forced() {
    let (h, spec) = kept().await;
    // A leftover of an old generation that still mounts it.
    let mut leftover = spec;
    leftover.name = "hoster-notes-storage-g9".into();
    h.runtime.create_container(&leftover).await.unwrap();

    let refused = h.orchestrator.delete_volume("notes", OLD, OLD).await;
    assert!(
        matches!(
            &refused,
            Err(OrchestratorError::VolumeInUse { volume, containers })
                if volume == OLD && containers == &["hoster-notes-storage-g9"]
        ),
        "{refused:?}"
    );
    assert_eq!(
        refused.unwrap_err().to_string(),
        "volume hoster-notes-old is in use by container hoster-notes-storage-g9; it is not \
         deleted while a container mounts it"
    );
    assert!(h.runtime.volume_names().contains(&OLD.to_owned()));
    assert!(h.volume_events().await.is_empty());
}

#[tokio::test]
async fn a_delete_is_refused_while_a_deployment_is_active() {
    let h = harness_with(Duration::from_millis(20)).await;
    let first = h.apply(&with_old()).await;
    assert_eq!(
        h.finish(first.deployment.as_ref().unwrap()).await.state,
        S::Live
    );
    let second = h.apply(NOTES).await;
    assert_eq!(
        h.finish(second.deployment.as_ref().unwrap()).await.state,
        S::Live
    );

    let hold = h.runtime.hold_pulls("acme/notes-api");
    let deploying = h.deploy(&[("api", 1)]).await;
    hold.reached().await;
    assert!(matches!(
        h.orchestrator.delete_volume("notes", OLD, OLD).await,
        Err(OrchestratorError::StackBusy(stack)) if stack == "notes"
    ));
    assert!(h.runtime.volume_names().contains(&OLD.to_owned()));
    hold.release();
    assert_eq!(h.finish(&deploying).await.state, S::Live);

    assert_eq!(
        h.orchestrator
            .delete_volume("notes", OLD, OLD)
            .await
            .unwrap(),
        VolumeDeletion::Deleted
    );
}

/// One kept volume deleted on a real rootless podman: refused while a container mounts it,
/// then gone from `podman volume ls`. Run with `TEST_HOSTER_PODMAN=1 cargo test`.
#[tokio::test]
async fn delete_a_kept_volume_on_real_podman() {
    use std::process::Command;

    use futures_util::FutureExt;

    use crate::config::PortRange;
    use crate::registry::{Anonymous, RegistryClient};
    use crate::runtime::{PodmanRuntime, PodmanSocket};
    use crate::secrets::{SecretKey, SecretStore};
    use crate::store::Store;

    if !std::env::var("TEST_HOSTER_PODMAN").is_ok_and(|v| v == "1") {
        eprintln!("skipped: set TEST_HOSTER_PODMAN=1 to delete a kept volume on podman");
        return;
    }
    const FIRST: &str = r#"
version = 1
name = "hostervol"

[services.db]
image = "docker.io/library/busybox:1.37"
command = ["sleep", "3600"]
stop_timeout = "1s"
update = "stop-first"
volumes = { data = "/data", old = "/old" }
"#;
    const OLD: &str = "hoster-hostervol-old";
    const USER: &str = "hostervol-volume-user";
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
        Arc::new(RegistryClient::new(Arc::new(Anonymous)).unwrap()),
        PortAllocator::new(store.clone(), PortRange::try_from(28160..=28175).unwrap()),
        SecretStore::new(store.clone(), &SecretKey::generate()),
        Settings {
            settle: Duration::from_secs(1),
            ..Settings::default()
        },
        Arc::default(),
    );
    let listed = || {
        let out = Command::new("podman")
            .args(["volume", "ls", "--format", "{{.Name}}"])
            .output()
            .expect("podman volume ls");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|name| name == OLD)
    };
    let deploy = |toml: String| {
        let orchestrator = Arc::clone(&orchestrator);
        async move {
            let applied = orchestrator.apply(&toml).await.unwrap();
            let deployment = applied.deployment.unwrap().deployment;
            orchestrator.wait(deployment).await.unwrap()
        }
    };

    let result = async {
        assert_eq!(deploy(FIRST.to_owned()).await.state, S::Live);
        let second = FIRST.replace(", old = \"/old\"", "");
        assert_eq!(deploy(second).await.state, S::Live);
        assert!(listed(), "the volume is kept");

        // A container (not hoster's) that still mounts it.
        let created = Command::new("podman")
            .args(["create", "--name", USER, "-v", &format!("{OLD}:/old")])
            .arg("docker.io/library/busybox:1.37")
            .arg("true")
            .status()
            .expect("podman create");
        assert!(created.success());
        let refused = orchestrator.delete_volume("hostervol", OLD, OLD).await;
        assert!(
            matches!(
                &refused,
                Err(OrchestratorError::VolumeInUse { volume, containers })
                    if volume == OLD && containers.len() == 1
            ),
            "{refused:?}"
        );
        assert!(listed(), "a volume in use is never forced");

        let _ = Command::new("podman").args(["rm", "-f", USER]).status();
        assert_eq!(
            orchestrator
                .delete_volume("hostervol", OLD, OLD)
                .await
                .unwrap(),
            VolumeDeletion::Deleted
        );
        assert!(!listed(), "the volume is gone");
    };
    // Clean up whatever the checks say, then report them.
    let checked = std::panic::AssertUnwindSafe(result).catch_unwind().await;
    let _ = Command::new("podman").args(["rm", "-f", USER]).status();
    orchestrator
        .remove(RemoveStack::deleting_volumes("hostervol", "hostervol"))
        .await
        .unwrap();
    if let Err(panic) = checked {
        std::panic::resume_unwind(panic);
    }
}
