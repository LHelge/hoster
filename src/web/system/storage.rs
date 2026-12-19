//! The System page's "Images & storage" section (ADR-0078 §1, §7): a bar of what podman's
//! volumes and images (and hoster's log store, when it shares the filesystem) take of the
//! filesystem holding podman's storage root, and a table of every image in podman's store with
//! its state, size, age and digest, with **Remove** on each image that may be removed and
//! **"Prune unused"** for all of them (ADR-0078 §3, §4).
//!
//! `system df` can take seconds, so the page renders a placeholder that loads this section with
//! htmx from [`StorageSection::PATH`] once the page is shown; the answer is the whole section
//! (`<section id="storage">`), which replaces the placeholder and can be re-rendered on its own.
//! The figures come from the orchestrator's cached image inventory ([`StorageFacts`]), the
//! resource sampler's `statvfs` figure for podman's storage root (ADR-0066), the host's facts
//! (the storage root's path, and whether hoster's state dir is on another filesystem) and the
//! log store's size (ADR-0067). A failed read is shown inline in the section.
//!
//! Remove (`POST /system/storage/remove`) asks for a browser confirmation naming the image and
//! its size. "Prune unused" first shows a confirmation that lists every image it will remove
//! and their total (`GET /system/storage/prune`, [`PruneConfirm`]), then prunes
//! (`POST /system/storage/prune`). Both answer with the section read anew and what came of it
//! ([`StorageResult`]) at its top, with the status of a refusal. What may be removed is the
//! orchestrator's to decide, from podman's store read anew, never from the form: the page only
//! offers what the inventory says is removable ([`InventoryImage::removable`]).

use std::fmt;
use std::sync::Arc;
use std::time::SystemTime;

use crate::orchestrator::{
    ImageInventory, ImageState, InventoryError, InventoryImage, KeepReason, Operator, Orchestrator,
    OrchestratorError, PruneReport, RemovedImage,
};
use crate::runtime::{ContainerRuntime, ImageId};
use crate::stats::Usage;
use crate::web::ui::{Bytes, Escaped, Uptime};

/// Where the System page's image inventory comes from, and what removes images from it.
#[async_trait::async_trait]
pub trait StorageFacts: Send + Sync + 'static {
    /// The inventory, from the orchestrator's cache or one read of podman's store.
    async fn inventory(&self) -> Result<Arc<ImageInventory>, InventoryError>;

    /// Removes the image `id`, done `by` the signed-in operator. See
    /// [`Orchestrator::remove_image`].
    async fn remove_image(
        &self,
        id: &ImageId,
        by: &Operator,
    ) -> Result<RemovedImage, OrchestratorError>;

    /// "Prune unused", done `by` the signed-in operator. See [`Orchestrator::prune_images`].
    async fn prune_images(&self, by: &Operator) -> Result<PruneReport, OrchestratorError>;
}

#[async_trait::async_trait]
impl<R: ContainerRuntime> StorageFacts for Arc<Orchestrator<R>> {
    async fn inventory(&self) -> Result<Arc<ImageInventory>, InventoryError> {
        self.image_inventory().await
    }

    async fn remove_image(
        &self,
        id: &ImageId,
        by: &Operator,
    ) -> Result<RemovedImage, OrchestratorError> {
        self.by(by).remove_image(id).await
    }

    async fn prune_images(&self, by: &Operator) -> Result<PruneReport, OrchestratorError> {
        self.by(by).prune_images().await
    }
}

/// A fixed inventory, which tests and the UI preview can change between requests. Removing
/// takes removable images out of it, and refuses the others as the orchestrator does; while
/// [`Self::set_busy`] is on, every removal is refused or deferred as during a deployment.
#[cfg(test)]
pub struct FakeStorage {
    answer: std::sync::Mutex<Result<Arc<ImageInventory>, InventoryError>>,
    busy: std::sync::atomic::AtomicBool,
    /// The images removed, by name, and who removed them.
    removed: std::sync::Mutex<Vec<(String, Operator)>>,
}

