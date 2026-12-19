//! `GET /stacks/{name}`: a stack's overview tab (ADR-0054, epic 8bf), under the shared
//! [`StackHeader`].
//!
//! The overview opens with the stack's KPI tiles and its responses by status over the last
//! hour of traffic history (ADR-0062 §8, the [`TrafficWindow`] the stack cards show too), then
//! shows the services with their containers, the routes
//! and named volumes of the active revision, the stack's Recent events (ADR-0055, kept live by
//! their own stream at `/stacks/{name}/events`, [`StackFeed`]), the form that deploys explicit
//! digests to the CI-built services, a link to apply a new revision, the refused webhook deploys
//! (ADR-0047) and, last, the danger zone: removing the stack once its name is typed (ADR-0030).
//! The danger zone says what goes (containers, network, routes) and what stays (revisions,
//! history, and the volumes unless they are ticked for deletion), and lists the volumes ticking
//! deletes: those of every revision, as [`Orchestrator::stack_volumes`] finds them (a kept one
//! that no longer exists is left out), with where the active revision mounts each. When some
//! are kept from earlier revisions, each volume gets a row of its own below: a kept one a form
//! to delete it once its name is typed (`volumes.rs`, ADR-0077 §7), the others why not.
//!
//! Each volume is shown with its size on disk (ADR-0078 §7), on the Volumes card and on both
//! lists of the danger zone, so the operator sees what deleting one frees. The overview never
//! waits on podman's `system df` for it: it takes the sizes from the orchestrator's image
//! inventory when the cache holds one, and otherwise shows `—` and loads them after the page
//! has rendered from [`VolumeSizes`](super::volumes::VolumeSizes). A volume podman does not
//! report a size for stays `—`.
//!
//! The tiles, the responses by status and the routes card are built in `figures.rs`; the services
//! table, which lists the stack's containers too, in `services.rs`; its CPU and Memory cells,
//! which the same stream keeps live after each resource sampler tick (ADR-0066 §9), in
//! `usage.rs`.
//!
//! [`Orchestrator::stack_volumes`]: crate::orchestrator::Orchestrator::stack_volumes

mod figures;
mod services;
mod usage;

use crate::web::terminals::Terminals;
use std::collections::BTreeMap;
use std::sync::Arc;

use askama::Template;
use axum::Extension;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};

use self::figures::{Figures, Readings, RouteRow, StatusChart};
#[cfg(test)]
pub(super) use self::services::Role;
pub(super) use self::services::{Controls, LogCandidate, ServicesCard, StackContainers};
use self::services::{ServiceRow, ServiceTable};
pub(in crate::web) use self::usage::UsageFeed;
use super::frame::{StackHeader, Tab};
use super::list::{StackCard, TrafficWindow};
use super::volumes::VolumeSizes;
use super::{Outcome, Stacks, UpdatesCard, When};
use crate::orchestrator::{
    ImageInventory, InForce, ServiceState, StackSecret, StackStatus, StackVolume, VolumeStanding,
};
use crate::runtime::VolumeMount;
use crate::stack::{ConfigFile, ContainerPath, FileSource, Ownership, Stack};
use crate::stats::{Range, Stats};
use crate::store::WebhookRejection;
use crate::web::auth::{Auth, Session};
use crate::web::containers::Containers;
use crate::web::events::{RecentEvents, StackFeed};
use crate::web::pages::{Layout, Page, Section, Shell};
use crate::web::ui::{Bytes, Kpi};

