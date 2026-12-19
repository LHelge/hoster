//! The stack pages against a fake orchestrator, through the whole app (sessions, CSRF), and
//! their templates rendered on their own.

use std::sync::Mutex;

use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt as _;

use super::*;
use crate::health::HealthStats;
use crate::orchestrator::{
    InForce, PinChange, RestartStats, ServiceState, ServiceStatus, StoppedDependency,
    VolumeStanding, Wave,
};
use crate::runtime::VolumeMount;
use crate::stack::{Name, Stack};
use crate::store::{ContentHash, RevisionId, StackRevision};
use crate::web::auth::tests::{Browser, ORIGIN, TestApp};

pub const NOTES: &str = r#"version = 1
name = "notes"

[services.api]
image = "ghcr.io/acme/notes-api"
env = { RUST_LOG = "info,notes=debug" }
secrets = { DATABASE_URL = "notes/db", S3_SECRET_KEY = "notes/missing" }

[[services.api.routes]]
host = "notes.example.com"
port = 8080

[services.storage]
image = "docker.io/rustfs/rustfs:1.0.0"
env = { RUSTFS_ADDRESS = ":9000" }
"#;

pub(super) fn digest(n: u8) -> String {
    format!("sha256:{}", format!("{n:02x}").repeat(32))
}

pub(super) fn revision(stack: &str, number: u32, toml: &str) -> StackRevision {
    StackRevision {
        id: RevisionId::from(i64::from(number)),
        stack: stack.into(),
        revision: number,
        toml: toml.into(),
        hash: ContentHash::of(toml),
        created_at: Timestamp::now(),
    }
}

pub(crate) fn deployment(id: i64, state: DeploymentState) -> Deployment {
    Deployment {
        id: DeploymentId::from(id),
        stack: "notes".into(),
        revision: Some(RevisionId::from(1)),
        generation: Some(2),
        state,
        source: DeploymentSource::Apply,
        target: DigestSet::from([("api".into(), digest(1))]),
        provenance: None,
        error: None,
        created_at: Timestamp::now(),
        updated_at: Timestamp::now(),
        committed_at: None,
        finished_at: state.is_terminal().then(Timestamp::now),
        skipped: Vec::new(),
    }
}

/// The `notes` stack, at revision 1 of [`NOTES`], api running generation 2.
pub(crate) fn notes_status() -> StackStatus {
    StackStatus {
        name: "notes".into(),
        committed: None,
        revision: revision("notes", 1, NOTES),
        services: vec![
            ServiceStatus {
                name: "api".into(),
                image: "ghcr.io/acme/notes-api".into(),
                ci_built: true,
                state: ServiceState::Running {
                    generation: 2,
                    digest: digest(1),
                },
                restarts: RestartStats::default(),
                health: HealthStats::default(),
                waiting_for: Vec::new(),
            },
            ServiceStatus {
                name: "storage".into(),
                image: "docker.io/rustfs/rustfs:1.0.0".into(),
                ci_built: false,
                state: ServiceState::NotDeployed,
                restarts: RestartStats::default(),
                health: HealthStats::default(),
                waiting_for: Vec::new(),
            },
        ],
        active: None,
        queued: None,
        last: Some(deployment(3, DeploymentState::Live)),
        flag: Some("revision 1: deploy failed: <pull> denied".into()),
        stopped: 0,
        rejections: Vec::new(),
    }
}

/// A call the stack pages made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Preview(String),
    Check(String),
    Apply(String),
    Deploy(String, DigestSet),
    Webhook(Box<WebhookDeploy>),
    Remove(RemoveStack),
    ReresolvePreview(String),
    Reresolve(String, u32),
    UpdatePreview(String, Vec<UpdateChoice>),
    Update(String, Vec<UpdateChoice>, u32),
    /// A stored secret, with the value it was given (only the fake keeps it, to prove the
    /// pages never show it).
    SetSecret(String, String, String),
    DeleteSecret(String, String),
    Cancel(String, DeploymentId),
    Rollback(String, DeploymentId),
    /// A kept volume deleted: the stack and the volume's podman name.
    DeleteVolume(String, String),
    /// A service stopped, started or restarted: the stack and the service.
    StopService(String, String),
    StartService(String, String),
    RestartService(String, String),
}

/// The value the secret fakes hold; it must never appear in a page.
pub const SECRET_VALUE: &str = "s3cr3t-Value-42";

/// The secrets of `notes`: `db` set and used by api, `old` set and unused, `missing` used by
/// api but not set.
fn notes_secrets() -> Vec<StackSecret> {
    vec![
        StackSecret {
            name: "db".into(),
            updated_at: Some(Timestamp::now()),
            services: vec!["api".into()],
        },
        StackSecret {
            name: "missing".into(),
            updated_at: None,
            services: vec!["api".into()],
        },
        StackSecret {
            name: "old".into(),
            updated_at: Some(Timestamp::now()),
            services: Vec::new(),
        },
    ]
}

/// An orchestrator that knows the stacks it is given, validates stack files for real and
/// records every call that would change something.
pub struct FakeStacks {
    pub stacks: Mutex<Vec<StackStatus>>,
    pub deployments: Mutex<Vec<(Deployment, Vec<DeploymentEvent>)>>,
    /// The services a preview or apply reports as changing.
    pub changed: Mutex<Vec<String>>,
    /// The start order a preview reports.
    pub start_order: Mutex<Vec<Wave>>,
    /// The state a deploy answers with.
    pub deploy_state: Mutex<DeploymentState>,
    /// The secrets of `notes`.
    pub secrets: Mutex<Vec<StackSecret>>,
    /// Whether a re-resolve finds a moved digest.
    pub tags_moved: Mutex<bool>,
    pub calls: Mutex<Vec<Call>>,
    /// Digests a webhook deploy finds in some other repository than its service's.
    pub foreign: Mutex<Vec<String>>,
    /// Every refused webhook attempt recorded, oldest first.
    pub rejections: Mutex<Vec<WebhookRejection>>,
    /// The `ui_events` the deployment streams follow.
    pub events: broadcast::Sender<UiEvent>,
    /// Volumes only earlier revisions declared, by podman name (`hoster-<stack>-<volume>`);
    /// kept, unless `volume_standings` says otherwise. Deleting one takes it off.
    pub earlier_volumes: Mutex<Vec<String>>,
    /// How an earlier volume stands when it is not simply kept, by podman name.
    pub volume_standings: Mutex<BTreeMap<String, VolumeStanding>>,
    /// The containers that mount the kept volumes: a delete is refused as in use while set.
    pub volume_users: Mutex<Vec<String>>,
    /// Whether a volume delete is refused as a deployment is active.
    pub volumes_busy: Mutex<bool>,
    /// What a volume delete that is not refused answers.
    pub volume_deletion: Mutex<VolumeDeletion>,
    /// Who did each operator action (apply, re-resolve, remove, secrets), in order.
    pub operators: Mutex<Vec<Operator>>,
    /// The event log, in any order.
    pub log: Mutex<Vec<crate::store::Event>>,
    /// What the live check reports for a file that parses, besides the parser's warnings.
    pub check: Mutex<CheckReport>,
    /// The updates on offer, by stack.
    pub updates: Mutex<BTreeMap<String, StackUpdates>>,
    /// What the check after a Start or Restart answers.
    pub service_check: Mutex<CheckOutcome>,
    /// What a read of the image inventory answers (ADR-0078 §7); no volumes by default.
    pub inventory: Mutex<Result<ImageInventory, InventoryError>>,
    /// Whether the inventory's cache holds that answer (when it is `Ok`); empty by default.
    pub inventory_cached: Mutex<bool>,
    /// How many times the inventory was read (not merely looked up in the cache).
    pub inventory_reads: Mutex<usize>,
}

impl Default for FakeStacks {
    fn default() -> Self {
        Self {
            stacks: Mutex::new(vec![notes_status()]),
            deployments: Mutex::new(Vec::new()),
            changed: Mutex::new(vec!["api".into()]),
            start_order: Mutex::new(Vec::new()),
            deploy_state: Mutex::new(DeploymentState::Received),
            secrets: Mutex::new(notes_secrets()),
            tags_moved: Mutex::new(true),
            calls: Mutex::new(Vec::new()),
            foreign: Mutex::new(Vec::new()),
            rejections: Mutex::new(Vec::new()),
            events: broadcast::channel(16).0,
            earlier_volumes: Mutex::new(Vec::new()),
            volume_standings: Mutex::new(BTreeMap::new()),
            volume_users: Mutex::new(Vec::new()),
            volumes_busy: Mutex::new(false),
            volume_deletion: Mutex::new(VolumeDeletion::Deleted),
            operators: Mutex::new(Vec::new()),
            log: Mutex::new(Vec::new()),
            check: Mutex::new(CheckReport::default()),
            updates: Mutex::new(BTreeMap::new()),
            service_check: Mutex::new(CheckOutcome::Passed),
            inventory: Mutex::new(Ok(ImageInventory {
                read_at: Timestamp::now(),
                images: Vec::new(),
                volumes: Vec::new(),
            })),
            inventory_cached: Mutex::new(false),
            inventory_reads: Mutex::new(0),
        }
    }
}

impl FakeStacks {
    /// `toml` with the tags the offers `choices` select written in, or the error the real
    /// orchestrator gives for a choice not on offer.
    fn updated_file(
        &self,
        stack: &str,
        toml: &str,
        choices: &[UpdateChoice],
    ) -> Result<String, OrchestratorError> {
        let updates = self.updates.lock().unwrap();
        let offers = updates.get(stack).cloned().unwrap_or_default();
        let chosen = offers
            .chosen(choices)
            .map_err(OrchestratorError::NoUpdate)?;
        let mut file = toml.to_owned();
        for offer in chosen.values() {
            file = file.replace(&format!(":{}\"", offer.from), &format!(":{}\"", offer.to));
        }
        Ok(file)
    }

    fn record(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
    }

    /// The operator action was done `by`.
    fn acted(&self, by: &Operator) {
        self.operators.lock().unwrap().push(by.clone());
    }

    pub fn operators(&self) -> Vec<Operator> {
        self.operators.lock().unwrap().clone()
    }

    pub fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    /// Makes `number` the active revision of `stack`, its file unchanged.
    pub fn set_revision(&self, stack: &str, number: u32) {
        for status in self.stacks.lock().unwrap().iter_mut() {
            if status.name == stack {
                status.revision.revision = number;
            }
        }
    }

    pub fn current(&self, stack: &str) -> Option<StackStatus> {
        self.stacks
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.name == stack)
            .cloned()
    }

    /// `stack`, refusing as the orchestrator does when its `service` cannot be acted on: an
    /// unknown stack or service, one never deployed, or a deployment active or queued.
    fn acting_on(&self, stack: &str, service: &str) -> Result<StackStatus, OrchestratorError> {
        let status = self
            .current(stack)
            .ok_or_else(|| OrchestratorError::UnknownStack(stack.into()))?;
        let found = status
            .services
            .iter()
            .find(|s| s.name == service)
            .ok_or_else(|| OrchestratorError::UnknownService(service.into()))?;
        if !matches!(
            found.state,
            ServiceState::Running { .. } | ServiceState::Stopped { .. }
        ) {
            return Err(OrchestratorError::NotDeployed {
                stack: stack.into(),
                service: service.into(),
            });
        }
        Ok(status)
    }

    /// The services `service` of `status` depends on (`up`) or that depend on it, transitively,
    /// from the active revision's `depends_on`, in name order.
    fn related(status: &StackStatus, service: &str, up: bool) -> Vec<String> {
        let Ok(stack) = status.revision.toml.parse::<Stack>() else {
            return Vec::new();
        };
        let edges: Vec<(String, String)> = stack
            .services
            .iter()
            .flat_map(|(name, s)| {
                s.depends_on
                    .iter()
                    .map(move |dep| (name.to_string(), dep.to_string()))
            })
            .collect();
        let mut found = std::collections::BTreeSet::new();
        let mut todo = vec![service.to_owned()];
        while let Some(next) = todo.pop() {
            for (dependent, dependency) in &edges {
                let (from, to) = if up {
                    (dependent, dependency)
                } else {
                    (dependency, dependent)
                };
                if *from == next && found.insert(to.clone()) {
                    todo.push(to.clone());
                }
            }
        }
        found.into_iter().collect()
    }

    fn is_stopped(status: &StackStatus, service: &str) -> bool {
        status
            .services
            .iter()
            .any(|s| s.name == service && matches!(s.state, ServiceState::Stopped { .. }))
    }

    /// What applying `stack` does to its stopped services, as the orchestrator's preview says
    /// it (ADR-0077 §2, §3): the `changed` ones it keeps stopped, or the first edge from a
    /// service that is not stopped to one that is.
    fn keeping_stopped(
        &self,
        stack: &Stack,
        changed: &[String],
    ) -> Result<Vec<String>, OrchestratorError> {
        let stopped: std::collections::BTreeSet<Name> = self
            .current(stack.name.as_ref())
            .map(|status| status.stopped_services())
            .unwrap_or_default()
            .iter()
            .filter_map(|name| name.parse().ok())
            .collect();
        if let Some(edge) = StoppedDependency::find(stack, &stopped).into_iter().next() {
            return Err(OrchestratorError::StoppedDependency(edge));
        }
        Ok(changed
            .iter()
            .filter(|service| stopped.iter().any(|s| s.as_ref() == service.as_str()))
            .cloned()
            .collect())
    }

    fn busy(status: &StackStatus) -> Result<(), OrchestratorError> {
        if status.active.is_some() || status.queued.is_some() {
            return Err(OrchestratorError::StackBusy(status.name.clone()));
        }
        Ok(())
    }

    /// Sets each of `services` of `stack` to `state`, keeping the generation and digest, and
    /// counts the stopped ones again.
    fn set_state(&self, stack: &str, services: &[String], stopped: bool, by: &Operator) {
        let mut stacks = self.stacks.lock().unwrap();
        let Some(status) = stacks.iter_mut().find(|s| s.name == stack) else {
            return;
        };
        for service in &mut status.services {
            if !services.contains(&service.name) {
                continue;
            }
            let (generation, digest) = match &service.state {
                ServiceState::Running { generation, digest }
                | ServiceState::Stopped {
                    generation, digest, ..
                } => (*generation, digest.clone()),
                _ => continue,
            };
            service.state = if stopped {
                ServiceState::Stopped {
                    generation,
                    digest,
                    since: Timestamp::now(),
                    by: Some(by.to_string().trim_start_matches('@').to_owned()),
                }
            } else {
                ServiceState::Running { generation, digest }
            };
        }
        status.stopped = status
            .services
            .iter()
            .filter(|s| matches!(s.state, ServiceState::Stopped { .. }))
            .count();
    }
}

#[async_trait::async_trait]
impl StackControl for FakeStacks {
    async fn status(&self) -> Result<Vec<StackStatus>, OrchestratorError> {
        Ok(self.stacks.lock().unwrap().clone())
    }

    async fn preview(&self, toml: &str) -> Result<ApplyPreview, OrchestratorError> {
        self.record(Call::Preview(toml.into()));
        let parsed = Stack::parse(toml)?;
        let stack = parsed.stack.name.to_string();
        let current = self.current(&stack);
        let changed = self.changed.lock().unwrap().clone();
        let kept_stopped = self.keeping_stopped(&parsed.stack, &changed)?;
        Ok(ApplyPreview {
            pins: vec![PinChange {
                service: "storage".into(),
                before: current.as_ref().map(|_| digest(0xaa)),
                after: digest(0xbb),
            }],
            current: current.map(|s| s.revision),
            stack,
            warnings: parsed.warnings,
            changed,
            start_order: self.start_order.lock().unwrap().clone(),
            kept_stopped,
        })
    }

    async fn check_file(&self, toml: &str) -> Result<CheckReport, OrchestratorError> {
        self.record(Call::Check(toml.into()));
        match Stack::parse(toml) {
            Ok(parsed) => {
                let mut report = self.check.lock().unwrap().clone();
                // An edge to a stopped service, at its `depends_on`, as the orchestrator
                // reports it.
                if let Err(OrchestratorError::StoppedDependency(edge)) =
                    self.keeping_stopped(&parsed.stack, &[])
                {
                    let path = crate::stack::FieldPath::default()
                        .key("services")
                        .key(edge.service.as_ref())
                        .key("depends_on");
                    report.errors.push(Diagnostic {
                        location: path.locate(toml),
                        path,
                        message: edge.to_string(),
                    });
                }
                report.warnings.extend(parsed.warnings);
                Ok(report)
            }
            Err(invalid) => Ok(CheckReport {
                errors: invalid.diagnostics().to_vec(),
                warnings: Vec::new(),
            }),
        }
    }

    async fn apply(&self, toml: &str, by: &Operator) -> Result<ApplyOutcome, OrchestratorError> {
        self.record(Call::Apply(toml.into()));
        self.acted(by);
        let stack = Stack::parse(toml)?.stack.name.to_string();
        let changed = self.changed.lock().unwrap().clone();
        Ok(ApplyOutcome {
            revision: revision(&stack, 2, toml),
            warnings: Vec::new(),
            deployment: (!changed.is_empty()).then(|| DeployOutcome {
                deployment: DeploymentId::from(7),
                state: DeploymentState::Validating,
            }),
            changed,
        })
    }

    async fn deploy(
        &self,
        stack: &str,
        images: DigestSet,
    ) -> Result<DeployOutcome, OrchestratorError> {
        self.record(Call::Deploy(stack.into(), images.clone()));
        let status = self
            .current(stack)
            .ok_or_else(|| OrchestratorError::UnknownStack(stack.into()))?;
        for service in images.keys() {
            match status.services.iter().find(|s| &s.name == service) {
                None => return Err(OrchestratorError::UnknownService(service.clone())),
                Some(s) if !s.ci_built => {
                    return Err(OrchestratorError::NotCiBuilt(service.clone()));
                }
                Some(_) => {}
            }
        }
        Ok(DeployOutcome {
            deployment: DeploymentId::from(8),
            state: *self.deploy_state.lock().unwrap(),
        })
    }

    /// Like the orchestrator: the stack's `[deploy]` rule first, then the services and digests.
    async fn deploy_webhook(
        &self,
        request: WebhookDeploy,
    ) -> Result<DeployOutcome, OrchestratorError> {
        self.record(Call::Webhook(Box::new(request.clone())));
        let forbidden = |reason: &str| OrchestratorError::Forbidden {
            stack: request.stack.clone(),
            reason: reason.into(),
        };
        let status = self
            .current(&request.stack)
            .ok_or_else(|| forbidden("the stack does not exist"))?;
        let definition: Stack = status.revision.toml.parse()?;
        definition
            .deploy
            .as_ref()
            .ok_or_else(|| forbidden("the stack file has no [deploy] section"))?
            .check(&request.caller)
            .map_err(|denied| forbidden(&denied.to_string()))?;
        let images = request.images.clone();
        for (service, digest) in &images {
            if self.foreign.lock().unwrap().contains(digest) {
                return Err(OrchestratorError::ForeignDigest {
                    service: service.clone(),
                    repository: "ghcr.io/acme/notes-api".into(),
                });
            }
        }
        let calls = self.calls.lock().unwrap().len();
        let outcome = self.deploy(&request.stack, images).await;
        // `deploy` recorded a manual deploy call too; this was one webhook call.
        self.calls.lock().unwrap().truncate(calls);
        outcome
    }

    /// The stack's rule as [`FakeStacks::deploy_webhook`] checks it, then the deployment if
    /// the read's run started it.
    async fn webhook_deployment(
        &self,
        read: &WebhookRead,
    ) -> Result<Deployment, OrchestratorError> {
        let forbidden = |reason: &str| OrchestratorError::Forbidden {
            stack: read.stack.clone(),
            reason: reason.into(),
        };
        let status = self
            .current(&read.stack)
            .ok_or_else(|| forbidden("the stack does not exist"))?;
        let definition: Stack = status.revision.toml.parse()?;
        definition
            .deploy
            .as_ref()
            .ok_or_else(|| forbidden("the stack file has no [deploy] section"))?
            .check(&read.caller)
            .map_err(|denied| forbidden(&denied.to_string()))?;
        self.deployments
            .lock()
            .unwrap()
            .iter()
            .map(|(d, _)| d)
            .find(|d| {
                d.id == read.deployment
                    && d.stack == read.stack
                    && d.provenance
                        .as_ref()
                        .is_some_and(|p| p.repository == read.repository && p.run_id == read.run_id)
            })
            .cloned()
            .ok_or(OrchestratorError::UnknownDeployment(read.deployment))
    }

    async fn record_rejection(
        &self,
        rejection: &WebhookRejection,
    ) -> Result<(), OrchestratorError> {
        self.rejections.lock().unwrap().push(rejection.clone());
        if let Some(status) = self
            .stacks
            .lock()
            .unwrap()
            .iter_mut()
            .find(|s| s.name == rejection.stack)
        {
            status.rejections.insert(0, rejection.clone());
        }
        Ok(())
    }

    async fn remove(
        &self,
        request: RemoveStack,
        by: &Operator,
    ) -> Result<RemoveOutcome, OrchestratorError> {
        self.record(Call::Remove(request.clone()));
        self.acted(by);
        if self.current(&request.stack).is_none() {
            return Err(OrchestratorError::UnknownStack(request.stack));
        }
        Ok(RemoveOutcome {
            containers: 2,
            volumes: if request.delete_volumes {
                vec!["hoster-notes-data".into()]
            } else {
                Vec::new()
            },
        })
    }

    async fn deployment(
        &self,
        stack: &str,
        id: DeploymentId,
    ) -> Result<(Deployment, Vec<DeploymentEvent>), OrchestratorError> {
        self.deployments
            .lock()
            .unwrap()
            .iter()
            .find(|(d, _)| d.id == id && d.stack == stack)
            .cloned()
            .ok_or(OrchestratorError::UnknownDeployment(id))
    }

    async fn cancel(&self, stack: &str, id: DeploymentId) -> Result<(), OrchestratorError> {
        self.record(Call::Cancel(stack.into(), id));
        let (deployment, _) = self.deployment(stack, id).await?;
        if deployment.state.is_cancellable() {
            Ok(())
        } else {
            Err(OrchestratorError::NotCancellable {
                id,
                state: deployment.state,
            })
        }
    }

    /// Every event of the stack's deployments in the range, as the store pages them, the
    /// event ids made up as `<deployment id> * 100 + <index>`; no caps.
    async fn deployment_log(
        &self,
        query: &DeploymentLogQuery,
    ) -> Result<DeploymentLogPage, OrchestratorError> {
        use crate::store::{DeploymentLogEntry, PageAt};
        let mut entries: Vec<DeploymentLogEntry> = self
            .deployments
            .lock()
            .unwrap()
            .iter()
            .filter(|(d, _)| d.stack == query.stack)
            .flat_map(|(d, events)| {
                events
                    .iter()
                    .enumerate()
                    .map(move |(n, event)| DeploymentLogEntry {
                        id: i64::from(d.id) * 100 + n as i64,
                        deployment: d.id,
                        event: event.clone(),
                    })
            })
            .filter(|e| query.range.contains(&e.event.at))
            .filter(|e| {
                query.text.as_ref().is_none_or(|text| {
                    text.is_match(e.event.message.as_deref().unwrap_or_default())
                })
            })
            .collect();
        entries.sort_by_key(DeploymentLogEntry::key);
        let limit = query.limit as usize;
        let (entries, older, newer) = match query.page {
            PageAt::Newest | PageAt::Before(_) => {
                if let PageAt::Before(key) = query.page {
                    entries.retain(|e| e.key() < key);
                }
                let skip = entries.len().saturating_sub(limit);
                (
                    entries.split_off(skip),
                    skip > 0,
                    query.page != PageAt::Newest,
                )
            }
            PageAt::After(key) => {
                entries.retain(|e| e.key() > key);
                let more = entries.len() > limit;
                entries.truncate(limit);
                (entries, true, more)
            }
        };
        Ok(DeploymentLogPage {
            entries,
            older,
            newer,
            scan_stopped: None,
        })
    }

    async fn history(&self, stack: &str, limit: u32) -> Result<Vec<Deployment>, OrchestratorError> {
        self.current(stack)
            .ok_or_else(|| OrchestratorError::UnknownStack(stack.into()))?;
        let mut deployments: Vec<Deployment> = self
            .deployments
            .lock()
            .unwrap()
            .iter()
            .filter(|(d, _)| d.stack == stack)
            .map(|(d, _)| d.clone())
            .collect();
        deployments.sort_by_key(|d| std::cmp::Reverse(d.id));
        deployments.truncate(limit as usize);
        Ok(deployments)
    }

    async fn latest_live(&self, stack: &str) -> Result<Option<Deployment>, OrchestratorError> {
        Ok(self
            .history(stack, u32::MAX)
            .await?
            .into_iter()
            .find(|d| d.state.is_redeployable()))
    }

    async fn stack_volumes(&self, stack: &str) -> Result<Vec<StackVolume>, OrchestratorError> {
        let status = self
            .current(stack)
            .ok_or_else(|| OrchestratorError::UnknownStack(stack.into()))?;
        let prefix = format!("hoster-{stack}-");
        let standings = self.volume_standings.lock().unwrap().clone();
        let mut volumes: BTreeMap<String, VolumeStanding> = self
            .earlier_volumes
            .lock()
            .unwrap()
            .iter()
            .filter(|volume| volume.starts_with(&prefix))
            .map(|volume| {
                let standing = standings
                    .get(volume)
                    .cloned()
                    .unwrap_or(VolumeStanding::Kept);
                (volume.clone(), standing)
            })
            .collect();
        if let Ok(definition) = status.revision.toml.parse::<Stack>() {
            let active = VolumeStanding::InForce(InForce::Active(status.revision.revision));
            for (_, mount) in VolumeMount::of(&definition) {
                volumes.insert(mount.volume().to_owned(), active.clone());
            }
        }
        Ok(volumes
            .into_iter()
            .map(|(name, standing)| StackVolume { name, standing })
            .collect())
    }

