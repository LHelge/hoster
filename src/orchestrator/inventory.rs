//! The image inventory of the System page (ADR-0078 §1 and §7): every image in podman's store in
//! exactly one of four states, every volume with its size, and the totals of both.
//!
//! An image's state is decided in this order:
//!
//! 1. **In use** ([`ImageState::InUse`]): a container, managed or not, running or not, uses it.
//!    Managed containers are matched to the image by the reference they were created from
//!    (`hoster.image@hoster.digest`, one of the image's repo digests) and named by stack and
//!    service; the rest of podman's container count is "other containers".
//! 2. **Kept** ([`ImageState::Kept`]): recorded in the `images` table under one of its repo
//!    digests (`repository@digest`) and in some service's retention set. "Kept" is GC's
//!    [`Retention`], never computed here.
//! 3. **Not kept** ([`ImageState::NotKept`]): recorded and in no retention set; the next daily
//!    GC pass removes it.
//! 4. **Not hoster's** ([`ImageState::NotHosters`]): not recorded (pulled by hand, pulled
//!    before the `images` table existed, or a dangling `<none>` image).
//!
//! `system df` can take seconds on a large store, so [`Orchestrator::image_inventory`] reads
//! through a cache that lives [`InventoryCache::LIFETIME`] and is dropped by
//! [`Orchestrator::forget_image_inventory`] after any removal. Callers that arrive while a read
//! is running share it, and its failure, instead of starting their own.
//! [`Orchestrator::cached_image_inventory`] never waits: it answers from the cache or not at
//! all.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use thiserror::Error;
use tokio::time::Instant;

use super::Orchestrator;
use super::gc::{Keeper, Retention};
use crate::runtime::{ContainerInfo, ContainerRuntime, DiskUsage, ImageUsage, RuntimeError};
use crate::runtime::{VolumeUsage, label};
use crate::store::{RecordedImage, Store, StoreError, Timestamp};

/// Why the image inventory could not be read. Cloned to every caller that shared the read.
#[derive(Debug, Clone, Error)]
pub enum InventoryError {
    /// podman's disk usage or container list failed.
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
    /// The `images` table or the services' digests could not be read.
    #[error(transparent)]
    Store(Arc<StoreError>),
    /// The task reading it panicked or was cancelled (hoster shutting down).
    #[error("reading podman's images and volumes stopped: {0}")]
    Interrupted(String),
}

impl From<StoreError> for InventoryError {
    fn from(err: StoreError) -> Self {
        Self::Store(Arc::new(err))
    }
}

/// What podman's store holds, as hoster sees it, at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageInventory {
    /// When podman was asked.
    pub read_at: Timestamp,
    /// Every image, sorted by ID.
    pub images: Vec<InventoryImage>,
    /// Every named volume, sorted by name. A volume podman did not report (one without a mount
    /// point) is absent: its size is unknown.
    pub volumes: Vec<VolumeUsage>,
}

/// One image of the inventory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InventoryImage {
    /// What podman says about it: ID, names, sizes.
    pub usage: ImageUsage,
    /// Its state; see the module documentation for the order the states are decided in.
    pub state: ImageState,
    /// The stacks and services whose managed containers use it, each once.
    pub users: Vec<ServiceName>,
    /// How many containers that are not hoster's managed ones use it (`None`: podman did not
    /// say how many containers use it at all).
    pub other_containers: Option<u32>,
    /// Whether hoster recorded pulling it (under any of its repo digests).
    pub recorded: bool,
    /// The services whose retention set names one of its digests, current or rollback, sorted.
    /// Only a recorded image is kept by them, but they are named for any image, so an image in
    /// use can say it is kept too.
    pub keepers: Vec<Keeper>,
}

/// A service of a stack.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ServiceName {
    pub stack: String,
    pub service: String,
}

/// The state of one image (ADR-0078 §1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ImageState {
    InUse,
    Kept,
    NotKept,
    NotHosters,
}

/// A sum of sizes in bytes, some of which may be unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ByteTotal {
    /// The sum of the sizes that are known.
    pub bytes: u64,
    /// Whether every size in the sum was known; when not, `bytes` is a lower bound.
    pub complete: bool,
}

impl ByteTotal {
    /// A total of no sizes: 0 bytes, complete.
    pub const ZERO: Self = Self {
        bytes: 0,
        complete: true,
    };

