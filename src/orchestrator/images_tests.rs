//! Removing unused images from the System page (ADR-0078 §2–§6): Remove and "Prune unused"
//! against [`FakeRuntime`] and a real (temporary) store, with an image in every state.

use super::tests::{Harness, NOTES, digest, harness};
use super::*;
use crate::runtime::{FakeRuntime, ImageId, ImageUsage, Operation};
use crate::store::{Event, EventKind, EventQuery, Severity};

use DeploymentState as S;

const API: &str = "ghcr.io/acme/notes-api";

fn api_image(d: u8) -> PinnedImage {
    format!("{API}@{}", digest(d)).parse().unwrap()
}

fn api_id(d: u8) -> ImageId {
    FakeRuntime::image_id(&api_image(d))
}

/// An image hoster did not pull, as podman reports it.
fn foreign(id: &str, tag: Option<&str>, size: u64, containers: u32) -> ImageUsage {
    ImageUsage {
        id: ImageId::from(id),
        repo_tags: tag.map(String::from).into_iter().collect(),
        repo_digests: Vec::new(),
        size: Some(size),
        shared_size: Some(0),
        created: None,
        containers: Some(containers),
    }
}

fn octocat() -> Operator {
    Operator::from("octocat")
}

/// NOTES applied, then api deployed at digests 1 to 5: api 5 is current and running, 4 to 2
/// are its rollback images, 1 is kept by nothing. Each api image's own size is 600 bytes.
async fn five_api_deploys() -> Harness {
    let h = harness().await;
    let applied = h.apply(NOTES).await;
    h.finish(applied.deployment.as_ref().unwrap()).await;
    let first = h.deploy(&[("api", 1), ("web", 0x21)]).await;
    assert_eq!(h.finish(&first).await.state, S::Live);
    for d in 2..=5 {
        let next = h.deploy(&[("api", d)]).await;
        assert_eq!(h.finish(&next).await.state, S::Live);
    }
    h.runtime
        .set_image_size("notes-api", Some(1_000), Some(400));
    h
}

/// Every image in all four states, and one in a fifth situation:
///
/// - in use: api 5 (current), and `busy`, an image hoster did not pull a container uses;
/// - kept: api 4 and api 2;
/// - kept, but not recorded: api 3, whose record is lost (pulled before the `images` table);
/// - not kept: api 1;
/// - not hoster's: postgres, pulled by hand, and a dangling `<none>` image.
async fn every_state() -> Harness {
    let h = five_api_deploys().await;
    let postgres: PinnedImage = format!("docker.io/library/postgres@{}", digest(0x77))
        .parse()
        .unwrap();
    h.runtime.pull_image(&postgres).await.unwrap();
    h.runtime.set_image_size("postgres", Some(5_000), Some(0));
    h.runtime.add_image(foreign("dead0001", None, 300, 0));
    h.runtime.add_image(foreign(
        "beef0002",
        Some("docker.io/library/redis:7"),
        700,
        1,
    ));
    h.store.forget_image(API, &digest(3)).await.unwrap();
    h
}

impl Harness {
    /// The events of `kind`, oldest first.
    async fn image_events(&self, kind: EventKind) -> Vec<Event> {
        let query = EventQuery {
            kinds: [kind].into(),
            limit: EventQuery::MAX,
            ..EventQuery::default()
        };
        let mut events = self.store.event_page(&query).await.unwrap().events;
        events.reverse();
        events
    }

    /// The `repository@digest` of every image in the `images` table, sorted.
    async fn records(&self) -> Vec<String> {
        let mut records: Vec<String> = self
            .store
            .recorded_images()
            .await
            .unwrap()
            .into_iter()
            .map(|r| format!("{}@{}", r.repository, r.digest))
            .collect();
        records.sort();
        records
    }

    /// The IDs of every image podman's store holds.
    async fn image_ids(&self) -> Vec<ImageId> {
        self.runtime
            .disk_usage()
            .await
            .unwrap()
            .images
            .into_iter()
            .map(|image| image.id)
            .collect()
    }
}

