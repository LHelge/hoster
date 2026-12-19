//! Deleting one kept volume of a live stack (ADR-0077 §7, architecture §8 "Deleting volumes").
//!
//! A named volume is kept when the revision that declared it is replaced (ADR-0030). One that
//! neither the active revision nor the last committed deployment's revision declares (they
//! differ after a failed deploy) is "kept": [`Orchestrator::delete_volume`] deletes it on its
//! own, once its podman name is typed as confirmation. The name must be the stack's twice: some
//! revision of the stack declared it ([`Orchestrator::volumes`]) and podman has it labelled for
//! the stack (ADR-0063), so a crafted name cannot reach another stack's volume or one hoster
//! does not manage.
//!
//! The delete holds the stack's slot as Stop and Start do ([`Orchestrator::action_claim`],
//! ADR-0077 §5): it is refused while a deployment is active or queued, and no deployment can
//! start mounting the volume meanwhile. It is never forced: a volume podman reports in use (an
//! old generation's leftover, a stopped service's kept container) is refused, naming the
//! containers. A volume already gone is no error. Each delete writes one `volume_deleted`
//! event naming the operator.
//!
//! [`Orchestrator::stack_volumes`] tells the danger zone what it may offer to delete.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use super::event_log::OperatorEvents;
use super::{Operator, Orchestrator, OrchestratorError, Result};
use crate::runtime::{ContainerRuntime, ObjectKind, RuntimeError, VolumeMount};
use crate::stack::Stack;
use crate::store::StackRevision;

/// A revision in force, which keeps the volumes it declares from being deleted on their own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InForce {
    /// The active revision, by number: the current stack file.
    Active(u32),
    /// The last committed deployment's revision, when it is not the active one (after a failed
    /// deploy): its containers may still mount the volume.
    Committed(u32),
}

/// `the active revision 3`, or `revision 2, the one last deployed`.
impl fmt::Display for InForce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Active(revision) => write!(f, "the active revision {revision}"),
            Self::Committed(revision) => write!(f, "revision {revision}, the one last deployed"),
        }
    }
}

/// Whether a volume of a stack may be deleted on its own, and if not, why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VolumeStanding {
    /// A revision in force declares it.
    InForce(InForce),
    /// Kept from an earlier revision and labelled for the stack: it may be deleted.
    Kept,
    /// Kept from an earlier revision, but podman does not have it labelled for the stack: it
    /// belongs to `owner`, or (`None`) hoster did not label it, e.g. it was restored by hand.
    NotLabelled { owner: Option<String> },
    /// The stored revision in force `revision` no longer parses (only a different hoster could
    /// refuse it), so whether it mounts the volume is not known: it is not deleted on its own.
    Unknown { revision: u32 },
}

/// One named volume some revision of a stack declared, as [`Orchestrator::stack_volumes`]
/// reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackVolume {
    /// The podman name, `hoster-<stack>-<volume>` (ADR-0030).
    pub name: String,
    pub standing: VolumeStanding,
}

/// The reply to [`Orchestrator::delete_volume`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeDeletion {
    /// The volume and its data are gone.
    Deleted,
    /// There was no such volume any more; nothing was done and no event written.
    AlreadyGone,
}

/// The volumes of a stack's revisions, and which of them the revisions in force declare.
struct Ledger {
    /// Every volume any revision declared ([`Orchestrator::volumes`]).
    declared: BTreeSet<String>,
    /// The revisions in force with the volumes each declares, the active one first; `None`
    /// for one that no longer parses.
    in_force: Vec<(InForce, Option<BTreeSet<String>>)>,
}

impl Ledger {
    /// What keeps `volume` from being deleted on its own, if anything: the first revision in
    /// force, the active one first, that declares it or that no longer parses.
    fn hold(&self, volume: &str) -> Option<VolumeStanding> {
        self.in_force
            .iter()
            .find_map(|(revision, volumes)| match volumes {
                Some(volumes) => volumes
                    .contains(volume)
                    .then_some(VolumeStanding::InForce(*revision)),
                None => Some(VolumeStanding::Unknown {
                    revision: revision.number(),
                }),
            })
    }