    fn add(&mut self, size: Option<u64>) {
        match size {
            Some(bytes) => self.bytes = self.bytes.saturating_add(bytes),
            None => self.complete = false,
        }
    }
}

/// The sum of two totals: complete when both are.
impl std::ops::Add for ByteTotal {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            bytes: self.bytes.saturating_add(other.bytes),
            complete: self.complete && other.complete,
        }
    }
}

impl std::iter::Sum for ByteTotal {
    fn sum<I: Iterator<Item = Self>>(totals: I) -> Self {
        totals.fold(Self::ZERO, std::ops::Add::add)
    }
}

impl FromIterator<Option<u64>> for ByteTotal {
    fn from_iter<I: IntoIterator<Item = Option<u64>>>(sizes: I) -> Self {
        let mut total = Self::ZERO;
        for size in sizes {
            total.add(size);
        }
        total
    }
}

/// The totals of an [`ImageInventory`], from [`ImageInventory::totals`].
///
/// Shared layers are counted once. Each image counts its own bytes (`size - shared_size`, the
/// bytes no other image uses) toward its state, and the layers images share count once, in
/// [`Self::shared`], as the largest shared size any image reports. podman does not say which
/// layers are shared with which image, so that is exact when the shared layers are one common
/// base and a lower bound otherwise; the images' grand total is the four states plus `shared`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageTotals {
    pub in_use: ByteTotal,
    pub kept: ByteTotal,
    pub not_kept: ByteTotal,
    pub not_hosters: ByteTotal,
    /// The layers images share, counted once (see above).
    pub shared: ByteTotal,
    /// Every volume's data.
    pub volumes: ByteTotal,
    /// What "Prune unused" frees (ADR-0078 §4): the own bytes of every image not kept and of
    /// every image hoster did not pull and no container uses, unless a retention set names it
    /// ([`InventoryImage::removable`]). Layers only those images share are freed too but not
    /// counted, so this is a lower bound.
    pub reclaimable: ByteTotal,
}

impl StorageTotals {
    /// Every image's bytes: the four states' own bytes and the shared layers once.
    pub fn images(&self) -> ByteTotal {
        [
            self.in_use,
            self.kept,
            self.not_kept,
            self.not_hosters,
            self.shared,
        ]
        .into_iter()
        .sum()
    }
}

impl InventoryImage {
    /// The bytes only this image uses: its size less its shared size. Unknown when its size
    /// is; an unknown shared size counts as none shared.
    pub fn own_size(&self) -> Option<u64> {
        let size = self.usage.size?;
        Some(size.saturating_sub(self.usage.shared_size.unwrap_or(0)))
    }

    /// Whether the operator may remove it from the System page (ADR-0078 §2, §3): it is not
    /// kept and not in use, and no service's retention set names one of its digests. The last
    /// is checked apart from the state: an image hoster did not record pulling (its state is
    /// "not hoster's") may still be a service's rollback image, and a rollback must not depend
    /// on the registry.
    pub fn removable(&self) -> bool {
        matches!(self.state, ImageState::NotKept | ImageState::NotHosters)
            && self.keepers.is_empty()
    }

    /// How it is named to the operator: its first tag, else the digest reference it was
    /// pulled by, else `<none>` and its ID.
    pub fn name(&self) -> String {
        let usage = &self.usage;
        usage
            .repo_tags
            .first()
            .or_else(|| usage.repo_digests.first())
            .cloned()
            .unwrap_or_else(|| format!("<none> {}", usage.id))
    }
}

