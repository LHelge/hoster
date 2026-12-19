//! The image inventory of the System page (ADR-0078 §1, §7): the four states against
//! [`FakeRuntime`] and a real (temporary) store, and its cache.

use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use tokio::sync::Notify;

use super::inventory::InventoryCache;
use super::tests::{Harness, NOTES, digest, harness};
use super::*;
use crate::runtime::{FakeRuntime, ImageId, ImageUsage, Operation};

use DeploymentState as S;

fn api_image(d: u8) -> PinnedImage {
    format!("ghcr.io/acme/notes-api@{}", digest(d))
        .parse()
        .unwrap()
}

fn service(stack: &str, service: &str) -> ServiceName {
    ServiceName {
        stack: stack.into(),
        service: service.into(),
    }
}

fn keeper(stack: &str, service: &str, reason: KeepReason) -> Keeper {
    Keeper {
        stack: stack.into(),
        service: service.into(),
        reason,
    }
}

impl ImageInventory {
    fn image(&self, image: &PinnedImage) -> &InventoryImage {
        let id = FakeRuntime::image_id(image);
        self.images
            .iter()
            .find(|i| i.usage.id == id)
            .unwrap_or_else(|| panic!("{image} is in the inventory"))
    }
}

/// NOTES applied, then api deployed at digests 1 to 5 (web at 0x21): api 5 is current and
/// running, 4 to 2 are its rollback images, 1 is kept by nothing.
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
    h
}

fn dangling() -> ImageUsage {
    ImageUsage {
        id: ImageId::from("sha256:0000dead"),
        repo_tags: Vec::new(),
        repo_digests: Vec::new(),
        size: Some(300),
        shared_size: Some(0),
        created: None,
        containers: Some(0),
    }
}

#[tokio::test]
async fn every_image_is_in_use_kept_not_kept_or_not_hosters() {
    let h = five_api_deploys().await;
    // Pulled by hand: in podman, not in the images table.
    let foreign: PinnedImage = format!("docker.io/library/postgres@{}", digest(0x77))
        .parse()
        .unwrap();
    h.runtime.pull_image(&foreign).await.unwrap();
    h.runtime.add_image(dangling());
    // A container outside hoster runs one of api's rollback images.
    h.runtime.set_image_users("notes-api@sha256:0202", 1);
    h.runtime
        .set_image_size("notes-api", Some(1_000), Some(400));
    h.runtime.set_image_size("postgres", Some(5_000), Some(0));

    let inventory = h.orchestrator.image_inventory().await.unwrap();

    // Running and current: in use, and kept too.
    let current = inventory.image(&api_image(5));
    assert_eq!(current.state, ImageState::InUse);
    assert_eq!(current.users, [service("notes", "api")]);
    assert_eq!(current.other_containers, Some(0));
    assert!(current.recorded);
    assert_eq!(
        current.keepers,
        [keeper("notes", "api", KeepReason::Current)]
    );

    // A rollback image some other container uses: in use, by no service.
    let borrowed = inventory.image(&api_image(2));
    assert_eq!(borrowed.state, ImageState::InUse);
    assert!(borrowed.users.is_empty());
    assert_eq!(borrowed.other_containers, Some(1));

    for d in [3, 4] {
        let rollback = inventory.image(&api_image(d));
        assert_eq!(rollback.state, ImageState::Kept, "digest {d}");
        assert_eq!(
            rollback.keepers,
            [keeper("notes", "api", KeepReason::Rollback)]
        );
        assert!(rollback.users.is_empty());
    }

    let old = inventory.image(&api_image(1));
    assert_eq!(old.state, ImageState::NotKept);
    assert!(old.recorded);
    assert!(old.keepers.is_empty());

    let by_hand = inventory.image(&foreign);
    assert_eq!(by_hand.state, ImageState::NotHosters);
    assert!(!by_hand.recorded);
    let none = inventory
        .images
        .iter()
        .find(|i| i.usage.id == dangling().id)
        .unwrap();
    assert_eq!(none.state, ImageState::NotHosters);

    // Every image podman has is listed once.
    assert_eq!(inventory.images.len(), h.runtime.images().len() + 1);

    let totals = inventory.totals();
    // Own bytes: api is 600 each (5 in use, 2 in use, 4 and 3 kept, 1 not kept); web and
    // storage take 0; postgres 5000 and the dangling image 300 are not hoster's.
    assert_eq!(totals.in_use.bytes, 1_200);
    assert_eq!(totals.kept.bytes, 1_200);
    assert_eq!(totals.not_kept.bytes, 600);
    assert_eq!(totals.not_hosters.bytes, 5_300);
    assert_eq!(
        totals.shared,
        ByteTotal {
            bytes: 400,
            complete: true
        }
    );
    assert_eq!(totals.reclaimable.bytes, 5_900);
    assert!(totals.reclaimable.complete);
}