#[cfg(test)]
impl FakeStorage {
    pub fn new(answer: Result<ImageInventory, InventoryError>) -> Self {
        Self {
            answer: std::sync::Mutex::new(answer.map(Arc::new)),
            busy: std::sync::atomic::AtomicBool::new(false),
            removed: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Makes removals refused (Remove) or deferred (Prune), as while a deployment runs.
    pub fn set_busy(&self, busy: bool) {
        self.busy.store(busy, std::sync::atomic::Ordering::SeqCst);
    }

    /// The images removed so far, by name, with who removed them.
    pub fn removed(&self) -> Vec<(String, Operator)> {
        self.removed.lock().unwrap().clone()
    }

    fn busy(&self) -> bool {
        self.busy.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Takes the images `which` picks out of the inventory and returns them.
    fn take(&self, which: impl Fn(&InventoryImage) -> bool) -> Vec<InventoryImage> {
        let mut answer = self.answer.lock().unwrap();
        let Ok(inventory) = answer.as_ref() else {
            return Vec::new();
        };
        let mut inventory = ImageInventory::clone(inventory);
        let (taken, kept) = inventory.images.into_iter().partition(which);
        inventory.images = kept;
        *answer = Ok(Arc::new(inventory));
        taken
    }

    /// A store with an image in every state and some volumes, read a few seconds ago (tests
    /// and the UI preview).
    pub fn sample() -> Self {
        use std::time::Duration;

        use crate::orchestrator::{Keeper, ServiceName};
        use crate::runtime::{ImageUsage, VolumeUsage};
        use crate::store::Timestamp;

        const MIB: u64 = 1024 * 1024;
        let now = SystemTime::now();
        let day = Duration::from_secs(86_400);
        let service = |stack: &str, service: &str| ServiceName {
            stack: stack.into(),
            service: service.into(),
        };
        let keeper = |stack: &str, service: &str, reason| Keeper {
            stack: stack.into(),
            service: service.into(),
            reason,
        };
        let image = |hex: &str, tag: Option<&str>, mib: u64, shared: u64, days: u32| {
            let id = hex.repeat(64 / hex.len());
            let digest = format!("sha256:{}", hex.repeat(64 / hex.len()).replace('0', "7"));
            InventoryImage {
                usage: ImageUsage {
                    id: id.as_str().into(),
                    repo_tags: tag.map(String::from).into_iter().collect(),
                    repo_digests: tag
                        .map(|tag| {
                            let repo = tag.rsplit_once(':').map_or(tag, |(repo, _)| repo);
                            format!("{repo}@{digest}")
                        })
                        .into_iter()
                        .collect(),
                    size: Some(mib * MIB),
                    shared_size: Some(shared * MIB),
                    created: Some(now - day * days),
                    containers: Some(0),
                },
                state: ImageState::NotHosters,
                users: Vec::new(),
                other_containers: Some(0),
                recorded: false,
                keepers: Vec::new(),
            }
        };
        let in_use = |mut image: InventoryImage, users: Vec<ServiceName>, others: u32| {
            image.usage.containers = Some(u32::try_from(users.len()).unwrap() + others);
            image.state = ImageState::InUse;
            image.recorded = !users.is_empty();
            image.users = users;
            image.other_containers = Some(others);
            image
        };
        let kept = |mut image: InventoryImage, keepers: Vec<Keeper>| {
            image.state = ImageState::Kept;
            image.recorded = true;
            image.keepers = keepers;
            image
        };
        let not_kept = |mut image: InventoryImage| {
            image.state = ImageState::NotKept;
            image.recorded = true;
            image
        };
        let mut dangling = image("aa19", None, 62, 0, 40);
        dangling.usage.size = None;
        let images = vec![
            in_use(
                image("9f1c", Some("ghcr.io/acme/notes:1.4.2"), 181, 74, 2),
                vec![service("notes", "web"), service("notes", "worker")],
                0,
            ),
            in_use(
                image(
                    "44d0",
                    Some("docker.io/library/postgres:16-alpine"),
                    274,
                    0,
                    12,
                ),
                vec![
                    service("blog", "db"),
                    service("notes", "db"),
                    service("shop", "db"),
                ],
                0,
            ),
            in_use(
                image("51cf", Some("docker.io/library/redis:7.4"), 117, 0, 20),
                Vec::new(),
                1,
            ),
            kept(
                image("1d02", Some("ghcr.io/acme/notes:1.4.1"), 179, 74, 9),
                vec![keeper("notes", "web", KeepReason::Rollback)],
            ),
            kept(
                image("c90e", Some("ghcr.io/acme/shop:2.0.0"), 312, 0, 1),
                vec![keeper("shop", "web", KeepReason::InFlight)],
            ),
            not_kept(image("e3a8", Some("ghcr.io/acme/notes:1.3.0"), 168, 74, 31)),
            image("77a1", Some("docker.io/library/busybox:1.37"), 4, 0, 60),
            dangling,
        ];
        let volume = |name: &str, mib: Option<u64>| VolumeUsage {
            name: name.into(),
            labels: Default::default(),
            size: mib.map(|mib| mib * MIB),
        };
        Self::new(Ok(ImageInventory {
            read_at: Timestamp::from(now - Duration::from_secs(14)),
            images,
            volumes: vec![
                volume("hoster-notes-data", Some(4_300)),
                volume("hoster-shop-pg", Some(1_850)),
                volume("hoster-blog-uploads", Some(620)),
            ],
        }))
    }

    /// Answers `answer` from now on.
    pub fn set(&self, answer: Result<ImageInventory, InventoryError>) {
        *self.answer.lock().unwrap() = answer.map(Arc::new);
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl StorageFacts for FakeStorage {
    async fn inventory(&self) -> Result<Arc<ImageInventory>, InventoryError> {
        self.answer.lock().unwrap().clone()
    }

    async fn remove_image(
        &self,
        id: &ImageId,
        by: &Operator,
    ) -> Result<RemovedImage, OrchestratorError> {
        if self.busy() {
            return Err(OrchestratorError::ImagesBusy);
        }
        let inventory = self.inventory().await?;
        let Some(image) = inventory.images.iter().find(|i| i.usage.id == *id) else {
            return Err(OrchestratorError::UnknownImage(id.to_string()));
        };
        if image.state == ImageState::InUse {
            return Err(OrchestratorError::ImageInUse {
                image: image.name(),
                users: Vec::new(),
            });
        }
        if !image.removable() {
            return Err(OrchestratorError::ImageKept {
                image: image.name(),
                keepers: image
                    .keepers
                    .iter()
                    .map(|k| format!("{}/{}", k.stack, k.service))
                    .collect(),
            });
        }
        let removed = self.take(|i| i.usage.id == *id).remove(0);
        self.removed
            .lock()
            .unwrap()
            .push((removed.name(), by.clone()));
        Ok(RemovedImage {
            name: removed.name(),
            freed: removed.own_size(),
        })
    }

    async fn prune_images(&self, by: &Operator) -> Result<PruneReport, OrchestratorError> {
        if self.busy() {
            return Ok(PruneReport {
                deferred: true,
                ..PruneReport::default()
            });
        }
        let removed: Vec<RemovedImage> = self
            .take(InventoryImage::removable)
            .iter()
            .map(|image| RemovedImage {
                name: image.name(),
                freed: image.own_size(),
            })
            .collect();
        self.removed
            .lock()
            .unwrap()
            .extend(removed.iter().map(|i| (i.name.clone(), by.clone())));
        Ok(PruneReport {
            removed,
            ..PruneReport::default()
        })
    }
}

/// What the section is drawn from besides the inventory.
#[derive(Debug, Clone, Default)]
pub struct StorageContext {
    /// The filesystem of podman's storage root, from the resource sampler; `None` before its
    /// first tick or when `statvfs` failed.
    pub disk: Option<Usage>,
    /// podman's storage root.
    pub storage_root: Option<String>,
    /// The log store's size; `None` leaves logs out (no log store card), `Some(None)` is unknown.
    pub logs: Option<Option<u64>>,
    /// Whether hoster's state dir, which holds the log store, is on another filesystem than
    /// podman's storage root: then the logs are shown beside the bar, not in it.
    pub logs_elsewhere: bool,
}

/// `GET /system/storage`: the "Images & storage" section, loaded after the page.
#[derive(askama::Template)]
#[template(path = "system_storage.html")]
pub struct StorageSection {
    /// The section, or why the inventory could not be read.
    view: Result<StorageView, String>,
    /// What a removal or prune just did, shown at the section's top.
    result: Option<StorageResult>,
}

impl StorageSection {
    /// The route the page loads the section from, and a re-render (after a removal) asks.
    pub const PATH: &str = "/system/storage";
    /// The section's element id.
    pub const ID: &str = "storage";
    /// Where Remove posts the image's ID (`image`).
    pub const REMOVE: &str = "/system/storage/remove";
    /// Where "Prune unused" asks for its confirmation (GET) and prunes (POST).
    pub const PRUNE: &str = "/system/storage/prune";
    /// The element the prune confirmation is shown in.
    const CONFIRM_ID: &str = "storage-confirm";

    /// The section for `inventory`, or its error, with `context`, as of `now`.
    pub fn new(
        inventory: Result<Arc<ImageInventory>, String>,
        context: &StorageContext,
        now: SystemTime,
    ) -> Self {
        Self {
            view: inventory.map(|inventory| StorageView::new(&inventory, context, now)),
            result: None,
        }
    }

    /// The same section with what an action did at its top.
    pub fn with_result(mut self, result: StorageResult) -> Self {
        self.result = Some(result);
        self
    }
}

/// What Remove or "Prune unused" did, or why it was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageResult {
    /// The flash's tone: `success`, `info`, `warning` or `error`.
    kind: &'static str,
    message: String,
    /// The images removed, by name, with the bytes each freed.
    removed: Vec<(String, Bytes)>,
    /// The images not removed, by name, with why.
    failed: Vec<(String, String)>,
}

impl From<&RemovedImage> for StorageResult {
    fn from(image: &RemovedImage) -> Self {
        Self {
            kind: "success",
            message: format!(
                "Removed the image {}, freeing {}.",
                image.name,
                Bytes::from(image.freed)
            ),
            removed: Vec::new(),
            failed: Vec::new(),
        }
    }
}

impl From<&PruneReport> for StorageResult {
    fn from(report: &PruneReport) -> Self {
        let images = |n: usize| if n == 1 { "image" } else { "images" };
        let removed = report.removed.len();
        let mut message = if report.deferred && report.is_empty() {
            "A deployment is in progress, so nothing was pruned; prune again once it finished."
                .to_owned()
        } else if removed == 0 {
            "Nothing was removed.".to_owned()
        } else {
            format!(
                "Removed {removed} unused {}, freeing {}.",
                images(removed),
                Bytes::from(report.freed())
            )
        };
        if !report.failed.is_empty() {
            let failed = report.failed.len();
            message.push_str(&format!(
                " {failed} {} could not be removed.",
                images(failed)
            ));
        }
        if report.deferred && !report.is_empty() {
            message.push_str(
                " A deployment started, so the rest was not removed; prune again once it finished.",
            );
        }
        let kind = if !report.failed.is_empty() || report.deferred {
            "warning"
        } else if removed == 0 {
            "info"
        } else {
            "success"
        };
        Self {
            kind,
            message,
            removed: report
                .removed
                .iter()
                .map(|image| (image.name.clone(), Bytes::from(image.freed)))
                .collect(),
            failed: report
                .failed
                .iter()
                .map(|image| (image.name.clone(), image.reason.clone()))
                .collect(),
        }
    }
}

impl StorageResult {
    /// A refusal or failure, as a sentence.
    pub fn refused(message: &str) -> Self {
        Self {
            kind: "error",
            message: message.to_owned(),
            removed: Vec::new(),
            failed: Vec::new(),
        }
    }
}

/// `GET /system/storage/prune`: the confirmation of "Prune unused", listing every image it
/// will remove and their total, or why there is nothing to prune.
#[derive(askama::Template)]
#[template(path = "system_storage_prune.html")]
pub struct PruneConfirm {
    /// The images to remove and their total, or why the inventory could not be read.
    images: Result<(Vec<ImageRow>, Bytes), String>,
}

impl PruneConfirm {
    /// The confirmation for `inventory`, or its error.
    pub fn new(inventory: Result<Arc<ImageInventory>, String>) -> Self {
        Self {
            images: inventory.map(|inventory| {
                let rows = inventory
                    .images
                    .iter()
                    .filter(|image| image.removable())
                    .map(ImageRow::from)
                    .collect();
                (rows, Bytes::from(inventory.totals().reclaimable))
            }),
        }
    }
}

/// "Prune unused" as its button names it: how many images, and their bytes.
#[derive(Debug, Clone, PartialEq)]
struct PruneOffer {
    count: usize,
    size: Bytes,
}

impl PruneOffer {
    /// `image` or `images`.
    fn noun(&self) -> &'static str {
        if self.count == 1 { "image" } else { "images" }
    }
}

/// The section of a read inventory.
#[derive(Debug, Clone, PartialEq)]
struct StorageView {
    /// When podman was asked (`2026-12-19T10:42:07Z`) and how long ago (`12s`).
    read_at: String,
    read_ago: String,
    bar: StorageBar,
    /// What the bar is a share of: `of 100.0 GiB on /var/lib/containers · 70.0 GiB used`.
    of: String,
    /// The log store's size when it is on another filesystem than the bar's.
    logs_elsewhere: Option<Bytes>,
    images: Vec<ImageRow>,
    /// The images' bytes, shared layers counted once.
    images_total: Bytes,
    /// "Prune unused", when some image is removable.
    prune: Option<PruneOffer>,
}

impl StorageView {
    fn new(inventory: &ImageInventory, context: &StorageContext, now: SystemTime) -> Self {
        let totals = inventory.totals();
        let images_total = totals.images();
        let mut parts = vec![
            BarPart::new(Part::Volumes, Bytes::from(totals.volumes)),
            BarPart::new(Part::Images, Bytes::from(images_total)),
        ];
        let mut logs_elsewhere = None;
        if let Some(logs) = context.logs {
            if context.logs_elsewhere {
                logs_elsewhere = Some(Bytes::from(logs));
            } else {
                parts.push(BarPart::new(Part::Logs, Bytes::from(logs)));
            }
        }
        let root = context
            .storage_root
            .as_deref()
            .unwrap_or("podman's storage root");
        let of = match context.disk {
            Some(disk) => format!(
                "of {} on {root} · {} used",
                Bytes::from(disk.total),
                Bytes::from(disk.used)
            ),
            None => format!("of an unknown size on {root}"),
        };
        let read_at = SystemTime::from(inventory.read_at);
        let mut images: Vec<ImageRow> = inventory.images.iter().map(ImageRow::from).collect();
        images.sort_by(|a, b| {
            a.state
                .cmp(&b.state)
                .then_with(|| b.created_at.cmp(&a.created_at))
                .then_with(|| a.references.cmp(&b.references))
        });
        for row in &mut images {
            row.created = row.created_at.map(|created| {
                (
                    format!(
                        "{} ago",
                        Uptime(now.duration_since(created).unwrap_or_default())
                    ),
                    humantime::format_rfc3339_seconds(created).to_string(),
                )
            });
        }
        Self {
            read_at: humantime::format_rfc3339_seconds(read_at).to_string(),
            read_ago: Uptime(now.duration_since(read_at).unwrap_or_default()).to_string(),
            bar: StorageBar {
                parts,
                total: context.disk.map(|disk| disk.total),
                of: of.clone(),
            },
            of,
            logs_elsewhere,
            prune: inventory
                .images
                .iter()
                .any(InventoryImage::removable)
                .then(|| PruneOffer {
                    count: inventory.images.iter().filter(|i| i.removable()).count(),
                    size: Bytes::from(totals.reclaimable),
                }),
            images,
            images_total: Bytes::from(images_total),
        }
    }
}

/// A part of the storage bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Volumes,
    Images,
    Logs,
}

impl Part {
    /// Its name in the legend.
    fn name(self) -> &'static str {
        match self {
            Part::Volumes => "volumes",
            Part::Images => "images",
            Part::Logs => "logs",
        }
    }
}

/// The class suffix of its colour (`storage-volumes`, …).
impl fmt::Display for Part {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// One part of the bar and its size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BarPart {
    part: Part,
    size: Bytes,
}

impl BarPart {
    fn new(part: Part, size: Bytes) -> Self {
        Self { part, size }
    }
}

/// The storage bar: its parts side by side as shares of the filesystem, drawn on the server as
/// an SVG like [`Meter`](crate::web::ui::Meter) (the CSP allows no inline widths). Without the
/// filesystem's size the parts fill the bar in proportion to each other.
#[derive(Debug, Clone, PartialEq)]
struct StorageBar {
    parts: Vec<BarPart>,
    /// The filesystem's size in bytes.
    total: Option<u64>,
    /// What the bar is a share of, for its label.
    of: String,
}

impl StorageBar {
    /// The viewBox width: parts are drawn in hundredths of the track.
    const WIDTH: f64 = 100.0;
    const HEIGHT: u32 = 10;