impl Stacks {
    /// `GET /stacks/{name}`: one stack, with its containers and the deploy and remove forms.
    pub async fn show(
        Extension(stacks): Extension<Stacks>,
        Extension(stats): Extension<Stats>,
        Extension(containers): Extension<Containers>,
        Extension(terminals): Extension<Terminals>,
        Extension(session): Extension<Session>,
        shell: Shell,
        Path(name): Path<String>,
    ) -> Response {
        let layout = shell.layout(Section::Stacks);
        let status = match stacks.find(&name).await {
            Ok(status) => status,
            Err(outcome) => return outcome.page(layout),
        };
        let feed = StackFeed::new(stacks.clone(), &name);
        // Only a cached inventory: a read of podman's disk usage can take seconds, so without
        // one the sizes are loaded after the page has rendered (ADR-0078 §7).
        let inventory = stacks.0.cached_inventory();
        let (volumes, secrets, events, updates, actions) = tokio::join!(
            stacks.0.stack_volumes(&name),
            stacks.0.secrets(&name),
            feed.read(),
            stacks.0.stack_updates(&name),
            stacks.actions(&status, &session)
        );
        // The card is left out when the updates cannot be read; the page still serves.
        let updates = updates
            .inspect_err(|err| {
                tracing::warn!(stack = %name, error = %err, "cannot read the stack's updates");
            })
            .ok()
            .and_then(|updates| UpdatesCard::new(&name, &updates, std::time::SystemTime::now()));
        let volumes = match volumes {
            Ok(volumes) => volumes,
            Err(err) => return Outcome::from(err).page(layout),
        };
        // Only the "not set" mark of a file's secret needs them; the environment tab reports
        // a store that cannot be read.
        let secrets = secrets.ok();
        let containers = StackContainers::list(&containers, &name).await;
        let ci_built: Vec<String> = status
            .services
            .iter()
            .filter(|service| service.ci_built)
            .map(|service| service.name.clone())
            .collect();
        let stopped = status.stopped_services();
        let deploy_stopped = ci_built
            .iter()
            .filter(|service| stopped.contains(service))
            .cloned()
            .collect();
        Page(StackPage {
            layout,
            updates,
            deploy_terminals: terminals.note(&name, &ci_built),
            deploy_stopped,
            header: stacks.header(&status, Tab::Overview, &terminals).await,
            stack: StackView::new(
                &status,
                volumes,
                secrets.as_deref(),
                containers,
                events,
                &Readings::of(&stats).await,
                actions,
            )
            .sized(inventory.as_deref()),
        })
        .into_response()
    }

    /// What the services card's action forms need for `status`: the session's CSRF token, and
    /// for each stopped service the stopped dependencies that hold its Start back, as the
    /// orchestrator answers (ADR-0077 §2). A service it cannot answer for is left out; its
    /// Start says why when pressed.
    pub(super) async fn actions(&self, status: &StackStatus, session: &Session) -> Actions {
        let mut blocked = BTreeMap::new();
        for service in &status.services {
            if !matches!(service.state, ServiceState::Stopped { .. }) {
                continue;
            }
            match self
                .0
                .stopped_dependencies(&status.name, &service.name)
                .await
            {
                Ok(held) if held.is_empty() => {}
                Ok(held) => {
                    blocked.insert(service.name.clone(), held);
                }
                Err(err) => tracing::warn!(
                    stack = %status.name,
                    service = %service.name,
                    error = %err,
                    "cannot read what holds a stopped service back"
                ),
            }
        }
        Actions {
            csrf: session.csrf_token().to_owned(),
            blocked,
        }
    }

    /// The services card of stack `name` as it is now, to send again after an action on one of
    /// its services.
    pub(super) async fn services_card(
        &self,
        name: &str,
        containers: &Containers,
        stats: &Stats,
        session: &Session,
    ) -> Result<ServicesCard, Outcome> {
        let status = self.find(name).await?;
        let actions = self.actions(&status, session).await;
        let containers = StackContainers::list(containers, name).await;
        let stack = status.revision.toml.parse::<Stack>().ok();
        let now = std::time::SystemTime::now();
        let table = ServiceTable::new(
            &status,
            stack.as_ref(),
            containers,
            stats.resources().stack(name),
            now,
        )
        .blocked(&actions.blocked);
        Ok(ServicesCard::new(&status, table, &actions.csrf, now))
    }

    /// `GET /stacks/{name}/events`: the overview's Recent events card as `text/event-stream`,
    /// sent again as the stack's events are recorded, and its containers' CPU and memory cells
    /// after each resource sampler tick, until the session ends.
    pub async fn events(
        State(auth): State<Arc<Auth>>,
        Extension(stacks): Extension<Stacks>,
        Extension(stats): Extension<Stats>,
        Extension(session): Extension<Session>,
        Path(name): Path<String>,
    ) -> Response {
        // Subscribed before the stack is looked up, so no event between the two is missed.
        let events = stacks.subscribe();
        let status = match stacks.find(&name).await {
            Ok(status) => status,
            Err(outcome) => return outcome.into_response(),
        };
        let usage = UsageFeed::new(&status, stats.resources().clone());
        StackFeed::new(stacks, &name)
            .with_usage(usage)
            .respond(events, auth, session)
    }
}

