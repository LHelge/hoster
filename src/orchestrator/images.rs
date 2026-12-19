//! Removing unused images from the System page (ADR-0078 §2–§6): **Remove** of one image and
//! **"Prune unused"**.
//!
//! What may be removed is decided here, from an inventory read anew for the purpose, never from
//! what the page showed or the form sent: an image is removable when it is neither in use nor
//! kept and no service's retention set names one of its digests
//! ([`InventoryImage::removable`]). The last catches an image hoster did not record pulling
//! that is still a service's rollback image: removing it would make the rollback depend on the
//! registry, which ADR-0041 promises it does not.
//!
//! Both follow image garbage collection's rules for a deployment in progress (`gc.rs`): nothing
//! is removed while a deployment, reconcile pass or stack removal runs, and each removal holds
//! the image lock exclusively, so a deployment that starts meanwhile pulls only after it.
//! Removals are never forced: podman's refusal for an image a container uses is reported.
//!
//! - [`Orchestrator::remove_image`] removes one removable image by its ID, with every name
//!   that tags it. A recorded image is forgotten in the `images` table, as GC does.
//! - [`Orchestrator::prune_images`] runs one GC pass ([`Orchestrator::collect_garbage`]:
//!   every recorded image no service keeps), then removes every image hoster did not record
//!   pulling that is removable, one at a time.
//!
//! Each writes an operator event of no stack (`image_removed`, `images_pruned`), and drops the
//! inventory cache after removing anything.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::event_log::ImageEvents;
use super::{ImageInventory, ImageState, InventoryImage};
use super::{Operator, Orchestrator, OrchestratorError, Result};
use crate::runtime::{ContainerRuntime, ImageId, RuntimeError};

/// One image removed from podman's store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedImage {
    /// How the operator knows it ([`InventoryImage::name`]); for an image GC removed, the
    /// `registry/repository@digest` reference it was recorded by.
    pub name: String,
    /// The bytes only it used, which its removal freed; `None` when podman did not know. 0 for
    /// a name GC removed while other names kept the image, or for an image already gone.
    pub freed: Option<u64>,
}

/// One image a prune could not remove, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnremovedImage {
    pub name: String,
    pub reason: String,
}

/// What "Prune unused" did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub removed: Vec<RemovedImage>,
    pub failed: Vec<UnremovedImage>,
    /// A deployment was in progress, or started: what was not removed yet waits, and the
    /// operator prunes again once it finished.
    pub deferred: bool,
}

impl PruneReport {
    /// The bytes the removals freed, and whether every one was known.
    pub fn freed(&self) -> super::ByteTotal {
        self.removed.iter().map(|image| image.freed).collect()
    }

    /// Whether it did nothing at all: nothing removed, nothing failed.
    pub fn is_empty(&self) -> bool {
        self.removed.is_empty() && self.failed.is_empty()
    }
}

impl ImageInventory {
    /// The image with ID `id`, however it is spelled (with `sha256:` or without).
    fn find(&self, id: &ImageId) -> Option<&InventoryImage> {
        self.images.iter().find(|image| image.usage.id == *id)
    }

    /// Why the image `id` may not be removed, if it may not (ADR-0078 §2).
    fn refusal(&self, id: &ImageId) -> std::result::Result<&InventoryImage, OrchestratorError> {
        let image = self
            .find(id)
            .ok_or_else(|| OrchestratorError::UnknownImage(id.to_string()))?;
        if image.state == ImageState::InUse {
            let mut users: Vec<String> = image
                .users
                .iter()
                .map(|user| format!("{}/{}", user.stack, user.service))
                .collect();
            match image.other_containers {
                Some(0) | None => {}
                Some(1) => users.push("1 other container".into()),
                Some(n) => users.push(format!("{n} other containers")),
            }
            return Err(OrchestratorError::ImageInUse {
                image: image.name(),
                users,
            });
        }
        if !image.removable() {
            let mut keepers: Vec<String> = image
                .keepers
                .iter()
                .map(|keeper| format!("{}/{}", keeper.stack, keeper.service))
                .collect();
            keepers.dedup();
            return Err(OrchestratorError::ImageKept {
                image: image.name(),
                keepers,
            });
        }
        Ok(image)
    }
}