    /// The label for assistive technology:
    /// `Storage used: volumes 46.2 GiB, images 18.4 GiB, logs 1.3 GiB, of 100.0 GiB on /srv`.
    fn label(&self) -> String {
        let parts: Vec<String> = self
            .parts
            .iter()
            .map(|p| format!("{} {}", p.part.name(), p.size))
            .collect();
        format!("Storage used: {}, {}", parts.join(", "), self.of)
    }

    /// Each part's x and width in viewBox units, to one decimal.
    fn geometry(&self) -> Vec<(Part, f64, f64)> {
        let known = |p: &BarPart| p.size.bytes().unwrap_or(0);
        let scale = self
            .total
            .unwrap_or_else(|| self.parts.iter().map(known).fold(0, u64::saturating_add));
        let mut x = 0.0;
        let mut drawn = Vec::new();
        for part in &self.parts {
            #[expect(clippy::cast_precision_loss, reason = "only the share matters")]
            let share = if scale > 0 {
                known(part) as f64 / scale as f64
            } else {
                0.0
            };
            let width = (share * Self::WIDTH).clamp(0.0, Self::WIDTH - x);
            let width = (width * 10.0).round() / 10.0;
            drawn.push((part.part, x, width));
            x = ((x + width) * 10.0).round() / 10.0;
        }
        drawn
    }
}

impl fmt::Display for StorageBar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (w, h) = (Self::WIDTH, Self::HEIGHT);
        write!(
            f,
            r#"<svg class="storage-bar" role="img" aria-label="{label}" width="{w}" height="{h}" viewBox="0 0 {w} {h}" preserveAspectRatio="none"><rect class="storage-track" width="{w}" height="{h}"></rect>"#,
            label = Escaped(&self.label()),
        )?;
        for (part, x, width) in self.geometry() {
            if width > 0.0 {
                write!(
                    f,
                    r#"<rect class="storage-{part}" x="{x}" width="{width}" height="{h}"></rect>"#
                )?;
            }
        }
        f.write_str("</svg>")
    }
}