#[tokio::test]
async fn kept_and_in_use_images_are_never_removed_whatever_the_form_names() {
    let h = every_state().await;
    let images = h.image_ids().await;
    let records = h.records().await;
    let operator = octocat();
    let o = h.orchestrator.by(&operator);

    // In use: the current image, and an image hoster did not pull that a container uses.
    for id in [api_id(5), ImageId::from("beef0002")] {
        let refused = o.remove_image(&id).await;
        assert!(
            matches!(refused, Err(OrchestratorError::ImageInUse { .. })),
            "{id}: {refused:?}"
        );
    }
    // Kept for rollback, recorded or not: removing it would make the rollback need the
    // registry.
    for d in [2, 3, 4] {
        match o.remove_image(&api_id(d)).await {
            Err(OrchestratorError::ImageKept { image, keepers }) => {
                assert_eq!(image, api_image(d).to_string());
                assert_eq!(keepers, ["notes/api"]);
            }
            other => panic!("api {d}: {other:?}"),
        }
    }
    // The ID spelled with its prefix is the same image.
    let prefixed = ImageId::from(format!("sha256:{}", api_id(4)));
    assert!(matches!(
        o.remove_image(&prefixed).await,
        Err(OrchestratorError::ImageKept { .. })
    ));
    assert!(matches!(
        o.remove_image(&ImageId::from("0123456789ab")).await,
        Err(OrchestratorError::UnknownImage(_))
    ));

    assert_eq!(h.image_ids().await, images);
    assert_eq!(h.records().await, records);
    assert!(!h.runtime.calls().contains(&Operation::RemoveImage));
    assert!(h.image_events(EventKind::ImageRemoved).await.is_empty());
}

#[tokio::test]
async fn removing_a_not_kept_image_forgets_its_record_and_is_an_event() {
    let h = every_state().await;
    // Read once, so the cache holds the image.
    let before = h.orchestrator.image_inventory().await.unwrap();
    assert!(before.images.iter().any(|i| i.usage.id == api_id(1)));

    let removed = h
        .orchestrator
        .by(&octocat())
        .remove_image(&api_id(1))
        .await
        .unwrap();
    assert_eq!(removed.name, api_image(1).to_string());
    assert_eq!(removed.freed, Some(600));

    assert!(!h.runtime.has_image(&api_image(1)));
    assert!(!h.records().await.contains(&api_image(1).to_string()));
    // The cache was dropped: the next read no longer has it.
    let after = h.orchestrator.image_inventory().await.unwrap();
    assert!(!after.images.iter().any(|i| i.usage.id == api_id(1)));

    let events = h.image_events(EventKind::ImageRemoved).await;
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event.severity, Severity::Info);
    assert_eq!(event.stack, None);
    assert_eq!(event.message, format!("Removed the image {}", api_image(1)));
    assert_eq!(event.subject.as_deref(), Some("/system#storage"));
    let meta = event.meta.as_deref().unwrap();
    assert!(meta.starts_with("600 B freed · id "), "{meta}");
    assert!(meta.ends_with(" · by @octocat"), "{meta}");
}

#[tokio::test]
async fn images_hoster_did_not_pull_can_be_removed() {
    let h = every_state().await;
    let dangling = ImageId::from("dead0001");
    let removed = h.orchestrator.remove_image(&dangling).await.unwrap();
    assert_eq!(removed.name, "<none> dead0001");
    assert_eq!(removed.freed, Some(300));
    assert!(!h.image_ids().await.contains(&dangling));

    let postgres: PinnedImage = format!("docker.io/library/postgres@{}", digest(0x77))
        .parse()
        .unwrap();
    h.orchestrator
        .remove_image(&FakeRuntime::image_id(&postgres))
        .await
        .unwrap();
    assert!(!h.runtime.has_image(&postgres));
    // Without an operator, the event names none.
    let events = h.image_events(EventKind::ImageRemoved).await;
    assert_eq!(events.len(), 2);
    assert!(!events[0].meta.as_deref().unwrap().contains("by "));
}

#[tokio::test]
async fn podmans_in_use_refusal_is_shown_and_recorded() {
    let h = every_state().await;
    h.runtime.fail_next(
        Operation::RemoveImage,
        RuntimeError::InUse {
            kind: crate::runtime::ObjectKind::Image,
            name: "dead0001".into(),
            users: vec!["0123abcd".into()],
        },
    );
    let refused = h
        .orchestrator
        .by(&octocat())
        .remove_image(&ImageId::from("dead0001"))
        .await;
    match refused {
        Err(err @ OrchestratorError::ImageInUse { .. }) => assert_eq!(
            err.to_string(),
            "image <none> dead0001 is in use by 0123abcd; it is not removed while a container \
             uses it"
        ),
        other => panic!("{other:?}"),
    }
    assert!(h.image_ids().await.contains(&ImageId::from("dead0001")));
    let events = h.image_events(EventKind::ImageRemoved).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].severity, Severity::Warning);
    assert_eq!(
        events[0].message,
        "Could not remove the image <none> dead0001"
    );
}