    /// The podman names of the volumes `revision` declares; `None`, logged, when it no longer
    /// parses.
    fn declared_by(revision: &StackRevision) -> Option<BTreeSet<String>> {
        let definition = revision
            .toml
            .parse::<Stack>()
            .inspect_err(|err| {
                tracing::warn!(stack = revision.stack, revision = revision.revision, %err, "stored revision no longer parses; its volumes are not known");
            })
            .ok()?;
        Some(
            VolumeMount::of(&definition)
                .map(|(_, mount)| mount.volume().to_owned())
                .collect(),
        )
    }
}

impl InForce {
    /// The revision's number.
    fn number(self) -> u32 {
        match self {
            Self::Active(revision) | Self::Committed(revision) => revision,
        }
    }
}

impl<R: ContainerRuntime> Orchestrator<R> {
    /// Deletes `stack`'s kept volume `volume` (its podman name, `hoster-<stack>-<volume>`) and
    /// its data, once `confirmation` is that name (ADR-0077 §7; see the module docs).
    ///
    /// Refused, with nothing deleted: [`OrchestratorError::VolumeNameConfirmation`] for a wrong
    /// confirmation, before anything is read; [`OrchestratorError::UnknownStack`];
    /// [`OrchestratorError::StackBusy`] while a deployment is active or queued and
    /// [`OrchestratorError::Removing`] while the stack is being removed;
    /// [`OrchestratorError::UnknownVolume`] when no revision of the stack declares it;
    /// [`OrchestratorError::VolumeInForce`] when the active or the last committed revision does;
    /// [`OrchestratorError::ForeignVolume`] when podman does not have it labelled for the
    /// stack; and [`OrchestratorError::VolumeInUse`] while a container mounts it. A volume that
    /// no longer exists is [`VolumeDeletion::AlreadyGone`].
    #[tracing::instrument(skip(self, confirmation))]
    pub async fn delete_volume(
        self: &Arc<Self>,
        stack: &str,
        volume: &str,
        confirmation: &str,
    ) -> Result<VolumeDeletion> {
        self.delete_volume_by(stack, volume, confirmation, None)
            .await
    }

    /// [`delete_volume`](Self::delete_volume), recorded as done by `by`. It runs to its end
    /// once begun, so a volume deleted is never left without its event.
    pub(super) async fn delete_volume_by(
        self: &Arc<Self>,
        stack: &str,
        volume: &str,
        confirmation: &str,
        by: Option<&Operator>,
    ) -> Result<VolumeDeletion> {
        if confirmation != volume {
            return Err(OrchestratorError::VolumeNameConfirmation {
                volume: volume.to_owned(),
            });
        }
        let (this, stack, volume, by) = (
            Arc::clone(self),
            stack.to_owned(),
            volume.to_owned(),
            by.cloned(),
        );
        Self::to_completion(
            async move { this.delete_volume_now(&stack, &volume, by.as_ref()).await },
        )
        .await
    }