/// The label is escaped by `Display`; everything else is numbers and fixed names.
impl askama::filters::HtmlSafe for StorageBar {}

/// One row of the image table.
#[derive(Debug, Clone, PartialEq)]
struct ImageRow {
    /// podman's image ID, in full (what a removal names).
    id: String,
    /// How a confirmation names it ([`InventoryImage::name`]).
    name: String,
    /// The bytes only it uses, which removing it frees.
    own: Bytes,
    /// Whether Remove is offered ([`InventoryImage::removable`]).
    removable: bool,
    /// Why an image that is neither in use nor kept has no Remove: the services whose
    /// retention set names it (`kept by notes/web`).
    held: Option<String>,
    /// Its tags; empty for an untagged image, shown as `<none>`.
    references: Vec<String>,
    state: ImageState,
    /// What its state means for it: who uses or keeps it, or what happens to it.
    state_text: String,
    size: Bytes,
    /// The part of the size in layers other images use too, when there is some.
    shared: Option<Bytes>,
    created_at: Option<SystemTime>,
    /// How long ago it was built (`3d 4h ago`) and when, for the tooltip.
    created: Option<(String, String)>,
    /// The digest it was pulled by, shortened (`sha256:9f1c…a20e`), and in full; the image ID
    /// when podman knows no digest of it.
    digest: Option<(String, String)>,
    short_id: String,
}