impl<R: ContainerRuntime> Orchestrator<R> {
    /// Removes the image `id` from podman's store, with every name that tags it, if it is
    /// neither in use nor kept (ADR-0078 §3; see the module docs). Not forced.
    ///
    /// Refused, with nothing removed: [`OrchestratorError::ImagesBusy`] while a deployment is
    /// in progress; [`OrchestratorError::UnknownImage`] when podman has no such image (any
    /// more); [`OrchestratorError::ImageInUse`] when a container uses it, by the inventory or
    /// by podman's refusal; [`OrchestratorError::ImageKept`] when a retention set names it; and
    /// [`OrchestratorError::Inventory`] when podman's store cannot be read.
    #[tracing::instrument(skip(self))]
    pub async fn remove_image(self: &Arc<Self>, id: &ImageId) -> Result<RemovedImage> {
        self.remove_image_by(id, None).await
    }

    /// [`remove_image`](Self::remove_image), recorded as done by `by`. It runs to its end once
    /// begun, so an image removed is never left without its event.
    pub(super) async fn remove_image_by(
        self: &Arc<Self>,
        id: &ImageId,
        by: Option<&Operator>,
    ) -> Result<RemovedImage> {
        let (this, id, by) = (Arc::clone(self), id.clone(), by.cloned());
        Self::to_completion(async move { this.remove_image_now(&id, by.as_ref()).await }).await
    }

    async fn remove_image_now(&self, id: &ImageId, by: Option<&Operator>) -> Result<RemovedImage> {
        if self.deploying() {
            return Err(OrchestratorError::ImagesBusy);
        }
        let inventory = self.fresh_image_inventory().await?;
        let image = inventory.refusal(id)?;
        let Ok(_removing) = self.images.try_write() else {
            return Err(OrchestratorError::ImagesBusy);
        };
        if self.deploying() {
            return Err(OrchestratorError::ImagesBusy);
        }
        let name = image.name();
        let removal = self.runtime.remove_image_by_id(id).await;
        self.forget_image_inventory();
        let events = ImageEvents::new(by);
        match removal {
            Ok(()) => {
                let removed = RemovedImage {
                    name,
                    freed: image.own_size(),
                };
                tracing::warn!(image = %removed.name, id = %id, "removed an image from the System page");
                self.events.record(events.removed(id, &removed)).await;
                self.forget_records(image).await?;
                Ok(removed)
            }
            Err(RuntimeError::NotFound { .. }) => {
                self.forget_records(image).await?;
                Err(OrchestratorError::UnknownImage(id.to_string()))
            }
            Err(RuntimeError::InUse { users, .. }) => {
                let refused = OrchestratorError::ImageInUse {
                    image: name.clone(),
                    users: self.container_names(&users).await,
                };
                self.events
                    .record(events.not_removed(&name, &refused.to_string()))
                    .await;
                Err(refused)
            }
            Err(err) => {
                self.events
                    .record(events.not_removed(&name, &err.to_string()))
                    .await;
                Err(err.into())
            }
        }
    }

    /// "Prune unused" (ADR-0078 §4; see the module docs): one GC pass, then every removable
    /// image hoster did not record pulling, unforced. Deferred, with nothing or not everything
    /// removed, while a deployment is in progress. A failed removal is reported, not an error;
    /// [`OrchestratorError::Inventory`] when podman's store cannot be read.
    #[tracing::instrument(skip(self))]
    pub async fn prune_images(self: &Arc<Self>) -> Result<PruneReport> {
        self.prune_images_by(None).await
    }

