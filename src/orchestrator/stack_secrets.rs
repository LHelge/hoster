//! A stack's secrets (ADR-0029) and the redeploy a change to one starts (ADR-0049).
//!
//! The UI lists a stack's secret names with their last change and the services of the active
//! revision that reference each one, never the values. Setting, replacing or deleting a secret
//! redeploys exactly the services whose config hash moves with it, in one `source = apply`
//! deployment. A secret no service references is stored or deleted without a deployment.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::engine::Target;
use super::{DeployOutcome, Operator, OperatorEvents, Orchestrator, OrchestratorError, Result};
use crate::runtime::ContainerRuntime;
use crate::secrets::{Redactor, SecretError, SecretName, SecretValue};
use crate::stack::{SecretUse, Stack};
use crate::store::{DeploymentSource, DigestSet, StackRevision, Timestamp};

/// One secret of a stack, as its environment tab lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackSecret {
    /// The name within the stack: `db` for the secret `notes/db`.
    pub name: String,
    /// When it was last set; `None` when the active revision references it but it is not set.
    pub updated_at: Option<Timestamp>,
    /// The services of the active revision that reference it.
    pub services: Vec<String>,
}

/// The reply to [`Orchestrator::set_secret`] and [`Orchestrator::delete_secret`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretChange {
    /// The full secret name, `<stack>/<name>`.
    pub secret: String,
    /// Whether the secret existed before.
    pub existed: bool,
    /// The services that reference it, which the change redeploys.
    pub services: Vec<String>,
    /// The `source = apply` deployment; `None` when no service references the secret.
    pub deployment: Option<DeployOutcome>,
}

impl<R: ContainerRuntime> Orchestrator<R> {
    /// Every secret of `stack`: the ones stored under `<stack>/`, and the ones its active
    /// revision references but that are not set, by name. Values are never read.
    pub async fn secrets(&self, stack: &str) -> Result<Vec<StackSecret>> {
        let definition = self.active_definition(stack).await?;
        let users = Self::secret_users(&definition);
        let prefix = format!("{stack}/");
        let mut secrets: BTreeMap<String, StackSecret> = BTreeMap::new();
        for entry in self.secrets.list().await? {
            if let Some(name) = entry.name.strip_prefix(&prefix) {
                secrets.insert(
                    name.to_owned(),
                    StackSecret {
                        name: name.to_owned(),
                        updated_at: Some(entry.updated_at),
                        services: users.get(&entry.name).cloned().unwrap_or_default(),
                    },
                );
            }
        }
        for (full, services) in users {
            if let Some(name) = full.strip_prefix(&prefix) {
                secrets
                    .entry(name.to_owned())
                    .or_insert_with(|| StackSecret {
                        name: name.to_owned(),
                        updated_at: None,
                        services,
                    });
            }
        }
        Ok(secrets.into_values().collect())
    }

    /// Sets (or replaces) the secret `name` of `stack` and redeploys the services that
    /// reference it (ADR-0049). The value is never logged.
    pub async fn set_secret(
        self: &Arc<Self>,
        stack: &str,
        name: &str,
        value: &SecretValue,
    ) -> Result<SecretChange> {
        self.set_secret_by(stack, name, value, None).await
    }

    /// [`set_secret`](Self::set_secret), recorded in the event log (by name, never the value)
    /// as done by `by` (ADR-0055).
    #[tracing::instrument(skip(self, value))]
    pub(super) async fn set_secret_by(
        self: &Arc<Self>,
        stack: &str,
        name: &str,
        value: &SecretValue,
        by: Option<&Operator>,
    ) -> Result<SecretChange> {
        let (secret, short) = Self::secret_name(stack, name)?;
        let revision = self.active_revision(stack).await?;
        let definition: Stack = revision.toml.parse()?;
        let existed = self.secrets.version(secret.as_ref()).await?.is_some();
        let event = OperatorEvents::new(stack, by).secret_set(short, existed);
        let (_, event) = self.secrets.set_recorded(&secret, value, &event).await?;
        self.events.announce(event);
        self.redeploy_for(revision, definition, secret, existed)
            .await
    }

    /// Deletes the secret `name` of `stack` and redeploys the services that reference it
    /// (ADR-0049). Those deploys fail until the secret is set again or the stack stops
    /// referencing it; the running containers keep serving meanwhile. The UI asks for a typed
    /// confirmation first.
    pub async fn delete_secret(self: &Arc<Self>, stack: &str, name: &str) -> Result<SecretChange> {
        self.delete_secret_by(stack, name, None).await
    }