/// `GET /stacks/{name}`.
#[derive(Template)]
#[template(path = "stack.html")]
pub struct StackPage {
    layout: Layout,
    header: StackHeader,
    stack: StackView,
    /// The Updates card (ADR-0061 §9), when there is something on it.
    updates: Option<UpdatesCard>,
    /// The open terminals a deploy of the CI-built services ends (ADR-0076 §5).
    deploy_terminals: Option<String>,
    /// The CI-built services the operator stopped, which a deploy keeps stopped (ADR-0077 §3).
    deploy_stopped: Vec<String>,
}

/// What the services card's action forms need (ADR-0077): the session's CSRF token, so they
/// work without JavaScript, and the stopped dependencies holding each stopped service's Start
/// back, by service.
#[derive(Debug, Default)]
pub(super) struct Actions {
    csrf: String,
    blocked: BTreeMap<String, Vec<String>>,
}

/// A stack's overview.
#[derive(Debug)]
pub struct StackView {
    name: String,
    url: String,
    /// The services, with the stack's containers.
    services: ServicesCard,
    /// Whether any service takes its digest from deploys, so the deploy form has fields.
    deployable: bool,
    /// Refused webhook attempts, newest first (ADR-0047).
    rejections: Vec<RejectionView>,
    /// `host` or `host/prefix` of every route of the active revision.
    routes: Vec<String>,
    /// The named volumes of every revision that exist or are in force, which removing with
    /// `delete_volumes` deletes.
    volumes: Vec<VolumeView>,
    /// Where the volumes' sizes are loaded from after the page has rendered, when the cache
    /// held none (ADR-0078 §7).
    sizes_url: Option<String>,
    /// The config files of the active revision (ADR-0057), service by service.
    files: Vec<FileRow>,
    /// The KPI tiles.
    kpis: Vec<Kpi>,
    /// The responses by status over the [`TrafficWindow`].
    statuses: StatusChart,
    /// The routes of the active revision, for the routes card.
    route_rows: Vec<RouteRow>,
    /// The stack's newest events.
    events: RecentEvents,
}

impl StackView {
    pub(in crate::web) fn url(stack: &str) -> String {
        format!("/stacks/{stack}")
    }

    pub fn deploy_url(&self) -> String {
        format!("{}/deploy", self.url)
    }

    pub fn remove_url(&self) -> String {
        format!("{}/remove", self.url)
    }

    /// Where a kept volume's row posts (ADR-0077 §7).
    pub fn delete_volume_url(&self) -> String {
        format!("{}/volumes/delete", self.url)
    }

    /// The stream that keeps the Recent events card live.
    pub fn events_url(&self) -> String {
        StackFeed::url(&self.name)
    }

    /// The services that take their digest from deploys.
    fn ci_built(&self) -> impl Iterator<Item = &ServiceRow> {
        self.services.table.rows.iter().filter(|s| s.ci_built)
    }

    /// The range of traffic history the overview shows, for the chart's heading (`1h`).
    fn window(&self) -> Range {
        TrafficWindow::RANGE
    }

    /// The same in words, for the chart's tooltip (`last hour`).
    fn window_words(&self) -> TrafficWindow {
        TrafficWindow
    }

    /// Whether the danger zone has rows to delete single volumes: some volume is kept from an
    /// earlier revision.
    fn has_kept(&self) -> bool {
        self.unmounted() > 0
    }

    /// The volumes the active revision mounts, for the volumes card.
    fn mounted(&self) -> impl Iterator<Item = &VolumeView> {
        self.volumes.iter().filter(|v| !v.mounts.is_empty())
    }

    /// Where a file's secret is set or replaced.
    fn environment_url(&self) -> String {
        format!("{}/environment", self.url)
    }

    /// How many volumes only earlier revisions declare.
    fn unmounted(&self) -> usize {
        self.volumes.iter().filter(|v| v.mounts.is_empty()).count()
    }