impl ImageInventory {
    /// Classifies every image of `usage`: `managed` are hoster's containers, `recorded` the
    /// images table, `retention` the union of every service's retention set.
    pub(super) fn new(
        usage: DiskUsage,
        managed: &[ContainerInfo],
        recorded: &[RecordedImage],
        retention: &Retention,
        read_at: Timestamp,
    ) -> Self {
        let recorded: BTreeSet<String> = recorded
            .iter()
            .map(|r| format!("{}@{}", r.repository, r.digest))
            .collect();
        // The reference each managed container was created from, with its stack and service.
        let mut managed_by_reference: BTreeMap<String, Vec<ServiceName>> = BTreeMap::new();
        for container in managed {
            let labels = &container.labels;
            let (Some(image), Some(digest), Some(stack), Some(service)) = (
                labels.get(label::IMAGE),
                labels.get(label::DIGEST),
                labels.get(label::STACK),
                labels.get(label::SERVICE),
            ) else {
                continue;
            };
            managed_by_reference
                .entry(format!("{image}@{digest}"))
                .or_default()
                .push(ServiceName {
                    stack: stack.clone(),
                    service: service.clone(),
                });
        }
        let images = usage
            .images
            .into_iter()
            .map(|usage| {
                let mut users: Vec<ServiceName> = Vec::new();
                let mut managed_containers: u32 = 0;
                let mut keepers: BTreeSet<Keeper> = BTreeSet::new();
                let mut is_recorded = false;
                for reference in &usage.repo_digests {
                    if let Some(services) = managed_by_reference.get(reference) {
                        managed_containers = managed_containers
                            .saturating_add(u32::try_from(services.len()).unwrap_or(u32::MAX));
                        users.extend(services.iter().cloned());
                    }
                    is_recorded |= recorded.contains(reference);
                    if let Some((_, digest)) = reference.rsplit_once('@') {
                        keepers.extend(retention.keepers(digest).iter().cloned());
                    }
                }
                users.sort();
                users.dedup();
                let other_containers = usage
                    .containers
                    .map(|all| all.saturating_sub(managed_containers));
                let state = if managed_containers > 0 || other_containers.is_some_and(|n| n > 0) {
                    ImageState::InUse
                } else if is_recorded && !keepers.is_empty() {
                    ImageState::Kept
                } else if is_recorded {
                    ImageState::NotKept
                } else {
                    ImageState::NotHosters
                };
                InventoryImage {
                    usage,
                    state,
                    users,
                    other_containers,
                    recorded: is_recorded,
                    keepers: keepers.into_iter().collect(),
                }
            })
            .collect();
        Self {
            read_at,
            images,
            volumes: usage.volumes,
        }
    }

    /// The images in `state`.
    pub fn in_state(&self, state: ImageState) -> impl Iterator<Item = &InventoryImage> {
        self.images.iter().filter(move |image| image.state == state)
    }

    /// The volume named `name`, if podman reported it.
    pub fn volume(&self, name: &str) -> Option<&VolumeUsage> {
        self.volumes.iter().find(|volume| volume.name == name)
    }

    /// The bytes per state, of shared layers, of volumes, and what "Prune unused" frees.
    pub fn totals(&self) -> StorageTotals {
        let own =
            |state| -> ByteTotal { self.in_state(state).map(InventoryImage::own_size).collect() };
        let shared = self
            .images
            .iter()
            .map(|image| image.usage.shared_size)
            .fold(ByteTotal::ZERO, |mut total, size| {
                match size {
                    Some(bytes) => total.bytes = total.bytes.max(bytes),
                    None => total.complete = false,
                }
                total
            });
        let not_kept = own(ImageState::NotKept);
        let not_hosters = own(ImageState::NotHosters);
        StorageTotals {
            in_use: own(ImageState::InUse),
            kept: own(ImageState::Kept),
            not_kept,
            not_hosters,
            shared,
            volumes: self.volumes.iter().map(|volume| volume.size).collect(),
            reclaimable: self
                .images
                .iter()
                .filter(|image| image.removable())
                .map(InventoryImage::own_size)
                .collect(),
        }
    }

    /// Reads podman's store and what hoster knows about it, and classifies it.
    async fn read<R: ContainerRuntime>(
        runtime: Arc<R>,
        store: Store,
        keep: usize,
    ) -> Result<Self, InventoryError> {
        let read_at = Timestamp::now();
        let usage = runtime.disk_usage().await?;
        let managed = runtime.list_managed().await?;
        let recorded = store.recorded_images().await?;
        let retention = Retention::new(keep, &store.image_uses().await?);
        Ok(Self::new(usage, &managed, &recorded, &retention, read_at))
    }
}

type Reading = Shared<BoxFuture<'static, Result<Arc<ImageInventory>, InventoryError>>>;

/// The last inventory read, for [`InventoryCache::LIFETIME`], and the read in progress.
#[derive(Default)]
pub(super) struct InventoryCache {
    slot: Mutex<CacheSlot>,
}