/// Two services of one stack on the same third-party image (both tags resolve to one digest).
const PAIR: &str = r#"
version = 1
name = "pair"

[services.a]
image = "docker.io/library/redis:7"

[services.b]
image = "docker.io/library/redis:7"
"#;

#[tokio::test]
async fn a_digest_kept_by_two_services_names_both() {
    let h = harness().await;
    let applied = h.apply(PAIR).await;
    assert_eq!(
        h.finish(applied.deployment.as_ref().unwrap()).await.state,
        S::Live
    );
    let redis: PinnedImage = format!("docker.io/library/redis:7@{}", digest(0xaa))
        .parse()
        .unwrap();

    let inventory = h.orchestrator.image_inventory().await.unwrap();
    let image = inventory.image(&redis);
    assert_eq!(image.state, ImageState::InUse);
    assert_eq!(image.users, [service("pair", "a"), service("pair", "b")]);
    assert_eq!(
        image.keepers,
        [
            keeper("pair", "a", KeepReason::Current),
            keeper("pair", "b", KeepReason::Current),
        ]
    );
}

#[tokio::test]
async fn unknown_sizes_leave_totals_incomplete_and_volumes_are_listed() {
    let h = five_api_deploys().await;
    h.runtime
        .set_image_size("notes-api@sha256:0101", None, None);
    h.runtime.set_volume_size("hoster-notes-data", Some(2_048));

    let inventory = h.orchestrator.image_inventory().await.unwrap();
    assert_eq!(inventory.image(&api_image(1)).own_size(), None);
    let totals = inventory.totals();
    assert!(!totals.not_kept.complete);
    assert!(!totals.reclaimable.complete);
    assert!(!totals.shared.complete);
    assert!(totals.kept.complete);
    assert_eq!(
        inventory.volume("hoster-notes-data").unwrap().size,
        Some(2_048)
    );
    assert_eq!(
        totals.volumes,
        ByteTotal {
            bytes: 2_048,
            complete: true
        }
    );
}

#[test]
fn byte_totals_add_and_the_images_total_counts_every_state_and_shared_once() {
    let total = |bytes, complete| ByteTotal { bytes, complete };
    assert_eq!(total(1, true) + total(2, true), total(3, true));
    assert_eq!(total(1, true) + total(2, false), total(3, false));
    assert_eq!(
        total(u64::MAX, true) + total(1, true),
        total(u64::MAX, true)
    );
    assert_eq!(
        std::iter::empty::<ByteTotal>().sum::<ByteTotal>(),
        ByteTotal::ZERO
    );
    let totals = StorageTotals {
        in_use: total(100, true),
        kept: total(20, true),
        not_kept: total(3, true),
        not_hosters: total(4, true),
        shared: total(50, true),
        volumes: total(1_000, true),
        reclaimable: total(7, true),
    };
    // Volumes and the reclaimable bytes are not images of their own.
    assert_eq!(totals.images(), total(177, true));
    let incomplete = StorageTotals {
        not_hosters: total(4, false),
        ..totals
    };
    assert_eq!(incomplete.images(), total(177, false));
}

fn disk_usage_reads(h: &Harness) -> usize {
    h.runtime
        .calls()
        .iter()
        .filter(|op| **op == Operation::DiskUsage)
        .count()
}