    /// [`prune_images`](Self::prune_images), recorded as done by `by`; it runs to its end once
    /// begun.
    pub(super) async fn prune_images_by(
        self: &Arc<Self>,
        by: Option<&Operator>,
    ) -> Result<PruneReport> {
        let (this, by) = (Arc::clone(self), by.cloned());
        Self::to_completion(async move { this.prune_images_now(by.as_ref()).await }).await
    }

    async fn prune_images_now(&self, by: Option<&Operator>) -> Result<PruneReport> {
        let mut report = PruneReport::default();
        if self.deploying() {
            report.deferred = true;
            return Ok(report);
        }
        let before = self.fresh_image_inventory().await?;
        // 1. GC's own pass: every recorded image no service keeps, forgotten once removed.
        let gc = self.collect_garbage().await?;
        let after = self.fresh_image_inventory().await?;
        // A removed reference's image, by the inventory read before; its bytes are freed only
        // if the image is gone now (another name may keep it).
        let by_reference: BTreeMap<&str, &InventoryImage> = before
            .images
            .iter()
            .flat_map(|image| {
                image
                    .usage
                    .repo_digests
                    .iter()
                    .map(move |reference| (reference.as_str(), image))
            })
            .collect();
        for reference in gc.removed {
            let image = by_reference.get(reference.as_str());
            report.removed.push(RemovedImage {
                freed: match image {
                    Some(image) if after.find(&image.usage.id).is_none() => image.own_size(),
                    _ => Some(0),
                },
                name: reference,
            });
        }
        report.failed.extend(
            gc.failed
                .into_iter()
                .map(|(name, reason)| UnremovedImage { name, reason }),
        );
        report.deferred = gc.deferred;
        // 2. The images hoster did not pull that nothing uses or keeps.
        if !report.deferred {
            for image in after.images.iter().filter(|i| !i.recorded && i.removable()) {
                let Ok(_removing) = self.images.try_write() else {
                    report.deferred = true;
                    break;
                };
                if self.deploying() {
                    report.deferred = true;
                    break;
                }
                let name = image.name();
                match self.runtime.remove_image_by_id(&image.usage.id).await {
                    Ok(()) => {
                        self.forget_image_inventory();
                        report.removed.push(RemovedImage {
                            name,
                            freed: image.own_size(),
                        });
                    }
                    // Already gone (another prune, a removal by hand): not this prune's doing,
                    // so neither removed nor failed, and nothing freed.
                    Err(RuntimeError::NotFound { .. }) => {
                        self.forget_image_inventory();
                        tracing::debug!(image = name, "unused image already gone");
                    }
                    Err(err) => {
                        tracing::warn!(image = name, %err, "cannot remove an unused image");
                        report.failed.push(UnremovedImage {
                            name,
                            reason: err.to_string(),
                        });
                    }
                }
            }
        }
        self.forget_image_inventory();
        tracing::warn!(
            removed = report.removed.len(),
            failed = report.failed.len(),
            deferred = report.deferred,
            "pruned unused images from the System page"
        );
        // A pass that found a deployment before doing anything did nothing to record.
        if !(report.is_empty() && report.deferred) {
            self.events
                .record(ImageEvents::new(by).pruned(&report))
                .await;
        }
        Ok(report)
    }

    /// The image inventory read anew from podman, for deciding what may be removed.
    async fn fresh_image_inventory(&self) -> Result<Arc<ImageInventory>> {
        self.forget_image_inventory();
        Ok(self.image_inventory().await?)
    }

    /// Forgets `image` in the `images` table under each digest it was pulled by, as GC does
    /// for a removed image; one hoster did not record has no rows.
    async fn forget_records(&self, image: &InventoryImage) -> Result<()> {
        if !image.recorded {
            return Ok(());
        }
        for reference in &image.usage.repo_digests {
            if let Some((repository, digest)) = reference.rsplit_once('@') {
                self.store.forget_image(repository, digest).await?;
            }
        }
        Ok(())
    }
}