impl ImageRow {
    /// Whether the row is in the unused tone: nothing uses or keeps the image.
    fn unused(&self) -> bool {
        matches!(self.state, ImageState::NotKept | ImageState::NotHosters)
    }

    /// The state's class suffix.
    fn state_class(&self) -> &'static str {
        match self.state {
            ImageState::InUse => "in-use",
            ImageState::Kept => "kept",
            ImageState::NotKept => "not-kept",
            ImageState::NotHosters => "not-hosters",
        }
    }
}

impl From<&InventoryImage> for ImageRow {
    fn from(image: &InventoryImage) -> Self {
        let usage = &image.usage;
        let digest = usage.repo_digests.first().map(|reference| {
            let digest = reference
                .rsplit_once('@')
                .map_or(reference.as_str(), |(_, d)| d);
            (Short(digest).to_string(), reference.clone())
        });
        let removable = image.removable();
        let held = (!removable
            && matches!(image.state, ImageState::NotKept | ImageState::NotHosters))
        .then(|| {
            let keepers: Vec<String> = image
                .keepers
                .iter()
                .map(|keeper| format!("{}/{}", keeper.stack, keeper.service))
                .collect();
            format!("kept by {}", List(&keepers))
        });
        Self {
            id: usage.id.to_string(),
            name: image.name(),
            own: Bytes::from(image.own_size()),
            removable,
            held,
            references: usage.repo_tags.clone(),
            state: image.state,
            state_text: StateText(image).to_string(),
            size: Bytes::from(usage.size),
            shared: usage
                .shared_size
                .filter(|shared| *shared > 0)
                .map(Bytes::from),
            created_at: usage.created,
            created: None,
            digest,
            short_id: Short(usage.id.as_ref()).to_string(),
        }
    }
}