    /// Refuses as the orchestrator does, by the volume's standing.
    async fn delete_volume(
        &self,
        stack: &str,
        volume: &str,
        confirmation: &str,
        by: &Operator,
    ) -> Result<VolumeDeletion, OrchestratorError> {
        if confirmation != volume {
            return Err(OrchestratorError::VolumeNameConfirmation {
                volume: volume.into(),
            });
        }
        let standing = self
            .stack_volumes(stack)
            .await?
            .into_iter()
            .find(|v| v.name == volume)
            .map(|v| v.standing)
            .ok_or_else(|| OrchestratorError::UnknownVolume {
                stack: stack.into(),
                volume: volume.into(),
            })?;
        match standing {
            VolumeStanding::Kept => {}
            VolumeStanding::InForce(revision) => {
                return Err(OrchestratorError::VolumeInForce {
                    volume: volume.into(),
                    revision,
                });
            }
            VolumeStanding::NotLabelled { owner } => {
                return Err(OrchestratorError::ForeignVolume {
                    stack: stack.into(),
                    volume: volume.into(),
                    owner,
                });
            }
            VolumeStanding::Unknown { revision } => {
                return Err(OrchestratorError::Unsupported(format!(
                    "revision {revision} no longer parses"
                )));
            }
        }
        if *self.volumes_busy.lock().unwrap() {
            return Err(OrchestratorError::StackBusy(stack.into()));
        }
        let users = self.volume_users.lock().unwrap().clone();
        if !users.is_empty() {
            return Err(OrchestratorError::VolumeInUse {
                volume: volume.into(),
                containers: users,
            });
        }
        self.record(Call::DeleteVolume(stack.into(), volume.into()));
        self.acted(by);
        self.earlier_volumes.lock().unwrap().retain(|v| v != volume);
        Ok(*self.volume_deletion.lock().unwrap())
    }

    fn cached_inventory(&self) -> Option<Arc<ImageInventory>> {
        if !*self.inventory_cached.lock().unwrap() {
            return None;
        }
        self.inventory.lock().unwrap().clone().ok().map(Arc::new)
    }

    async fn inventory(&self) -> Result<Arc<ImageInventory>, InventoryError> {
        *self.inventory_reads.lock().unwrap() += 1;
        self.inventory.lock().unwrap().clone().map(Arc::new)
    }

    async fn rollback(
        &self,
        stack: &str,
        id: DeploymentId,
    ) -> Result<DeployOutcome, OrchestratorError> {
        self.record(Call::Rollback(stack.into(), id));
        let (deployment, _) = self.deployment(stack, id).await?;
        if !deployment.state.is_redeployable() {
            return Err(OrchestratorError::NotRedeployable {
                id,
                reason: "it never went live".into(),
            });
        }
        Ok(DeployOutcome {
            deployment: DeploymentId::from(20),
            state: *self.deploy_state.lock().unwrap(),
        })
    }

    async fn stop_dependents(
        &self,
        stack: &str,
        service: &str,
    ) -> Result<Vec<String>, OrchestratorError> {
        let status = self.acting_on(stack, service)?;
        Ok(Self::related(&status, service, false)
            .into_iter()
            .filter(|s| !Self::is_stopped(&status, s))
            .collect())
    }

    async fn stopped_dependencies(
        &self,
        stack: &str,
        service: &str,
    ) -> Result<Vec<String>, OrchestratorError> {
        let status = self.acting_on(stack, service)?;
        Ok(Self::related(&status, service, true)
            .into_iter()
            .filter(|s| Self::is_stopped(&status, s))
            .collect())
    }

    async fn stop_service(
        &self,
        stack: &str,
        service: &str,
        by: &Operator,
    ) -> Result<StopOutcome, OrchestratorError> {
        let status = self.acting_on(stack, service)?;
        Self::busy(&status)?;
        self.record(Call::StopService(stack.into(), service.into()));
        self.acted(by);
        let stopped: Vec<String> = std::iter::once(service.to_owned())
            .chain(Self::related(&status, service, false))
            .filter(|s| !Self::is_stopped(&status, s))
            .collect();
        self.set_state(stack, &stopped, true, by);
        Ok(StopOutcome { stopped })
    }

    async fn start_service(
        &self,
        stack: &str,
        service: &str,
        by: &Operator,
    ) -> Result<StartOutcome, OrchestratorError> {
        let status = self.acting_on(stack, service)?;
        Self::busy(&status)?;
        if !Self::is_stopped(&status, service) {
            return Ok(StartOutcome::NotStopped);
        }
        let stopped = self.stopped_dependencies(stack, service).await?;
        if !stopped.is_empty() {
            return Err(OrchestratorError::DependencyStopped {
                service: service.into(),
                stopped,
            });
        }
        self.record(Call::StartService(stack.into(), service.into()));
        self.acted(by);
        self.set_state(stack, &[service.to_owned()], false, by);
        Ok(StartOutcome::Started(
            self.service_check.lock().unwrap().clone(),
        ))
    }

    async fn restart_service(
        &self,
        stack: &str,
        service: &str,
        by: &Operator,
    ) -> Result<CheckOutcome, OrchestratorError> {
        let status = self.acting_on(stack, service)?;
        Self::busy(&status)?;
        if Self::is_stopped(&status, service) {
            return Err(OrchestratorError::ServiceStopped {
                service: service.into(),
            });
        }
        self.record(Call::RestartService(stack.into(), service.into()));
        self.acted(by);
        Ok(self.service_check.lock().unwrap().clone())
    }

    fn subscribe(&self) -> broadcast::Receiver<UiEvent> {
        self.events.subscribe()
    }

    /// Like the store: the query's events, newest first, a page of at most its limit from its
    /// cursor, with where the next page starts.
    async fn event_page(&self, query: &EventQuery) -> Result<EventPage, OrchestratorError> {
        let mut events: Vec<_> = self
            .log
            .lock()
            .unwrap()
            .iter()
            .filter(|e| query.stack.is_none() || e.stack == query.stack)
            .filter(|e| query.kinds.is_empty() || query.kinds.contains(&e.kind))
            .filter(|e| e.severity >= query.min_severity)
            .filter(|e| query.before.is_none_or(|cursor| e.is_older_than(cursor)))
            .cloned()
            .collect();
        events.sort_by_key(|e| std::cmp::Reverse((e.at, e.id)));
        let limit = query.limit.clamp(1, EventQuery::MAX) as usize;
        let next = (events.len() > limit).then(|| events[limit - 1].cursor());
        events.truncate(limit);
        Ok(EventPage { events, next })
    }

    async fn reresolve_preview(&self, stack: &str) -> Result<ApplyPreview, OrchestratorError> {
        self.record(Call::ReresolvePreview(stack.into()));
        let status = self
            .current(stack)
            .ok_or_else(|| OrchestratorError::UnknownStack(stack.into()))?;
        let moved = *self.tags_moved.lock().unwrap();
        let changed = if moved {
            vec!["storage".into()]
        } else {
            Vec::new()
        };
        let kept_stopped =
            self.keeping_stopped(&Stack::parse(&status.revision.toml)?.stack, &changed)?;
        Ok(ApplyPreview {
            stack: stack.into(),
            current: Some(status.revision),
            warnings: Vec::new(),
            pins: vec![PinChange {
                service: "storage".into(),
                before: Some(digest(0xaa)),
                after: digest(if moved { 0xbb } else { 0xaa }),
            }],
            changed,
            start_order: Vec::new(),
            kept_stopped,
        })
    }

    async fn reresolve(
        &self,
        stack: &str,
        expected: u32,
        by: &Operator,
    ) -> Result<Option<ApplyOutcome>, OrchestratorError> {
        self.record(Call::Reresolve(stack.into(), expected));
        self.acted(by);
        let status = self
            .current(stack)
            .ok_or_else(|| OrchestratorError::UnknownStack(stack.into()))?;
        if status.revision.revision != expected {
            return Err(OrchestratorError::RevisionChanged {
                stack: stack.into(),
                expected,
                active: status.revision.revision,
            });
        }
        if !*self.tags_moved.lock().unwrap() {
            return Ok(None);
        }
        Ok(Some(ApplyOutcome {
            revision: revision(stack, expected + 1, &status.revision.toml),
            warnings: Vec::new(),
            changed: vec!["storage".into()],
            deployment: Some(DeployOutcome {
                deployment: DeploymentId::from(9),
                state: DeploymentState::Validating,
            }),
        }))
    }

    async fn stack_updates(&self, stack: &str) -> Result<StackUpdates, OrchestratorError> {
        self.current(stack)
            .ok_or_else(|| OrchestratorError::UnknownStack(stack.into()))?;
        Ok(self
            .updates
            .lock()
            .unwrap()
            .get(stack)
            .cloned()
            .unwrap_or_default())
    }

    async fn all_updates(&self) -> Result<BTreeMap<String, StackUpdates>, OrchestratorError> {
        Ok(self.updates.lock().unwrap().clone())
    }

    /// The active revision with each chosen service's image tag replaced, as the real one
    /// would write it.
    async fn update_preview(
        &self,
        stack: &str,
        choices: &[UpdateChoice],
    ) -> Result<UpdatePreview, OrchestratorError> {
        self.record(Call::UpdatePreview(stack.into(), choices.to_vec()));
        let status = self
            .current(stack)
            .ok_or_else(|| OrchestratorError::UnknownStack(stack.into()))?;
        let file = self.updated_file(stack, &status.revision.toml, choices)?;
        let changed = self.changed.lock().unwrap().clone();
        let kept_stopped = self.keeping_stopped(&Stack::parse(&file)?.stack, &changed)?;
        Ok(UpdatePreview {
            preview: ApplyPreview {
                stack: stack.into(),
                current: Some(status.revision.clone()),
                warnings: Vec::new(),
                pins: Vec::new(),
                changed,
                start_order: Vec::new(),
                kept_stopped,
            },
            revision: status.revision,
            file,
        })
    }

    async fn update(
        &self,
        stack: &str,
        choices: &[UpdateChoice],
        expected: u32,
        by: &Operator,
    ) -> Result<ApplyOutcome, OrchestratorError> {
        self.record(Call::Update(stack.into(), choices.to_vec(), expected));
        self.acted(by);
        let status = self
            .current(stack)
            .ok_or_else(|| OrchestratorError::UnknownStack(stack.into()))?;
        if status.revision.revision != expected {
            return Err(OrchestratorError::RevisionChanged {
                stack: stack.into(),
                expected,
                active: status.revision.revision,
            });
        }
        let file = self.updated_file(stack, &status.revision.toml, choices)?;
        Ok(ApplyOutcome {
            revision: revision(stack, expected + 1, &file),
            warnings: Vec::new(),
            changed: self.changed.lock().unwrap().clone(),
            deployment: Some(DeployOutcome {
                deployment: DeploymentId::from(9),
                state: DeploymentState::Validating,
            }),
        })
    }

    async fn secrets(&self, stack: &str) -> Result<Vec<StackSecret>, OrchestratorError> {
        self.current(stack)
            .ok_or_else(|| OrchestratorError::UnknownStack(stack.into()))?;
        Ok(self.secrets.lock().unwrap().clone())
    }

    async fn set_secret(
        &self,
        stack: &str,
        name: &str,
        value: &SecretValue,
        by: &Operator,
    ) -> Result<SecretChange, OrchestratorError> {
        self.acted(by);
        self.record(Call::SetSecret(
            stack.into(),
            name.into(),
            value.expose().into(),
        ));
        let current = self.secrets(stack).await?;
        let found = current.iter().find(|s| s.name == name);
        let services = found.map(|s| s.services.clone()).unwrap_or_default();
        Ok(SecretChange {
            secret: format!("{stack}/{name}"),
            existed: found.is_some_and(|s| s.updated_at.is_some()),
            deployment: (!services.is_empty()).then(|| DeployOutcome {
                deployment: DeploymentId::from(11),
                state: DeploymentState::Validating,
            }),
            services,
        })
    }

    async fn delete_secret(
        &self,
        stack: &str,
        name: &str,
        by: &Operator,
    ) -> Result<SecretChange, OrchestratorError> {
        self.record(Call::DeleteSecret(stack.into(), name.into()));
        self.acted(by);
        let current = self.secrets(stack).await?;
        let found = current
            .iter()
            .find(|s| s.name == name && s.updated_at.is_some());
        let services = found.map(|s| s.services.clone()).unwrap_or_default();
        Ok(SecretChange {
            secret: format!("{stack}/{name}"),
            existed: found.is_some(),
            deployment: (!services.is_empty()).then(|| DeployOutcome {
                deployment: DeploymentId::from(12),
                state: DeploymentState::Validating,
            }),
            services,
        })
    }

    /// Redacts [`SECRET_VALUE`], as the stack's one secret value.
    async fn secret_redactor(&self, stack: &str) -> Result<Redactor, OrchestratorError> {
        self.current(stack)
            .ok_or_else(|| OrchestratorError::UnknownStack(stack.into()))?;
        Ok(Redactor::default().redacting(&[SecretValue::from(SECRET_VALUE)]))
    }

    async fn record_event(&self, event: crate::store::NewEvent) {
        let mut log = self.log.lock().unwrap();
        let id = i64::try_from(log.len()).unwrap() + 1;
        log.push(crate::store::Event {
            id: crate::store::EventId::from(id),
            at: Timestamp::now(),
            kind: event.kind,
            severity: event.severity,
            stack: event.stack,
            subject: event.subject,
            message: event.message,
            meta: event.meta,
        });
    }
}

// ---------------------------------------------------------------------------------------------
// Through the app
// ---------------------------------------------------------------------------------------------