    /// [`delete_volume_by`](Self::delete_volume_by) once confirmed, cancelled with the
    /// caller's future.
    async fn delete_volume_now(
        self: &Arc<Self>,
        stack: &str,
        volume: &str,
        by: Option<&Operator>,
    ) -> Result<VolumeDeletion> {
        if self.store.stack(stack).await?.is_none() {
            return Err(OrchestratorError::UnknownStack(stack.to_owned()));
        }
        let _claim = self.action_claim(stack).await?;
        let ledger = self.ledger(stack).await?;
        if !ledger.declared.contains(volume) {
            return Err(OrchestratorError::UnknownVolume {
                stack: stack.to_owned(),
                volume: volume.to_owned(),
            });
        }
        match ledger.hold(volume) {
            Some(VolumeStanding::InForce(revision)) => {
                return Err(OrchestratorError::VolumeInForce {
                    volume: volume.to_owned(),
                    revision,
                });
            }
            Some(VolumeStanding::Unknown { revision }) => {
                return Err(OrchestratorError::Unsupported(format!(
                    "revision {revision} of stack {stack} no longer parses, so whether it mounts \
                     volume {volume} is not known; it is not deleted"
                )));
            }
            _ => {}
        }
        let gone = |err: &RuntimeError| {
            matches!(
                err,
                RuntimeError::NotFound {
                    kind: ObjectKind::Volume,
                    ..
                }
            )
        };
        let existing = match self.runtime.inspect_volume(volume).await {
            Ok(existing) => existing,
            Err(err) if gone(&err) => return Ok(VolumeDeletion::AlreadyGone),
            Err(err) => return Err(err.into()),
        };
        if let Err(owner) = existing.labelled_for(stack) {
            return Err(OrchestratorError::ForeignVolume {
                stack: stack.to_owned(),
                volume: volume.to_owned(),
                owner,
            });
        }
        match self.runtime.remove_volume(volume).await {
            Ok(()) => {}
            Err(err) if gone(&err) => return Ok(VolumeDeletion::AlreadyGone),
            Err(RuntimeError::InUse { users, .. }) => {
                return Err(OrchestratorError::VolumeInUse {
                    volume: volume.to_owned(),
                    containers: self.container_names(&users).await,
                });
            }
            Err(err) => return Err(err.into()),
        }
        tracing::warn!(stack, volume, "deleted a kept volume");
        self.forget_image_inventory();
        self.events
            .record(OperatorEvents::new(stack, by).volume_deleted(volume))
            .await;
        Ok(VolumeDeletion::Deleted)
    }

    /// Every volume some revision of `stack` declared that still exists, with whether it may be
    /// deleted on its own ([`delete_volume`](Self::delete_volume)), by name. A volume of a
    /// revision in force is listed whether it exists or not (it is created on first use), and
    /// so is every volume while a revision in force no longer parses
    /// ([`VolumeStanding::Unknown`]); a
    /// kept one that no longer exists is left out. One whose labels cannot be read is listed as
    /// kept: the delete reads them again and refuses what it must.
    pub async fn stack_volumes(&self, stack: &str) -> Result<Vec<StackVolume>> {
        let ledger = self.ledger(stack).await?;
        let mut volumes = Vec::new();
        for name in &ledger.declared {
            let standing = match ledger.hold(name) {
                Some(standing) => standing,
                None => match self.runtime.inspect_volume(name).await {
                    Ok(existing) => match existing.labelled_for(stack) {
                        Ok(()) => VolumeStanding::Kept,
                        Err(owner) => VolumeStanding::NotLabelled { owner },
                    },
                    Err(RuntimeError::NotFound { .. }) => continue,
                    Err(err) => {
                        tracing::warn!(stack, volume = name, %err, "cannot read a kept volume's labels");
                        VolumeStanding::Kept
                    }
                },
            };
            volumes.push(StackVolume {
                name: name.clone(),
                standing,
            });
        }
        Ok(volumes)
    }

    /// The volumes of `stack`'s revisions and those its revisions in force declare.
    async fn ledger(&self, stack: &str) -> Result<Ledger> {
        let declared = self.volumes(stack).await?;
        let mut in_force = Vec::new();
        let active = self.store.latest_revision(stack).await?;
        if let Some(active) = &active {
            in_force.push((
                InForce::Active(active.revision),
                Ledger::declared_by(active),
            ));
        }
        if let Some(committed) = self.committed_revision(stack).await?
            && active
                .as_ref()
                .is_none_or(|a| a.revision != committed.revision)
        {
            in_force.push((
                InForce::Committed(committed.revision),
                Ledger::declared_by(&committed),
            ));
        }
        Ok(Ledger { declared, in_force })
    }

    /// The names of the containers podman gave by id (`ids`, full or shortened), as far as
    /// they are hoster's; the others by their short id.
    pub(super) async fn container_names(&self, ids: &[String]) -> Vec<String> {
        let containers = self.runtime.list_managed().await.unwrap_or_else(|err| {
            tracing::warn!(%err, "cannot list the containers to name those using a volume");
            Vec::new()
        });
        ids.iter()
            .map(|id| {
                containers
                    .iter()
                    .find(|c| {
                        let full: &str = c.id.as_ref();
                        full.starts_with(id.as_str()) || id.starts_with(full)
                    })
                    .map_or_else(|| id.chars().take(12).collect(), |c| c.name.clone())
            })
            .collect()
    }
}