/// A digest or ID shortened to its first and last four hex digits: `sha256:9f1c…a20e`.
struct Short<'a>(&'a str);

impl fmt::Display for Short<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (prefix, hex) = match self.0.split_once(':') {
            Some((algorithm, hex)) => (Some(algorithm), hex),
            None => (None, self.0),
        };
        if let Some(algorithm) = prefix {
            write!(f, "{algorithm}:")?;
        }
        match (hex.get(..4), hex.get(hex.len().saturating_sub(4)..)) {
            (Some(head), Some(tail)) if hex.len() > 12 => write!(f, "{head}…{tail}"),
            _ => f.write_str(hex),
        }
    }
}

/// What an image's state means for it (ADR-0078 §1): `in use by notes/web and 1 other
/// container`, `kept for rollback by notes/web`, `not kept: removed at the next daily cleanup`,
/// `not hoster's`.
struct StateText<'a>(&'a InventoryImage);

impl fmt::Display for StateText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let image = self.0;
        match image.state {
            ImageState::InUse => {
                let mut users: Vec<String> = image
                    .users
                    .iter()
                    .map(|user| format!("{}/{}", user.stack, user.service))
                    .collect();
                match image.other_containers {
                    Some(0) | None => {}
                    Some(1) if users.is_empty() => users.push("1 container".into()),
                    Some(n) if users.is_empty() => users.push(format!("{n} containers")),
                    Some(1) => users.push("1 other container".into()),
                    Some(n) => users.push(format!("{n} other containers")),
                }
                if users.is_empty() {
                    f.write_str("in use")
                } else {
                    write!(f, "in use by {}", List(&users))
                }
            }
            ImageState::Kept => {
                let rollback_only = image
                    .keepers
                    .iter()
                    .all(|keeper| keeper.reason == KeepReason::Rollback);
                let keepers: Vec<String> = image
                    .keepers
                    .iter()
                    .map(|keeper| {
                        let name = format!("{}/{}", keeper.stack, keeper.service);
                        match (rollback_only, keeper.reason) {
                            (true, _) => name,
                            (false, KeepReason::Current) => format!("{name} (current)"),
                            (false, KeepReason::InFlight) => format!("{name} (deploying)"),
                            (false, KeepReason::Rollback) => format!("{name} (rollback)"),
                        }
                    })
                    .collect();
                if rollback_only {
                    write!(f, "kept for rollback by {}", List(&keepers))
                } else {
                    write!(f, "kept by {}", List(&keepers))
                }
            }
            ImageState::NotKept => f.write_str("not kept: removed at the next daily cleanup"),
            ImageState::NotHosters => f.write_str("not hoster's"),
        }
    }
}

/// Names joined as prose: `a`, `a and b`, `a, b and c`.
struct List<'a>(&'a [String]);