    /// The services' names, for the danger zone's "one container per service".
    fn service_names(&self) -> String {
        self.services
            .table
            .rows
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

impl StackView {
    /// The overview with the volumes' sizes from `inventory`, the orchestrator's cached one;
    /// without one the sizes are `—` and the page loads them once it has rendered.
    fn sized(mut self, inventory: Option<&ImageInventory>) -> Self {
        match inventory {
            Some(inventory) => {
                for volume in &mut self.volumes {
                    volume.size = VolumeSize::of(&volume.name, inventory);
                }
            }
            None if !self.volumes.is_empty() => {
                self.sizes_url = Some(VolumeSizes::url(&self.name));
            }
            None => {}
        }
        self
    }

    /// The overview of `status`, whose revisions declare `volumes`, with its
    /// `containers` (or why they cannot be listed), `events` as its Recent events card and the
    /// figures of `readings`. `secrets` are the stack's, when the store could be read, for the
    /// "not set" mark of a config file's secret.
    fn new(
        status: &StackStatus,
        volumes: Vec<StackVolume>,
        secrets: Option<&[StackSecret]>,
        containers: Result<StackContainers, String>,
        events: RecentEvents,
        readings: &Readings,
        actions: Actions,
    ) -> Self {
        let stack = status.revision.toml.parse::<Stack>().ok();
        let usage = readings.resources.stack(&status.name);
        let table = ServiceTable::new(status, stack.as_ref(), containers, usage, readings.now)
            .blocked(&actions.blocked);
        let services = ServicesCard::new(status, table, &actions.csrf, readings.now);
        let figures = Figures::new(status, stack.as_ref(), readings);
        Self {
            kpis: figures.kpis,
            statuses: figures.statuses,
            route_rows: figures.routes,
            events,
            url: Self::url(&status.name),
            name: status.name.clone(),
            deployable: services.table.rows.iter().any(|s| s.ci_built),
            services,
            rejections: status.rejections.iter().map(RejectionView::from).collect(),
            routes: StackCard::routes(status),
            volumes: VolumeView::all(status, volumes),
            sizes_url: None,
            files: stack
                .as_ref()
                .map(|stack| FileRow::all(stack, secrets))
                .unwrap_or_default(),
        }
    }
}

/// One config file of the active revision (ADR-0057 §10): where it goes, who may read it and
/// where its content comes from. The content itself is never part of the page.
#[derive(Debug, PartialEq, Eq)]
struct FileRow {
    service: String,
    path: String,
    /// Four octal digits, the default resolved.
    mode: String,
    /// `uid:gid`, or "container user" for a secret file without `owner`.
    owner: String,
    content: FileContent,
}

/// Where a config file's content comes from.
#[derive(Debug, PartialEq, Eq)]
enum FileContent {
    /// Text in the stack file, by its size.
    Inline { size: String },
    Secret {
        /// The secret's full name, `<stack>/<name>`.
        full: String,
        /// Whether it is set; `None` when the secret store could not be read.
        set: Option<bool>,
    },
}

impl FileRow {
    /// Every config file of `stack`, by service and path. `secrets` are the stack's, as
    /// [`crate::orchestrator::Orchestrator::secrets`] lists them.
    fn all(stack: &Stack, secrets: Option<&[StackSecret]>) -> Vec<Self> {
        let prefix = format!("{}/", stack.name);
        stack
            .services
            .iter()
            .flat_map(|(service, spec)| {
                let prefix = &prefix;
                spec.files.iter().map(move |(path, file)| {
                    Self::new(service.as_ref(), path, file, prefix, secrets)
                })
            })
            .collect()
    }

    fn new(
        service: &str,
        path: &ContainerPath,
        file: &ConfigFile,
        prefix: &str,
        secrets: Option<&[StackSecret]>,
    ) -> Self {
        let content = match &file.source {
            FileSource::Inline(content) => FileContent::Inline {
                size: FileSize(content.len()).to_string(),
            },
            FileSource::Secret(full) => {
                let name = full.strip_prefix(prefix).unwrap_or(full);
                FileContent::Secret {
                    full: full.clone(),
                    set: secrets.map(|secrets| {
                        secrets
                            .iter()
                            .any(|s| s.name == name && s.updated_at.is_some())
                    }),
                }
            }
        };
        Self {
            service: service.to_owned(),
            path: path.to_string(),
            mode: file.resolved_mode().to_string(),
            owner: match file.ownership() {
                Ownership::Ids(owner) => owner.to_string(),
                Ownership::ContainerUser => "container user".to_owned(),
            },
            content,
        }
    }
}

/// A file's size as the files card shows it: `812 B`, `1.5 KiB`.
struct FileSize(usize);

impl std::fmt::Display for FileSize {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            bytes @ 0..1024 => write!(f, "{bytes} B"),
            // Tenths of a KiB, rounded up so a file never looks smaller than it is.
            bytes => {
                let tenths = (bytes * 10).div_ceil(1024);
                write!(f, "{}.{} KiB", tenths / 10, tenths % 10)
            }
        }
    }
}