#[tokio::test]
async fn the_inventory_is_cached_until_something_is_removed() {
    let h = five_api_deploys().await;
    assert!(h.orchestrator.cached_image_inventory().is_none());

    let first = h.orchestrator.image_inventory().await.unwrap();
    let again = h.orchestrator.image_inventory().await.unwrap();
    assert!(Arc::ptr_eq(&first, &again));
    assert_eq!(disk_usage_reads(&h), 1);
    let peeked = h.orchestrator.cached_image_inventory().unwrap();
    assert!(Arc::ptr_eq(&first, &peeked));

    // GC removes api 1: the next read asks podman again and no longer lists it.
    let report = h.orchestrator.collect_garbage().await.unwrap();
    assert_eq!(report.removed.len(), 1, "{report:?}");
    assert!(h.orchestrator.cached_image_inventory().is_none());
    let after = h.orchestrator.image_inventory().await.unwrap();
    assert_eq!(disk_usage_reads(&h), 2);
    assert!(
        after
            .images
            .iter()
            .all(|i| i.usage.id != FakeRuntime::image_id(&api_image(1)))
    );

    h.orchestrator.forget_image_inventory();
    h.orchestrator.image_inventory().await.unwrap();
    assert_eq!(disk_usage_reads(&h), 3);
}

#[tokio::test]
async fn a_failed_read_is_an_error_and_is_not_cached() {
    let h = five_api_deploys().await;
    h.runtime.fail_next(
        Operation::DiskUsage,
        RuntimeError::Api {
            operation: Operation::DiskUsage,
            message: "boom".into(),
        },
    );
    let err = h.orchestrator.image_inventory().await.unwrap_err();
    assert!(matches!(err, InventoryError::Runtime(_)), "{err:?}");
    assert!(h.orchestrator.cached_image_inventory().is_none());
    assert!(
        !h.orchestrator
            .image_inventory()
            .await
            .unwrap()
            .images
            .is_empty()
    );
}

/// A cache read that counts how often it ran and, when `gate` is given, waits for it.
fn counting_read(
    reads: &Arc<AtomicUsize>,
    gate: Option<Arc<Notify>>,
    outcome: Result<(), RuntimeError>,
) -> impl FnOnce() -> BoxFuture<'static, Result<ImageInventory, InventoryError>> + use<> {
    let reads = Arc::clone(reads);
    move || {
        async move {
            reads.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = gate {
                gate.notified().await;
            }
            outcome?;
            Ok(ImageInventory {
                read_at: crate::store::Timestamp::now(),
                images: Vec::new(),
                volumes: Vec::new(),
            })
        }
        .boxed()
    }
}

#[tokio::test]
async fn concurrent_callers_share_one_read_and_its_failure() {
    let cache = Arc::new(InventoryCache::default());
    let reads = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(Notify::new());
    let failure = RuntimeError::Api {
        operation: Operation::DiskUsage,
        message: "boom".into(),
    };
    let callers: Vec<_> = (0..3)
        .map(|_| {
            let cache = Arc::clone(&cache);
            let read = counting_read(&reads, Some(Arc::clone(&gate)), Err(failure.clone()));
            tokio::spawn(async move { cache.get(read).await })
        })
        .collect();
    while reads.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    // Let every caller reach the shared read before it ends.
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    gate.notify_one();
    for caller in callers {
        assert!(caller.await.unwrap().is_err());
    }
    assert_eq!(reads.load(Ordering::SeqCst), 1);

    // Not cached: the next caller reads again, and that success is shared and cached.
    let gate = Arc::new(Notify::new());
    let callers: Vec<_> = (0..3)
        .map(|_| {
            let cache = Arc::clone(&cache);
            let read = counting_read(&reads, Some(Arc::clone(&gate)), Ok(()));
            tokio::spawn(async move { cache.get(read).await })
        })
        .collect();
    while reads.load(Ordering::SeqCst) == 1 {
        tokio::task::yield_now().await;
    }
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    gate.notify_one();
    let mut results = Vec::new();
    for caller in callers {
        results.push(caller.await.unwrap().unwrap());
    }
    assert!(results.iter().all(|r| Arc::ptr_eq(r, &results[0])));
    assert_eq!(reads.load(Ordering::SeqCst), 2);
    assert!(Arc::ptr_eq(&cache.peek().unwrap(), &results[0]));
}