pub async fn body(response: Response) -> String {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// An HTMX form post from a signed-in browser.
pub fn post(
    uri: &str,
    browser: &Browser,
    content_type: &str,
    body: impl Into<Body>,
) -> Request<Body> {
    Request::post(uri)
        .header(header::COOKIE, &browser.cookie)
        .header(header::ORIGIN, ORIGIN)
        .header("x-csrf-token", &browser.csrf)
        .header("hx-request", "true")
        .header(header::CONTENT_TYPE, content_type)
        .body(body.into())
        .unwrap()
}

pub const FORM: &str = "application/x-www-form-urlencoded";

pub fn encoded(fields: &[(&str, &str)]) -> String {
    fields
        .iter()
        .map(|(k, v)| {
            let encode = |s: &str| {
                s.bytes()
                    .map(|b| match b {
                        b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                            (b as char).to_string()
                        }
                        b' ' => "+".into(),
                        b => format!("%{b:02X}"),
                    })
                    .collect::<String>()
            };
            format!("{}={}", encode(k), encode(v))
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// A `multipart/form-data` body with the pasted text and an uploaded file.
fn multipart(pasted: &str, file: &str) -> (String, String) {
    let boundary = "XhosterBoundaryX";
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"toml\"\r\n\r\n{pasted}\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"stack.toml\"\r\n\
         Content-Type: application/toml\r\n\r\n{file}\r\n--{boundary}--\r\n"
    );
    (format!("multipart/form-data; boundary={boundary}"), body)
}

#[tokio::test]
async fn stacks_list_shows_cards_with_services_revision_and_last_deploy() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    let response = app.get("/stacks", Some(&browser.cookie)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = body(response).await;
    assert!(
        html.contains(&format!(
            r#"<a href="/stacks" aria-current="page">{}Stacks <span class="nav-count">1</span></a>"#,
            crate::web::Icon::Stacks
        )),
        "{html}"
    );
    assert!(
        html.contains(&format!(
            r#"<a class="button primary" href="/apply">{}New stack</a>"#,
            crate::web::Icon::New
        )),
        "the header's action: {html}"
    );
    assert!(
        html.contains(r#"<h2><a href="/stacks/notes">notes</a></h2>"#),
        "{html}"
    );
    let hash = ContentHash::of(NOTES).to_string();
    assert!(html.contains(&format!(
        r#"rev 1 <code title="{hash}">{}</code>"#,
        &hash[..12]
    )));
    // The services as chips: a state other than ok in words, the digest in the tooltip and for
    // screen readers.
    assert!(
        html.contains(&format!(
            r#"<li class="chip" title="generation 2, sha256:{}, health unknown"><span class="dot dot-ok" aria-hidden="true"></span>api<span class="visually-hidden">: ok, generation 2, sha256:{}, health unknown</span></li>"#,
            "01".repeat(6),
            "01".repeat(6)
        )),
        "{html}"
    );
    assert!(
        html.contains(r#"<li class="chip" title="not deployed"><span class="dot dot-neutral" aria-hidden="true"></span>storage <span class="chip-state chip-state-neutral">not deployed</span><span class="visually-hidden">: not deployed</span></li>"#),
        "{html}"
    );
    assert!(
        html.contains(&format!(
            r##"<a href="/stacks/notes/deployments/3">#3</a> <span class="pill pill-ok">{}live</span> <span class="muted">apply</span>"##,
            crate::web::Icon::Ok
        )),
        "{html}"
    );
    assert!(
        html.contains(r#"<a href="https://notes.example.com" target="_blank" rel="noopener noreferrer" title="Open https://notes.example.com in a new tab"><span aria-hidden="true">↗ </span>notes.example.com</a></li>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<a class="add-stack" href="/apply">"#),
        "{html}"
    );
    // The failed-deploy flag (ADR-0049), escaped.
    assert!(
        html.contains(&format!(
            r#"<span class="pill pill-fail pill-long">{}revision 1: deploy failed: &#60;pull&#62; denied</span>"#,
            crate::web::Icon::Failed
        )),
        "{html}"
    );
}

#[tokio::test]
async fn the_stack_header_has_the_status_deployments_actions_and_tabs() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    assert!(
        html.contains(r#"<nav class="crumb" aria-label="Breadcrumb"><a href="/stacks">~/stacks</a>/notes</nav>"#),
        "{html}"
    );
    // The flag of the failed deploy makes the stack failed; one of two services is up.
    assert!(
        html.contains(&format!(
            r#"<span class="pill pill-fail">{}failed · 1/2 up</span>"#,
            crate::web::Icon::Failed
        )),
        "{html}"
    );
    let hash = ContentHash::of(NOTES).to_string();
    assert!(
        html.contains(&format!(
            r#"rev 1 <code title="{hash}">{}</code> · applied <time"#,
            &hash[..12]
        )),
        "{html}"
    );
    assert!(
        html.contains(&format!(
            r##"<a href="/stacks/notes/deployments/3">#3</a> <span class="pill pill-ok">{}live</span> · apply"##,
            crate::web::Icon::Ok
        )),
        "{html}"
    );
    // Redeploy redeploys the last live deployment, through the history's endpoint and confirm.
    assert!(
        html.contains(r##"hx-post="/stacks/notes/deployments/3/redeploy" hx-target="#stack-action-result" hx-confirm="Redeploy deployment #3? Its digests"##),
        "{html}"
    );
    assert!(
        html.contains(
            r##"hx-post="/stacks/notes/reresolve/preview" hx-target="#reresolve-result""##
        ),
        "{html}"
    );
    for (href, label, current) in [
        ("/stacks/notes", "overview", true),
        ("/stacks/notes/logs", "logs", false),
        ("/stacks/notes/environment", "environment", false),
        ("/stacks/notes/deployments", "deployments", false),
    ] {
        let current = if current {
            r#"aria-selected="true" aria-current="page""#
        } else {
            r#"aria-selected="false""#
        };
        assert!(
            html.contains(&format!(
                r#"<a role="tab" href="{href}" {current}>{label}</a>"#
            )),
            "{label}: {html}"
        );
    }
    assert!(html.contains(r#"<div role="tablist">"#), "{html}");

    assert!(
        html.contains(&format!("{}Redeploy</button>", crate::web::Icon::Redeploy)),
        "{html}"
    );
    // Third-party tags are pinned; the services card says what re-resolving does.
    assert!(
        html.contains("Re-resolve tags previews newer ones"),
        "{html}"
    );

    // Without records, the logs tab explains JSON logging; an unknown stack is a 404.
    let logs = app.get("/stacks/notes/logs", Some(&browser.cookie)).await;
    assert_eq!(logs.status(), StatusCode::OK);
    let html = body(logs).await;
    assert!(html.contains("No records in this range"), "{html}");
    assert!(
        html.contains(r#"<a href="https://docs.hoster.lhelge.se/wiki/logging/">"#),
        "{html}"
    );
    // It follows the stack's new records from the newest committed one.
    assert!(
        html.contains(r#"hx-sse:connect="/stacks/notes/logs/stream?from=0""#),
        "{html}"
    );
    let missing = app.get("/stacks/nope/logs", Some(&browser.cookie)).await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

/// Starts `hoster-<stack>-<service>-g<generation>` in the app's fake runtime, publishing
/// `ports` (host port, container port), up for `up`.
pub(crate) async fn start_container(
    app: &TestApp,
    stack: &str,
    service: &str,
    generation: u32,
    ports: &[(u16, u16)],
    up: std::time::Duration,
) -> crate::runtime::ContainerId {
    use crate::runtime::{
        ContainerRuntime, ContainerSpec, NetworkSpec, PortBinding, ServiceGeneration,
    };
    let generation = ServiceGeneration {
        stack: stack.parse().unwrap(),
        service: service.parse().unwrap(),
        generation,
    };
    let image = format!("ghcr.io/acme/{service}@{}", digest(1));
    let mut spec = ContainerSpec::new(&generation, DeploymentId::from(1), image.parse().unwrap());
    spec.ports = ports
        .iter()
        .map(|&(host_port, container_port)| PortBinding {
            container_port,
            host_port,
        })
        .collect();
    let runtime = &app.runtime;
    runtime
        .ensure_network(&NetworkSpec::for_stack(&generation.stack))
        .await
        .unwrap();
    runtime.pull_image(&spec.image).await.unwrap();
    let id = runtime.create_container(&spec).await.unwrap();
    runtime.start(&id).await.unwrap();
    runtime.set_started_at(&id, std::time::SystemTime::now() - up);
    id
}

#[tokio::test]
async fn the_services_table_lists_the_containers_with_ports_and_uptime() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    let hour = std::time::Duration::from_secs(3_600);
    // api runs generation 2; generation 1 is still draining. A container of another stack is
    // not listed.
    start_container(&app, "notes", "api", 1, &[(20001, 8080)], 26 * hour).await;
    start_container(&app, "notes", "api", 2, &[(20004, 8080)], 2 * hour).await;
    start_container(&app, "blog", "web", 1, &[(20002, 8080)], hour).await;

    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    assert!(
        html.contains(r#"<h2 id="services-title">Services <span class="card-count">· 2 · 2 containers</span></h2>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<span class="mono service-name">api</span><code class="service-container"><span class="visually-hidden">container </span>hoster-notes-api-g2</code>"#),
        "{html}"
    );
    assert!(
        html.contains(&format!(
            r#"<code class="service-digest" title="{}">sha256:{}</code>"#,
            digest(1),
            "01".repeat(6)
        )),
        "{html}"
    );
    assert!(
        html.contains(r#"<td class="mono nowrap">20004 → 8080</td>"#),
        "{html}"
    );
    assert!(html.contains(">2h 00m</span>"), "{html}");
    assert!(
        html.contains(r#"<a class="mono" href="/stacks/notes/logs?service=api">logs<span class="visually-hidden"> of api</span></a>"#),
        "{html}"
    );
    // The draining generation, muted under its service.
    assert!(
        html.contains(
            r#"<td><span aria-hidden="true">↳ </span><code>hoster-notes-api-g1</code></td>"#
        ),
        "{html}"
    );
    assert!(html.contains("<td>previous generation</td>"), "{html}");
    assert!(html.contains(">1d 2h</span>"), "{html}");
    assert!(
        html.contains(r#"href="/containers/hoster-notes-api-g1/logs""#),
        "{html}"
    );
    // A Terminal action on each running container's row (ADR-0076), the generation picked
    // for the draining one.
    let icon = crate::web::Icon::Terminal;
    assert!(
        html.contains(&format!(r#"<a class="mono" href="/stacks/notes/services/api/terminal">{icon}terminal<span class="visually-hidden"> in api</span></a>"#)),
        "{html}"
    );
    assert!(
        html.contains(&format!(r#"<a class="mono" href="/stacks/notes/services/api/terminal?generation=1">{icon}terminal<span class="visually-hidden"> in hoster-notes-api-g1</span></a>"#)),
        "{html}"
    );
    assert!(!html.contains("/services/storage/terminal"), "{html}");
    // storage is not routed and not deployed.
    assert!(
        html.contains(r#"<td class="mono nowrap">internal</td>"#),
        "{html}"
    );
    // "stopped" is the operator's Stop alone (ADR-0077).
    assert!(html.contains(">not deployed</span>"), "{html}");
    assert!(!html.contains(">stopped</span>"), "{html}");
    assert!(!html.contains("hoster-blog-web-g1"), "{html}");
    assert!(!html.contains("style="), "{html}");

    // The logs tab links each container's live log.
    let html = body(app.get("/stacks/notes/logs", Some(&browser.cookie)).await).await;
    assert!(
        html.contains(
            r#"<nav class="log-choices log-containers" aria-label="Live container logs">"#
        ),
        "{html}"
    );
    assert!(
        html.contains(r#"<a class="log-chip" href="/containers/hoster-notes-api-g1/logs">hoster-notes-api-g1 <span class="log-chip-detail">api · g1 · previous generation · running</span></a>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"href="/containers/hoster-notes-api-g2/logs""#),
        "{html}"
    );
    assert!(!html.contains("hoster-blog-web-g1"), "{html}");

    // When podman cannot be reached, the services are still shown, and the card says why.
    app.runtime.fail_always(
        crate::runtime::Operation::ListManaged,
        crate::runtime::RuntimeError::Unreachable {
            socket: "/run/podman.sock".into(),
            message: "socket gone".into(),
        },
    );
    let response = app.get("/stacks/notes", Some(&browser.cookie)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = body(response).await;
    assert!(
        html.contains("Cannot list the containers: cannot reach podman at /run/podman.sock"),
        "{html}"
    );
    assert!(
        html.contains(r#"<span class="mono service-name">api</span>"#),
        "{html}"
    );
    // The logs tab still has its service chips and records, and says why there are no live
    // links.
    let html = body(app.get("/stacks/notes/logs", Some(&browser.cookie)).await).await;
    assert!(html.contains("flash-error"), "{html}");
    assert!(
        html.contains("Cannot list the stack&#39;s containers")
            || html.contains("Cannot list the stack&#x27;s containers")
            || html.contains("Cannot list the stack's containers"),
        "{html}"
    );
    assert!(html.contains(r#"class="log-chip""#), "{html}");
    assert!(!html.contains("Live container logs"), "{html}");
}

/// ADR-0056: each service shows its `depends_on`, the health check in effect (declared or the
/// default, with its command or path) and the dependencies the reconciler waits for.
#[tokio::test]
async fn the_services_table_shows_dependencies_checks_and_waits() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    let toml = format!(
        "{}\n[services.storage.health]\nexec = [\"pg_isready\", \"-U\", \"app\"]\n",
        NOTES.replace(
            "[services.storage]\n",
            "[services.storage]\ndepends_on = [\"api\"]\n"
        )
    );
    {
        let mut stacks = app.stacks.stacks.lock().unwrap();
        let notes = &mut stacks[0];
        notes.revision = revision("notes", 2, &toml);
        let storage = &mut notes.services[1];
        storage.state = ServiceState::Running {
            generation: 1,
            digest: digest(2),
        };
        storage.waiting_for = vec!["api".into()];
    }
    start_container(
        &app,
        "notes",
        "api",
        2,
        &[(20004, 8080)],
        std::time::Duration::ZERO,
    )
    .await;

    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    // storage names its dependency under its name; api depends on nothing.
    assert!(
        html.contains(r#"<span class="mono service-name">storage</span><span class="service-deps">depends on api</span>"#),
        "{html}"
    );
    assert_eq!(html.matches("service-deps").count(), 1, "{html}");
    // api gets the routed default, storage its declared exec check.
    assert!(
        html.contains(r#"<span class="service-check" title="the default for a routed service without health"><span class="visually-hidden">health check </span>GET /healthz on container port 8080 <span class="service-check-source">· default</span></span>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<span class="service-check" title="declared in health.exec"><span class="visually-hidden">health check </span>exec: pg_isready -U app <span class="service-check-source">· declared</span></span>"#),
        "{html}"
    );
    // The reconciler holds storage back until api runs and passes.
    assert!(
        html.contains(&format!(
            r#"<span class="pill pill-warn" title="not running: the reconciler starts it once api runs and passes its check">{}waiting for api</span>"#,
            crate::web::Icon::Warning
        )),
        "{html}"
    );
    assert!(
        html.contains(r#"<span class="visually-hidden">: not running: the reconciler starts it once api runs and passes its check</span>"#),
        "{html}"
    );
}

/// ADR-0056: notes within a state span the From and To columns and say what they are; an exec
/// probe's output is collapsed under its result.
#[tokio::test]
async fn the_deployment_page_shows_waves_checks_and_probe_output() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    let at = Timestamp::now();
    let event = |from: DeploymentState, to: DeploymentState, message: &str| DeploymentEvent {
        from: Some(from),
        to,
        message: Some(message.into()),
        at,
    };
    let checking = DeploymentState::HealthChecking;
    let events = vec![
        event(
            DeploymentState::Pulling,
            DeploymentState::Starting,
            "pulled 2 images",
        ),
        event(
            DeploymentState::Starting,
            DeploymentState::Starting,
            "starting db, cache",
        ),
        event(DeploymentState::Starting, checking, ""),
        event(
            checking,
            checking,
            "checking db with exec: pg_isready -U app, declared in health.exec",
        ),
        event(
            checking,
            checking,
            r#"health probe exec: pg_isready -U app: exit 2, output "/run/postgresql:5432 - no response
<retrying>""#,
        ),
        event(
            checking,
            checking,
            "health check exec: pg_isready -U app passed 1 time(s) in a row after 3s 241ms",
        ),
        event(
            checking,
            checking,
            "db healthy after 3s 241ms; starting app",
        ),
        event(checking, checking, "health probe exec: true: exit 1"),
        event(
            checking,
            checking,
            r#"health probe exec: x: exit 1, output "bad \q escape""#,
        ),
        event(
            checking,
            checking,
            "`health.exec` cannot run: `pg_isready`: executable file not found in $PATH",
        ),
        event(
            DeploymentState::Replacing,
            DeploymentState::Replacing,
            "replacing db (stop-first)",
        ),
        event(
            DeploymentState::Replacing,
            DeploymentState::Replacing,
            "starting app (held back for db)",
        ),
        event(checking, checking, "drain timed out"),
    ];
    app.stacks
        .deployments
        .lock()
        .unwrap()
        .push((deployment(8, DeploymentState::HealthChecking), events));

    let html = body(
        app.get("/stacks/notes/deployments/8", Some(&browser.cookie))
            .await,
    )
    .await;
    // A transition keeps its From and To.
    assert!(
        html.contains(r#"<td class="mono shrink">Pulling</td><td class="mono shrink">Starting</td><td><span class="event-message">pulled 2 images</span></td>"#),
        "{html}"
    );
    // Notes span both columns and carry their kind.
    assert!(html.contains(r#"<tr class="event-note">"#), "{html}");
    assert!(
        html.contains(r#"<td class="mono shrink muted" colspan="2"><span class="visually-hidden">note in </span>Starting</td><td><span class="tag event-kind">wave</span> <span class="event-message">starting db, cache</span></td>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<span class="tag event-kind">check</span> <span class="event-message">checking db with exec: pg_isready -U app, declared in health.exec</span>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<span class="tag event-kind">wave</span> <span class="event-message">db healthy after 3s 241ms; starting app</span>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<span class="tag event-kind">probe</span> <span class="event-message">health check exec: pg_isready -U app passed"#),
        "{html}"
    );
    // The probe's output is unescaped (then escaped as HTML) and collapsed.
    assert!(
        html.contains("<span class=\"tag event-kind\">probe</span> <span class=\"event-message\">health probe exec: pg_isready -U app: exit 2</span><details class=\"event-output\"><summary>output</summary><pre>/run/postgresql:5432 - no response\n&#60;retrying&#62;</pre></details>"),
        "{html}"
    );
    // Only the probe that printed something has an output; one whose tail does not read back
    // is shown as written.
    assert_eq!(html.matches("event-output").count(), 1, "{html}");
    assert!(
        html.contains(r#"<span class="tag event-kind">probe</span> <span class="event-message">health probe exec: true: exit 1</span></td>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<span class="tag event-kind">probe</span> <span class="event-message">health probe exec: x: exit 1, output &#34;bad \q escape&#34;</span></td>"#),
        "{html}"
    );
    // Why the probes stopped is a probe event too.
    assert!(
        html.contains(r#"<span class="tag event-kind">probe</span> <span class="event-message">`health.exec` cannot run: "#),
        "{html}"
    );
    // Replacements and held-back starts are waves.
    for wave in [
        "replacing db (stop-first)",
        "starting app (held back for db)",
    ] {
        assert!(
            html.contains(&format!(
                r#"<span class="tag event-kind">wave</span> <span class="event-message">{wave}</span>"#
            )),
            "{html}"
        );
    }
    // A note of another kind gets no tag.
    assert!(
        html.contains(
            r#"HealthChecking</td><td><span class="event-message">drain timed out</span></td>"#
        ),
        "{html}"
    );
}

#[tokio::test]
async fn redeploy_falls_back_to_the_latest_live_deployment_in_the_history() {
    let app = TestApp::new().await;
    {
        let mut stacks = app.stacks.stacks.lock().unwrap();
        stacks[0].last = Some(deployment(5, DeploymentState::Failed));
        stacks[0].flag = None;
    }
    *app.stacks.deployments.lock().unwrap() = [
        (2, DeploymentState::Live),
        (4, DeploymentState::Superseded),
        (5, DeploymentState::Failed),
    ]
    .map(|(id, state)| (deployment(id, state), Vec::new()))
    .into();
    let browser = app.sign_in().await;
    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    assert!(
        html.contains(r#"hx-post="/stacks/notes/deployments/2/redeploy""#),
        "{html}"
    );
    // Redeploying #2 rolls back past the latest deployment, #5: the button and confirm say so.
    assert!(
        html.contains(&format!(
            "{}Redeploy #2</button>",
            crate::web::Icon::Redeploy
        )),
        "{html}"
    );
    assert!(
        html.contains(r#"hx-confirm="Roll back to deployment #2? The latest deployment, #5, is not live; #2&#39;s digests and stack revision become the running ones.""#),
        "{html}"
    );
    assert!(
        html.contains(r#"<span><a href="/stacks/notes/deployments/5">#5</a>"#),
        "{html}"
    );

    // While #6 runs and #7, the latest, waits, the redeploy queues behind #6 and replaces #7.
    {
        let mut stacks = app.stacks.stacks.lock().unwrap();
        stacks[0].last = Some(deployment(7, DeploymentState::Queued));
        stacks[0].active = Some((DeploymentId::from(6), DeploymentState::Pulling));
        stacks[0].queued = Some(DeploymentId::from(7));
    }
    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    assert!(
        html.contains(r#"hx-confirm="Redeploy deployment #2? It queues behind the running deployment #6 and replaces the queued deployment #7; then #2&#39;s digests and stack revision become the running ones.""#),
        "{html}"
    );
    assert!(
        html.contains(r#"<a href="/stacks/notes/deployments/6">#6</a> running: pulling"#),
        "{html}"
    );
    assert!(html.contains("<span>#7 queued</span>"), "{html}");
    // The latest deployment is the queued one, so it is not listed a second time.
    assert!(!html.contains("/stacks/notes/deployments/7"), "{html}");

    // Nothing ever went live: no Redeploy button.
    app.stacks.deployments.lock().unwrap().clear();
    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    assert!(!html.contains("/redeploy"), "{html}");
}

#[tokio::test]
async fn the_danger_zone_names_what_goes_and_lists_the_volumes() {
    let app = TestApp::new().await;
    let toml = format!("{NOTES}\n[services.api.volumes]\ndata = \"/data\"\n");
    app.stacks.stacks.lock().unwrap()[0].revision = revision("notes", 1, &toml);
    let browser = app.sign_in().await;
    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    let danger = &html[html
        .find(r#"class="card danger-zone""#)
        .expect("a danger zone")..];
    assert!(
        danger.contains("(one per service: api, storage), its network and its routes for <span class=\"mono\">notes.example.com</span>."),
        "{danger}"
    );
    assert!(
        danger.contains("revisions and deployment history are kept"),
        "{danger}"
    );
    assert!(
        danger.contains(
            r#"<li><code>hoster-notes-data</code> <span class="muted">→ api:/data</span> <span class="volume-size" data-volume-size="hoster-notes-data">—</span></li>"#
        ),
        "{danger}"
    );
    assert!(danger.contains(r#"name="delete_volumes""#), "{danger}");
    assert!(danger.contains("unless you tick the box"), "{danger}");
    assert!(danger.contains(r#"name="confirm" required"#), "{danger}");
    assert!(
        danger.contains(r#"hx-post="/stacks/notes/remove""#),
        "{danger}"
    );
    // It is the last section of the overview.
    assert!(!danger.contains("<section"), "{danger}");

    // The box deletes the volumes of every revision, so those only earlier ones declared are
    // listed too.
    *app.stacks.earlier_volumes.lock().unwrap() = vec!["hoster-notes-pgdata".into()];
    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    assert!(
        html.contains(r#"<li><code>hoster-notes-pgdata</code> <span class="muted">from an earlier revision</span> <span class="volume-size" data-volume-size="hoster-notes-pgdata">—</span></li>"#),
        "{html}"
    );

    // Without volumes there is nothing to tick.
    app.stacks.earlier_volumes.lock().unwrap().clear();
    app.stacks.stacks.lock().unwrap()[0].revision = revision("notes", 1, NOTES);
    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    assert!(
        html.contains("No revision of the stack declares a volume."),
        "{html}"
    );
    assert!(!html.contains(r#"name="delete_volumes""#), "{html}");
    assert!(!html.contains("unless you tick the box"), "{html}");
}

#[tokio::test]
async fn read_only_pages_need_a_session_but_no_javascript() {
    let app = TestApp::new().await;
    let response = app.get("/stacks", None).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);

    let browser = app.sign_in().await;
    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    assert!(html.contains("<h1>notes</h1>"), "{html}");
    // Only the CI-built service gets a digest field.
    assert!(html.contains(r#"name="digest.api""#), "{html}");
    assert!(!html.contains(r#"name="digest.storage""#), "{html}");
    assert!(html.contains(r#"hx-post="/stacks/notes/deploy""#), "{html}");
    assert!(html.contains(r#"hx-post="/stacks/notes/remove""#), "{html}");

    let missing = app.get("/stacks/nope", Some(&browser.cookie)).await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert!(
        body(missing)
            .await
            .contains("There is no stack called nope.")
    );

    let apply = body(app.get("/apply", Some(&browser.cookie)).await).await;
    assert!(
        apply.contains(r#"enctype="multipart/form-data""#),
        "{apply}"
    );
    assert!(apply.contains(r#"hx-post="/apply/preview""#), "{apply}");
    // Laid out as "New stack": the editor, the aside the preview fills, the diff card's slot.
    assert!(
        apply.contains(r#"<a href="/stacks">~/stacks</a>/new"#),
        "{apply}"
    );
    assert!(
        apply.contains(r#"<aside class="apply-aside" aria-label="Plan and help">"#),
        "{apply}"
    );
    assert!(
        apply.contains(r#"<div id="apply-result" class="apply-result" aria-live="polite">"#),
        "{apply}"
    );
    assert!(apply.contains(r#"<div id="apply-diff"></div>"#), "{apply}");
    assert!(
        apply.contains(r#"<button class="primary" type="submit">Check</button>"#),
        "{apply}"
    );
    // ADR-0060: the editor script enhances the textarea, which works as a plain form field
    // without it.
    assert!(
        apply.contains(&format!(
            r#"<script type="module" src="{}"></script>"#,
            crate::web::assets::Assets::get().editor.url()
        )),
        "{apply}"
    );
    assert!(
        apply.contains(r#"<textarea id="stack-toml" name="toml" rows="22" data-editor="toml""#),
        "{apply}"
    );

    // The live check posts only the editor's text, a moment after typing stops, into the panel
    // under it.
    assert!(
        apply.contains(r##"hx-post="/apply/check" hx-trigger="input changed delay:500ms" hx-target="#apply-check" hx-swap="innerMorph" hx-sync="this:replace" hx-encoding="application/x-www-form-urlencoded""##),
        "{apply}"
    );
    assert!(
        apply.contains(
            r#"<div id="apply-check" class="live-check" data-editor-for="stack-toml"></div>"#
        ),
        "{apply}"
    );

    // An empty editor starts with the skeleton (escaped), and the aside offers the snippets and
    // the field reference, closed. Without the editor script the snippets are only to copy.
    assert!(
        apply.contains("spellcheck=\"false\" autocomplete=\"off\">\n#:schema https://docs.hoster.lhelge.se/stack.schema.json"),
        "{apply}"
    );
    assert!(apply.contains("name = &#34;&#34;"), "{apply}");
    assert!(
        apply.contains(
            r#"<details class="card editor-help" id="snippets" data-snippets-for="stack-toml">"#
        ),
        "{apply}"
    );
    assert!(
        apply.contains(r#"<button type="button" class="ghost snippet-insert" data-snippet="route" data-per-service hidden>Insert<span class="visually-hidden"> Route</span></button>"#),
        "{apply}"
    );
    assert!(
        apply.contains(r#"<pre class="snippet-code" id="snippet-deploy">[deploy]"#),
        "{apply}"
    );
    assert!(
        apply.contains(r#"<details class="card editor-help" id="field-reference">"#),
        "{apply}"
    );
    assert!(
        apply.contains(r#"<h3><code>[[services.&#60;service&#62;.routes]]</code></h3>"#),
        "{apply}"
    );
    assert!(
        apply.contains(r#"<dt><code class="ref-name">image</code> <span class="ref-kind">string</span> <span class="ref-required">required</span></dt>"#),
        "{apply}"
    );
    // Code in a description stays code.
    assert!(
        apply.contains("<code>&#34;start-first&#34;</code>"),
        "{apply}"
    );

    // Other pages don't load the editor.
    let stacks = body(app.get("/stacks", Some(&browser.cookie)).await).await;
    assert!(!stacks.contains("/assets/editor."), "{stacks}");
}

#[tokio::test]
async fn preview_reports_validation_errors_with_line_numbers() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    let bad = "version = 1\nname = \"notes\"\n\n[services.api]\nimage = \"ghcr.io/acme/api\"\nbogus = true\n";
    let response = app
        .send(post(
            "/apply/preview",
            &browser,
            FORM,
            encoded(&[("toml", bad)]),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let html = body(response).await;
    assert!(html.contains("The stack file is invalid."), "{html}");
    assert!(
        html.contains(r#"<section class="card plan-card preflight-fail">"#),
        "{html}"
    );
    assert!(html.contains(r#"<li class="check-fail">"#), "{html}");
    assert!(html.contains("line 6"), "{html}");
    // The diff of an earlier check no longer matches the editor.
    assert!(
        html.ends_with(r#"<div id="apply-diff" hx-swap-oob="innerHTML"></div>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<pre class="problem-source">bogus = true</pre>"#),
        "{html}"
    );
    assert!(
        app.stacks
            .calls()
            .iter()
            .all(|c| !matches!(c, Call::Apply(_)))
    );
}

#[tokio::test]
async fn preview_shows_the_diff_pins_and_services_to_redeploy() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    let edited = NOTES.replace("port = 8080", "port = 9090");
    // Browsers send form text with CRLF line endings.
    let pasted = edited.replace('\n', "\r\n");
    let response = app
        .send(post(
            "/apply/preview",
            &browser,
            FORM,
            encoded(&[("toml", &pasted)]),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = body(response).await;
    assert_eq!(app.stacks.calls(), [Call::Preview(edited.clone())]);
    // The plan: the replaced revision, the redeploy, the route that moves and the pin.
    assert!(
        html.contains(r#"replace <a href="/stacks/notes"><strong>notes revision 1</strong></a>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<li class="plan-change"><span class="plan-mark" aria-hidden="true">~</span><span class="plan-text"><span class="visually-hidden">Changes: </span>redeploy <strong>api</strong></span></li>"#),
        "{html}"
    );
    assert!(
        html.contains("route <strong>notes.example.com/ → api:9090</strong>"),
        "{html}"
    );
    assert!(
        html.contains(r#"<li class="plan-remove"><span class="plan-mark" aria-hidden="true">−</span><span class="plan-text"><span class="visually-hidden">Removes: </span>route <strong>notes.example.com/ → api:8080</strong>"#),
        "{html}"
    );
    assert!(html.contains("re-pin <strong>storage</strong>"), "{html}");
    // Pre-flight: what the preview checked.
    assert!(
        html.contains(r#"<li class="check-ok"><span class="check-mark" aria-hidden="true">✓</span><span class="check-body">stack file valid · 2 services</span></li>"#),
        "{html}"
    );
    assert!(html.contains("1 route, none taken by hoster"), "{html}");
    assert!(html.contains("1 third-party tag resolved"), "{html}");
    // The diff goes into its full-width card out of band.
    assert!(
        html.contains(r#"<div id="apply-diff" hx-swap-oob="innerHTML">"#),
        "{html}"
    );
    assert!(html.contains("against revision 1"), "{html}");
    assert!(
        html.contains(r#"<td class="diff-sign">-</td><td class="diff-text">port = 8080</td>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<td class="diff-sign">+</td><td class="diff-text">port = 9090</td>"#),
        "{html}"
    );
    assert!(
        html.contains(&format!(
            r#"<span class="plan-detail">from <code>{}</code></span>"#,
            digest(0xaa)
        )),
        "{html}"
    );
    assert!(
        html.contains(&format!(
            r#"<span class="plan-detail">to <code>{}</code></span>"#,
            digest(0xbb)
        )),
        "{html}"
    );
    assert!(html.contains("Apply and redeploy 1 service<"), "{html}");
    assert!(
        html.contains(r#"<a class="plan-cancel" href="/stacks">"#),
        "{html}"
    );
    // The confirm form carries the file, escaped.
    assert!(html.contains(r#"<input type="hidden" name="toml" value="version = 1"#));
    assert!(html.contains("name = &#34;notes&#34;"), "{html}");
}

#[tokio::test]
async fn preview_takes_an_uploaded_file_over_the_pasted_text() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    let (content_type, form) = multipart("ignored", NOTES);
    let response = app
        .send(post("/apply/preview", &browser, &content_type, form))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(app.stacks.calls(), [Call::Preview(NOTES.into())]);

    let (content_type, form) = multipart("", "");
    let response = app
        .send(post("/apply/preview", &browser, &content_type, form))
        .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body(response).await.contains("Paste the stack file"));
}

/// `text` as the templates escape it.
fn escaped(text: &str) -> String {
    askama::filters::escape(text, askama::filters::Html)
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn editing_starts_from_the_active_revision_byte_for_byte() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    // A blank first line, comments, quotes and a trailing newline all survive the editor.
    let file = format!("\n# The notes app.\n{NOTES}# end <of> file & 'all'\n");
    app.stacks.stacks.lock().unwrap()[0].revision = revision("notes", 6, &file);

    let stack = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    assert!(
        stack.contains(r#"<a class="button primary" href="/apply?stack=notes">"#),
        "{stack}"
    );
    assert!(
        stack.contains(r#"<a class="button" href="/apply">Apply a new file</a>"#),
        "{stack}"
    );

    let edit = body(app.get("/apply?stack=notes", Some(&browser.cookie)).await).await;
    assert!(
        edit.contains("<title>Edit notes · hoster</title>"),
        "{edit}"
    );
    assert!(edit.contains("<h1>Edit notes</h1>"), "{edit}");
    assert!(
        edit.contains(r#"<a href="/stacks">~/stacks</a>/<a href="/stacks/notes">notes</a>/edit"#),
        "{edit}"
    );
    assert!(edit.contains("The stack file of revision 6"), "{edit}");
    // HTML drops one newline after `<textarea>`, so the page always starts with one.
    assert!(
        edit.contains(&format!(
            "autocomplete=\"off\">\n{}</textarea>",
            escaped(&file)
        )),
        "{edit}"
    );
    assert!(
        edit.contains(r#"<input type="hidden" name="base_stack" value="notes">"#),
        "{edit}"
    );
    assert!(
        edit.contains(r#"<input type="hidden" name="base_revision" value="6">"#),
        "{edit}"
    );
    // The file is checked as soon as the page loads, not only once the admin types.
    assert!(
        edit.contains(r#"hx-trigger="load, input changed delay:500ms""#),
        "{edit}"
    );

    // The New stack page has no base and starts with the skeleton.
    let new = body(app.get("/apply?stack=", Some(&browser.cookie)).await).await;
    assert!(new.contains("<h1>Apply a stack file</h1>"), "{new}");
    assert!(!new.contains("base_revision"), "{new}");
    assert!(
        new.contains(r#"hx-trigger="input changed delay:500ms""#),
        "{new}"
    );

    let missing = app.get("/apply?stack=nope", Some(&browser.cookie)).await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert!(
        body(missing)
            .await
            .contains("There is no stack called nope.")
    );
}

#[tokio::test]
async fn the_preview_warns_when_another_revision_became_active_since_the_edit_began() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    app.stacks.stacks.lock().unwrap()[0].revision = revision("notes", 7, NOTES);
    let edited = NOTES.replace("port = 8080", "port = 9090");
    let preview = async |toml: &str, base: &str, revision: &str| {
        let response = app
            .send(post(
                "/apply/preview",
                &browser,
                FORM,
                encoded(&[
                    ("toml", toml),
                    ("base_stack", base),
                    ("base_revision", revision),
                ]),
            ))
            .await;
        let status = response.status();
        let html = body(response).await;
        assert_eq!(status, StatusCode::OK, "{html}");
        html
    };
    let stale = "Revision 7 became active after you opened the editor at revision 6.";

    // Opened at 6, and 7 is active now: a warning, and the diff is against 7.
    let html = preview(&edited, "notes", "6").await;
    assert!(html.contains(stale), "{html}");
    assert!(
        html.contains(r#"<span class="card-note">1 warning</span>"#),
        "{html}"
    );
    assert!(html.contains("against revision 7"), "{html}");
    // The warning doesn't stop the apply.
    assert!(html.contains(r#"<form class="plan-confirm""#), "{html}");

    // Opened at the active revision: nothing to warn about.
    let html = preview(&edited, "notes", "7").await;
    assert!(!html.contains("became active"), "{html}");

    // Renamed in the editor: a new stack, never compared with the one it came from.
    let renamed = edited
        .replace(r#"name = "notes""#, r#"name = "jottings""#)
        .replace("\"notes/", "\"jottings/");
    let html = preview(&renamed, "notes", "6").await;
    assert!(!html.contains("became active"), "{html}");
    assert!(html.contains("create stack"), "{html}");

    // A file from the upload form carries the base as well.
    let boundary = "XhosterBoundaryX";
    let field = |name: &str, value: &str| {
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        )
    };
    let form = format!(
        "{}{}{}--{boundary}--\r\n",
        field("base_stack", "notes"),
        field("base_revision", "6"),
        field("toml", &edited),
    );
    let response = app
        .send(post(
            "/apply/preview",
            &browser,
            &format!("multipart/form-data; boundary={boundary}"),
            form,
        ))
        .await;
    assert!(body(response).await.contains(stale));

    // A removed stack is created again.
    app.stacks.stacks.lock().unwrap().clear();
    let html = preview(&edited, "notes", "6").await;
    assert!(
        html.contains("notes was removed after you opened the editor at revision 6."),
        "{html}"
    );
}

#[tokio::test]
async fn confirming_applies_and_sends_the_browser_to_the_deployment() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    let response = app
        .send(post("/apply", &browser, FORM, encoded(&[("toml", NOTES)])))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["hx-redirect"],
        "/stacks/notes/deployments/7"
    );
    assert_eq!(app.stacks.calls(), [Call::Apply(NOTES.into())]);
    // The signed-in handle is who applied it, for the event log (ADR-0055).
    assert_eq!(app.stacks.operators(), [Operator::from("octocat")]);

    // Nothing changes: applied, but nothing to follow.
    app.stacks.changed.lock().unwrap().clear();
    let response = app
        .send(post("/apply", &browser, FORM, encoded(&[("toml", NOTES)])))
        .await;
    assert!(!response.headers().contains_key("hx-redirect"));
    assert!(body(response).await.contains("Nothing to redeploy"));
}

/// A stack file may carry 1 MiB of config files (ADR-0057), which axum's default 2 MB body
/// limit would refuse once the form encodes it.
#[tokio::test]
async fn apply_forms_take_bodies_up_to_8_mib() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    let big = format!("{NOTES}\n# {}\n", "x".repeat(3 * 1024 * 1024));
    for uri in ["/apply/preview", "/apply"] {
        let response = app
            .send(post(uri, &browser, FORM, encoded(&[("toml", &big)])))
            .await;
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        let (content_type, form) = multipart("", &big);
        let response = app.send(post(uri, &browser, &content_type, form)).await;
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
    }
    assert_eq!(app.stacks.calls().len(), 4);

    let huge = format!("{NOTES}\n# {}\n", "x".repeat(StackFile::MAX_BODY));
    for uri in ["/apply/preview", "/apply"] {
        let response = app
            .send(post(uri, &browser, FORM, encoded(&[("toml", &huge)])))
            .await;
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE, "{uri}");
        let (content_type, form) = multipart("", &huge);
        let response = app.send(post(uri, &browser, &content_type, form)).await;
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE, "{uri}");
    }
    assert_eq!(app.stacks.calls().len(), 4);
}

/// The editor's live check (ADR-0060): a summary, every problem with its line for the gutter
/// and a link to put the caret there, and only the check called.
#[tokio::test]
async fn the_live_check_lists_problems_by_line() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    let check = async |toml: &str| {
        let response = app
            .send(post(
                "/apply/check",
                &browser,
                FORM,
                encoded(&[("toml", toml)]),
            ))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        body(response).await
    };

    let clean = check(NOTES).await;
    assert!(
        clean.contains(r#"<p class="live-summary live-ok" role="status">No problems found."#),
        "{clean}"
    );
    assert!(!clean.contains("<ul"), "{clean}");

    let invalid = check(
        "version = 1\r\nname = \"Bad\"\r\n\r\n[services.a]\r\nimage = \"ghcr.io/acme/a\"\r\n",
    )
    .await;
    assert!(
        invalid.contains(r#"<p class="live-summary live-fail" role="status">1 error</p>"#),
        "{invalid}"
    );
    assert!(
        invalid.contains(r#"<li class="check-fail" data-line="2" data-severity="error">"#),
        "{invalid}"
    );
    assert!(
        invalid.contains(r##"<a class="problem-at" href="#stack-toml" data-line="2" data-column="8">line 2, column 8</a>"##),
        "{invalid}"
    );
    assert!(
        invalid.contains(r#"<code class="problem-path">name</code>"#),
        "{invalid}"
    );

    // Problems beyond the parser's, such as an unset secret, come from the orchestrator.
    app.stacks.check.lock().unwrap().warnings.push(Diagnostic {
        path: crate::stack::FieldPath::default()
            .key("services")
            .key("api"),
        location: None,
        message: "secret `notes/db` (for DB) is not set".into(),
    });
    let warned = check(NOTES).await;
    assert!(
        warned.contains(r#"<p class="live-summary live-warn" role="status">1 warning</p>"#),
        "{warned}"
    );
    // Without a line there is nothing to mark or link to.
    assert!(
        warned.contains(
            r#"<li class="check-warn"><span class="check-mark" aria-hidden="true">!</span>"#
        ),
        "{warned}"
    );
    assert!(!warned.contains("data-line"), "{warned}");

    let empty = check("  \n").await;
    assert!(
        empty.contains("The file is checked as you type."),
        "{empty}"
    );

    // Only the check ran, on the text with its line endings normalized.
    let calls = app.stacks.calls();
    assert_eq!(calls.len(), 3, "an empty editor isn't sent on: {calls:?}");
    assert!(
        calls.iter().all(|c| matches!(c, Call::Check(_))),
        "{calls:?}"
    );
    assert!(!format!("{calls:?}").contains("\\r"), "{calls:?}");

    // Like every form, it needs the CSRF token.
    let request = Request::post("/apply/check")
        .header(header::COOKIE, &browser.cookie)
        .header(header::ORIGIN, ORIGIN)
        .header(header::CONTENT_TYPE, FORM)
        .body(Body::from(encoded(&[("toml", NOTES)])))
        .unwrap();
    assert_eq!(app.send(request).await.status(), StatusCode::FORBIDDEN);
    assert_eq!(app.stacks.calls().len(), 3);
}

/// The danger zone of notes, whose api mounts `data` and whose earlier revisions declared
/// `old` (kept), `prev` (the last deployed revision's) and `byhand` (not labelled by hoster).
fn danger_of(html: &str) -> &str {
    &html[html
        .find(r#"class="card danger-zone""#)
        .expect("a danger zone")..]
}

async fn kept_volumes_app() -> TestApp {
    let app = TestApp::new().await;
    let toml = format!("{NOTES}\n[services.api.volumes]\ndata = \"/data\"\n");
    app.stacks.stacks.lock().unwrap()[0].revision = revision("notes", 3, &toml);
    *app.stacks.earlier_volumes.lock().unwrap() = vec![
        "hoster-notes-old".into(),
        "hoster-notes-prev".into(),
        "hoster-notes-byhand".into(),
    ];
    *app.stacks.volume_standings.lock().unwrap() = BTreeMap::from([
        (
            "hoster-notes-prev".into(),
            VolumeStanding::InForce(InForce::Committed(2)),
        ),
        (
            "hoster-notes-byhand".into(),
            VolumeStanding::NotLabelled { owner: None },
        ),
    ]);
    app
}

#[tokio::test]
async fn the_danger_zone_offers_a_delete_only_for_kept_volumes() {
    let app = kept_volumes_app().await;
    let browser = app.sign_in().await;
    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    let danger = danger_of(&html);
    let deletes = &danger[danger.find("Delete a kept volume").expect("the deletes")..];
    assert_eq!(
        deletes
            .matches(r#"hx-post="/stacks/notes/volumes/delete""#)
            .count(),
        1,
        "{deletes}"
    );
    assert!(
        deletes.contains(r#"<input type="hidden" name="volume" value="hoster-notes-old">"#),
        "{deletes}"
    );
    assert!(
        deletes.contains(r#"Type <strong class="mono">hoster-notes-old</strong> to delete it"#),
        "{deletes}"
    );
    assert!(
        deletes.contains(r##"hx-target="#volume-result""##),
        "{deletes}"
    );
    assert!(
        deletes.contains(r#"<div id="volume-result" class="card-result" aria-live="polite">"#),
        "{deletes}"
    );
    for (volume, reason) in [
        ("hoster-notes-data", "the current stack file mounts it"),
        (
            "hoster-notes-prev",
            "revision 2, the one last deployed, still mounts it",
        ),
        ("hoster-notes-byhand", "not labelled by hoster"),
    ] {
        let row = format!(r#"<p><code>{volume}</code> <span class="muted">{reason}"#);
        assert!(deletes.contains(&row), "{row} in {deletes}");
        assert!(
            !deletes.contains(&format!(r#"name="volume" value="{volume}""#)),
            "{volume} has no delete"
        );
    }
    // The volumes card's count links here.
    assert!(
        html.contains(
            r##"+ 3 from earlier revisions, listed in the <a href="#danger">danger zone</a>"##
        ),
        "{html}"
    );

    // With no volume kept from an earlier revision there are no delete rows.
    app.stacks.earlier_volumes.lock().unwrap().clear();
    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    assert!(!html.contains("Delete a kept volume"), "{html}");
    assert!(!html.contains("/volumes/delete"), "{html}");
}

#[tokio::test]
async fn deleting_a_kept_volume_needs_the_csrf_token_and_its_name_typed() {
    let app = kept_volumes_app().await;
    let browser = app.sign_in().await;
    let form = encoded(&[
        ("volume", "hoster-notes-old"),
        ("confirm", "hoster-notes-old"),
    ]);
    let request = Request::post("/stacks/notes/volumes/delete")
        .header(header::COOKIE, &browser.cookie)
        .header(header::ORIGIN, ORIGIN)
        .header(header::CONTENT_TYPE, FORM)
        .body(Body::from(form.clone()))
        .unwrap();
    assert_eq!(app.send(request).await.status(), StatusCode::FORBIDDEN);

    for typed in ["", "notes", "hoster-notes-ol"] {
        let response = app
            .send(post(
                "/stacks/notes/volumes/delete",
                &browser,
                FORM,
                encoded(&[("volume", "hoster-notes-old"), ("confirm", typed)]),
            ))
            .await;
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{typed}"
        );
        assert!(
            body(response)
                .await
                .contains("Type the volume&#39;s name, hoster-notes-old, to delete it."),
            "{typed}"
        );
    }
    assert!(app.stacks.calls().is_empty(), "nothing deleted");

    let response = app
        .send(post("/stacks/notes/volumes/delete", &browser, FORM, form))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = body(response).await;
    assert!(
        html.contains("Deleted volume hoster-notes-old and its data."),
        "{html}"
    );
    assert!(html.contains(r##"href="/stacks/notes#danger""##), "{html}");
    assert_eq!(
        app.stacks.calls(),
        [Call::DeleteVolume(
            "notes".into(),
            "hoster-notes-old".into()
        )]
    );
    assert_eq!(app.stacks.operators(), [Operator::from("octocat")]);

    // The page after the delete no longer lists it.
    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    assert!(!html.contains("hoster-notes-old"), "{html}");
}

/// An inventory whose volumes are `data` (3 GiB, mounted), `old` (512 MiB, kept) and `prev`
/// (podman reports no size); `byhand` is missing from it.
fn sized_inventory() -> ImageInventory {
    const MIB: u64 = 1024 * 1024;
    let volume = |name: &str, size: Option<u64>| crate::runtime::VolumeUsage {
        name: name.into(),
        labels: Default::default(),
        size,
    };
    ImageInventory {
        read_at: Timestamp::now(),
        images: Vec::new(),
        volumes: vec![
            volume("hoster-notes-data", Some(3 * 1024 * MIB)),
            volume("hoster-notes-old", Some(512 * MIB)),
            volume("hoster-notes-prev", None),
            volume("hoster-other-data", Some(MIB)),
        ],
    }
}

/// The size of `volume` as the overview marks it up.
fn size_of(volume: &str, size: &str) -> String {
    format!(r#"<span class="volume-size" data-volume-size="{volume}">{size}</span>"#)
}

#[tokio::test]
async fn the_overview_shows_cached_volume_sizes_without_reading_them() {
    let app = kept_volumes_app().await;
    *app.stacks.inventory.lock().unwrap() = Ok(sized_inventory());
    *app.stacks.inventory_cached.lock().unwrap() = true;
    let browser = app.sign_in().await;
    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    // A known size on the Volumes card and on both lists of the danger zone.
    let data = size_of("hoster-notes-data", "3.0 GiB");
    assert!(
        html.contains(&format!(
            r#"<li><code>hoster-notes-data</code> <span class="muted">→ api:/data</span> {data}</li>"#
        )),
        "{html}"
    );
    let danger = danger_of(&html);
    assert_eq!(danger.matches(&data).count(), 2, "{danger}");
    // The kept volume's delete row says what deleting it frees.
    let old = size_of("hoster-notes-old", "512 MiB");
    assert!(
        danger.contains(&format!(
            r#"Type <strong class="mono">hoster-notes-old</strong> to delete it <span class="muted">· {old}</span></label>"#
        )),
        "{danger}"
    );
    assert!(
        danger.contains(&format!(
            r#"<li><code>hoster-notes-old</code> <span class="muted">from an earlier revision</span> {old}</li>"#
        )),
        "{danger}"
    );
    // Unknown (podman reports no size) and missing (podman does not report the volume) are `—`.
    for volume in ["hoster-notes-prev", "hoster-notes-byhand"] {
        assert_eq!(
            danger.matches(&size_of(volume, "—")).count(),
            2,
            "{volume} in {danger}"
        );
    }
    // Sizes were in the cache: nothing to load, and podman was not asked.
    assert!(!html.contains("/volumes/sizes"), "{html}");
    assert_eq!(*app.stacks.inventory_reads.lock().unwrap(), 0);
}

#[tokio::test]
async fn without_cached_sizes_the_overview_loads_them_after_it_renders() {
    let app = kept_volumes_app().await;
    *app.stacks.inventory.lock().unwrap() = Ok(sized_inventory());
    let browser = app.sign_in().await;
    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    // The overview did not wait on podman: every size is `—` and loads once the page is shown.
    assert_eq!(*app.stacks.inventory_reads.lock().unwrap(), 0);
    assert!(
        html.contains(&format!(
            r#"<span class="muted">→ api:/data</span> {}</li>"#,
            size_of("hoster-notes-data", "—")
        )),
        "{html}"
    );
    assert!(!html.contains("GiB"), "{html}");
    assert!(
        html.contains(
            r#"<div class="volume-sizes" hx-get="/stacks/notes/volumes/sizes" hx-trigger="load" hx-swap="outerHTML"></div>"#
        ),
        "{html}"
    );

    // The fragment replaces each size out of band, by the volume's name: known, unknown and
    // missing from podman's report. The placeholder is replaced by one that loads nothing.
    let response = app
        .get("/stacks/notes/volumes/sizes", Some(&browser.cookie))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let fragment = body(response).await;
    assert_eq!(*app.stacks.inventory_reads.lock().unwrap(), 1);
    let oob = |volume: &str, size: &str| {
        format!(
            r#"<span class="volume-size" data-volume-size="{volume}" hx-swap-oob="outerHTML:[data-volume-size='{volume}']">{size}</span>"#
        )
    };
    for (volume, size) in [
        ("hoster-notes-data", "3.0 GiB"),
        ("hoster-notes-old", "512 MiB"),
        ("hoster-notes-prev", "—"),
        ("hoster-notes-byhand", "—"),
    ] {
        assert!(
            fragment.contains(&oob(volume, size)),
            "{volume} in {fragment}"
        );
    }
    // Only the stack's own volumes.
    assert!(!fragment.contains("hoster-other-data"), "{fragment}");
    assert_eq!(fragment.matches("<span").count(), 4, "{fragment}");
    assert!(
        fragment.starts_with(r#"<div class="volume-sizes"></div>"#),
        "{fragment}"
    );
    assert!(!fragment.contains("hx-get"), "{fragment}");
    assert!(!fragment.contains("card-error"), "{fragment}");
}

#[tokio::test]
async fn volume_sizes_that_cannot_be_read_say_why_inline() {
    let app = kept_volumes_app().await;
    *app.stacks.inventory.lock().unwrap() =
        Err(InventoryError::Interrupted("shutting down".into()));
    let browser = app.sign_in().await;
    // The cache holds nothing for a failed read, so the overview loads the sizes.
    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    assert!(
        html.contains(r#"hx-get="/stacks/notes/volumes/sizes""#),
        "{html}"
    );
    // A 200, as htmx swaps no error, with the error in place of the placeholder.
    let response = app
        .get("/stacks/notes/volumes/sizes", Some(&browser.cookie))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let fragment = body(response).await;
    assert!(
        fragment.contains(
            r#"<p class="card-foot card-error" role="status">Cannot read the volumes' sizes: reading podman&#39;s images and volumes stopped: shutting down</p>"#
        ),
        "{fragment}"
    );
    assert!(!fragment.contains("hx-swap-oob"), "{fragment}");
}

#[tokio::test]
async fn volume_sizes_need_a_session_and_a_stack() {
    let app = kept_volumes_app().await;
    let response = app.get("/stacks/notes/volumes/sizes", None).await;
    assert_ne!(response.status(), StatusCode::OK);
    assert!(!body(response).await.contains("volume-size"));
    assert_eq!(*app.stacks.inventory_reads.lock().unwrap(), 0);

    let browser = app.sign_in().await;
    let response = app
        .get("/stacks/missing/volumes/sizes", Some(&browser.cookie))
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_stack_without_volumes_loads_no_sizes() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    assert!(!html.contains("/volumes/sizes"), "{html}");
    assert!(!html.contains("volume-size"), "{html}");
}

#[tokio::test]
async fn each_refused_volume_delete_says_why() {
    let app = kept_volumes_app().await;
    let browser = app.sign_in().await;
    let delete = |volume: &'static str| {
        post(
            "/stacks/notes/volumes/delete",
            &browser,
            FORM,
            encoded(&[("volume", volume), ("confirm", volume)]),
        )
    };
    for (volume, status, message) in [
        (
            "hoster-notes-data",
            StatusCode::CONFLICT,
            "Volume hoster-notes-data is declared by the active revision 3; deploy a revision \
             without it first.",
        ),
        (
            "hoster-notes-prev",
            StatusCode::CONFLICT,
            "Volume hoster-notes-prev is declared by revision 2, the one last deployed; deploy a \
             revision without it first.",
        ),
        (
            "hoster-notes-byhand",
            StatusCode::CONFLICT,
            "Volume hoster-notes-byhand is not labelled for stack notes (hoster did not label \
             it), so hoster does not delete it.",
        ),
        (
            "hoster-other-data",
            StatusCode::NOT_FOUND,
            "No revision of stack notes declares a volume hoster-other-data.",
        ),
    ] {
        let response = app.send(delete(volume)).await;
        assert_eq!(response.status(), status, "{volume}");
        let html = body(response).await;
        assert!(html.contains(message), "{message} in {html}");
    }

    *app.stacks.volume_users.lock().unwrap() = vec!["hoster-notes-storage-g1".into()];
    let response = app.send(delete("hoster-notes-old")).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(body(response).await.contains(
        "Volume hoster-notes-old is in use by container hoster-notes-storage-g1; it is not \
             deleted while a container mounts it."
    ));
    app.stacks.volume_users.lock().unwrap().clear();
    *app.stacks.volumes_busy.lock().unwrap() = true;
    let response = app.send(delete("hoster-notes-old")).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(
        body(response)
            .await
            .contains("Stack notes has an active deployment.")
    );
    assert!(app.stacks.calls().is_empty(), "nothing deleted");

    // A volume already gone is no error.
    *app.stacks.volumes_busy.lock().unwrap() = false;
    *app.stacks.volume_deletion.lock().unwrap() = VolumeDeletion::AlreadyGone;
    let response = app.send(delete("hoster-notes-old")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = body(response).await;
    assert!(
        html.contains("Volume hoster-notes-old was already gone; nothing was deleted."),
        "{html}"
    );
    assert!(html.contains("flash-info"), "{html}");
}

#[tokio::test]
async fn the_overview_serves_when_a_revision_in_force_no_longer_parses() {
    let app = kept_volumes_app().await;
    app.stacks.stacks.lock().unwrap()[0].revision = revision("notes", 3, "version = 99\n");
    *app.stacks.volume_standings.lock().unwrap() = BTreeMap::from(
        [
            "hoster-notes-old",
            "hoster-notes-prev",
            "hoster-notes-byhand",
        ]
        .map(|v| (v.to_owned(), VolumeStanding::Unknown { revision: 3 })),
    );
    let browser = app.sign_in().await;
    let response = app.get("/stacks/notes", Some(&browser.cookie)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = body(response).await;
    let danger = danger_of(&html);
    assert!(
        danger.contains(r#"hx-post="/stacks/notes/remove""#),
        "{danger}"
    );
    assert!(!danger.contains("/volumes/delete"), "{danger}");
    assert!(
        danger.contains(
            r#"<p><code>hoster-notes-old</code> <span class="muted">revision 3 no longer parses, so whether it mounts this volume is not known; it is not deleted here</span> <span class="volume-size" data-volume-size="hoster-notes-old">—</span></p>"#
        ),
        "{danger}"
    );
}

#[tokio::test]
async fn forms_need_the_csrf_token() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    let request = Request::post("/apply")
        .header(header::COOKIE, &browser.cookie)
        .header(header::ORIGIN, ORIGIN)
        .header(header::CONTENT_TYPE, FORM)
        .body(Body::from(encoded(&[("toml", NOTES)])))
        .unwrap();
    assert_eq!(app.send(request).await.status(), StatusCode::FORBIDDEN);
    assert!(app.stacks.calls().is_empty());
}

#[tokio::test]
async fn manual_deploy_sends_the_filled_in_digests_and_shows_the_result() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    let form = encoded(&[("digest.api", &format!(" {} ", digest(2)))]);
    let response = app
        .send(post("/stacks/notes/deploy", &browser, FORM, form.clone()))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = body(response).await;
    assert!(
        html.contains("Accepted: deployment 8 is Received."),
        "{html}"
    );
    assert!(
        html.contains(r#"href="/stacks/notes/deployments/8""#),
        "{html}"
    );
    assert_eq!(
        app.stacks.calls(),
        [Call::Deploy(
            "notes".into(),
            DigestSet::from([("api".into(), digest(2))])
        )]
    );

    *app.stacks.deploy_state.lock().unwrap() = DeploymentState::Noop;
    let html = body(
        app.send(post("/stacks/notes/deploy", &browser, FORM, form))
            .await,
    )
    .await;
    assert!(html.contains("Noop: these digests already run"), "{html}");
    assert!(html.contains("flash-info"), "{html}");

    let empty = app
        .send(post(
            "/stacks/notes/deploy",
            &browser,
            FORM,
            encoded(&[("digest.api", "")]),
        ))
        .await;
    assert_eq!(empty.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let third_party = app
        .send(post(
            "/stacks/notes/deploy",
            &browser,
            FORM,
            encoded(&[("digest.storage", &digest(3))]),
        ))
        .await;
    assert_eq!(third_party.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        body(third_party)
            .await
            .contains("does not use a CI-built image")
    );
}

#[tokio::test]
async fn remove_needs_the_stack_name_typed() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    let response = app
        .send(post(
            "/stacks/notes/remove",
            &browser,
            FORM,
            encoded(&[("confirm", "note"), ("delete_volumes", "on")]),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        body(response)
            .await
            .contains("Type the stack&#39;s name, notes")
    );
    assert!(app.stacks.calls().is_empty(), "nothing removed");

    let response = app
        .send(post(
            "/stacks/notes/remove",
            &browser,
            FORM,
            encoded(&[("confirm", "notes")]),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = body(response).await;
    assert!(
        html.contains("Removed stack notes and its 2 containers."),
        "{html}"
    );
    assert!(html.contains("Its volumes were kept."), "{html}");

    let response = app
        .send(post(
            "/stacks/notes/remove",
            &browser,
            FORM,
            encoded(&[("confirm", "notes"), ("delete_volumes", "on")]),
        ))
        .await;
    assert!(
        body(response)
            .await
            .contains("Deleted volumes: hoster-notes-data.")
    );
    assert_eq!(
        app.stacks.calls(),
        [
            Call::Remove(RemoveStack::keeping_volumes("notes")),
            Call::Remove(RemoveStack::deleting_volumes("notes", "notes")),
        ]
    );
    assert_eq!(app.stacks.operators(), vec![Operator::from("octocat"); 2]);
}

#[tokio::test]
async fn the_deployment_page_follows_a_running_deployment_until_it_ends() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    let event = DeploymentEvent {
        from: Some(DeploymentState::Received),
        to: DeploymentState::Pulling,
        message: Some("pulling <api>".into()),
        at: Timestamp::now(),
    };
    app.stacks
        .deployments
        .lock()
        .unwrap()
        .push((deployment(7, DeploymentState::Pulling), vec![event.clone()]));

    let html = body(
        app.get("/stacks/notes/deployments/7", Some(&browser.cookie))
            .await,
    )
    .await;
    assert!(
        html.contains(r#"<h2 id="deployment-title">Deployment #7</h2>"#),
        "{html}"
    );
    assert!(
        html.contains(
            r#"hx-sse:connect="/stacks/notes/deployments/7/events" hx-swap="innerHTML" hx-sse:close="end""#
        ),
        "{html}"
    );
    assert!(html.contains("pulling &#60;api&#62;"), "{html}");

    app.stacks.deployments.lock().unwrap()[0].0 = deployment(7, DeploymentState::Live);
    let partial = body(
        app.get("/stacks/notes/deployments/7/status", Some(&browser.cookie))
            .await,
    )
    .await;
    assert!(
        partial.starts_with(r#"<div id="deployment-status" class="deployment-status">"#),
        "{partial}"
    );
    assert!(
        !partial.contains("hx-sse"),
        "the partial never opens a stream itself"
    );
    assert!(
        partial.contains(&format!(
            r#"<span class="pill pill-ok" title="Went live">{}live</span>"#,
            crate::web::Icon::Ok
        )),
        "{partial}"
    );

    for path in [
        "/stacks/other/deployments/7",
        "/stacks/notes/deployments/99",
        "/stacks/notes/deployments/x",
    ] {
        let response = app.get(path, Some(&browser.cookie)).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn a_deployment_before_switching_can_be_cancelled_from_its_page() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    app.stacks
        .deployments
        .lock()
        .unwrap()
        .push((deployment(7, DeploymentState::Pulling), Vec::new()));

    let html = body(
        app.get("/stacks/notes/deployments/7", Some(&browser.cookie))
            .await,
    )
    .await;
    assert!(
        html.contains(
            r##"hx-post="/stacks/notes/deployments/7/cancel" hx-target="#cancel-result""##
        ),
        "{html}"
    );
    assert!(
        html.contains(r#"<div id="cancel-result" aria-live="polite"></div>"#),
        "{html}"
    );

    let response = app
        .send(post(
            "/stacks/notes/deployments/7/cancel",
            &browser,
            FORM,
            String::new(),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        body(response).await.contains("Cancelling deployment 7"),
        "the answer says what happens"
    );
    assert_eq!(
        app.stacks.calls(),
        [Call::Cancel("notes".into(), DeploymentId::from(7))]
    );

    // From `Switching` on, there is no button, and a late request is refused.
    app.stacks.deployments.lock().unwrap()[0].0 = deployment(7, DeploymentState::Switching);
    let partial = body(
        app.get("/stacks/notes/deployments/7/status", Some(&browser.cookie))
            .await,
    )
    .await;
    assert!(!partial.contains("/cancel"), "{partial}");
    let late = app
        .send(post(
            "/stacks/notes/deployments/7/cancel",
            &browser,
            FORM,
            String::new(),
        ))
        .await;
    assert_eq!(late.status(), StatusCode::CONFLICT);
    assert!(
        body(late)
            .await
            .contains("cannot be cancelled: it is Switching"),
        "the refusal names the state"
    );

    let missing = app
        .send(post(
            "/stacks/notes/deployments/x/cancel",
            &browser,
            FORM,
            String::new(),
        ))
        .await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------------------------

#[test]
fn short_digests_keep_the_algorithm() {
    assert_eq!(
        ShortDigest(&digest(0xab)).to_string(),
        format!("sha256:{}", "ab".repeat(6))
    );
    assert_eq!(ShortDigest("abc").to_string(), "abc");
}

#[test]
fn orchestrator_errors_map_to_status_codes_and_messages() {
    let invalid = Stack::parse("version = 1\nname = \"Bad\"\n").unwrap_err();
    let outcome =
        Outcome::from(OrchestratorError::Invalid(invalid)).quoting("version = 1\nname = \"Bad\"\n");
    assert_eq!(outcome.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!outcome.problems.is_empty());
    assert!(
        outcome.problems.iter().any(|p| p.source.is_some()),
        "{outcome:?}"
    );

    let busy = Outcome::from(OrchestratorError::StackBusy("notes".into()));
    assert_eq!(busy.status, StatusCode::CONFLICT);
    assert_eq!(busy.message, "Stack notes has an active deployment.");
    assert_eq!(
        Outcome::from(OrchestratorError::UnknownStack("x".into())).status,
        StatusCode::NOT_FOUND
    );
}

#[test]
fn preview_lists_warnings_as_pre_flight_lines_with_their_source() {
    let toml = "version = 1\nname = \"wiki\"\n\n[services.web]\nimage = \"docker.io/library/nginx:1\"\nvolumes = { data = \"/data\" }\n";
    let parsed = Stack::parse(toml).unwrap();
    assert_eq!(parsed.warnings.len(), 1, "{:?}", parsed.warnings);
    let preview = ApplyPreview {
        stack: "wiki".into(),
        current: None,
        warnings: parsed.warnings,
        pins: Vec::new(),
        changed: vec!["web".into()],
        start_order: Vec::new(),
        kept_stopped: Vec::new(),
    };
    let html = PreviewView::new(preview, toml.into(), None)
        .render()
        .unwrap();
    assert!(
        html.contains(r#"<span class="card-note">1 warning</span>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<li class="check-warn"><span class="check-mark" aria-hidden="true">!</span><span class="check-body"><span class="visually-hidden">Warning: </span><span class="problem-where"><span class="problem-at">line 6"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<pre class="problem-source">volumes = { data = &#34;/data&#34; }</pre>"#),
        "{html}"
    );
    // A new stack: its service is new.
    assert!(
        html.contains(r#"deploy <strong>web</strong> <span class="plan-note">new service</span>"#),
        "{html}"
    );
    assert!(html.contains("stack file valid · 1 service<"), "{html}");
}

#[test]
fn preview_of_a_new_stack_says_so_and_lists_no_redeploy() {
    let preview = ApplyPreview {
        stack: "notes".into(),
        current: None,
        warnings: Vec::new(),
        pins: Vec::new(),
        changed: Vec::new(),
        start_order: Vec::new(),
        kept_stopped: Vec::new(),
    };
    let html = PreviewView::new(preview, NOTES.into(), None)
        .render()
        .unwrap();
    assert!(
        html.contains("create stack <strong>notes</strong>"),
        "{html}"
    );
    assert!(
        html.contains(r#"redeploy <strong>no service</strong> <span class="plan-note">every service already runs this configuration</span>"#),
        "{html}"
    );
    // Every route of a new stack appears.
    assert!(
        html.contains(r#"<li class="plan-add"><span class="plan-mark" aria-hidden="true">+</span><span class="plan-text"><span class="visually-hidden">Adds: </span>route <strong>notes.example.com/ → api:8080</strong>"#),
        "{html}"
    );
    assert!(html.contains("a new stack"), "{html}");
    assert!(html.contains(">Apply</button>"), "{html}");
    // Nothing starts: no start order.
    assert!(!html.contains("Start order"), "{html}");
}

/// ADR-0056: the preview lists the start waves, then the stop-first replacements and the
/// services held back behind them.
#[tokio::test]
async fn preview_shows_the_start_order() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    let name = |n: &str| n.parse::<crate::stack::Name>().unwrap();
    *app.stacks.changed.lock().unwrap() = ["app", "cache", "db", "web", "worker"]
        .map(str::to_owned)
        .to_vec();
    *app.stacks.start_order.lock().unwrap() = vec![
        Wave::Start(
            [(name("cache"), Vec::new()), (name("web"), Vec::new())]
                .into_iter()
                .collect(),
        ),
        Wave::Start(
            [(name("worker"), vec![name("cache"), name("web")])]
                .into_iter()
                .collect(),
        ),
        Wave::Replace(name("db")),
        Wave::HeldBack {
            service: name("app"),
            behind: vec![name("db")],
        },
    ];
    let html = body(
        app.send(post(
            "/apply/preview",
            &browser,
            FORM,
            encoded(&[("toml", NOTES)]),
        ))
        .await,
    )
    .await;
    assert!(
        html.contains(r#"<h2 id="order-title">Start order</h2><span class="card-note">each service starts once its own dependencies pass</span>"#),
        "{html}"
    );
    let order: Vec<&str> = html
        .split(r#"<ol class="plan start-order">"#)
        .nth(1)
        .and_then(|rest| rest.split("</ol>").next())
        .unwrap()
        .split("<li>")
        .skip(1)
        .collect();
    assert_eq!(order.len(), 4, "{html}");
    assert!(
        order[0].starts_with(r#"<span class="plan-mark" aria-hidden="true">1</span><span class="plan-text">start <strong>cache</strong>, <strong>web</strong></span></li>"#),
        "{}",
        order[0]
    );
    assert!(
        order[1].contains(r#"start <strong>worker</strong> <span class="plan-note">worker after cache, web</span>"#),
        "{}",
        order[1]
    );
    assert!(
        order[2].contains(r#"replace <strong>db</strong> <span class="plan-note">stop-first: down until the new one passes</span>"#),
        "{}",
        order[2]
    );
    assert!(
        order[3].contains(r#"<span class="plan-mark" aria-hidden="true">4</span>"#)
            && order[3].contains(r#"start <strong>app</strong> <span class="plan-note">held back until db is replaced and passes</span>"#),
        "{}",
        order[3]
    );
}

// ---------------------------------------------------------------------------------------------
// Re-resolve tags (ADR-0025, ADR-0049)
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn stack_page_offers_reresolve_and_secrets() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    assert!(
        html.contains(r#"hx-post="/stacks/notes/reresolve/preview""#),
        "{html}"
    );
    assert!(
        html.contains(r#"href="/stacks/notes/environment""#),
        "{html}"
    );
}

#[tokio::test]
async fn reresolve_previews_the_moved_digests_then_applies_the_reviewed_revision() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    let response = app
        .send(post("/stacks/notes/reresolve/preview", &browser, FORM, ""))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = body(response).await;
    assert!(html.contains("re-pin <strong>storage</strong>"), "{html}");
    assert!(html.contains(&digest(0xbb)), "{html}");
    assert!(html.contains("redeploy <strong>storage</strong>"), "{html}");
    assert!(
        html.contains(r#"<input type="hidden" name="revision" value="1">"#),
        "{html}"
    );
    assert!(
        html.contains("Apply and redeploy 1 service</button>"),
        "{html}"
    );
    // The preview changes nothing.
    assert_eq!(app.stacks.calls(), [Call::ReresolvePreview("notes".into())]);

    let response = app
        .send(post(
            "/stacks/notes/reresolve",
            &browser,
            FORM,
            encoded(&[("revision", "1")]),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        crate::web::auth::tests::header(&response, "hx-redirect"),
        "/stacks/notes/deployments/9"
    );
    assert!(
        app.stacks
            .calls()
            .contains(&Call::Reresolve("notes".into(), 1))
    );

    // A confirmation for a revision that is no longer active is refused.
    let response = app
        .send(post(
            "/stacks/notes/reresolve",
            &browser,
            FORM,
            encoded(&[("revision", "4")]),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(body(response).await.contains("review the change again"));
}

#[tokio::test]
async fn reresolve_with_unchanged_tags_offers_nothing_to_apply() {
    let app = TestApp::new().await;
    *app.stacks.tags_moved.lock().unwrap() = false;
    let browser = app.sign_in().await;
    let html = body(
        app.send(post("/stacks/notes/reresolve/preview", &browser, FORM, ""))
            .await,
    )
    .await;
    assert!(html.contains("Every tag still resolves"), "{html}");
    assert!(!html.contains("<button"), "{html}");

    let response = app
        .send(post(
            "/stacks/notes/reresolve",
            &browser,
            FORM,
            encoded(&[("revision", "1")]),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = body(response).await;
    assert!(html.contains("flash-info"), "{html}");
    assert!(html.contains("nothing changed"), "{html}");
}

#[tokio::test]
async fn reresolve_needs_the_csrf_token() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    let request = Request::post("/stacks/notes/reresolve")
        .header(header::COOKIE, &browser.cookie)
        .header(header::ORIGIN, ORIGIN)
        .header(header::CONTENT_TYPE, FORM)
        .body(Body::from("revision=1"))
        .unwrap();
    assert_eq!(app.send(request).await.status(), StatusCode::FORBIDDEN);
    assert!(app.stacks.calls().is_empty());
}

#[tokio::test]
async fn the_overview_shows_kpis_responses_by_status_routes_and_volumes() {
    use crate::stats::CertExpiry;
    use crate::store::{DeploymentOutcome, Resolution, Timestamp};
    use crate::web::dashboard::tests::{MINUTE, bucket};

    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    let toml = format!(
        "{NOTES}\n[[services.api.routes]]\nhost = \"notes.example.com\"\nprefix = \"/files\"\nstrip_prefix = true\nport = 9000\ntimeouts = {{ read = \"60s\" }}\n\n[services.api.volumes]\ndata = \"/data\"\n"
    );
    app.stacks.stacks.lock().unwrap()[0].revision = revision("notes", 1, &toml);
    // Two minutes back is flushed whatever the second.
    let minute = Resolution::Minute.bucket(Timestamp::now()) - MINUTE * 2;
    app.stats.traffic.lock().unwrap().push(bucket(
        minute,
        ("notes.example.com", "notes", "api"),
        &[(200, 2, 5), (503, 1, 5)],
    ));
    app.stats
        .deployments
        .lock()
        .unwrap()
        .push(DeploymentOutcome {
            stack: "notes".into(),
            state: DeploymentState::Failed,
            count: 2,
            mean: std::time::Duration::from_secs(5),
            max: std::time::Duration::from_secs(9),
        });
    app.stats.certificates.lock().unwrap().push(CertExpiry {
        host: "notes.example.com".into(),
        not_after: std::time::SystemTime::now() + std::time::Duration::from_secs(61 * 86_400 + 60),
    });

    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    // The tiles: 3 requests in the last 5 minutes, one 5xx, two failed deploys.
    assert!(
        html.contains(r#"<dt class="kpi-label">req/min · last hour</dt><dd class="kpi-value">0.6</dd><dd class="kpi-sub">peak 3, "#),
        "{html}"
    );
    assert!(
        html.contains(r#"<div class="kpi kpi-fail" title="Share of 5xx responses over the last hour"><dt class="kpi-label">5xx rate · last hour</dt><dd class="kpi-value">33.3 %</dd><dd class="kpi-sub">1 of 3</dd>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<dt class="kpi-label">deploys · 30 d</dt><dd class="kpi-value">0 live</dd><dd class="kpi-sub">2 failed</dd>"#),
        "{html}"
    );
    // The responses by status over the hour, with the legend's totals; no per-route figures.
    assert!(
        html.contains(r#"Responses by status <span class="card-count">· 1h</span></h2>"#),
        "{html}"
    );
    assert!(html.contains("2xx 2</li>"), "{html}");
    assert!(html.contains("5xx 1</li>"), "{html}");
    assert!(!html.contains("slow-route"), "{html}");
    // The routes card, with the certificate's days left and the route's settings.
    assert!(
        html.contains(r#"<a class="route-url" href="https://notes.example.com/files" target="_blank" rel="noopener noreferrer" title="Open https://notes.example.com/files in a new tab">https://notes.example.com/files<span aria-hidden="true"> ↗</span></a>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<span class="route-target">api:9000</span>"#),
        "{html}"
    );
    assert!(html.contains(">TLS · 61 d left</span>"), "{html}");
    assert!(
        html.contains(r#"<span class="tag">strip prefix</span>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<span class="tag">read timeout 1 min</span>"#),
        "{html}"
    );
    // The volumes card names where the active revision mounts each volume.
    assert!(
        html.contains(
            r#"<li><code>hoster-notes-data</code> <span class="muted">→ api:/data</span> <span class="volume-size" data-volume-size="hoster-notes-data">—</span></li>"#
        ),
        "{html}"
    );
    assert!(!html.contains("style="), "{html}");
}

/// `NOTES` with config files (ADR-0057): two on `api`, one of them a secret that is set, and a
/// secret file on `storage` whose secret is not.
fn notes_with_files() -> String {
    format!(
        "{NOTES}\n[services.api.files]\n\
         \"/etc/notes/config.yml\" = {{ content = \"\"\"\nlisten: 8080\npassword: inline-hunter2\n\"\"\" }}\n\
         \"/run/secrets/db.json\" = {{ secret = \"notes/db\", mode = \"0440\", owner = \"0:65534\" }}\n\n\
         [services.storage.files]\n\"/etc/rustfs/license\" = {{ secret = \"notes/missing\" }}\n"
    )
}

/// ADR-0057 §10: the overview lists each file's path, mode, owner and size or secret name,
/// and never its content.
#[tokio::test]
async fn the_overview_lists_config_files_without_their_content() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    // No files, no card.
    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    assert!(!html.contains(r#"id="files""#), "{html}");
    assert!(!html.contains("config file"), "{html}");

    app.stacks.stacks.lock().unwrap()[0].revision = revision("notes", 4, &notes_with_files());
    let response = app.get("/stacks/notes", Some(&browser.cookie)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = body(response).await;
    assert!(
        html.contains(
            r#"<h2 id="files-title">Config files <span class="card-count">· 3</span></h2>"#
        ),
        "{html}"
    );
    // The service rows point at the card.
    assert!(
        html.contains(r##"<a class="service-deps" href="#files">2 config files</a>"##),
        "{html}"
    );
    assert!(
        html.contains(r##"<a class="service-deps" href="#files">1 config file</a>"##),
        "{html}"
    );
    let card = &html[html.find(r#"id="files""#).unwrap()..];
    let card = &card[..card.find("</section>").unwrap()];
    let cells: Vec<&str> = card
        .split("<tr>")
        .skip(2)
        .map(|row| row.split("</tr>").next().unwrap().trim())
        .collect();
    assert_eq!(cells.len(), 3, "{card}");
    // Inline: the defaults resolved, and the size.
    for part in [
        r#"<span class="mono">api</span>"#,
        r#"<code class="wrap">/etc/notes/config.yml</code>"#,
        r#"<td class="mono nowrap">0444</td>"#,
        r#"<td class="mono nowrap">0:0</td>"#,
        r#"<span class="tag tag-neutral">inline</span> <span class="muted nowrap">38 B</span>"#,
    ] {
        assert!(cells[0].contains(part), "{part} in {}", cells[0]);
    }
    // A secret that is set: its name, linked to where it is replaced.
    for part in [
        r#"<code class="wrap">/run/secrets/db.json</code>"#,
        r#"<td class="mono nowrap">0440</td>"#,
        r#"<td class="mono nowrap">0:65534</td>"#,
        r#"<a href="/stacks/notes/environment"><code class="env-secret">notes/db</code></a>"#,
    ] {
        assert!(cells[1].contains(part), "{part} in {}", cells[1]);
    }
    assert!(!cells[1].contains("not set"), "{}", cells[1]);
    // One that is not: marked like in the environment tab, owned by the container's user.
    for part in [
        r#"<span class="mono">storage</span>"#,
        r#"<td class="mono nowrap">0400</td>"#,
        r#"<td class="mono nowrap">container user</td>"#,
        r#"<code class="env-secret">notes/missing</code></a> <span class="pill pill-warn""#,
        "not set",
    ] {
        assert!(cells[2].contains(part), "{part} in {}", cells[2]);
    }
    // Neither inline nor secret content is on the page.
    assert!(!html.contains("inline-hunter2"), "{html}");
    assert!(!html.contains("listen: 8080"), "{html}");
}

/// The plan says which file makes a service redeploy.
#[tokio::test]
async fn the_preview_names_the_files_that_redeploy_a_service() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    app.stacks.stacks.lock().unwrap()[0].revision = revision("notes", 4, &notes_with_files());
    *app.stacks.changed.lock().unwrap() = vec!["api".into(), "storage".into()];

    let preview = |toml: String| {
        let (app, browser) = (&app, &browser);
        async move {
            let response = app
                .send(post(
                    "/apply/preview",
                    browser,
                    FORM,
                    encoded(&[("toml", &toml)]),
                ))
                .await;
            assert_eq!(response.status(), StatusCode::OK);
            body(response).await
        }
    };
    let changed = notes_with_files()
        .replace("listen: 8080", "listen: 9090")
        .replace(
            "secret = \"notes/missing\"",
            "secret = \"notes/missing\", mode = \"0444\"",
        );
    let html = preview(changed).await;
    assert!(
        html.contains(
            r#"redeploy <strong>api</strong> <span class="plan-note">file /etc/notes/config.yml changed</span>"#
        ),
        "{html}"
    );
    assert!(
        html.contains(
            r#"redeploy <strong>storage</strong> <span class="plan-note">file /etc/rustfs/license changed</span>"#
        ),
        "{html}"
    );

    // Added and removed files are named too; a service redeployed for another reason says
    // nothing about files.
    let changed = notes_with_files()
        .replace("\"/run/secrets/db.json\"", "\"/run/secrets/database.json\"")
        .replace("RUSTFS_ADDRESS = \":9000\"", "RUSTFS_ADDRESS = \":9001\"");
    let html = preview(changed).await;
    assert!(
        html.contains(
            r#"redeploy <strong>api</strong> <span class="plan-note">files /run/secrets/db.json removed, /run/secrets/database.json added</span>"#
        ),
        "{html}"
    );
    assert!(
        html.contains(r#"redeploy <strong>storage</strong></span>"#),
        "{html}"
    );
    // The diff and the confirm form carry the file, like any stack file text, but the plan
    // never quotes content.
    let plan = &html[..html.find("</ol>").unwrap()];
    assert!(!plan.contains("inline-hunter2"), "{plan}");
}

/// ADR-0059: each service row shows its limits and runtime options from the committed
/// revision, sizes as `ByteSize` writes them; a crash loop names its last exit, OOM included.
#[tokio::test]
async fn the_overview_shows_limits_options_and_the_last_exit_of_a_crash_loop() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    assert!(!html.contains("runtime options"), "{html}");
    assert!(!html.contains("resource limits"), "{html}");

    let committed = NOTES.replace(
        "[services.storage]\n",
        "[services.storage]\nshm_size = \"256MiB\"\ninit = true\n\
         tmpfs = { \"/tmp\" = \"64MiB\", \"/run\" = \"1024KiB\" }\n\
         limits = { memory = \"512MiB\", pids = 256, cpus = 1.5 }\n",
    );
    {
        let mut stacks = app.stacks.stacks.lock().unwrap();
        let notes = &mut stacks[0];
        // The active revision raises the limit; the committed one is in effect.
        notes.revision = revision("notes", 3, &committed.replace("512MiB", "1GiB"));
        notes.committed = Some(revision("notes", 2, &committed));
        let api = &mut notes.services[0];
        api.restarts = RestartStats {
            restarts: 6,
            crash_looping: true,
            last_exit: Some(crate::orchestrator::ExitReason::OomKilled(
                crate::orchestrator::MemoryLimit(Some(crate::stack::ByteSize::mebibytes(64))),
            )),
        };
    }
    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    assert!(
        html.contains(r#"<span class="service-deps" title="resource limits"><span class="visually-hidden">limits </span>memory 512MiB · pids 256 · cpus 1.5</span>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<span class="service-deps" title="runtime options"><span class="visually-hidden">runtime options </span>shm_size 256MiB · tmpfs /run 1MiB, /tmp 64MiB · init</span>"#),
        "{html}"
    );
    assert_eq!(
        html.matches("resource limits").count(),
        1,
        "api sets none: {html}"
    );
    assert!(
        html.contains("restarted 6 times; last: OOM-killed (limit 64MiB)"),
        "{html}"
    );
}

/// The logs tab over a seeded log store (ADR-0067, ADR-0068).
mod stored_logs {
    use std::time::Duration;

    use super::*;
    use crate::store::{Level, LogBatch, LogRecord, Stream};

    fn record(ago_secs: u64, service: &str, generation: Option<u32>, message: &str) -> LogRecord {
        LogRecord {
            time: Timestamp::now() - Duration::from_secs(ago_secs),
            stack: Some("notes".into()),
            service: service.into(),
            generation,
            stream: Stream::Stdout,
            level: None,
            message: message.into(),
            fields: None,
            cut: false,
            marker: false,
            trace_id: None,
            span_id: None,
            received: None,
        }
    }

    async fn seed(app: &TestApp, records: Vec<LogRecord>) {
        app.logs
            .append(&LogBatch {
                records,
                ..LogBatch::default()
            })
            .await
            .unwrap();
    }

    /// The text of the rows, in page order.
    fn messages(html: &str) -> Vec<String> {
        html.split(r#"<span class="log-msg">"#)
            .skip(1)
            .map(|rest| {
                // A row ends with its TRACE cell, its item, or the summary of a record with
                // fields.
                let text = rest
                    .split(r#"</span><span class="log-trace"#)
                    .next()
                    .unwrap()
                    .split("</span></li>")
                    .next()
                    .unwrap()
                    .split("</span></summary>")
                    .next()
                    .unwrap();
                text.replace(r#"<span class="visually-hidden">stderr: </span>"#, "")
            })
            .collect()
    }

    #[tokio::test]
    async fn the_tab_merges_every_service_oldest_first() {
        let app = TestApp::new().await;
        let browser = app.sign_in().await;
        let mut stderr = record(240, "storage", Some(1), "disk almost full");
        stderr.stream = Stream::Stderr;
        let mut json = record(180, "api", Some(2), "request failed");
        json.level = Some(Level::Error);
        let mut own = record(120, "hoster", Some(2), "health check failed");
        own.stream = Stream::Hoster;
        own.level = Some(Level::Warn);
        let mut marker = record(60, "api", Some(2), "dropped 40 lines: rate cap");
        marker.marker = true;
        let mut other = record(30, "web", Some(1), "not ours");
        other.stack = Some("blog".into());
        seed(
            &app,
            vec![
                record(300, "api", Some(1), "Listening on :8080"),
                json,
                stderr,
                own,
                marker,
                other,
                // Out of the default hour.
                record(7_200, "api", Some(1), "two hours ago"),
            ],
        )
        .await;

        let html = body(app.get("/stacks/notes/logs", Some(&browser.cookie)).await).await;
        assert_eq!(
            messages(&html),
            [
                "Listening on :8080",
                "disk almost full",
                "request failed",
                "health check failed",
                "dropped 40 lines: rate cap",
            ],
            "{html}"
        );
        // Chips: all, the revision's services, hoster's own last.
        assert!(
            html.contains(r#"<a class="log-chip" href="/stacks/notes/logs" aria-current="page"><span class="dot svc-all" aria-hidden="true"></span>all</a>"#),
            "{html}"
        );
        assert!(
            html.contains(r#"<a class="log-chip" href="/stacks/notes/logs?service=storage"><span class="dot svc-1" aria-hidden="true"></span>storage</a>"#),
            "{html}"
        );
        assert!(
            html.contains(r#"<span class="dot svc-hoster" aria-hidden="true"></span>hoster</a>"#),
            "{html}"
        );
        assert!(
            !html.contains(">web</a>"),
            "another stack's service: {html}"
        );
        // api has two generations in the range, so its rows say which.
        assert!(
            html.contains(r#"<span class="log-svc">api <span class="log-gen">g1</span></span>"#),
            "{html}"
        );
        assert!(
            html.contains(r#"<span class="log-svc">storage</span>"#),
            "{html}"
        );
        // A text line has no level; stderr is set apart; levels colour their rows.
        assert!(
            html.contains(r#"<li class="log-record svc-1 log-stderr" title="stderr">"#),
            "{html}"
        );
        assert!(
            html.contains(
                r#"<span class="log-lvl"><span class="visually-hidden">no level</span></span>"#
            ),
            "{html}"
        );
        assert!(
            html.contains(r#"<li class="log-record svc-0 log-error">"#),
            "{html}"
        );
        assert!(
            html.contains(r#"<li class="log-record svc-hoster log-warn">"#),
            "{html}"
        );
        assert!(
            html.contains(r#"<li class="log-record log-marker">"#),
            "{html}"
        );
        assert!(
            html.contains(
                r#"<span class="log-total">4</span> lines shown · 1 errors · 1 warnings"#
            ),
            "{html}"
        );
        // The store reaches back past the hour, so there is no "starts at" notice.
        assert!(!html.contains("log-starts"), "{html}");
        assert!(html.contains(r#"<time datetime=""#), "{html}");
        assert!(!html.contains("style="), "{html}");

        // One service, over a preset; the form keeps the service.
        let html = body(
            app.get(
                "/stacks/notes/logs?service=api&since=24h",
                Some(&browser.cookie),
            )
            .await,
        )
        .await;
        assert_eq!(
            messages(&html),
            [
                "two hours ago",
                "Listening on :8080",
                "request failed",
                "dropped 40 lines: rate cap",
            ],
            "{html}"
        );
        assert!(
            html.contains(r#"<input type="hidden" name="service" value="api">"#),
            "{html}"
        );
        assert!(
            html.contains(r#"<a class="log-preset" href="/stacks/notes/logs?service=api&#38;since=24h" aria-current="true">24h</a>"#),
            "{html}"
        );
        assert!(html.contains(r#"name="since" value="24h""#), "{html}");

        // A since that does not parse is reported, and the hour shown.
        let html = body(
            app.get("/stacks/notes/logs?since=soon", Some(&browser.cookie))
                .await,
        )
        .await;
        assert!(html.contains("flash-error"), "{html}");
        assert!(html.contains("is not a start time"), "{html}");
        assert_eq!(messages(&html).len(), 5, "{html}");
    }

    #[tokio::test]
    async fn level_and_grep_filter_the_tab_and_mark_matches() {
        let app = TestApp::new().await;
        let browser = app.sign_in().await;
        let mut error = record(240, "api", Some(1), "<script>alert(1)</script> &amp; Error");
        error.level = Some(Level::Error);
        let mut warn = record(180, "api", Some(1), "slow response");
        warn.level = Some(Level::Warn);
        let mut info = record(120, "api", Some(1), "GET /api/users 200");
        info.level = Some(Level::Info);
        info.fields = Some(r#"{"user":{"id":42}}"#.into());
        let mut trace = record(90, "api", Some(1), "entering handler");
        trace.level = Some(Level::Trace);
        seed(
            &app,
            vec![
                error,
                warn,
                info,
                trace,
                record(60, "storage", Some(1), "plain text error line"),
            ],
        )
        .await;
        let get = |uri: &'static str| {
            let app = &app;
            let cookie = browser.cookie.clone();
            async move {
                let response = app.get(uri, Some(&cookie)).await;
                assert_eq!(response.status(), StatusCode::OK, "{uri}");
                body(response).await
            }
        };

        // warn+ lists warn and error; the text line is hidden, and the toolbar says so.
        let html = get("/stacks/notes/logs?level=warn").await;
        assert_eq!(
            messages(&html),
            [
                "&#60;script&#62;alert(1)&#60;/script&#62; &#38;amp; Error",
                "slow response"
            ],
            "{html}"
        );
        assert!(
            html.contains(r#"<a class="log-chip" href="/stacks/notes/logs?level=warn" aria-current="page"><span class="dot lvl-warn" aria-hidden="true"></span>warn+</a>"#),
            "{html}"
        );
        assert!(
            html.contains("1 record without a level (a text line) is hidden by the level filter."),
            "{html}"
        );
        assert!(
            html.contains(r#"<input type="hidden" name="level" value="warn">"#),
            "{html}"
        );
        assert_eq!(
            messages(&get("/stacks/notes/logs?level=error").await).len(),
            1
        );
        assert_eq!(
            messages(&get("/stacks/notes/logs?level=debug").await),
            ["entering handler"]
        );
        assert_eq!(messages(&get("/stacks/notes/logs").await).len(), 5);

        // Grep ignores case and is marked in the escaped message, never inside an entity.
        let html = get("/stacks/notes/logs?q=error").await;
        assert_eq!(
            messages(&html),
            [
                "&#60;script&#62;alert(1)&#60;/script&#62; &#38;amp; <mark>Error</mark>",
                "plain text <mark>error</mark> line"
            ],
            "{html}"
        );
        assert!(!html.contains("<script>"), "{html}");
        let html = get("/stacks/notes/logs?q=amp").await;
        assert!(html.contains("&#38;<mark>amp</mark>; Error"), "{html}");
        // Fields match too; the message has nothing to mark.
        assert_eq!(
            messages(&get("/stacks/notes/logs?q=user.id%3D42").await),
            ["GET /api/users 200"]
        );
        // A regular expression, combined with a level and a service.
        let html =
            get("/stacks/notes/logs?q=%5E%28GET%7Cslow%29&regex=on&level=warn&service=api").await;
        assert_eq!(messages(&html), ["<mark>slow</mark> response"], "{html}");
        assert!(
            html.contains(r#"name="regex" value="on" checked"#),
            "{html}"
        );
        assert!(
            html.contains(
                r#"href="/stacks/notes/logs?level=warn&#38;q=%5E%28GET%7Cslow%29&#38;regex=on""#
            ),
            "the all chip keeps the filters: {html}"
        );

        // An invalid pattern is shown beside the field, with no records; never a 500.
        let html = get("/stacks/notes/logs?q=%28unclosed&regex=on").await;
        assert!(messages(&html).is_empty(), "{html}");
        assert!(html.contains(r#"aria-invalid="true""#), "{html}");
        assert!(
            html.contains(
                r#"<span class="field-error" id="log-grep-error">invalid regular expression"#
            ),
            "{html}"
        );
        assert!(!html.contains("No records"), "{html}");

        // No match: the empty state names the filters and clears them.
        let html = get("/stacks/notes/logs?q=nothing&level=error&service=api").await;
        assert!(
            html.contains(r#"No records match level error and grep “nothing” in this range. <a href="/stacks/notes/logs?service=api">clear filters</a>"#),
            "{html}"
        );
        assert!(!html.contains("style="), "{html}");
    }

    #[tokio::test]
    async fn records_with_fields_open_on_them_and_a_value_filters_the_tab() {
        let app = TestApp::new().await;
        let browser = app.sign_in().await;
        let mut first = record(240, "api", Some(1), "GET /notes");
        first.level = Some(Level::Info);
        first.fields = Some(
            r#"{"target":"notes::http","span":{"request_id":"r-1"},"<odd key>":"<b>&</b>"}"#.into(),
        );
        let mut second = record(180, "api", Some(1), "query took 3ms");
        second.level = Some(Level::Debug);
        second.fields = Some(r#"{"target":"notes::db","span":{"request_id":"r-1"}}"#.into());
        let mut other = record(120, "api", Some(1), "GET /other");
        other.fields = Some(r#"{"target":"notes::http","span":{"request_id":"r-2"}}"#.into());
        seed(
            &app,
            vec![
                first,
                second,
                other,
                record(60, "web", Some(1), "plain text"),
            ],
        )
        .await;
        let get = |uri: &'static str| {
            let app = &app;
            let cookie = browser.cookie.clone();
            async move {
                let response = app.get(uri, Some(&cookie)).await;
                assert_eq!(response.status(), StatusCode::OK, "{uri}");
                body(response).await
            }
        };

        let html = get("/stacks/notes/logs").await;
        assert_eq!(html.matches("<details>").count(), 3, "{html}");
        // The target is in the row; the text line has no expander.
        assert!(
            html.contains(r#"<span class="log-msg"><span class="log-target">notes::http</span> GET /notes</span><span class="log-trace log-trace-none"><span aria-hidden="true">—</span><span class="visually-hidden">no trace</span></span></summary>"#),
            "{html}"
        );
        assert!(
            html.contains(r#"<span class="log-msg">plain text</span><span class="log-trace log-trace-none"><span aria-hidden="true">—</span><span class="visually-hidden">no trace</span></span></li>"#),
            "{html}"
        );
        // Keys and values escaped, in the text and in the links.
        assert!(
            html.contains(r#"<dt>&#60;odd key&#62;</dt><dd><a href="/stacks/notes/logs?field=%3Codd+key%3E%3D%3Cb%3E%26%3C%2Fb%3E" title="Only records with this value">&#60;b&#62;&#38;&#60;/b&#62;</a></dd>"#),
            "{html}"
        );
        assert!(!html.contains("<b>"), "{html}");
        assert!(!html.contains("style="), "{html}");
        let link = r#"href="/stacks/notes/logs?field=span.request_id%3Dr-1""#;
        assert!(html.contains(link), "{html}");

        // Following a value: every line of that request, and a chip that removes the filter.
        let html = get("/stacks/notes/logs?field=span.request_id%3Dr-1").await;
        assert_eq!(
            messages(&html),
            [
                r#"<span class="log-target">notes::http</span> GET /notes"#,
                r#"<span class="log-target">notes::db</span> query took 3ms"#,
            ],
            "{html}"
        );
        assert!(
            html.contains(r#"<a class="log-chip log-field-chip" href="/stacks/notes/logs" title="Remove this filter">span.request_id=r-1 <span aria-hidden="true">×</span>"#),
            "{html}"
        );
        assert!(
            html.contains(r#"<input type="hidden" name="field" value="span.request_id=r-1">"#),
            "{html}"
        );
        assert!(
            html.contains(r#"hx-sse:connect="/stacks/notes/logs/stream?field=span.request_id%3Dr-1&#38;from=2""#),
            "{html}"
        );
        // Several filters must all match; a level combines with them.
        let html =
            get("/stacks/notes/logs?field=span.request_id%3Dr-1&field=target%3Dnotes%3A%3Adb")
                .await;
        assert_eq!(messages(&html).len(), 1, "{html}");
        assert_eq!(
            messages(&get("/stacks/notes/logs?field=target%3Dnotes%3A%3Ahttp&level=info").await)
                .len(),
            1
        );
        // No match: the empty state names it.
        let html = get("/stacks/notes/logs?field=span.request_id%3Dr-9").await;
        assert!(
            html.contains(r#"No records match field span.request_id=r-9 in this range. <a href="/stacks/notes/logs">clear filters</a>"#),
            "{html}"
        );
        // Grep in the fields opens the record and marks the value.
        let html = get("/stacks/notes/logs?q=r-2").await;
        assert!(html.contains("<details open>"), "{html}");
        assert!(html.contains("<mark>r-2</mark></a></dd>"), "{html}");
    }

    #[tokio::test]
    async fn a_young_store_says_from_when_its_data_starts() {
        let app = TestApp::new().await;
        let browser = app.sign_in().await;
        seed(&app, vec![record(600, "api", Some(1), "first line")]).await;
        let html = body(app.get("/stacks/notes/logs", Some(&browser.cookie)).await).await;
        assert!(
            html.contains(
                r#"<p class="log-starts">The log store&#39;s records start at <time datetime=""#
            ) || html.contains(
                r#"<p class="log-starts">The log store's records start at <time datetime=""#
            ),
            "{html}"
        );
        // A service without records in the range is shown empty, not as an error.
        let html = body(
            app.get("/stacks/notes/logs?service=storage", Some(&browser.cookie))
                .await,
        )
        .await;
        assert!(html.contains("No records in this range"), "{html}");
        assert!(html.contains("log-starts"), "{html}");
    }

    #[tokio::test]
    async fn pages_go_back_by_record_key_through_equal_times() {
        let app = TestApp::new().await;
        let browser = app.sign_in().await;
        let extra = 5;
        let total = crate::web::logs::LogsView::PAGE_SIZE as usize + extra;
        let records = (0..total)
            .map(|n| {
                let mut r = record(60, "api", Some(1), &format!("line {n}"));
                // Every record in the same millisecond: only the id orders them.
                r.time =
                    Timestamp::from_millis(Timestamp::now().as_millis() / 1000 * 1000 - 60_000);
                r
            })
            .collect();
        seed(&app, records).await;

        // Following hides "older"; switched off, the newest page links it.
        let html = body(app.get("/stacks/notes/logs", Some(&browser.cookie)).await).await;
        assert!(!html.contains(">older</a>"), "{html}");
        let html = body(
            app.get("/stacks/notes/logs?follow=off", Some(&browser.cookie))
                .await,
        )
        .await;
        let newest = messages(&html);
        assert_eq!(newest.len(), total - extra);
        assert_eq!(newest[0], format!("line {extra}"));
        assert_eq!(newest.last().unwrap(), &format!("line {}", total - 1));
        assert!(!html.contains(">newer</a>"), "{html}");
        assert!(!html.contains(">newest</a>"), "{html}");
        let older = html
            .split(r#"<p class="log-pages"><a href=""#)
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("an older link")
            .replace("&#38;", "&");
        assert!(
            older.starts_with("/stacks/notes/logs?follow=off&before="),
            "{older}"
        );

        let html = body(app.get(&older, Some(&browser.cookie)).await).await;
        let page = messages(&html);
        assert_eq!(
            page,
            (0..extra).map(|n| format!("line {n}")).collect::<Vec<_>>()
        );
        assert!(!html.contains(">older</a>"), "{html}");
        assert!(
            html.contains(r#"<a href="/stacks/notes/logs">newest</a>"#),
            "{html}"
        );
        let newer = html
            .split(r#"<p class="log-pages"><a href=""#)
            .last()
            .and_then(|rest| rest.split('"').next())
            .unwrap()
            .replace("&#38;", "&");
        assert!(newer.starts_with("/stacks/notes/logs?after="), "{newer}");
        let html = body(app.get(&newer, Some(&browser.cookie)).await).await;
        assert_eq!(messages(&html)[0], format!("line {extra}"));
    }

    #[tokio::test]
    async fn an_unreadable_store_leaves_the_live_logs() {
        let app = TestApp::new().await;
        let browser = app.sign_in().await;
        start_container(&app, "notes", "api", 2, &[], Duration::from_secs(60)).await;
        app.logs.close().await;
        let response = app.get("/stacks/notes/logs", Some(&browser.cookie)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = body(response).await;
        assert!(html.contains("Cannot read the log store"), "{html}");
        assert!(
            html.contains("The live logs linked above are read straight from podman."),
            "{html}"
        );
        assert!(
            html.contains(r#"href="/containers/hoster-notes-api-g2/logs""#),
            "{html}"
        );
        assert!(!html.contains("No records in this range"), "{html}");
    }

    #[tokio::test]
    async fn a_removed_stack_with_records_is_not_found() {
        let app = TestApp::new().await;
        let browser = app.sign_in().await;
        let mut gone = record(60, "web", Some(1), "still stored");
        gone.stack = Some("gone".into());
        seed(&app, vec![gone]).await;
        let response = app.get("/stacks/gone/logs", Some(&browser.cookie)).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    /// The `access` source (task bq6): the proxy's request rows of the stack.
    mod access_source {
        use std::net::IpAddr;

        use super::*;
        use crate::store::{LogHead, RequestId, RequestRow};

        pub(in crate::web::stacks::tests) fn request(
            ago_secs: u64,
            service: &str,
            path: &str,
            status: u16,
        ) -> RequestRow {
            RequestRow {
                time: Timestamp::now() - Duration::from_secs(ago_secs),
                host: "notes.example.com".into(),
                prefix: "/".into(),
                stack: "notes".into(),
                service: service.into(),
                method: "GET".into(),
                path: path.into(),
                status,
                to_header: Some(Duration::from_millis(4)),
                total: Duration::from_millis(12),
                bytes: 2048,
                client: IpAddr::from([203, 0, 113, 7]),
                upstream_failed: false,
                request_id: RequestId::from([ago_secs as u8; 16]),
                server_span: None,
                client_span: None,
                upstream_start: None,
            }
        }

        /// Appends `requests` as the recorder would, and announces the commit.
        pub(in crate::web::stacks::tests) async fn commit(
            app: &TestApp,
            requests: Vec<RequestRow>,
        ) -> LogHead {
            let head = app
                .logs
                .append(&LogBatch {
                    requests,
                    ..LogBatch::default()
                })
                .await
                .unwrap();
            app.log_head.send_replace(head);
            head
        }

        /// The paths of the request rows, in page order, as the closed rows show them.
        pub(in crate::web::stacks::tests) fn paths(html: &str) -> Vec<String> {
            html.split(r#"<span class="log-msg req-path">"#)
                .skip(1)
                .map(|rest| {
                    let cell = rest.split(r#"<span class="req-status"#).next().unwrap();
                    cell.trim_end().strip_suffix("</span>").unwrap().to_owned()
                })
                .collect()
        }

        /// notes: `web` and `api` over the last minute, a slow failed `POST`, a hostile path, a
        /// long one; blog's request and one two hours ago are not shown.
        async fn seed(app: &TestApp) {
            let mut failed = request(40, "api", "/api/users", 502);
            failed.method = "POST".into();
            failed.total = Duration::from_millis(1_500);
            failed.to_header = None;
            failed.upstream_failed = true;
            failed.bytes = 0;
            let mut other = request(35, "app", "/posts", 200);
            other.stack = "blog".into();
            let mut long = request(20, "web", &format!("/{}", "a".repeat(300)), 200);
            long.client = "2001:db8::7".parse().unwrap();
            commit(
                app,
                vec![
                    request(7_200, "web", "/old", 200),
                    request(50, "web", "/", 200),
                    failed,
                    other,
                    request(30, "web", r#"/missing"><script>x</script>"#, 404),
                    long,
                ],
            )
            .await;
        }

        #[tokio::test]
        async fn the_access_source_lists_the_stacks_requests() {
            let app = TestApp::new().await;
            let browser = app.sign_in().await;
            seed(&app).await;
            let get = async |path: &str| body(app.get(path, Some(&browser.cookie)).await).await;

            let html = get("/stacks/notes/logs?source=access").await;
            let long = format!("/{}", "a".repeat(159));
            assert_eq!(
                paths(&html),
                [
                    "/",
                    "/api/users",
                    "/missing&#34;&#62;&#60;script&#62;x&#60;/script&#62;",
                    &format!(
                        r#"{long}<span class="log-cut" title="The path is longer; open the row for all of it.">…</span>"#
                    ),
                ],
                "{html}"
            );
            assert!(!html.contains("<script>x"), "{html}");
            // The failed POST: method, toned status, duration, bytes and client.
            assert!(
                html.contains(r#"<span class="req-method">POST</span>"#),
                "{html}"
            );
            assert!(
                html.contains(r#"<span class="req-status req-5xx">502</span>"#),
                "{html}"
            );
            assert!(
                html.contains(r#"<span class="req-status req-4xx">404</span>"#),
                "{html}"
            );
            assert!(
                html.contains(r#"<span class="req-num" title="Total duration">1.5 s</span>"#),
                "{html}"
            );
            assert!(
                html.contains(r#"<span class="req-num" title="Response bytes">2.0 KiB</span>"#),
                "{html}"
            );
            assert!(
                html.contains(r#"<span class="req-client" title="203.0.113.7">203.0.113.7</span>"#),
                "{html}"
            );
            assert!(html.contains(">2001:db8::7</span>"), "{html}");
            // Opened: host, route, the whole path, to header, upstream and the request id,
            // which links the containers' records that mention it.
            assert!(
                html.contains("<dt>host</dt><dd>notes.example.com</dd>"),
                "{html}"
            );
            assert!(html.contains("<dt>route</dt><dd>/</dd>"), "{html}");
            assert!(
                html.contains(&format!("<dt>path</dt><dd>/{}</dd>", "a".repeat(300))),
                "{html}"
            );
            assert!(html.contains("<dt>to header</dt><dd>-</dd>"), "{html}");
            assert!(
                html.contains(r#"<dt>upstream</dt><dd><span class="req-5xx">failed</span></dd>"#),
                "{html}"
            );
            let id = RequestId::from([40; 16]).to_string();
            assert!(
                html.contains(&format!(
                    r#"<a href="/stacks/notes/logs?q={id}" title="The containers' records that mention this id">{id}</a>"#
                )),
                "{html}"
            );
            // The switch, the toolbar of the source, and no levels, fields or live logs.
            assert!(
                html.contains(
                    r#"<a href="/stacks/notes/logs?source=access" aria-current="page">access</a>"#
                ),
                "{html}"
            );
            assert!(!html.contains(r#"aria-label="Levels""#), "{html}");
            assert!(!html.contains("Live container logs"), "{html}");
            assert!(
                html.contains(r#"aria-label="Grep: text in the path""#),
                "{html}"
            );
            assert!(
                html.contains(r#"<input type="text" name="slower" value="""#),
                "{html}"
            );
            assert!(
                html.contains(r#"<a class="log-chip" href="/stacks/notes/logs?source=access&#38;status=5xx"><span class="dot req-5xx" aria-hidden="true"></span>5xx</a>"#),
                "{html}"
            );
            // The footer: the range's requests, 4xx and 5xx.
            assert!(
                html.contains(r#"<span class="log-total">4</span> requests shown · 4 in the range: <span class="req-4xx">1 4xx</span> · <span class="req-5xx">1 5xx</span>"#),
                "{html}"
            );
            // Following from the newest row committed.
            assert!(
                html.contains("hx-sse:connect=\"/stacks/notes/logs/stream?source=access&#38;from="),
                "{html}"
            );
            let from = html
                .split("stream?source=access&#38;from=")
                .nth(1)
                .and_then(|rest| rest.split('"').next())
                .unwrap();
            // Past the newest row committed (blog's and the old one included): by id.
            assert!(from.ends_with(".6"), "{from}");
            // The download offers the requests.
            assert!(
                html.contains(
                    r#"href="/stacks/notes/logs/download?source=access&#38;format=jsonl""#
                ),
                "{html}"
            );
            // The containers' switch keeps nothing of the source's own options.
            let html =
                get("/stacks/notes/logs?source=access&status=5xx&slower=1s&service=api").await;
            assert!(
                html.contains(r#"<a href="/stacks/notes/logs?service=api">containers</a>"#),
                "{html}"
            );
        }

        #[tokio::test]
        async fn a_request_with_trace_context_links_its_trace_and_an_older_one_does_not() {
            use crate::store::SpanId;
            let app = TestApp::new().await;
            let browser = app.sign_in().await;
            let mut traced = request(20, "web", "/traced", 200);
            traced.server_span = Some(SpanId::from([0x5e; 8]));
            traced.client_span = Some(SpanId::from([0x5f; 8]));
            commit(&app, vec![request(30, "web", "/untraced", 200), traced]).await;
            let get = async |path: &str| body(app.get(path, Some(&browser.cookie)).await).await;

            let html = get("/stacks/notes/logs?source=access").await;
            assert_eq!(paths(&html), ["/untraced", "/traced"], "{html}");
            assert!(
                html.contains(r#"class="log log-records log-traces""#),
                "{html}"
            );
            // The trace id is the request id; the link opens it at the proxy's server span.
            let id = RequestId::from([20; 16]).to_string();
            let href = format!(
                "/telemetry/traces?trace={id}&#38;span={}",
                SpanId::from([0x5e; 8])
            );
            assert!(
                html.contains(&format!(
                    r#"<span class="log-trace"><a href="{href}" title="Trace {id} in the Traces tab">14141414<span aria-hidden="true"> →</span></a></span></summary>"#
                )),
                "{html}"
            );
            assert!(
                html.contains(&format!(
                    r#"<dt>trace</dt><dd><a href="{href}" title="The request's trace in the Traces tab">{id}</a></dd>"#
                )),
                "{html}"
            );
            // A row from before trace context has no link.
            assert_eq!(html.matches("<dt>trace</dt>").count(), 1, "{html}");
            assert!(
                html.contains(r#"<span class="log-trace log-trace-none"><span aria-hidden="true">—</span><span class="visually-hidden">no trace</span></span></summary>"#),
                "{html}"
            );

            // The trace filter is the records': the access log ignores it, range included.
            let html = get(&format!("/stacks/notes/logs?source=access&trace={id}")).await;
            assert_eq!(paths(&html), ["/untraced", "/traced"], "{html}");
            assert!(!html.contains("trace_id ="), "{html}");
            assert!(
                html.contains(r#"href="/stacks/notes/logs?source=access&#38;since=1h" aria-current="true">1h</a>"#),
                "{html}"
            );
        }

        #[tokio::test]
        async fn the_access_filters_narrow_the_rows() {
            let app = TestApp::new().await;
            let browser = app.sign_in().await;
            seed(&app).await;
            let get = async |path: &str| body(app.get(path, Some(&browser.cookie)).await).await;
            let base = "/stacks/notes/logs?source=access";

            let html = get(&format!("{base}&service=api")).await;
            assert_eq!(paths(&html), ["/api/users"], "{html}");
            // The footer counts the service picked.
            assert!(html.contains("1 in the range of this service: "), "{html}");
            let html = get(&format!("{base}&status=4xx")).await;
            assert_eq!(paths(&html).len(), 1, "{html}");
            let html = get(&format!("{base}&status=200")).await;
            assert_eq!(paths(&html).len(), 2, "{html}");
            // A single code gets a chip of its own.
            assert!(
                html.contains(r#"href="/stacks/notes/logs?source=access&#38;status=200" aria-current="page"><span class="dot req-2xx" aria-hidden="true"></span>200</a>"#),
                "{html}"
            );
            let html = get(&format!("{base}&slower=1s")).await;
            assert_eq!(paths(&html), ["/api/users"], "{html}");
            let html = get(&format!("{base}&q=USERS")).await;
            assert_eq!(paths(&html), ["/api/<mark>users</mark>"], "{html}");

            // Nothing left: what filtered, and the view without them.
            let html = get(&format!("{base}&status=5xx&slower=2s")).await;
            assert!(
                html.contains(r#"No records match status 5xx and slower than 2s in this range. <a href="/stacks/notes/logs?source=access">clear filters</a>"#),
                "{html}"
            );
            // An empty range.
            let html = get(&format!("{base}&since=5s")).await;
            assert!(
                html.contains(r#"No requests to the stack&#39;s routes in this range. <a href="/stacks/notes">overview</a>"#),
                "{html}"
            );
            // Options that do not parse are dropped, and said.
            let html = get(&format!("{base}&status=teapot&slower=soon")).await;
            assert_eq!(paths(&html).len(), 4, "{html}");
            assert!(html.contains("`teapot` is not a status filter"), "{html}");
            // Level and field filters are not the access log's.
            let html = get(&format!("{base}&level=error&field=a%3Db")).await;
            assert_eq!(paths(&html).len(), 4, "{html}");
            assert!(!html.contains("level=error"), "{html}");
        }

        #[tokio::test]
        async fn access_pages_go_back_by_key() {
            let app = TestApp::new().await;
            let browser = app.sign_in().await;
            commit(
                &app,
                (0..250)
                    .map(|i| request(1_000 - i, "web", &format!("/{i}"), 200))
                    .collect(),
            )
            .await;
            let html = body(
                app.get(
                    "/stacks/notes/logs?source=access&follow=off",
                    Some(&browser.cookie),
                )
                .await,
            )
            .await;
            let shown = paths(&html);
            assert_eq!(shown.len(), 200, "{html}");
            assert_eq!(shown[0], "/50");
            let older = html
                .split(r#"<a href=""#)
                .find(|rest| rest.contains("before="))
                .and_then(|rest| rest.split('"').next())
                .unwrap_or_else(|| panic!("{html}"))
                .replace("&#38;", "&");
            let html = body(app.get(&older, Some(&browser.cookie)).await).await;
            let shown = paths(&html);
            assert_eq!(shown.len(), 50, "{html}");
            assert_eq!(shown[0], "/0");
        }

        #[tokio::test]
        async fn the_access_log_downloads_as_text_and_json_lines() {
            let app = TestApp::new().await;
            let browser = app.sign_in().await;
            seed(&app).await;
            let response = app
                .get(
                    "/stacks/notes/logs/download?source=access&status=5xx",
                    Some(&browser.cookie),
                )
                .await;
            assert_eq!(response.status(), StatusCode::OK);
            let disposition = response.headers()[axum::http::header::CONTENT_DISPOSITION]
                .to_str()
                .unwrap()
                .to_owned();
            assert!(disposition.contains("notes-access-"), "{disposition}");
            let text = body(response).await;
            let id = RequestId::from([40; 16]);
            assert_eq!(text.lines().count(), 1, "{text}");
            assert!(text.starts_with("203.0.113.7 - - ["), "{text}");
            assert!(
                text.ends_with(&format!(
                    "] \"POST /api/users\" 502 0 notes.example.com api 1500ms {id}\n"
                )),
                "{text}"
            );

            let text = body(
                app.get(
                    "/stacks/notes/logs/download?source=access&format=jsonl",
                    Some(&browser.cookie),
                )
                .await,
            )
            .await;
            assert_eq!(text.lines().count(), 4, "{text}");
            let hostile: serde_json::Value =
                serde_json::from_str(text.lines().nth(2).unwrap()).unwrap();
            assert_eq!(hostile["path"], r#"/missing"><script>x</script>"#);
            assert_eq!(hostile["status"], 404);
            assert_eq!(hostile["to_header_ms"], 4);
            assert_eq!(hostile["client"], "203.0.113.7");

            // The text line escapes what would break it.
            let text = body(
                app.get(
                    "/stacks/notes/logs/download?source=access&status=404",
                    Some(&browser.cookie),
                )
                .await,
            )
            .await;
            assert!(
                text.contains(r#""GET /missing\"><script>x</script>" 404"#),
                "{text}"
            );
        }
    }

    /// The download of the tab's records (task gz9).
    mod download {
        use axum::http::header;

        use super::*;
        use crate::web::logs::LogDownload;

        fn header_of(response: &Response, name: header::HeaderName) -> String {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned()
        }

        #[tokio::test]
        async fn the_tabs_filters_select_the_file_in_either_format() {
            let app = TestApp::new().await;
            let browser = app.sign_in().await;
            let mut error = record(240, "api", Some(2), "request failed\nat line 3");
            error.level = Some(Level::Error);
            error.fields = Some(r#"{"span":{"request_id":"r-1"}}"#.into());
            let mut other = record(30, "web", Some(1), "not ours");
            other.stack = Some("blog".into());
            seed(
                &app,
                vec![
                    record(300, "api", Some(1), "Listening on :8080"),
                    error,
                    record(120, "storage", None, "disk almost full"),
                    other,
                    record(7_200, "api", Some(1), "two hours ago"),
                ],
            )
            .await;

            // Text, by default: the whole hour, oldest first, a line break escaped.
            let response = app
                .get("/stacks/notes/logs/download", Some(&browser.cookie))
                .await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                header_of(&response, header::CONTENT_TYPE),
                "text/plain; charset=utf-8"
            );
            let disposition = header_of(&response, header::CONTENT_DISPOSITION);
            assert!(
                disposition.starts_with(r#"attachment; filename="notes-"#)
                    && disposition.ends_with(r#"Z-1h.log""#),
                "{disposition}"
            );
            let text = body(response).await;
            let lines: Vec<&str> = text.lines().collect();
            assert_eq!(lines.len(), 3, "{text}");
            assert!(lines[0].ends_with(" api - Listening on :8080"), "{text}");
            assert!(
                lines[1].ends_with(r" api error request failed\nat line 3"),
                "{text}"
            );
            assert!(lines[2].ends_with(" storage - disk almost full"), "{text}");
            assert!(lines[0].starts_with("20") && lines[0].as_bytes()[23] == b'Z');

            // The tab's filters apply, a range and a field filter among them; JSON lines.
            let response = app
                .get(
                    "/stacks/notes/logs/download?since=24h&field=span.request_id%3Dr-1&format=jsonl",
                    Some(&browser.cookie),
                )
                .await;
            assert_eq!(response.status(), StatusCode::OK);
            assert!(
                header_of(&response, header::CONTENT_DISPOSITION).ends_with(r#"Z-1d.jsonl""#),
                "{:?}",
                response.headers()
            );
            let text = body(response).await;
            assert_eq!(text.lines().count(), 1, "{text}");
            let value: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
            assert_eq!(value["stack"], "notes");
            assert_eq!(value["service"], "api");
            assert_eq!(value["generation"], 2);
            assert_eq!(value["stream"], "stdout");
            assert_eq!(value["level"], "error");
            assert_eq!(value["message"], "request failed\nat line 3");
            assert_eq!(value["fields"]["span"]["request_id"], "r-1");
            let text = body(
                app.get(
                    "/stacks/notes/logs/download?since=24h&service=api&q=hours",
                    Some(&browser.cookie),
                )
                .await,
            )
            .await;
            assert!(text.ends_with(" api - two hours ago\n"), "{text}");
            assert_eq!(text.lines().count(), 1, "{text}");

            // Nothing matches: an empty file, not an error.
            let response = app
                .get(
                    "/stacks/notes/logs/download?q=nothing",
                    Some(&browser.cookie),
                )
                .await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(body(response).await, "");

            // What the tab says of a bad pattern, as a 400; an unknown format; another
            // source; an unknown stack.
            let response = app
                .get(
                    "/stacks/notes/logs/download?q=%28unclosed&regex=on",
                    Some(&browser.cookie),
                )
                .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert!(
                body(response)
                    .await
                    .starts_with("invalid regular expression")
            );
            for uri in [
                "/stacks/notes/logs/download?format=csv",
                "/stacks/notes/logs/download?source=deploy",
            ] {
                let response = app.get(uri, Some(&browser.cookie)).await;
                assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
            }
            let response = app
                .get("/stacks/gone/logs/download", Some(&browser.cookie))
                .await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            // Signed out: to the sign-in page, like every other page.
            let response = app.get("/stacks/notes/logs/download", None).await;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
        }

        #[tokio::test]
        async fn a_download_spans_pages_and_ends_at_its_cap_with_a_line_saying_so() {
            let app = TestApp::new().await;
            let browser = app.sign_in().await;
            let cap = LogDownload::CAP as usize;
            // More than one page of the store, and more than the cap.
            let extra = 7;
            let total = cap + extra;
            assert!(total > crate::store::LogQuery::MAX_LIMIT as usize);
            let records: Vec<LogRecord> = (0..total)
                .map(|n| record(1_800, "api", Some(1), &format!("line {n}")))
                .collect();
            seed(&app, records).await;

            // Grep matches every record, so each page is filtered in Rust as well.
            for uri in [
                "/stacks/notes/logs/download",
                "/stacks/notes/logs/download?q=line",
            ] {
                let text = body(app.get(uri, Some(&browser.cookie)).await).await;
                let lines: Vec<&str> = text.lines().collect();
                assert_eq!(lines.len(), cap + 1, "{uri}");
                assert!(lines[0].ends_with(" line 0"), "{uri}");
                assert!(
                    lines[cap - 1].ends_with(&format!(" line {}", cap - 1)),
                    "{uri}"
                );
                assert!(
                    lines[cap].starts_with("-- cut: a download holds at most ")
                        && lines[cap].contains(" on are not included"),
                    "{}",
                    lines[cap]
                );
            }
            // Under the cap, every record and no cut line.
            let text = body(
                app.get(
                    "/stacks/notes/logs/download?q=line+1",
                    Some(&browser.cookie),
                )
                .await,
            )
            .await;
            assert!(!text.contains("-- cut"), "{text}");
            assert!(text.lines().count() > 1);
        }

        #[tokio::test]
        async fn the_tab_offers_both_formats_with_its_filters_and_states_the_cap() {
            let app = TestApp::new().await;
            let browser = app.sign_in().await;
            let html = body(
                app.get(
                    "/stacks/notes/logs?level=warn&q=slow&follow=off",
                    Some(&browser.cookie),
                )
                .await,
            )
            .await;
            assert!(
                html.contains(r#"<a class="log-chip" href="/stacks/notes/logs/download?level=warn&#38;q=slow" download>text</a>"#),
                "{html}"
            );
            assert!(
                html.contains(r#"<a class="log-chip" href="/stacks/notes/logs/download?level=warn&#38;q=slow&#38;format=jsonl" download>JSON lines</a>"#),
                "{html}"
            );
            assert!(
                html.contains(&format!(
                    "at most {}</span>",
                    crate::web::ui::Count(u64::from(LogDownload::CAP))
                )),
                "{html}"
            );
            assert!(!html.contains("style="), "{html}");
            // The deploy source has no download.
            let html = body(
                app.get("/stacks/notes/logs?source=deploy", Some(&browser.cookie))
                    .await,
            )
            .await;
            assert!(!html.contains("/logs/download"), "{html}");
        }
    }

    /// The follow stream of the newest page (task gfn).
    mod following {
        use axum::http::header;
        use tokio_util::sync::CancellationToken;

        use super::*;
        use crate::orchestrator::UiEvent;
        use crate::store::{Event, EventId, EventKind, Severity};
        use crate::web::logs::LogFollow;

        /// Appends `records` as the recorder would, and announces the commit.
        async fn commit(app: &TestApp, records: Vec<LogRecord>) {
            let head = app
                .logs
                .append(&LogBatch {
                    records,
                    ..LogBatch::default()
                })
                .await
                .unwrap();
            app.log_head.send_replace(head);
        }

        async fn open(app: &TestApp, browser: &Browser, query: &str) -> Body {
            let response = app
                .get(
                    &format!("/stacks/notes/logs/stream?{query}"),
                    Some(&browser.cookie),
                )
                .await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "text/event-stream"
            );
            response.into_body()
        }

        async fn read_until(stream: &mut Body, text: &mut String, needle: &str) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !text.contains(needle) {
                    let frame = stream
                        .frame()
                        .await
                        .expect("the stream ended early")
                        .unwrap();
                    if let Ok(data) = frame.into_data() {
                        text.push_str(std::str::from_utf8(&data).unwrap());
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("no {needle:?} in {text:?}"));
        }

        /// Reads until the stream ends; the text it sent.
        async fn read_to_end(stream: &mut Body, text: &mut String) {
            read_until(stream, text, "event: end").await;
            let rest = tokio::time::timeout(Duration::from_secs(5), stream.frame())
                .await
                .expect("the stream ends after its end event");
            assert!(rest.is_none(), "{rest:?}");
        }

        /// The messages of the rows in `text`, in order.
        fn rows(text: &str) -> Vec<String> {
            messages(&text.replace("\ndata: ", ""))
        }

        #[tokio::test]
        async fn new_records_follow_the_page_in_order_without_duplicates() {
            let app = TestApp::new().await;
            let browser = app.sign_in().await;
            commit(
                &app,
                vec![
                    record(120, "api", Some(1), "on the page"),
                    record(60, "web", Some(1), "also on the page"),
                ],
            )
            .await;
            let html = body(app.get("/stacks/notes/logs", Some(&browser.cookie)).await).await;
            assert!(
                html.contains(r#"hx-sse:connect="/stacks/notes/logs/stream?from=2""#),
                "{html}"
            );
            assert!(html.contains(r#"<ol id="log-records""#), "{html}");
            assert!(
                html.contains(r#"href="/stacks/notes/logs?follow=off""#),
                "{html}"
            );

            let mut stream = open(&app, &browser, "from=2").await;
            let mut other = record(1, "web", Some(1), "another stack's");
            other.stack = Some("blog".into());
            // Committed late but stamped early: it still follows, by id.
            commit(
                &app,
                vec![
                    record(1, "api", Some(1), "first new"),
                    other,
                    record(200, "web", Some(1), "late"),
                ],
            )
            .await;
            let mut text = String::new();
            read_until(&mut stream, &mut text, "id: 5").await;
            commit(&app, vec![record(0, "api", Some(1), "second new")]).await;
            read_until(&mut stream, &mut text, "id: 6").await;
            assert_eq!(rows(&text), ["late", "first new", "second new"]);
            // Each message trims the list and drops the "no records" notice.
            assert!(
                text.contains(
                    r##"hx-target="#log-records > li:nth-last-child(n+1001)" hx-swap="delete""##
                ),
                "{text}"
            );
            assert!(text.contains(r##"hx-target="#log-empty""##), "{text}");
        }

        #[tokio::test]
        async fn the_stream_applies_the_page_filters() {
            let app = TestApp::new().await;
            let browser = app.sign_in().await;
            let mut stream = open(&app, &browser, "service=api&level=error&q=boom&from=0").await;
            let mut error = record(3, "api", Some(1), "boom: disk full");
            error.level = Some(Level::Error);
            let mut info = record(2, "api", Some(1), "boom but fine");
            info.level = Some(Level::Info);
            let mut other = record(1, "web", Some(1), "boom elsewhere");
            other.level = Some(Level::Error);
            let mut quiet = record(0, "api", Some(1), "disk full again");
            quiet.level = Some(Level::Error);
            commit(&app, vec![error, info, other, quiet]).await;
            let mut marked = record(0, "api", Some(1), "BOOM again");
            marked.level = Some(Level::Error);
            commit(&app, vec![marked]).await;
            let mut text = String::new();
            read_until(&mut stream, &mut text, "id: 5").await;
            assert_eq!(
                rows(&text),
                ["<mark>boom</mark>: disk full", "<mark>BOOM</mark> again"]
            );
        }

        #[tokio::test]
        async fn the_stream_applies_field_filters() {
            let app = TestApp::new().await;
            let browser = app.sign_in().await;
            let mut stream = open(&app, &browser, "field=span.id%3D7&from=0").await;
            let mut wanted = record(2, "api", Some(1), "wanted");
            wanted.fields = Some(r#"{"span":{"id":7}}"#.into());
            let mut other = record(1, "api", Some(1), "other span");
            other.fields = Some(r#"{"span":{"id":8}}"#.into());
            commit(
                &app,
                vec![wanted, other, record(0, "api", Some(1), "no fields")],
            )
            .await;
            let mut last = record(0, "api", Some(1), "wanted again");
            last.fields = Some(r#"{"span":{"id":7}}"#.into());
            commit(&app, vec![last]).await;
            let mut text = String::new();
            read_until(&mut stream, &mut text, "id: 4").await;
            assert_eq!(rows(&text), ["wanted", "wanted again"]);
            // Values in streamed rows link the page, not the stream.
            assert!(
                text.contains(r#"href="/stacks/notes/logs?field=span.id%3D7""#),
                "{text}"
            );
        }

        #[tokio::test]
        async fn a_burst_arrives_in_order_over_several_messages() {
            let app = TestApp::new().await;
            let browser = app.sign_in().await;
            let mut stream = open(&app, &browser, "from=0").await;
            let burst = 2 * LogFollow::CHUNK + 50;
            commit(
                &app,
                (0..burst)
                    .map(|i| record(10, "api", Some(1), &format!("line {i}")))
                    .collect(),
            )
            .await;
            let mut text = String::new();
            read_until(&mut stream, &mut text, &format!("id: {burst}\n")).await;
            let expected: Vec<String> = (0..burst).map(|i| format!("line {i}")).collect();
            assert_eq!(rows(&text), expected);
            assert_eq!(text.matches("\nid: ").count(), 3, "{text}");
        }

        #[tokio::test]
        async fn a_reconnect_resumes_after_the_last_event_id() {
            let app = TestApp::new().await;
            let browser = app.sign_in().await;
            commit(
                &app,
                vec![
                    record(3, "api", Some(1), "seen"),
                    record(2, "api", Some(1), "missed"),
                ],
            )
            .await;
            let request = Request::get("/stacks/notes/logs/stream?from=0")
                .header(header::COOKIE, &browser.cookie)
                .header("last-event-id", "1")
                .body(Body::empty())
                .unwrap();
            let mut stream = app.send(request).await.into_body();
            let mut text = String::new();
            read_until(&mut stream, &mut text, "id: 2").await;
            assert_eq!(rows(&text), ["missed"]);
        }

        #[tokio::test]
        async fn the_stream_holds_nothing_once_the_browser_leaves() {
            let app = TestApp::new().await;
            let browser = app.sign_in().await;
            let idle = app.log_head.receiver_count();
            let mut stream = open(&app, &browser, "from=0").await;
            commit(&app, vec![record(1, "api", Some(1), "one")]).await;
            let mut text = String::new();
            read_until(&mut stream, &mut text, "id: 1").await;
            assert!(app.log_head.receiver_count() > idle);
            drop(stream);
            assert_eq!(app.log_head.receiver_count(), idle);
        }

        #[tokio::test]
        async fn the_stream_ends_when_the_stack_is_removed() {
            let app = TestApp::new().await;
            let browser = app.sign_in().await;
            let mut stream = open(&app, &browser, "from=0").await;
            app.stacks
                .stacks
                .lock()
                .unwrap()
                .retain(|s| s.name != "notes");
            app.stacks
                .events
                .send(UiEvent::Event(Event {
                    id: EventId::from(1),
                    at: Timestamp::now(),
                    kind: EventKind::StackRemoved,
                    severity: Severity::Info,
                    stack: Some("notes".into()),
                    subject: None,
                    message: "Removed notes".into(),
                    meta: None,
                }))
                .unwrap();
            let mut text = String::new();
            read_to_end(&mut stream, &mut text).await;
            assert!(text.contains("The stack was removed."), "{text}");
        }

        #[tokio::test]
        async fn an_unreadable_store_ends_the_stream_with_one_error_row() {
            let app = TestApp::new().await;
            let browser = app.sign_in().await;
            let mut stream = open(&app, &browser, "from=0").await;
            app.logs.close().await;
            app.log_head.send_modify(|head| head.record += 1);
            let mut text = String::new();
            read_to_end(&mut stream, &mut text).await;
            assert_eq!(
                text.matches("Cannot read the log store").count(),
                1,
                "{text}"
            );
            assert!(text.contains("log-closing"), "{text}");
        }

        #[tokio::test]
        async fn the_stream_ends_when_the_app_stops() {
            let mut app = TestApp::new().await;
            let browser = app.sign_in().await;
            let stop = CancellationToken::new();
            app.app.logs = app.app.logs.clone().closing_with(stop.clone());
            let mut stream = open(&app, &browser, "from=0").await;
            stop.cancel();
            let mut text = String::new();
            read_to_end(&mut stream, &mut text).await;
            assert!(text.contains("hoster is shutting down"), "{text}");
        }

        #[tokio::test]
        async fn the_stream_ends_when_the_session_ends() {
            let app = TestApp::new().await;
            let browser = app.sign_in().await;
            let mut stream = open(&app, &browser, "from=0").await;
            app.store.remove_all_sessions().await.unwrap();
            let mut text = String::new();
            read_to_end(&mut stream, &mut text).await;
            assert!(text.contains("Signed out"), "{text}");
        }

        /// The `deploy` source (task cb6): the stack's deployment events.
        mod deploy_source {
            use super::*;

            fn event(
                from: Option<DeploymentState>,
                to: DeploymentState,
                message: &str,
                ago: Duration,
            ) -> DeploymentEvent {
                DeploymentEvent {
                    from,
                    to,
                    message: (!message.is_empty()).then(|| message.into()),
                    at: Timestamp::now() - ago,
                }
            }

            /// Deployment 7, ten days ago, failed; 8 started an hour and a half ago and is
            /// still running into the last hour; 9 of another stack.
            fn seed(app: &TestApp) {
                use DeploymentState::*;
                let mins = |m: u64| Duration::from_secs(m * 60);
                let mut other = deployment(9, Live);
                other.stack = "blog".into();
                *app.stacks.deployments.lock().unwrap() = vec![
                    (
                        deployment(7, Failed),
                        vec![
                            event(None, Received, "", mins(14_400)),
                            event(Some(Received), Failed, "pull <api> denied", mins(14_399)),
                        ],
                    ),
                    (
                        deployment(8, Starting),
                        vec![
                            event(None, Received, "", mins(90)),
                            event(Some(Received), Pulling, "", mins(50)),
                            event(
                                Some(Starting),
                                Starting,
                                "health probe http: 200 OK",
                                mins(5),
                            ),
                        ],
                    ),
                    (other, vec![event(None, Received, "not ours", mins(1))]),
                ];
            }

            #[tokio::test]
            async fn the_deploy_source_lists_the_events_across_deployments() {
                let app = TestApp::new().await;
                let browser = app.sign_in().await;
                seed(&app);
                let get = async |path: &str| body(app.get(path, Some(&browser.cookie)).await).await;

                let html = get("/stacks/notes/logs?source=deploy&since=14d").await;
                assert_eq!(
                    messages(&html),
                    [
                        r#"<span class="log-target">→ Received</span> "#,
                        r#"<span class="log-target">Received → Failed</span> pull &#60;api&#62; denied"#,
                        r#"<span class="log-target">→ Received</span> "#,
                        r#"<span class="log-target">Received → Pulling</span> "#,
                        r#"<span class="log-target">Starting · probe</span> health probe http: 200 OK"#,
                    ],
                    "{html}"
                );
                assert!(
                    html.contains(r#"<span class="log-svc"><a href="/stacks/notes/deployments/7">#7</a></span>"#),
                    "{html}"
                );
                assert!(
                    html.contains(r#"<span class="log-lvl">error</span>"#),
                    "{html}"
                );
                // Older than the log store keeps, and no notice about where its data starts.
                assert!(!html.contains("log-starts"), "{html}");
                // The switch: containers keeps the range, deploy is current.
                assert!(
                    html.contains(
                        r#"<nav class="range-picker log-sources" aria-label="Log source">"#
                    ),
                    "{html}"
                );
                assert!(
                    html.contains(r#"<a href="/stacks/notes/logs?since=14d">containers</a>"#),
                    "{html}"
                );
                assert!(
                    html.contains(r#"<a href="/stacks/notes/logs?source=deploy&#38;since=14d" aria-current="page">deploy</a>"#),
                    "{html}"
                );
                // No service, level or field filters, and no live logs.
                assert!(!html.contains(r#"aria-label="Services""#), "{html}");
                assert!(!html.contains(r#"aria-label="Levels""#), "{html}");
                assert!(!html.contains("Live container logs"), "{html}");
                assert!(
                    html.contains(r#"<input type="hidden" name="source" value="deploy">"#),
                    "{html}"
                );
                assert!(
                    html.contains(r#"aria-label="Grep: text in the message""#),
                    "{html}"
                );
                // It follows from the newest event on the page.
                assert!(
                    html.contains("hx-sse:connect=\"/stacks/notes/logs/stream?source=deploy&#38;since=14d&#38;from="),
                    "{html}"
                );

                // The default hour: only the events in it, of the deployment still running.
                let html = get("/stacks/notes/logs?source=deploy").await;
                assert_eq!(messages(&html).len(), 2, "{html}");

                // Parameters the source does not take are dropped, from links and the query.
                let html = get(
                    "/stacks/notes/logs?source=deploy&service=api&level=error&field=a%3Db&since=14d",
                )
                .await;
                assert_eq!(messages(&html).len(), 5, "{html}");
                assert!(!html.contains("level=error"), "{html}");
                assert!(!html.contains("service=api"), "{html}");
                // From the containers, the switch keeps what the deploy source takes.
                let html = get("/stacks/notes/logs?service=api&level=error&since=6h").await;
                assert!(
                    html.contains(
                        r#"<a href="/stacks/notes/logs?source=deploy&#38;since=6h">deploy</a>"#
                    ),
                    "{html}"
                );

                // Grep matches the message.
                let html = get("/stacks/notes/logs?source=deploy&since=14d&q=DENIED").await;
                assert_eq!(messages(&html).len(), 1, "{html}");
                assert!(html.contains("<mark>denied</mark>"), "{html}");
                let html = get("/stacks/notes/logs?source=deploy&since=14d&q=nothing").await;
                assert!(
                    html.contains(r#"No records match grep “nothing” in this range. <a href="/stacks/notes/logs?source=deploy&#38;since=14d">clear filters</a>"#),
                    "{html}"
                );

                // An empty range links the deployments tab.
                let html = get("/stacks/notes/logs?source=deploy&since=1m").await;
                assert!(
                    html.contains(r#"No deployments in this range. <a href="/stacks/notes/deployments">deployments</a>"#),
                    "{html}"
                );

                // An unknown source falls back to the containers, and says so.
                let html = get("/stacks/notes/logs?source=nope").await;
                assert!(html.contains("`nope` is not a log source"), "{html}");
                assert!(html.contains(r#"aria-label="Levels""#), "{html}");
            }

            #[tokio::test]
            async fn following_appends_new_deployment_events() {
                let app = TestApp::new().await;
                let browser = app.sign_in().await;
                seed(&app);
                let html = body(
                    app.get("/stacks/notes/logs?source=deploy", Some(&browser.cookie))
                        .await,
                )
                .await;
                let from = html
                    .split("stream?source=deploy&#38;from=")
                    .nth(1)
                    .and_then(|rest| rest.split('"').next())
                    .unwrap_or_else(|| panic!("{html}"))
                    .to_owned();
                let mut stream = open(&app, &browser, &format!("source=deploy&from={from}")).await;
                {
                    let mut deployments = app.stacks.deployments.lock().unwrap();
                    deployments[1].1.push(event(
                        Some(DeploymentState::Starting),
                        DeploymentState::Switching,
                        "switching <routes>",
                        Duration::ZERO,
                    ));
                }
                app.stacks
                    .events
                    .send(UiEvent::Deployment {
                        stack: "notes".into(),
                        id: DeploymentId::from(8),
                        state: DeploymentState::Switching,
                    })
                    .unwrap();
                let mut text = String::new();
                read_until(&mut stream, &mut text, "switching &#60;routes&#62;").await;
                // Only the new event: none of those on the page again.
                assert_eq!(rows(&text).len(), 1, "{text}");
                assert!(text.contains("id: "), "{text}");
            }
        }

        /// The `access` source (task bq6) follows the request rows by id.
        #[tokio::test]
        async fn following_appends_new_request_rows() {
            use super::access_source::{commit, paths, request};

            let app = TestApp::new().await;
            let browser = app.sign_in().await;
            commit(&app, vec![request(60, "web", "/on-the-page", 200)]).await;
            let html = body(
                app.get(
                    "/stacks/notes/logs?source=access&status=5xx",
                    Some(&browser.cookie),
                )
                .await,
            )
            .await;
            let from = html
                .split("stream?source=access&#38;status=5xx&#38;from=")
                .nth(1)
                .and_then(|rest| rest.split('"').next())
                .unwrap_or_else(|| panic!("{html}"))
                .to_owned();
            let mut stream = open(
                &app,
                &browser,
                &format!("source=access&status=5xx&from={from}"),
            )
            .await;
            let mut other = request(1, "app", "/blog-failed", 500);
            other.stack = "blog".into();
            // Committed late but stamped early: it still follows, by id.
            commit(
                &app,
                vec![
                    request(2, "api", "/first-failed", 502),
                    request(1, "web", "/fine", 200),
                    other,
                    request(300, "web", "/late-failed", 503),
                ],
            )
            .await;
            let mut text = String::new();
            read_until(&mut stream, &mut text, "id: ").await;
            read_until(&mut stream, &mut text, "/late-failed").await;
            commit(&app, vec![request(0, "api", "/second-failed", 500)]).await;
            read_until(&mut stream, &mut text, "/second-failed").await;
            let rows = paths(&text.replace("\ndata: ", ""));
            assert_eq!(
                rows,
                ["/late-failed", "/first-failed", "/second-failed"],
                "{text}"
            );
            // The event id carries the row id the stream read through.
            assert!(text.contains(".6\n"), "{text}");
        }

        #[tokio::test]
        async fn an_unknown_stack_has_no_stream() {
            let app = TestApp::new().await;
            let browser = app.sign_in().await;
            let response = app
                .get("/stacks/nope/logs/stream", Some(&browser.cookie))
                .await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
    }
}

/// `notes` with a chain of dependencies for the service actions (ADR-0077): `db`, `api` on
/// it (routed), `worker` on `api`, and `storage`, never deployed.
const CHAIN: &str = r#"version = 1
name = "notes"

[services.db]
image = "docker.io/library/postgres:17"

[services.api]
image = "ghcr.io/acme/notes-api"
depends_on = ["db"]

[[services.api.routes]]
host = "notes.example.com"
port = 8080

[services.worker]
image = "ghcr.io/acme/notes-worker"
depends_on = ["api"]

[services.storage]
image = "docker.io/rustfs/rustfs:1.0.0"
"#;

/// A signed-in app whose `notes` runs [`CHAIN`]: db, api and worker running in generation 2.
pub(in crate::web) async fn chain_app() -> (TestApp, Browser) {
    let app = TestApp::new().await;
    {
        let mut stacks = app.stacks.stacks.lock().unwrap();
        let notes = &mut stacks[0];
        notes.revision = revision("notes", 2, CHAIN);
        notes.flag = None;
        let running = |name: &str, n| ServiceStatus {
            name: name.into(),
            image: format!("ghcr.io/acme/notes-{name}"),
            ci_built: true,
            state: ServiceState::Running {
                generation: 2,
                digest: digest(n),
            },
            restarts: RestartStats::default(),
            health: HealthStats::default(),
            waiting_for: Vec::new(),
        };
        let storage = notes.services.pop().unwrap();
        notes.services = vec![
            running("db", 1),
            running("api", 2),
            running("worker", 3),
            storage,
        ];
    }
    let browser = app.sign_in().await;
    (app, browser)
}

/// The services card's row of `service` in `html`.
fn service_row<'a>(html: &'a str, service: &str) -> &'a str {
    let start = html
        .find(&format!(
            r#"<span class="mono service-name">{service}</span>"#
        ))
        .unwrap_or_else(|| panic!("no row of {service}: {html}"));
    let end = start + html[start..].find("</tbody>").unwrap();
    &html[start..end]
}

/// The buttons of a row: (action, disabled by).
fn controls_of(row: &str) -> Vec<(&str, Option<&str>)> {
    row.match_indices(r#"<form class="inline-form row-form service-action""#)
        .map(|(at, _)| {
            let form = &row[at..at + row[at..].find("</form>").unwrap()];
            let action = form
                .split(r#"" hx-post=""#)
                .next()
                .unwrap()
                .rsplit('/')
                .next()
                .unwrap();
            let disabled = form
                .split(r#" disabled aria-describedby=""#)
                .nth(1)
                .map(|rest| rest.split('"').next().unwrap());
            (action, disabled)
        })
        .collect()
}

impl FakeStacks {
    /// Marks `services` of `notes` stopped by @octocat, as a Stop would.
    pub(in crate::web) fn stop(&self, services: &[&str]) {
        let services: Vec<String> = services.iter().map(|s| (*s).to_owned()).collect();
        self.set_state("notes", &services, true, &Operator::from("octocat"));
    }
}

#[tokio::test]
async fn each_service_action_needs_the_csrf_token_and_a_known_service() {
    let (app, browser) = chain_app().await;
    for action in ["stop", "start", "restart"] {
        let path = format!("/stacks/notes/services/api/{action}");
        // Neither the header nor the form field.
        let request = Request::post(&path)
            .header(header::COOKIE, &browser.cookie)
            .header(header::ORIGIN, ORIGIN)
            .header("hx-request", "true")
            .header(header::CONTENT_TYPE, FORM)
            .body(Body::from(encoded(&[("confirm", "api")])))
            .unwrap();
        assert_eq!(
            app.send(request).await.status(),
            StatusCode::FORBIDDEN,
            "{action}"
        );
        // A wrong token in the field.
        let request = Request::post(&path)
            .header(header::COOKIE, &browser.cookie)
            .header(header::ORIGIN, ORIGIN)
            .header(header::CONTENT_TYPE, FORM)
            .body(Body::from(encoded(&[("csrf", "nope"), ("confirm", "api")])))
            .unwrap();
        assert_eq!(
            app.send(request).await.status(),
            StatusCode::FORBIDDEN,
            "{action}"
        );
        // A valid token in the body never stands in for the origin check: a foreign origin,
        // a sibling subdomain (`same-site`, whose request carries the `SameSite=Lax` cookie,
        // ADR-0076 §3), and a request that says where it comes from neither way.
        let body = encoded(&[("csrf", &browser.csrf), ("confirm", "api")]);
        for (origin, fetch_site) in [
            (Some("https://evil.example"), None),
            (Some("https://evil.example"), Some("cross-site")),
            (None, Some("same-site")),
            (Some(ORIGIN), Some("same-site")),
            (None, None),
        ] {
            let mut request = Request::post(&path).header(header::COOKIE, &browser.cookie);
            if let Some(origin) = origin {
                request = request.header(header::ORIGIN, origin);
            }
            if let Some(site) = fetch_site {
                request = request.header("sec-fetch-site", site);
            }
            let request = request
                .header(header::CONTENT_TYPE, FORM)
                .body(Body::from(body.clone()))
                .unwrap();
            assert_eq!(
                app.send(request).await.status(),
                StatusCode::FORBIDDEN,
                "{action} from {origin:?}, {fetch_site:?}"
            );
        }
        // Without a session the guard sends the browser to log in.
        let request = Request::post(&path)
            .header(header::ORIGIN, ORIGIN)
            .header(header::CONTENT_TYPE, FORM)
            .body(Body::from(encoded(&[("csrf", &browser.csrf)])))
            .unwrap();
        assert_ne!(app.send(request).await.status(), StatusCode::OK, "{action}");

        for path in [
            format!("/stacks/notes/services/ghost/{action}"),
            format!("/stacks/ghost/services/api/{action}"),
        ] {
            let response = app
                .send(post(
                    &path,
                    &browser,
                    FORM,
                    encoded(&[("confirm", "ghost")]),
                ))
                .await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }
    }
    assert!(app.stacks.calls().is_empty(), "nothing was acted on");
}

#[tokio::test]
async fn the_stop_confirmation_names_the_dependents_and_the_routes() {
    let (app, browser) = chain_app().await;
    let confirm = async |service: &str| {
        let response = app
            .send(post(
                &format!("/stacks/notes/services/{service}/stop"),
                &browser,
                FORM,
                encoded(&[]),
            ))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        body(response).await
    };

    let html = confirm("db").await;
    assert!(
        html.contains(r#"<div class="confirm-box confirm-danger">"#),
        "{html}"
    );
    for line in [
        "<p>Stopping db also stops api and worker. They stay stopped until you start each of them.</p>",
        "<p>The routes of api answer 503 until each is started again.</p>",
        "<p>The containers are kept, and a deploy meanwhile keeps them stopped.</p>",
        r#"<ul class="redeploy" aria-label="Stopped along with db">"#,
        "<li>api</li>",
        "<li>worker</li>",
        r#"<input type="hidden" name="confirm" value="db">"#,
        r##"hx-post="/stacks/notes/services/db/stop" hx-target="#service-result""##,
        "Stop db and 2 dependents</button>",
    ] {
        assert!(html.contains(line), "{line} in {html}");
    }

    let html = confirm("worker").await;
    assert!(
        html.contains(
            "<p>worker stays stopped until you start it again; nothing else depends on it.</p>"
        ),
        "{html}"
    );
    assert!(!html.contains("answer 503"), "worker has no route: {html}");
    assert!(html.contains("Stop worker</button>"), "{html}");

    // A dependent already stopped is not named again.
    app.stacks.stop(&["worker"]);
    let html = confirm("api").await;
    assert!(
        html.contains(
            "<p>api stays stopped until you start it again; nothing else depends on it.</p>"
        ),
        "{html}"
    );
    assert!(
        html.contains("<p>Its routes answer 503 until you start api again.</p>"),
        "{html}"
    );
    assert!(
        app.stacks.calls().is_empty(),
        "a confirmation acts on nothing"
    );

    // Restart's confirmation says the service is down for a moment and the rest keep running.
    let response = app
        .send(post(
            "/stacks/notes/services/api/restart",
            &browser,
            FORM,
            encoded(&[]),
        ))
        .await;
    let html = body(response).await;
    assert!(html.contains(r#"<div class="confirm-box">"#), "{html}");
    assert!(
        html.contains("its routes answer 503 meanwhile.</p>"),
        "{html}"
    );
    assert!(
        html.contains("<p>The services that depend on it keep running.</p>"),
        "{html}"
    );
    assert!(html.contains("Restart api</button>"), "{html}");
    assert!(app.stacks.calls().is_empty());
}

#[tokio::test]
async fn the_buttons_follow_each_services_state() {
    let (app, browser) = chain_app().await;
    let page = async || body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;

    // Running: restart and stop; never deployed: none.
    let html = page().await;
    for service in ["db", "api", "worker"] {
        assert_eq!(
            controls_of(service_row(&html, service)),
            [("restart", None), ("stop", None)],
            "{service}"
        );
    }
    assert_eq!(controls_of(service_row(&html, "storage")), []);
    assert!(
        html.contains(
            r#"<div id="service-result" class="service-result" aria-live="polite"></div>"#
        ),
        "{html}"
    );
    // Each form carries the token for the JavaScript-off post.
    assert!(
        html.contains(&format!(
            r#"<input type="hidden" name="csrf" value="{}">"#,
            browser.csrf
        )),
        "{html}"
    );

    // Stopped: start, with who stopped it; a stopped dependency holds Start back, saying why.
    app.stacks.stop(&["api", "worker"]);
    let html = page().await;
    let api = service_row(&html, "api");
    assert_eq!(controls_of(api), [("start", None)]);
    assert!(api.contains(">stopped</span>"), "{api}");
    assert!(api.contains("stopped by @octocat"), "{api}");
    let worker = service_row(&html, "worker");
    assert_eq!(controls_of(worker), [("start", Some("start-why-worker"))]);
    assert!(
        worker.contains(r#"id="start-why-worker">api is stopped; start it first</span>"#),
        "{worker}"
    );
    assert_eq!(
        controls_of(service_row(&html, "db")),
        [("restart", None), ("stop", None)]
    );

    // A deployment active or queued disables every action and says why.
    for (active, queued, note) in [
        (
            Some((DeploymentId::from(9), DeploymentState::Pulling)),
            None,
            "Stop, start and restart wait until deployment #9 has finished.",
        ),
        (
            None,
            Some(DeploymentId::from(10)),
            "Stop, start and restart wait until deployment #10 has finished.",
        ),
        (
            Some((DeploymentId::from(9), DeploymentState::Pulling)),
            Some(DeploymentId::from(10)),
            "Stop, start and restart wait until deployment #9 and the queued #10 have finished.",
        ),
    ] {
        {
            let mut stacks = app.stacks.stacks.lock().unwrap();
            stacks[0].active = active;
            stacks[0].queued = queued;
        }
        let html = page().await;
        assert!(
            html.contains(&format!(
                r#"<span class="card-note" id="services-busy">{note}</span>"#
            )),
            "{html}"
        );
        assert_eq!(
            controls_of(service_row(&html, "db")),
            [
                ("restart", Some("services-busy")),
                ("stop", Some("services-busy"))
            ]
        );
        assert_eq!(
            controls_of(service_row(&html, "api")),
            [("start", Some("services-busy"))]
        );
        // The held-back reason outranks the busy one.
        assert_eq!(
            controls_of(service_row(&html, "worker")),
            [("start", Some("start-why-worker"))]
        );
    }
}

#[tokio::test]
async fn stop_start_and_restart_answer_with_the_outcome_and_the_card() {
    let (app, browser) = chain_app().await;
    let act = async |service: &str, action: &str, confirm: bool| {
        let fields: &[(&str, &str)] = if confirm {
            &[("confirm", service)]
        } else {
            &[]
        };
        let response = app
            .send(post(
                &format!("/stacks/notes/services/{service}/{action}"),
                &browser,
                FORM,
                encoded(fields),
            ))
            .await;
        (response.status(), body(response).await)
    };

    let (status, html) = act("api", "stop", true).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains(r#"<div class="flash flash-success" role="status">"#),
        "{html}"
    );
    assert!(
        html.contains(
            "Stopped api and with it worker. They stay stopped until you start each of them."
        ),
        "{html}"
    );
    // The services card comes along, out of band, with the new state.
    let card = &html[html
        .find(r#"<section class="card" id="services" aria-labelledby="services-title" hx-swap-oob="outerHTML">"#)
        .expect("the card out of band")..];
    assert_eq!(controls_of(service_row(card, "api")), [("start", None)]);
    assert_eq!(
        controls_of(service_row(card, "worker")),
        [("start", Some("start-why-worker"))]
    );
    assert_eq!(
        app.stacks.calls(),
        [Call::StopService("notes".into(), "api".into())]
    );
    assert_eq!(app.stacks.operators(), [Operator::from("octocat")]);

    // Stopping what is stopped needs no confirmation and changes nothing.
    let (status, html) = act("api", "stop", false).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains("api is stopped already; nothing changed."),
        "{html}"
    );

    // Start on a service whose dependency is stopped is refused, naming it.
    let (status, html) = act("worker", "start", false).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        html.contains("Cannot start worker: api is stopped; start it first."),
        "{html}"
    );
    assert!(
        html.contains(r#"id="services""#),
        "the card comes along: {html}"
    );

    // Restart of a stopped service is refused.
    let (status, html) = act("api", "restart", true).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(html.contains("Cannot restart api: "), "{html}");

    // Start needs no confirmation; a check that passed is a success, one that did not a
    // warning that rolled nothing back.
    let (status, html) = act("api", "start", false).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains(r#"<div class="flash flash-success" role="status">"#),
        "{html}"
    );
    assert!(html.contains("Started api; its check passed."), "{html}");
    *app.stacks.service_check.lock().unwrap() =
        CheckOutcome::Failed("GET /healthz answered 503".into());
    let (status, html) = act("api", "restart", true).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains(r#"<div class="flash flash-warning" role="status">"#),
        "{html}"
    );
    assert!(
        html.contains("Restarted api, but its check did not pass: GET /healthz answered 503. Nothing was rolled back"),
        "{html}"
    );

    // While a deployment is active every action is refused, saying so.
    app.stacks.stacks.lock().unwrap()[0].active =
        Some((DeploymentId::from(9), DeploymentState::Pulling));
    let calls = app.stacks.calls().len();
    for (service, action) in [("db", "stop"), ("worker", "start"), ("db", "restart")] {
        let (status, html) = act(service, action, true).await;
        assert_eq!(status, StatusCode::CONFLICT, "{action}");
        assert!(
            html.contains(&format!(
                "Cannot {action} {service} while a deployment of notes is active or queued; try again once it has finished."
            )),
            "{html}"
        );
    }
    // Their confirmations say so too, before asking.
    let (status, html) = act("db", "stop", false).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(!html.contains("confirm-box"), "{html}");
    assert_eq!(app.stacks.calls().len(), calls, "nothing more was acted on");

    // A service never deployed has nothing to act on.
    app.stacks.stacks.lock().unwrap()[0].active = None;
    let (status, html) = act("storage", "stop", true).await;
    assert_eq!(status, StatusCode::CONFLICT, "{html}");
}

#[tokio::test]
async fn without_javascript_the_actions_post_and_redirect() {
    let (app, browser) = chain_app().await;
    let plain = |path: &str, fields: &[(&str, &str)]| {
        let mut fields = fields.to_vec();
        fields.push(("csrf", &browser.csrf));
        Request::post(path)
            .header(header::COOKIE, &browser.cookie)
            .header(header::ORIGIN, ORIGIN)
            .header(header::CONTENT_TYPE, FORM)
            .body(Body::from(encoded(&fields)))
            .unwrap()
    };

    // The confirmation is a page of its own whose form posts without htmx.
    let response = app.send(plain("/stacks/notes/services/db/stop", &[])).await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = body(response).await;
    assert!(html.starts_with("<!doctype html>"), "{html}");
    assert!(
        html.contains("Stopping db also stops api and worker."),
        "{html}"
    );
    assert!(
        html.contains(r#"<form class="inline-form service-action" method="post" action="/stacks/notes/services/db/stop">"#),
        "{html}"
    );
    assert!(
        !html.contains("hx-post=\"/stacks/notes/services/db/stop\""),
        "{html}"
    );
    assert!(
        html.contains(&format!(
            r#"<input type="hidden" name="csrf" value="{}">"#,
            browser.csrf
        )),
        "{html}"
    );

    // Confirmed, the action runs and the browser goes back to the services card.
    for (path, fields) in [
        ("/stacks/notes/services/db/stop", &[("confirm", "db")][..]),
        ("/stacks/notes/services/db/start", &[][..]),
        (
            "/stacks/notes/services/db/restart",
            &[("confirm", "db")][..],
        ),
    ] {
        let response = app.send(plain(path, fields)).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "{path}");
        assert_eq!(
            response.headers()[header::LOCATION],
            "/stacks/notes#services",
            "{path}"
        );
    }
    assert_eq!(
        app.stacks.calls(),
        [
            Call::StopService("notes".into(), "db".into()),
            Call::StartService("notes".into(), "db".into()),
            Call::RestartService("notes".into(), "db".into()),
        ]
    );

    // A refusal is a page that says why.
    app.stacks.stop(&["db", "api"]);
    let response = app
        .send(plain("/stacks/notes/services/api/start", &[]))
        .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let html = body(response).await;
    assert!(html.starts_with("<!doctype html>"), "{html}");
    assert!(
        html.contains("Cannot start api: db is stopped; start it first."),
        "{html}"
    );
}

/// The new markup adds no inline script or style (the CSP allows neither, ADR-0031).
#[tokio::test]
async fn the_service_actions_add_no_inline_script_or_style() {
    let (app, browser) = chain_app().await;
    app.stacks.stop(&["worker"]);
    let page = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    let confirm = body(
        app.send(post(
            "/stacks/notes/services/db/stop",
            &browser,
            FORM,
            encoded(&[]),
        ))
        .await,
    )
    .await;
    let done = body(
        app.send(post(
            "/stacks/notes/services/worker/start",
            &browser,
            FORM,
            encoded(&[]),
        ))
        .await,
    )
    .await;
    let card = &page[page.find(r#"id="services""#).unwrap()..];
    let card = &card[..card.find("</section>").unwrap()];
    for html in [card, &confirm, &done] {
        assert!(!html.contains("<script"), "{html}");
        assert!(!html.contains("style="), "{html}");
        for handler in ["onclick=", "onsubmit=", "onchange=", "onload="] {
            assert!(!html.contains(handler), "no inline handler: {html}");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Deploys of a stopped service (ADR-0077 §2, §3)
// ---------------------------------------------------------------------------------------------

/// [`CHAIN`] with storage depending on worker.
fn on_worker() -> String {
    CHAIN.replace(
        "[services.storage]\nimage = \"docker.io/rustfs/rustfs:1.0.0\"\n",
        "[services.storage]\nimage = \"docker.io/rustfs/rustfs:1.0.0\"\ndepends_on = [\"worker\"]\n",
    )
}

#[tokio::test]
async fn the_apply_preview_notes_a_stopped_changed_service_and_leaves_it_out_of_the_waves() {
    let (app, browser) = chain_app().await;
    app.stacks.stop(&["worker"]);
    *app.stacks.changed.lock().unwrap() = vec!["api".into(), "worker".into()];
    // The plan's start order has no wave for worker (the orchestrator's `Plan` leaves it out).
    *app.stacks.start_order.lock().unwrap() = vec![Wave::Start(BTreeMap::from([(
        "api".parse().unwrap(),
        Vec::new(),
    )]))];
    let response = app
        .send(post(
            "/apply/preview",
            &browser,
            FORM,
            encoded(&[("toml", CHAIN)]),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = body(response).await;
    assert!(
        html.contains(r#"<span class="visually-hidden">Changes: </span>redeploy <strong>worker</strong> <span class="plan-note">stopped: deployed, not started</span>"#),
        "{html}"
    );
    assert!(
        html.contains(
            r#"<span class="visually-hidden">Changes: </span>redeploy <strong>api</strong></span>"#
        ),
        "a running one has no such note: {html}"
    );
    let order = &html[html.find(r#"id="order-title""#).unwrap()..];
    let order = &order[..order.find("</section>").unwrap()];
    assert!(order.contains("<strong>api</strong>"), "{order}");
    assert!(!order.contains("worker"), "{order}");
    assert!(
        html.contains("Apply and redeploy 2 services</button>"),
        "{html}"
    );
}

#[tokio::test]
async fn a_dependency_on_a_stopped_service_is_an_error_in_the_check_and_the_preview() {
    let (app, browser) = chain_app().await;
    app.stacks.stop(&["worker"]);
    let file = on_worker();

    // The editor's check: an error at the edge's `depends_on`, on its line.
    let response = app
        .send(post(
            "/apply/check",
            &browser,
            FORM,
            encoded(&[("toml", &file)]),
        ))
        .await;
    let html = body(response).await;
    let line = file
        .lines()
        .position(|l| l.starts_with("depends_on = [\"worker\"]"))
        .unwrap()
        + 1;
    assert!(
        html.contains(r#"<p class="live-summary live-fail" role="status">1 error</p>"#),
        "{html}"
    );
    assert!(
        html.contains(&format!(r#"data-line="{line}" data-severity="error""#)),
        "{html}"
    );
    assert!(
        html.contains(r#"<code class="problem-path">services.storage.depends_on</code>"#),
        "{html}"
    );
    assert!(
        html.contains(
            "storage depends on worker, which is stopped; start worker or apply without the edge"
        ),
        "{html}"
    );

    // The preview: refused, the edge shown on its line, and no Apply button.
    let response = app
        .send(post(
            "/apply/preview",
            &browser,
            FORM,
            encoded(&[("toml", &file)]),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let html = body(response).await;
    assert!(
        html.contains(r#"class="card plan-card preflight-fail""#),
        "{html}"
    );
    assert!(
        html.contains(
            "The stack file makes a service that is not stopped depend on a stopped one."
        ),
        "{html}"
    );
    assert!(
        html.contains(&format!(
            r#"<span class="problem-at">line {line}, column 1</span> · <code class="problem-path">services.storage.depends_on</code></span>"#
        )),
        "{html}"
    );
    assert!(
        html.contains(r#"<pre class="problem-source">depends_on = [&#34;worker&#34;]</pre>"#),
        "{html}"
    );
    assert!(!html.contains("plan-confirm"), "no Apply button: {html}");
    assert!(!html.contains(r#"hx-post="/apply""#), "{html}");

    // Without the stop, the same file previews with its Apply button.
    let (app, browser) = chain_app().await;
    let response = app
        .send(post(
            "/apply/preview",
            &browser,
            FORM,
            encoded(&[("toml", &file)]),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(body(response).await.contains("plan-confirm"));
}

#[tokio::test]
async fn the_reresolve_preview_notes_a_stopped_service_and_refuses_an_edge_to_one() {
    let app = TestApp::new().await;
    let browser = app.sign_in().await;
    {
        let mut stacks = app.stacks.stacks.lock().unwrap();
        stacks[0].services[1].state = ServiceState::Stopped {
            generation: 1,
            digest: digest(0xaa),
            since: Timestamp::now(),
            by: Some("octocat".into()),
        };
    }
    let html = body(
        app.send(post("/stacks/notes/reresolve/preview", &browser, FORM, ""))
            .await,
    )
    .await;
    assert!(
        html.contains(r#"redeploy <strong>storage</strong> <span class="plan-note">stopped: deployed, not started</span>"#),
        "{html}"
    );
    assert!(
        html.contains("Apply and redeploy 1 service</button>"),
        "{html}"
    );

    // The active revision makes a running service depend on a stopped one.
    let (app, browser) = chain_app().await;
    app.stacks.stop(&["db"]);
    let response = app
        .send(post("/stacks/notes/reresolve/preview", &browser, FORM, ""))
        .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let html = body(response).await;
    assert!(
        html.contains("api depends on db, which is stopped; start db or apply without the edge"),
        "{html}"
    );
    assert!(!html.contains("plan-confirm"), "no Apply button: {html}");
}

#[tokio::test]
async fn the_deploy_form_names_the_stopped_ci_built_services() {
    let (app, browser) = chain_app().await;
    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    assert!(!html.contains("deploy-stopped"), "{html}");

    app.stacks.stop(&["api", "worker"]);
    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    assert!(
        html.contains(r#"<p class="muted deploy-stopped" role="note">Stopped services stay stopped: a digest for api, worker is deployed without being started.</p>"#),
        "{html}"
    );
}

#[tokio::test]
async fn a_stopped_service_deployed_meanwhile_says_its_generation_never_started() {
    use crate::runtime::{ContainerRuntime, ContainerSpec, NetworkSpec, ServiceGeneration};
    let (app, browser) = chain_app().await;
    app.stacks.stop(&["worker"]);
    // worker's current generation 2 was created by a deployment and never started.
    let generation = ServiceGeneration {
        stack: "notes".parse().unwrap(),
        service: "worker".parse().unwrap(),
        generation: 2,
    };
    let image = format!("ghcr.io/acme/worker@{}", digest(3));
    let spec = ContainerSpec::new(&generation, DeploymentId::from(4), image.parse().unwrap());
    app.runtime
        .ensure_network(&NetworkSpec::for_stack(&generation.stack))
        .await
        .unwrap();
    app.runtime.pull_image(&spec.image).await.unwrap();
    app.runtime.create_container(&spec).await.unwrap();
    // api's container ran and was stopped: no such line.
    let api = start_container(&app, "notes", "api", 2, &[], std::time::Duration::ZERO).await;
    app.runtime
        .stop(&api, std::time::Duration::ZERO)
        .await
        .unwrap();
    app.stacks.stop(&["api"]);

    let html = body(app.get("/stacks/notes", Some(&browser.cookie)).await).await;
    let worker = service_row(&html, "worker");
    assert!(
        worker.contains(r#"<span class="service-check service-never-started" title="Start runs this generation's container for the first time">g2 deployed while stopped, never started</span>"#),
        "{worker}"
    );
    let api = service_row(&html, "api");
    assert!(api.contains("stopped by @octocat"), "{api}");
    assert!(!api.contains("never started"), "{api}");
}