/// A named volume of the stack: its podman name, where the active revision mounts it, its size
/// and whether the danger zone may delete it on its own.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct VolumeView {
    /// `hoster-<stack>-<volume>` (ADR-0030).
    pub(super) name: String,
    /// Its size on disk, `—` until it is read or when podman does not report it.
    size: VolumeSize,
    /// `service:/path`, for every service of the active revision that mounts it; empty for a
    /// volume only an earlier revision declared.
    mounts: Vec<String>,
    standing: VolumeStanding,
}

impl VolumeView {
    /// The `volumes` of `status`'s revisions, by name, with where its active revision mounts
    /// each. The active revision adds none when it does not parse (it did when it was applied,
    /// so only a newer hoster could refuse it).
    pub(super) fn all(status: &StackStatus, volumes: Vec<StackVolume>) -> Vec<Self> {
        let mut views: BTreeMap<String, Self> = volumes
            .into_iter()
            .map(|volume| {
                let view = Self {
                    name: volume.name.clone(),
                    size: VolumeSize::default(),
                    mounts: Vec::new(),
                    standing: volume.standing,
                };
                (volume.name, view)
            })
            .collect();
        if let Ok(stack) = status.revision.toml.parse::<Stack>() {
            for (service, mount) in VolumeMount::of(&stack) {
                views
                    .entry(mount.volume().to_owned())
                    .or_insert_with(|| Self {
                        name: mount.volume().to_owned(),
                        size: VolumeSize::default(),
                        mounts: Vec::new(),
                        standing: VolumeStanding::InForce(InForce::Active(
                            status.revision.revision,
                        )),
                    })
                    .mounts
                    .push(format!("{service}:{}", mount.target()));
            }
        }
        views.into_values().collect()
    }

    /// Whether its row offers to delete it.
    fn deletable(&self) -> bool {
        self.standing == VolumeStanding::Kept
    }

    /// Why its row does not offer to delete it.
    fn reason(&self) -> String {
        match &self.standing {
            VolumeStanding::Kept => String::new(),
            VolumeStanding::InForce(InForce::Active(_)) => {
                "the current stack file mounts it".to_owned()
            }
            VolumeStanding::InForce(InForce::Committed(revision)) => format!(
                "revision {revision}, the one last deployed, still mounts it; deploy the active \
                 revision first"
            ),
            VolumeStanding::NotLabelled { owner: Some(owner) } => {
                format!("labelled for stack {owner}, so it is not deleted here")
            }
            VolumeStanding::Unknown { revision } => format!(
                "revision {revision} no longer parses, so whether it mounts this volume is not \
                 known; it is not deleted here"
            ),
            VolumeStanding::NotLabelled { owner: None } => {
                "not labelled by hoster (restored by hand?), so it is not deleted here".to_owned()
            }
        }
    }
}

/// A volume's size as the overview shows it (ADR-0078 §7): `4.2 GiB`, or `—` when it is unknown
/// or not read yet (ADR-0066). In the markup it is the target the sizes loaded after the page
/// replace, found by the volume's name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct VolumeSize(Option<u64>);

impl VolumeSize {
    /// The size of volume `name` in `inventory`; unknown when podman did not report it.
    pub(super) fn of(name: &str, inventory: &ImageInventory) -> Self {
        Self(inventory.volume(name).and_then(|volume| volume.size))
    }
}

impl std::fmt::Display for VolumeSize {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Bytes::from(self.0).fmt(f)
    }
}