impl fmt::Display for List<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            [] => Ok(()),
            [one] => f.write_str(one),
            [rest @ .., last] => write!(f, "{} and {last}", rest.join(", ")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use askama::Template;

    use super::*;
    use crate::orchestrator::{Keeper, ServiceName};
    use crate::runtime::{ImageUsage, VolumeUsage};
    use crate::store::Timestamp;

    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;

    fn image(id: &str, tag: Option<&str>, state: ImageState, age_days: u64) -> InventoryImage {
        let now = SystemTime::now();
        InventoryImage {
            usage: ImageUsage {
                id: id.into(),
                repo_tags: tag.map(String::from).into_iter().collect(),
                repo_digests: tag
                    .map(|tag| {
                        let repo = tag.rsplit_once(':').map_or(tag, |(r, _)| r);
                        format!("{repo}@sha256:{id}")
                    })
                    .into_iter()
                    .collect(),
                size: Some(200 * MIB),
                shared_size: Some(0),
                created: Some(now - Duration::from_secs(age_days * 86_400)),
                containers: Some(0),
            },
            state,
            users: Vec::new(),
            other_containers: Some(0),
            recorded: !matches!(state, ImageState::NotHosters),
            keepers: Vec::new(),
        }
    }

    fn keeper(service: &str, reason: KeepReason) -> Keeper {
        Keeper {
            stack: "notes".into(),
            service: service.into(),
            reason,
        }
    }

    fn inventory() -> ImageInventory {
        let hex = |c: char| c.to_string().repeat(64);
        let mut in_use = image(
            &hex('a'),
            Some("ghcr.io/acme/notes:1.2"),
            ImageState::InUse,
            2,
        );
        in_use.users = vec![ServiceName {
            stack: "notes".into(),
            service: "web".into(),
        }];
        in_use.other_containers = Some(1);
        let mut kept = image(
            &hex('b'),
            Some("ghcr.io/acme/notes:1.1"),
            ImageState::Kept,
            9,
        );
        kept.keepers = vec![keeper("web", KeepReason::Rollback)];
        let not_kept = image(
            &hex('c'),
            Some("ghcr.io/acme/notes:1.0"),
            ImageState::NotKept,
            30,
        );
        let mut dangling = image(&hex('d'), None, ImageState::NotHosters, 40);
        dangling.usage.size = None;
        let newer = image(
            &hex('e'),
            Some("docker.io/library/busybox:1.37"),
            ImageState::NotHosters,
            1,
        );
        ImageInventory {
            read_at: Timestamp::now() - Duration::from_secs(12),
            // Sorted by ID, not by state: the section orders them.
            images: vec![in_use, kept, not_kept, dangling, newer],
            volumes: vec![VolumeUsage {
                name: "hoster-notes-data".into(),
                labels: Default::default(),
                size: Some(3 * GIB),
            }],
        }
    }

    fn context() -> StorageContext {
        StorageContext {
            disk: Some(Usage {
                used: 60 * GIB,
                total: 100 * GIB,
            }),
            storage_root: Some("/home/hoster/.local/share/containers/storage".into()),
            logs: Some(Some(870 * MIB)),
            logs_elsewhere: false,
        }
    }

    fn render(inventory: Result<ImageInventory, String>, context: &StorageContext) -> String {
        StorageSection::new(inventory.map(Arc::new), context, SystemTime::now())
            .render()
            .unwrap()
    }

    #[test]
    fn every_state_is_shown_in_order_newest_first() {
        let html = render(Ok(inventory()), &context());
        let order: Vec<usize> = [
            "in use by notes/web and 1 other container",
            "kept for rollback by notes/web",
            "not kept: removed at the next daily cleanup",
            "docker.io/library/busybox:1.37",
            "&lt;none&gt;",
        ]
        .iter()
        .map(|text| html.find(text).unwrap_or_else(|| panic!("{text}: {html}")))
        .collect();
        assert!(order.is_sorted(), "{order:?}: {html}");
        assert_eq!(html.matches("not hoster&#39;s").count(), 2, "{html}");
        // Not kept and not hoster's are in the unused tone; the others are not.
        assert_eq!(html.matches("image-unused").count(), 3, "{html}");
        // Sizes, ages and short digests; the dangling image's unknown size is a dash.
        assert!(html.contains("200 MiB"), "{html}");
        assert!(html.contains(">—<"), "{html}");
        assert!(html.contains("2d 0h ago"), "{html}");
        assert!(html.contains("sha256:aaaa…aaaa"), "{html}");
        // The untagged image without a digest shows its ID.
        assert!(html.contains("id dddd…dddd"), "{html}");
        // Remove on the unused images only, naming the image in its confirmation, and "prune
        // unused" with their count and lower-bound total.
        assert_eq!(
            html.matches("hx-post=\"/system/storage/remove\"").count(),
            3,
            "{html}"
        );
        assert!(
            html.contains(r#"hx-confirm="Remove the image ghcr.io/acme/notes:1.0 (200 MiB)?"#),
            "{html}"
        );
        assert!(
            html.contains("prune unused · 3 images · ≥ 400 MiB"),
            "{html}"
        );
        // Two `system df` reads can outlast htmx's default timeout: Remove waits for its answer.
        assert_eq!(
            html.matches(r#"hx-swap="outerHTML" hx-disable="find button" hx-config="timeout:0" hx-confirm="Remove"#)
                .count(),
            3,
            "{html}"
        );
        // The section replaces itself, and does not load again.
        assert!(
            html.contains(r#"<section class="card storage-card" id="storage""#),
            "{html}"
        );
        assert!(!html.contains("hx-trigger"), "{html}");
        assert!(html.contains("read 12s ago"), "{html}");
    }

    #[test]
    fn the_bar_has_volumes_images_and_logs_of_the_filesystem() {
        let html = render(Ok(inventory()), &context());
        // The dangling image's size is unknown, so the images' total is a lower bound.
        assert!(
            html.contains(
                r#"aria-label="Storage used: volumes 3.0 GiB, images ≥ 800 MiB, logs 870 MiB, of 100.0 GiB on /home/hoster/.local/share/containers/storage · 60.0 GiB used""#
            ),
            "{html}"
        );
        assert!(
            html.contains(r#"<rect class="storage-volumes" x="0" width="3""#),
            "{html}"
        );
        assert!(html.contains(r#"class="storage-images" x="3""#), "{html}");
        assert!(html.contains(r#"class="storage-logs""#), "{html}");
        assert!(!html.contains("build cache"), "{html}");
    }

    #[test]
    fn logs_on_another_filesystem_are_beside_the_bar() {
        let context = StorageContext {
            logs_elsewhere: true,
            ..context()
        };
        let html = render(Ok(inventory()), &context);
        assert!(!html.contains(r#"class="storage-logs""#), "{html}");
        assert!(!html.contains("logs 870 MiB,"), "{html}");
        assert!(
            html.contains("logs 870 MiB <span class=\"muted\">· on hoster's state dir"),
            "{html}"
        );
    }

    #[test]
    fn an_empty_store_says_so() {
        let empty = ImageInventory {
            read_at: Timestamp::now(),
            images: Vec::new(),
            volumes: Vec::new(),
        };
        let context = StorageContext::default();
        let html = render(Ok(empty), &context);
        assert!(html.contains("podman's store holds no images."), "{html}");
        assert!(!html.contains("<table"), "{html}");
        assert!(
            html.contains(
                "volumes 0 B, images 0 B, of an unknown size on podman&#39;s storage root"
            ),
            "{html}"
        );
        // No log store card, no logs.
        assert!(!html.contains("logs"), "{html}");
    }

    #[test]
    fn a_failed_read_is_shown_inline() {
        let html = render(Err("podman is not answering".into()), &context());
        assert!(
            html.contains("Cannot read podman's images and volumes: podman is not answering"),
            "{html}"
        );
        assert!(html.contains(r#"id="storage""#), "{html}");
        assert!(
            html.contains(r##"hx-get="/system/storage" hx-target="#storage" hx-swap="outerHTML""##),
            "{html}"
        );
        assert!(!html.contains("<table"), "{html}");
    }

    #[test]
    fn state_texts_name_users_and_keepers() {
        let mut image = image("f", Some("x:1"), ImageState::InUse, 1);
        image.other_containers = Some(2);
        assert_eq!(StateText(&image).to_string(), "in use by 2 containers");
        image.users = vec![
            ServiceName {
                stack: "a".into(),
                service: "web".into(),
            },
            ServiceName {
                stack: "b".into(),
                service: "db".into(),
            },
        ];
        image.other_containers = Some(0);
        assert_eq!(StateText(&image).to_string(), "in use by a/web and b/db");
        image.state = ImageState::Kept;
        image.keepers = vec![
            keeper("web", KeepReason::Current),
            keeper("worker", KeepReason::InFlight),
            keeper("db", KeepReason::Rollback),
        ];
        assert_eq!(
            StateText(&image).to_string(),
            "kept by notes/web (current), notes/worker (deploying) and notes/db (rollback)"
        );
    }

    #[test]
    fn an_unrecorded_image_a_service_keeps_has_no_remove() {
        let mut inventory = inventory();
        // Not hoster's (its record is lost), but notes/web still keeps it for a rollback.
        inventory.images[4].keepers = vec![keeper("web", KeepReason::Rollback)];
        let html = render(Ok(inventory), &context());
        let remove = format!(r#"name="image" value="{}""#, "e".repeat(64));
        assert!(!html.contains(&remove), "{html}");
        assert!(html.contains("kept by notes/web"), "{html}");
        assert_eq!(
            html.matches("hx-post=\"/system/storage/remove\"").count(),
            2,
            "{html}"
        );
        assert!(
            html.contains("prune unused · 2 images · ≥ 200 MiB"),
            "{html}"
        );
    }

    #[test]
    fn results_say_what_was_removed_failed_and_deferred() {
        let report = PruneReport {
            removed: vec![RemovedImage {
                name: "docker.io/library/busybox:1.37".into(),
                freed: Some(4 * MIB),
            }],
            failed: vec![crate::orchestrator::UnremovedImage {
                name: "<none> dead".into(),
                reason: "image <none> dead is in use".into(),
            }],
            deferred: true,
        };
        let html = StorageSection::new(Err("x".into()), &context(), SystemTime::now())
            .with_result(StorageResult::from(&report))
            .render()
            .unwrap();
        assert!(html.contains(r#"class="flash flash-warning""#), "{html}");
        assert!(
            html.contains(
                "Removed 1 unused image, freeing 4 MiB. 1 image could not be removed. A \
                 deployment started, so the rest was not removed; prune again once it finished."
            ),
            "{html}"
        );
        assert!(
            html.contains(
                "removed docker.io/library/busybox:1.37 <span class=\"muted\">· 4 MiB</span>"
            ),
            "{html}"
        );
        assert!(
            html.contains("not removed &#60;none&#62; dead <span class=\"muted\">· image &#60;none&#62; dead is in use</span>"),
            "{html}"
        );
    }

    #[test]
    fn digests_are_shortened() {
        assert_eq!(
            Short("sha256:9f1c0000000000a20e").to_string(),
            "sha256:9f1c…a20e"
        );
        assert_eq!(Short("abc").to_string(), "abc");
    }
}