#[derive(Default)]
struct CacheSlot {
    /// The last successful read and when it started, unless dropped since.
    fresh: Option<(Instant, Arc<ImageInventory>)>,
    /// The read in progress and when it started, shared by every caller that waits for it. It
    /// runs on its own task, so it finishes even when every caller is gone; one that nobody
    /// collected within [`InventoryCache::LIFETIME`] is too old to join and is replaced.
    reading: Option<(Instant, Reading)>,
}

impl CacheSlot {
    fn unexpired(&self) -> Option<Arc<ImageInventory>> {
        self.fresh
            .as_ref()
            .filter(|(at, _)| at.elapsed() < InventoryCache::LIFETIME)
            .map(|(_, inventory)| Arc::clone(inventory))
    }
}

impl InventoryCache {
    /// How long a read is served before podman is asked again (ADR-0078 §7).
    pub(super) const LIFETIME: Duration = Duration::from_secs(60);

    fn lock(&self) -> std::sync::MutexGuard<'_, CacheSlot> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The cached inventory, or the one `read` returns: spawned unless a read younger than
    /// [`Self::LIFETIME`] is in progress, joined otherwise. A failed read is not cached; the
    /// next call tries again. A read is cached as of when it started, so its age is its data's.
    pub(super) async fn get(
        &self,
        read: impl FnOnce() -> BoxFuture<'static, Result<ImageInventory, InventoryError>>,
    ) -> Result<Arc<ImageInventory>, InventoryError> {
        let (started, reading) = {
            let mut slot = self.lock();
            if let Some(inventory) = slot.unexpired() {
                return Ok(inventory);
            }
            match &slot.reading {
                Some((started, reading)) if started.elapsed() < Self::LIFETIME => {
                    (*started, reading.clone())
                }
                _ => {
                    let task = tokio::spawn(read());
                    let reading = async move {
                        match task.await {
                            Ok(read) => read.map(Arc::new),
                            Err(err) => Err(InventoryError::Interrupted(err.to_string())),
                        }
                    }
                    .boxed()
                    .shared();
                    let started = Instant::now();
                    slot.reading = Some((started, reading.clone()));
                    (started, reading)
                }
            }
        };
        let outcome = reading.clone().await;
        let mut slot = self.lock();
        // Only the read still in the slot is cached: one dropped by `forget` may predate a
        // removal. Whichever caller gets here first moves it into the cache.
        if slot
            .reading
            .as_ref()
            .is_some_and(|(_, current)| current.ptr_eq(&reading))
        {
            slot.reading = None;
            if let Ok(inventory) = &outcome {
                slot.fresh = Some((started, Arc::clone(inventory)));
            }
        }
        outcome
    }

    /// The cached inventory if it has not expired; never reads.
    pub(super) fn peek(&self) -> Option<Arc<ImageInventory>> {
        self.lock().unexpired()
    }

    /// Drops the cached inventory and detaches the read in progress, whose callers still get
    /// its result but which is not cached.
    pub(super) fn forget(&self) {
        let mut slot = self.lock();
        slot.fresh = None;
        slot.reading = None;
    }
}

impl<R: ContainerRuntime> Orchestrator<R> {
    /// Every image in podman's store with its state, every volume with its size, and when they
    /// were read (ADR-0078 §1, §7). Served from a cache for a minute; callers that arrive while
    /// podman is being asked wait for that answer instead of asking again. A failure is an
    /// error, never an empty inventory.
    pub async fn image_inventory(&self) -> Result<Arc<ImageInventory>, InventoryError> {
        self.inventory
            .get(|| {
                ImageInventory::read(
                    Arc::clone(&self.runtime),
                    self.store.clone(),
                    self.settings.gc.keep,
                )
                .boxed()
            })
            .await
    }

    /// The cached image inventory if a read less than a minute old is there, without waiting
    /// for podman, for pages that must not wait on `system df` (the stack overview's volume
    /// sizes).
    pub fn cached_image_inventory(&self) -> Option<Arc<ImageInventory>> {
        self.inventory.peek()
    }

    /// Drops the cached image inventory, so the next read asks podman again. Called after
    /// anything removes an image or a volume.
    pub fn forget_image_inventory(&self) {
        self.inventory.forget();
    }
}