#[tokio::test]
async fn prune_removes_not_kept_and_unused_foreign_images_and_nothing_else() {
    let h = every_state().await;
    let report = h.orchestrator.by(&octocat()).prune_images().await.unwrap();
    assert!(!report.deferred);
    assert!(report.failed.is_empty(), "{report:?}");
    let mut removed: Vec<(String, Option<u64>)> = report
        .removed
        .iter()
        .map(|i| (i.name.clone(), i.freed))
        .collect();
    removed.sort();
    assert_eq!(
        removed,
        [
            ("<none> dead0001".to_owned(), Some(300)),
            (
                format!("docker.io/library/postgres@{}", digest(0x77)),
                Some(5_000)
            ),
            (api_image(1).to_string(), Some(600)),
        ]
    );
    assert_eq!(report.freed().bytes, 5_900);

    // Left: in use (api 5, redis), kept (api 4, 3 unrecorded, 2) and the other services'.
    let left = h.image_ids().await;
    for d in 2..=5 {
        assert!(left.contains(&api_id(d)), "api {d}");
    }
    assert!(left.contains(&ImageId::from("beef0002")));
    assert!(!left.contains(&api_id(1)));
    assert!(!left.contains(&ImageId::from("dead0001")));
    // GC forgot the not-kept record; the kept ones stay.
    let records = h.records().await;
    assert!(!records.contains(&api_image(1).to_string()));
    assert!(records.contains(&api_image(2).to_string()));

    let events = h.image_events(EventKind::ImagesPruned).await;
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event.severity, Severity::Info);
    assert_eq!(event.stack, None);
    assert_eq!(event.message, "Pruned 3 unused images, freeing 5.8 KiB");
    let meta = event.meta.as_deref().unwrap();
    assert!(meta.starts_with("removed "), "{meta}");
    assert!(meta.contains("<none> dead0001"), "{meta}");
    assert!(meta.ends_with(" · by @octocat"), "{meta}");

    // A second prune finds nothing more to remove.
    let again = h.orchestrator.prune_images().await.unwrap();
    assert!(again.is_empty(), "{again:?}");
}

#[tokio::test]
async fn a_failed_removal_in_a_prune_is_reported() {
    let h = harness().await;
    h.runtime.add_image(foreign("dead0001", None, 300, 0));
    h.runtime.add_image(foreign("dead0002", None, 200, 0));
    h.runtime.fail_next(
        Operation::RemoveImage,
        RuntimeError::Api {
            operation: Operation::RemoveImage,
            message: "boom".into(),
        },
    );
    let report = h.orchestrator.prune_images().await.unwrap();
    assert_eq!(report.removed.len(), 1);
    assert_eq!(report.failed.len(), 1);
    assert!(report.failed[0].reason.contains("boom"), "{report:?}");
    let events = h.image_events(EventKind::ImagesPruned).await;
    assert_eq!(events[0].severity, Severity::Warning);
    assert!(
        events[0]
            .message
            .ends_with("; 1 image could not be removed"),
        "{}",
        events[0].message
    );
}

#[tokio::test]
async fn removals_wait_for_a_deployment_to_finish() {
    let h = every_state().await;
    let hold = h.runtime.hold_pulls(&digest(9));
    let pending = h.deploy(&[("api", 9)]).await;
    hold.reached().await;

    assert!(matches!(
        h.orchestrator.remove_image(&api_id(1)).await,
        Err(OrchestratorError::ImagesBusy)
    ));
    let report = h.orchestrator.prune_images().await.unwrap();
    assert!(report.deferred);
    assert!(report.is_empty());
    assert!(h.runtime.has_image(&api_image(1)));
    assert!(h.image_ids().await.contains(&ImageId::from("dead0001")));
    // Nothing happened, so nothing is recorded.
    assert!(h.image_events(EventKind::ImagesPruned).await.is_empty());

    hold.release();
    assert_eq!(h.finish(&pending).await.state, S::Live);
    let report = h.orchestrator.prune_images().await.unwrap();
    assert!(!report.deferred);
    assert!(!report.removed.is_empty());
}

#[tokio::test]
async fn an_image_already_gone_is_neither_removed_nor_failed_by_a_prune() {
    let h = harness().await;
    h.runtime.add_image(foreign("dead0001", None, 300, 0));
    h.runtime.add_image(foreign("dead0002", None, 200, 0));
    // Another prune (another tab) removed the first one between the read and the removal.
    h.runtime.fail_next(
        Operation::RemoveImage,
        RuntimeError::NotFound {
            kind: crate::runtime::ObjectKind::Image,
            name: "dead0001".into(),
        },
    );
    let report = h.orchestrator.prune_images().await.unwrap();
    assert!(report.failed.is_empty(), "{report:?}");
    let removed: Vec<(&str, Option<u64>)> = report
        .removed
        .iter()
        .map(|i| (i.name.as_str(), i.freed))
        .collect();
    assert_eq!(removed, [("<none> dead0002", Some(200))]);
    assert_eq!(report.freed().bytes, 200);
    let events = h.image_events(EventKind::ImagesPruned).await;
    assert_eq!(events[0].message, "Pruned 1 unused image, freeing 200 B");
}