/// A refused webhook attempt, with the claims that help write the `[deploy]` rule.
#[derive(Debug)]
struct RejectionView {
    at: String,
    reason: String,
    repository: String,
    repository_id: String,
    git_ref: String,
    environment: String,
    /// The `workflow_ref` claim (ADR-0047).
    workflow_ref: String,
    /// The `job_workflow_ref` claim, the value a `[deploy]` rule names, when it differs from
    /// `workflow_ref` (a reusable workflow).
    job_workflow_ref: Option<String>,
    actor: String,
    run_id: String,
}

impl From<&WebhookRejection> for RejectionView {
    fn from(rejection: &WebhookRejection) -> Self {
        Self {
            at: When(rejection.at).to_string(),
            reason: rejection.reason.clone(),
            repository: rejection.repository.clone(),
            repository_id: rejection.repository_id.clone(),
            git_ref: rejection.git_ref.clone(),
            environment: rejection.environment.clone().unwrap_or_default(),
            workflow_ref: rejection.workflow_ref.clone().unwrap_or_default(),
            job_workflow_ref: rejection
                .job_workflow_ref
                .clone()
                .filter(|job| Some(job) != rejection.workflow_ref.as_ref()),
            actor: rejection.actor.clone(),
            run_id: rejection.run_id.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::stacks::tests::{NOTES, notes_status, revision};

    #[test]
    fn volumes_are_listed_once_with_every_mount() {
        let toml = format!(
            "{NOTES}\n[services.api.volumes]\ndata = \"/data\"\n\n[services.storage.volumes]\ndata = \"/srv\"\ncache = \"/cache\"\n"
        );
        let mut status = notes_status();
        status.revision = revision("notes", 1, &toml);
        let active = VolumeStanding::InForce(InForce::Active(1));
        let volumes = vec![
            StackVolume {
                name: "hoster-notes-cache".into(),
                standing: active.clone(),
            },
            StackVolume {
                name: "hoster-notes-old".into(),
                standing: VolumeStanding::Kept,
            },
        ];
        let views = VolumeView::all(&status, volumes);
        assert_eq!(
            views,
            [
                VolumeView {
                    name: "hoster-notes-cache".into(),
                    size: VolumeSize::default(),
                    mounts: vec!["storage:/cache".into()],
                    standing: active.clone(),
                },
                VolumeView {
                    name: "hoster-notes-data".into(),
                    size: VolumeSize::default(),
                    mounts: vec!["api:/data".into(), "storage:/srv".into()],
                    standing: active,
                },
                VolumeView {
                    name: "hoster-notes-old".into(),
                    size: VolumeSize::default(),
                    mounts: Vec::new(),
                    standing: VolumeStanding::Kept,
                },
            ]
        );
        assert_eq!(
            views.iter().map(VolumeView::deletable).collect::<Vec<_>>(),
            [false, false, true]
        );
        assert_eq!(views[0].reason(), "the current stack file mounts it");
        assert!(VolumeView::all(&notes_status(), Vec::new()).is_empty());
    }

    #[test]
    fn a_volume_that_is_not_deletable_says_why() {
        let view = |standing| VolumeView {
            name: "hoster-notes-old".into(),
            size: VolumeSize::default(),
            mounts: Vec::new(),
            standing,
        };
        assert!(
            view(VolumeStanding::InForce(InForce::Committed(2)))
                .reason()
                .starts_with("revision 2, the one last deployed, still mounts it")
        );
        assert!(
            view(VolumeStanding::NotLabelled {
                owner: Some("notes-old".into())
            })
            .reason()
            .contains("labelled for stack notes-old")
        );
        assert!(
            view(VolumeStanding::NotLabelled { owner: None })
                .reason()
                .contains("not labelled by hoster")
        );
    }

    #[test]
    fn the_danger_zone_names_the_services_and_routes() {
        let view = StackView::new(
            &notes_status(),
            Vec::new(),
            None,
            Ok(StackContainers::default()),
            RecentEvents::of_stack("notes", Some(Vec::new()), std::time::SystemTime::now()),
            &Readings::default(),
            Actions::default(),
        );
        assert_eq!(view.service_names(), "api, storage");
        assert_eq!(view.ci_built().count(), 1);
        assert_eq!(view.routes, ["notes.example.com"]);
    }
}