    /// [`delete_secret`](Self::delete_secret), recorded in the event log as done by `by`
    /// (ADR-0055). Deleting a secret that does not exist records nothing.
    #[tracing::instrument(skip(self))]
    pub(super) async fn delete_secret_by(
        self: &Arc<Self>,
        stack: &str,
        name: &str,
        by: Option<&Operator>,
    ) -> Result<SecretChange> {
        let (secret, short) = Self::secret_name(stack, name)?;
        let revision = self.active_revision(stack).await?;
        let definition: Stack = revision.toml.parse()?;
        let event = OperatorEvents::new(stack, by).secret_deleted(short);
        let Some(event) = self.secrets.remove_recorded(&secret, &event).await? else {
            return Ok(SecretChange {
                secret: secret.to_string(),
                existed: false,
                services: Vec::new(),
                deployment: None,
            });
        };
        self.events.announce(event);
        self.redeploy_for(revision, definition, secret, true).await
    }

    /// Redeploys `revision` (the stack's active one, parsed as `definition`) for a change of
    /// `secret`, unless no service references it. The services listed and the deployment's
    /// target come from the same revision, so an apply landing meanwhile cannot pair one
    /// revision's stack file with another revision's record.
    async fn redeploy_for(
        self: &Arc<Self>,
        revision: StackRevision,
        definition: Stack,
        secret: SecretName,
        existed: bool,
    ) -> Result<SecretChange> {
        let services = Self::secret_users(&definition)
            .remove(secret.as_ref())
            .unwrap_or_default();
        let deployment = if services.is_empty() {
            None
        } else {
            // The revision again: only the services whose config hash moved with the secret's
            // version change.
            let pins = self.store.revision_images(revision.id).await?;
            let target = Target::new(Arc::new(definition), revision, pins, DigestSet::new());
            Some(self.submit(target, DeploymentSource::Apply, None).await?)
        };
        Ok(SecretChange {
            secret: secret.to_string(),
            existed,
            services,
            deployment,
        })
    }

    /// What takes `stack`'s secret values out of text about it (architecture §5.5): every
    /// secret stored under `<stack>/`, and every one its active revision references, a config
    /// file's also line by line (ADR-0057 §6). The terminal manager redacts a session's command
    /// and its error reasons with it (ADR-0076 §7).
    pub async fn secret_redactor(&self, stack: &str) -> Result<Redactor> {
        let definition = self.active_definition(stack).await?;
        let mut whole: BTreeSet<String> = BTreeSet::new();
        let mut files: BTreeSet<String> = BTreeSet::new();
        for spec in definition.services.values() {
            for reference in spec.secret_refs() {
                match reference.usage {
                    SecretUse::Env(_) => whole.insert(reference.secret.to_owned()),
                    SecretUse::File(_) => files.insert(reference.secret.to_owned()),
                };
            }
        }
        let prefix = format!("{stack}/");
        for entry in self.secrets.list().await? {
            if entry.name.starts_with(&prefix) && !files.contains(&entry.name) {
                whole.insert(entry.name);
            }
        }
        let reveal = async |names: &BTreeSet<String>| -> Result<Vec<SecretValue>> {
            let mut values = Vec::new();
            for name in names {
                if let Some((value, _)) = self.secrets.reveal(name).await? {
                    values.push(value);
                }
            }
            Ok(values)
        };
        let whole = reveal(&whole).await?;
        let files = reveal(&files).await?;
        Ok(Redactor::default()
            .redacting(&whole)
            .redacting_lines(&files))
    }

    /// The parsed active revision of `stack`, which must exist and not be removed.
    async fn active_definition(&self, stack: &str) -> Result<Stack> {
        Ok(self.active_revision(stack).await?.toml.parse()?)
    }

    /// `<stack>/<name>`, where `name` is one segment as stack files may reference it, and that
    /// segment as stored (trimmed): what the event log names the secret by.
    fn secret_name<'n>(stack: &str, name: &'n str) -> Result<(SecretName, &'n str)> {
        let short = name.trim();
        let full = format!("{stack}/{short}");
        if short.contains('/') {
            return Err(OrchestratorError::Secret(SecretError::InvalidName {
                name: full,
                reason: "the name within the stack must not contain `/`".to_owned(),
            }));
        }
        Ok((full.parse()?, short))
    }

    /// Secret name → the services that reference it.
    fn secret_users(definition: &Stack) -> BTreeMap<String, Vec<String>> {
        let mut users: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (service, spec) in &definition.services {
            for reference in spec.secret_refs() {
                let list = users.entry(reference.secret.to_owned()).or_default();
                if !list.iter().any(|s| s == service.as_ref()) {
                    list.push(service.to_string());
                }
            }
        }
        users
    }
}