#[tokio::test(start_paused = true)]
async fn the_cache_lives_a_minute() {
    let cache = InventoryCache::default();
    let reads = Arc::new(AtomicUsize::new(0));
    let first = cache
        .get(counting_read(&reads, None, Ok(())))
        .await
        .unwrap();
    tokio::time::advance(InventoryCache::LIFETIME - Duration::from_secs(1)).await;
    let cached = cache
        .get(counting_read(&reads, None, Ok(())))
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&first, &cached));
    assert_eq!(reads.load(Ordering::SeqCst), 1);

    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(cache.peek().is_none(), "expired");
    let fresh = cache
        .get(counting_read(&reads, None, Ok(())))
        .await
        .unwrap();
    assert!(!Arc::ptr_eq(&first, &fresh));
    assert_eq!(reads.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_read_in_progress_when_forgotten_is_not_cached() {
    let cache = Arc::new(InventoryCache::default());
    let reads = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(Notify::new());
    let caller = tokio::spawn({
        let cache = Arc::clone(&cache);
        let read = counting_read(&reads, Some(Arc::clone(&gate)), Ok(()));
        async move { cache.get(read).await }
    });
    while reads.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    // Something is removed while podman is being asked.
    cache.forget();
    gate.notify_one();
    assert!(caller.await.unwrap().is_ok());
    assert!(cache.peek().is_none());
}

#[tokio::test(start_paused = true)]
async fn a_read_whose_callers_all_went_away_finishes_and_ages_out() {
    let cache = Arc::new(InventoryCache::default());
    let reads = Arc::new(AtomicUsize::new(0));

    // The page asking is closed while podman is slow: the read still finishes on its own, and
    // the next caller soon after gets it without asking podman again.
    let gate = Arc::new(Notify::new());
    let caller = tokio::spawn({
        let cache = Arc::clone(&cache);
        let read = counting_read(&reads, Some(Arc::clone(&gate)), Ok(()));
        async move { cache.get(read).await }
    });
    while reads.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    caller.abort();
    gate.notify_one();
    tokio::time::advance(Duration::from_secs(1)).await;
    cache
        .get(counting_read(&reads, None, Ok(())))
        .await
        .unwrap();
    assert_eq!(reads.load(Ordering::SeqCst), 1);

    // A read nobody collected for a minute is not joined: a new one replaces it.
    cache.forget();
    let gate = Arc::new(Notify::new());
    let caller = tokio::spawn({
        let cache = Arc::clone(&cache);
        let read = counting_read(&reads, Some(Arc::clone(&gate)), Ok(()));
        async move { cache.get(read).await }
    });
    while reads.load(Ordering::SeqCst) == 1 {
        tokio::task::yield_now().await;
    }
    caller.abort();
    tokio::time::advance(InventoryCache::LIFETIME).await;
    let fresh = cache
        .get(counting_read(&reads, None, Ok(())))
        .await
        .unwrap();
    assert_eq!(reads.load(Ordering::SeqCst), 3);
    assert!(Arc::ptr_eq(&cache.peek().unwrap(), &fresh));
}

#[tokio::test]
async fn removing_a_stack_drops_the_inventory() {
    let h = five_api_deploys().await;
    let before = h.orchestrator.image_inventory().await.unwrap();
    assert_eq!(before.image(&api_image(5)).state, ImageState::InUse);

    h.orchestrator
        .remove(RemoveStack::keeping_volumes("notes"))
        .await
        .unwrap();
    assert!(h.orchestrator.cached_image_inventory().is_none());
    let after = h.orchestrator.image_inventory().await.unwrap();
    // Its containers are gone, and so is every retention set of the stack.
    assert_eq!(after.image(&api_image(5)).state, ImageState::NotKept);
}

#[tokio::test]
async fn a_deployment_replacing_containers_drops_the_inventory() {
    let h = five_api_deploys().await;
    h.orchestrator.image_inventory().await.unwrap();
    let next = h.deploy(&[("api", 6)]).await;
    assert_eq!(h.finish(&next).await.state, S::Live);
    assert!(h.orchestrator.cached_image_inventory().is_none());
}
