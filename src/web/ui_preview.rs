//! The UI preview: every admin page rendered with fixture data into static files, for looking at
//! the design in a browser without running hoster (epic 8bf, ADR-0054). It is an ignored test,
//! so the normal test run skips it:
//!
//! ```sh
//! cargo test ui_preview -- --ignored
//! python3 -m http.server --bind 127.0.0.1 8765 -d target/ui-preview
//! # then open http://127.0.0.1:8765/pages.html
//! ```
//!
//! The app is the one the web tests use ([`TestApp`]: fake orchestrator, runtime, certificates,
//! registries and statistics) with a signed-in session. Each page is fetched through the router
//! and written at its own URL path (`/stacks/notes` → `stacks/notes/index.html`), so links
//! between pages work when the directory is served; the hashed assets (stylesheet, fonts, icon
//! sprite, htmx) go to `assets/` under the names the pages reference. Results of htmx actions
//! (an apply preview, an update check, …) are written as variants under `states/`, the page
//! with the partial put into its target element. `empty/` holds the pages of an app with no
//! stacks, deployments, certificates, registries or containers. `pages.html` links them all.
//!
//! Live parts (the dashboard stream, deployment progress, log follow, the sidebar host card's
//! poll) cannot connect when the files are served statically, so their `hx-sse:connect` (or
//! poll) attributes are left out and their first content is rendered into the page instead.
//!
//! When a page gains a state the fixtures cannot show yet, extend [`Fixtures`].

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt as _;

use super::assets::Assets;
use super::certificates::{AcmeDirectory, CertOverview, CertOwner, CertRow};
use super::charts::{
    Buckets, LineChart, Percentiles, SeverityBars, SeverityCounts, Sparkline, StackedBars, Timeline,
};
use super::settings::{EffectiveConfig, Settings};
use super::system::{Facts, FakeStorage, LogFigures, LogHealth, StorageSection, System};
use super::ui::Tone;
use crate::acme::{Backoff, DnsMismatch, DnsVerdict, Validity};
use crate::config::ConfigSource;
use crate::health::{HealthStats, HealthStatus};
use crate::notify::{Letterhead, Mail, Notice};
use crate::orchestrator::{
    CertStatus, CheckOutcome, ExitReason, MemoryLimit, RestartStats, ServiceState, ServiceStatus,
    StackStatus,
};
use crate::registry::{RegistryCheck, RegistryCredential};
use crate::routing::{Owner, RouteEntry, RouteOwner, Target};
use crate::runtime::{
    ContainerRuntime, ContainerSpec, ContainerState, LogLine, LogStream, NetworkSpec, Operation,
    PortBinding, RuntimeError, ServiceGeneration, label,
};
use crate::stack::{ByteSize, RouteTimeouts};
use crate::stats::{CertExpiry, Histogram, Range, RequestOutcome, StatusClass, StatusCounts};
use crate::store::{
    ContentHash, Deployment, DeploymentEvent, DeploymentId, DeploymentOutcome, DeploymentSource,
    DeploymentState, DigestSet, Event, EventId, EventKind, Provenance, Resolution, RevisionId,
    Severity, StackRevision, Timestamp, TrafficBucket, TrafficCounts, TrafficSeries,
    WebhookRejection,
};
use crate::supervisor::ShutdownRequest;
use crate::update::fake::{FakeReleases, Host, script};
use crate::web::auth::tests::{Browser, TestApp};
use crate::web::stacks::tests::{FORM, NOTES, encoded, post};

const DAY: Duration = Duration::from_secs(86_400);
const HOUR: Duration = Duration::from_secs(3_600);

const BLOG: &str = r#"version = 1
name = "blog"

[services.web]
image = "ghcr.io/acme/blog"

[[services.web.routes]]
host = "blog.example.com"
port = 8080

[[services.web.routes]]
host = "www.blog.example.com"
port = 8080

[services.worker]
image = "ghcr.io/acme/blog-worker"
depends_on = ["web"]
init = true
limits = { memory = "256MiB", pids = 256, cpus = 0.5 }

[services.cache]
image = "docker.io/library/redis:7"
"#;

/// A stack the operator stopped whole (ADR-0077): its database, and with it the two services
/// that depend on it.
const CRM: &str = r#"version = 1
name = "crm"

[services.db]
image = "docker.io/library/postgres:17"

[services.app]
image = "ghcr.io/acme/crm"
depends_on = ["db"]

[[services.app.routes]]
host = "crm.example.com"
port = 8080

[services.worker]
image = "ghcr.io/acme/crm-worker"
depends_on = ["db"]
"#;

const SHOP: &str = r#"version = 1
name = "shop"

[services.storefront]
image = "ghcr.io/acme/storefront"

[[services.storefront.routes]]
host = "shop.example.com"
port = 3000

[services.db]
image = "docker.io/library/postgres:17"
shm_size = "256MiB"
tmpfs = { "/tmp" = "64MiB", "/run/postgresql" = "1MiB" }
limits = { memory = "1GiB" }

[services.db.volumes]
pgdata = "/var/lib/postgresql/data"
backups = "/backups"
"#;

const WIKI: &str = r#"version = 1
name = "wiki"

[services.app]
image = "ghcr.io/acme/wiki"

[[services.app.routes]]
host = "wiki.example.com"
port = 8080
"#;

const DOCS: &str = r#"version = 1
name = "docs"

[services.site]
image = "ghcr.io/acme/docs"

[[services.site.routes]]
host = "acme.example.com"
prefix = "/docs"
strip_prefix = true
port = 8080
timeouts = { read = "60s", idle = "120s" }

[[services.site.routes]]
host = "docs.example.com"
port = 8080
"#;

fn digest(n: u8) -> String {
    format!("sha256:{}", format!("{n:02x}").repeat(32))
}

fn ago(d: Duration) -> Timestamp {
    Timestamp::now() - d
}

/// Where the preview is written: `target/ui-preview` of this crate.
fn out_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("target/ui-preview")
}

/// The fixture data: one builder per fake, each covering the states its pages can show.
struct Fixtures;

impl Fixtures {
    /// notes' updates: storage's tag moved two hours ago, a minor and a major were found a
    /// day ago, and api could not be checked.
    fn updates() -> crate::orchestrator::StackUpdates {
        use crate::orchestrator::UpdateOffer;
        use crate::store::UpdateKind;
        let offer = |kind, to: &str, digest: Option<String>, seen| UpdateOffer {
            kind,
            services: vec!["storage".into()],
            from: "1.0.0".into(),
            to: to.into(),
            digest: digest.map(|d| d.parse().unwrap()),
            first_seen: seen,
        };
        crate::orchestrator::StackUpdates {
            offers: vec![
                offer(
                    UpdateKind::Digest,
                    "1.0.0",
                    Some(digest(0xbb)),
                    ago(2 * HOUR),
                ),
                offer(UpdateKind::Minor, "1.1.0", None, ago(DAY)),
                offer(UpdateKind::Major, "2.0.0", None, ago(DAY)),
            ],
            errors: Vec::new(),
            checked_at: Some(ago(Duration::from_secs(20 * 60))),
        }
    }
}

impl Fixtures {
    fn revision(stack: &str, number: u32, toml: &str) -> StackRevision {
        StackRevision {
            id: RevisionId::from(i64::from(number)),
            stack: stack.into(),
            revision: number,
            toml: toml.into(),
            hash: ContentHash::of(toml),
            created_at: ago(3 * DAY),
        }
    }

    fn deployment(stack: &str, id: i64, state: DeploymentState, age: Duration) -> Deployment {
        let created_at = ago(age);
        Deployment {
            id: DeploymentId::from(id),
            stack: stack.into(),
            revision: Some(RevisionId::from(1)),
            generation: Some(2),
            state,
            source: DeploymentSource::Apply,
            target: DigestSet::from([("api".into(), digest(1))]),
            provenance: None,
            error: None,
            created_at,
            updated_at: created_at + Duration::from_secs(14),
            committed_at: None,
            finished_at: state
                .is_terminal()
                .then_some(created_at + Duration::from_secs(14)),
            skipped: Vec::new(),
        }
    }

    fn service(
        name: &str,
        state: ServiceState,
        health: HealthStatus,
        restarts: u32,
        crash_looping: bool,
    ) -> ServiceStatus {
        ServiceStatus {
            name: name.into(),
            image: format!("ghcr.io/acme/{name}"),
            ci_built: true,
            state,
            restarts: RestartStats {
                restarts,
                crash_looping,
                last_exit: crash_looping.then_some(ExitReason::OomKilled(MemoryLimit(Some(
                    ByteSize::mebibytes(256),
                )))),
            },
            health: HealthStats {
                status: health,
                last: (health != HealthStatus::Unknown)
                    .then(|| format!("GET /healthz of {name}: {}", Self::probe(health))),
                ..HealthStats::default()
            },
            waiting_for: Vec::new(),
        }
    }

    fn probe(health: HealthStatus) -> &'static str {
        match health {
            HealthStatus::Healthy => "200",
            _ => "503 Service Unavailable",
        }
    }

    fn running(generation: u32, n: u8) -> ServiceState {
        ServiceState::Running {
            generation,
            digest: digest(n),
        }
    }

    /// Stopped by `by` `age` ago (ADR-0077).
    fn stopped(generation: u32, n: u8, by: &str, age: Duration) -> ServiceState {
        ServiceState::Stopped {
            generation,
            digest: digest(n),
            since: ago(age),
            by: Some(by.into()),
        }
    }

    /// The OIDC claims of a webhook deploy of `notes` (ADR-0047).
    fn provenance() -> Provenance {
        Provenance {
            repository: "acme/notes".into(),
            sha: "4f2a9c1e8b7d6a5f4e3d2c1b0a9f8e7d6c5b4a39".into(),
            git_ref: "refs/tags/v1.4.2".into(),
            run_id: "11223300".into(),
            actor: "octocat".into(),
            tag: Some("v1.4.2".into()),
        }
    }

    fn rejection() -> WebhookRejection {
        WebhookRejection {
            stack: "notes".into(),
            reason: "the [deploy] rule allows refs/tags/v*, not refs/heads/main".into(),
            repository: "acme/notes".into(),
            repository_id: "812345678".into(),
            git_ref: "refs/heads/main".into(),
            environment: None,
            workflow_ref: Some("acme/notes/.github/workflows/deploy.yml@refs/heads/main".into()),
            job_workflow_ref: None,
            actor: "octocat".into(),
            run_id: "11223344".into(),
            at: ago(2 * HOUR),
        }
    }

    /// `notes` healthy and live (with a refused webhook), `blog` with a crash-looping worker,
    /// `shop` mid-deployment with one queued, `wiki` whose latest deploy failed, `docs` waiting
    /// for its first digest (with a route under a prefix).
    /// notes' stack file, with limits on api for the services table's meters.
    fn notes_toml() -> String {
        format!("{NOTES}\n[services.api.limits]\nmemory = \"512MiB\"\ncpus = 1.5\n")
    }

    fn stacks() -> Vec<StackStatus> {
        let mut notes_api =
            Self::service("api", Self::running(2, 1), HealthStatus::Healthy, 0, false);
        notes_api.image = "ghcr.io/acme/notes-api".into();
        let mut storage = Self::service(
            "storage",
            Self::running(2, 0xaa),
            HealthStatus::Unknown,
            1,
            false,
        );
        storage.image = "docker.io/rustfs/rustfs:1.0.0".into();
        storage.ci_built = false;
        let mut wiki_last = Self::deployment(
            "wiki",
            12,
            DeploymentState::Failed,
            40 * 60 * Duration::from_secs(1),
        );
        wiki_last.error = Some("health check of <app> timed out after 60 s".into());
        let mut cache = Self::service(
            "cache",
            // Deployed again while stopped (ADR-0077 §3): generation 5 was created, never
            // started.
            Self::stopped(5, 0xcd, "octocat", 3 * HOUR),
            HealthStatus::Unknown,
            0,
            false,
        );
        cache.image = "docker.io/library/redis:7".into();
        cache.ci_built = false;
        let crm = |name: &str, n| {
            let mut service = Self::service(
                name,
                Self::stopped(3, n, "lhelge", 26 * HOUR),
                HealthStatus::Unknown,
                0,
                false,
            );
            if name == "db" {
                service.image = "docker.io/library/postgres:17".into();
                service.ci_built = false;
            }
            service
        };
        let mut notes_last = Self::deployment("notes", 3, DeploymentState::Live, 2 * DAY);
        notes_last.source = DeploymentSource::Webhook;
        notes_last.provenance = Some(Self::provenance());
        vec![
            StackStatus {
                name: "notes".into(),
                committed: None,
                revision: Self::revision("notes", 1, &Self::notes_toml()),
                services: vec![notes_api, storage],
                active: None,
                queued: None,
                last: Some(notes_last),
                flag: None,
                stopped: 0,
                rejections: vec![Self::rejection()],
            },
            StackStatus {
                name: "blog".into(),
                committed: None,
                revision: Self::revision("blog", 4, BLOG),
                services: vec![
                    Self::service("web", Self::running(4, 2), HealthStatus::Healthy, 0, false),
                    Self::service(
                        "worker",
                        Self::running(4, 3),
                        HealthStatus::Unhealthy,
                        6,
                        true,
                    ),
                    cache,
                ],
                active: None,
                queued: None,
                last: Some(Self::blog_kept_stopped()),
                flag: None,
                stopped: 1,
                rejections: Vec::new(),
            },
            StackStatus {
                name: "shop".into(),
                committed: None,
                revision: Self::revision("shop", 2, SHOP),
                services: vec![
                    Self::service(
                        "storefront",
                        Self::running(7, 4),
                        HealthStatus::Healthy,
                        0,
                        false,
                    ),
                    Self::service(
                        "db",
                        ServiceState::NotDeployed,
                        HealthStatus::Unknown,
                        0,
                        false,
                    ),
                ],
                active: Some((DeploymentId::from(15), DeploymentState::Pulling)),
                queued: Some(DeploymentId::from(16)),
                last: Some(Self::deployment(
                    "shop",
                    16,
                    DeploymentState::Queued,
                    Duration::from_secs(5),
                )),
                flag: None,
                stopped: 0,
                rejections: Vec::new(),
            },
            StackStatus {
                name: "wiki".into(),
                committed: None,
                revision: Self::revision("wiki", 1, WIKI),
                services: vec![Self::service(
                    "app",
                    ServiceState::AwaitingFirstDigest,
                    HealthStatus::Unknown,
                    0,
                    false,
                )],
                active: None,
                queued: None,
                last: Some(wiki_last),
                flag: Some(
                    "revision 1: deploy failed: health check of <app> timed out after 60 s".into(),
                ),
                stopped: 0,
                rejections: Vec::new(),
            },
            StackStatus {
                name: "crm".into(),
                committed: None,
                revision: Self::revision("crm", 2, CRM),
                services: vec![crm("app", 0x31), crm("db", 0x32), crm("worker", 0x33)],
                active: None,
                queued: None,
                last: Some(Self::deployment("crm", 5, DeploymentState::Live, 3 * DAY)),
                flag: None,
                stopped: 3,
                rejections: Vec::new(),
            },
            StackStatus {
                name: "docs".into(),
                committed: None,
                revision: Self::revision("docs", 1, DOCS),
                services: vec![Self::service(
                    "site",
                    ServiceState::AwaitingFirstDigest,
                    HealthStatus::Unknown,
                    0,
                    false,
                )],
                active: None,
                queued: None,
                last: None,
                flag: None,
                stopped: 0,
                rejections: Vec::new(),
            },
        ]
    }

    /// blog's latest deployment: it went live after the operator stopped cache, so it deployed
    /// cache without starting it (ADR-0077 §3).
    fn blog_kept_stopped() -> Deployment {
        let mut kept = Self::deployment("blog", 10, DeploymentState::Live, 2 * HOUR);
        kept.generation = Some(5);
        kept.target = DigestSet::from([
            ("cache".into(), digest(0xcd)),
            ("web".into(), digest(2)),
            ("worker".into(), digest(3)),
        ]);
        kept.skipped = vec!["cache".into()];
        kept
    }

    /// The history of `notes`: live (with transitions), a failed webhook deploy (with
    /// provenance), one in progress, one queued behind it, a rejected one, a superseded one, a
    /// no-op and an older one that went live with warnings.
    fn deployments() -> Vec<(Deployment, Vec<DeploymentEvent>)> {
        let event = |from, to, message: Option<&str>, at| DeploymentEvent {
            from,
            to,
            message: message.map(str::to_owned),
            at,
        };
        let mut live = Self::deployment("notes", 3, DeploymentState::Live, 2 * DAY);
        live.source = DeploymentSource::Webhook;
        live.provenance = Some(Self::provenance());
        let t = live.created_at;
        let s = Duration::from_secs;
        let live_events = vec![
            event(None, DeploymentState::Received, None, t),
            event(
                Some(DeploymentState::Received),
                DeploymentState::Validating,
                None,
                t + s(1),
            ),
            event(
                Some(DeploymentState::Validating),
                DeploymentState::Pulling,
                None,
                t + s(1),
            ),
            event(
                Some(DeploymentState::Pulling),
                DeploymentState::Starting,
                Some("pulled ghcr.io/acme/notes-api"),
                t + s(6),
            ),
            event(
                Some(DeploymentState::Starting),
                DeploymentState::HealthChecking,
                None,
                t + s(7),
            ),
            event(
                Some(DeploymentState::HealthChecking),
                DeploymentState::Switching,
                Some("api healthy after 2 probes"),
                t + s(11),
            ),
            event(
                Some(DeploymentState::Switching),
                DeploymentState::Draining,
                None,
                t + s(11),
            ),
            event(
                Some(DeploymentState::Draining),
                DeploymentState::CleaningUp,
                None,
                t + s(13),
            ),
            event(
                Some(DeploymentState::CleaningUp),
                DeploymentState::Live,
                None,
                t + s(14),
            ),
        ];
        let mut failed = Self::deployment("notes", 4, DeploymentState::Failed, DAY);
        failed.source = DeploymentSource::Webhook;
        failed.error = Some("health check of <api> timed out".into());
        failed.target = DigestSet::from([("api".into(), digest(5))]);
        failed.provenance = Some(Self::provenance());
        let f = failed.created_at;
        let failed_events = vec![
            event(None, DeploymentState::Received, None, f),
            event(
                Some(DeploymentState::Received),
                DeploymentState::Pulling,
                None,
                f + s(1),
            ),
            event(
                Some(DeploymentState::Pulling),
                DeploymentState::Starting,
                None,
                f + s(4),
            ),
            event(
                Some(DeploymentState::Starting),
                DeploymentState::HealthChecking,
                None,
                f + s(5),
            ),
            event(
                Some(DeploymentState::HealthChecking),
                DeploymentState::Aborting,
                Some("health check of <api> timed out"),
                f + s(65),
            ),
            event(
                Some(DeploymentState::Aborting),
                DeploymentState::Failed,
                None,
                f + s(66),
            ),
        ];
        let running = Self::deployment(
            "notes",
            7,
            DeploymentState::HealthChecking,
            Duration::from_secs(20),
        );
        let r = running.created_at;
        let running_events = vec![
            event(None, DeploymentState::Received, None, r),
            event(
                Some(DeploymentState::Received),
                DeploymentState::Pulling,
                None,
                r + s(1),
            ),
            event(
                Some(DeploymentState::Pulling),
                DeploymentState::Starting,
                None,
                r + s(8),
            ),
            event(
                Some(DeploymentState::Starting),
                DeploymentState::Starting,
                Some("starting storage"),
                r + s(8),
            ),
            event(
                Some(DeploymentState::Starting),
                DeploymentState::HealthChecking,
                None,
                r + s(9),
            ),
            event(
                Some(DeploymentState::HealthChecking),
                DeploymentState::HealthChecking,
                Some("checking storage with exec: rustfs health, declared in health.exec"),
                r + s(9),
            ),
            event(
                Some(DeploymentState::HealthChecking),
                DeploymentState::HealthChecking,
                Some(
                    r#"health probe exec: rustfs health: exit 1, output "error: connecting to 127.0.0.1:9000\nconnection refused""#,
                ),
                r + s(10),
            ),
            event(
                Some(DeploymentState::HealthChecking),
                DeploymentState::HealthChecking,
                Some("storage healthy after 4s 112ms; starting api"),
                r + s(13),
            ),
        ];
        let superseded = Self::deployment("notes", 6, DeploymentState::Superseded, 3 * HOUR);
        let mut cancelled = Self::deployment("notes", 5, DeploymentState::Failed, 5 * HOUR);
        cancelled.source = DeploymentSource::Manual;
        cancelled.error = Some(crate::orchestrator::CANCELLED.into());
        let mut noop = Self::deployment("notes", 2, DeploymentState::Noop, 3 * DAY);
        noop.source = DeploymentSource::Poller;
        // An older deployment that went live, with warnings, which the history offers to roll
        // back to.
        let mut first = Self::deployment("notes", 1, DeploymentState::LiveWithWarnings, 5 * DAY);
        first.source = DeploymentSource::Manual;
        first.target =
            DigestSet::from([("api".into(), digest(7)), ("storage".into(), digest(0xaa))]);
        first.finished_at = Some(first.created_at + Duration::from_secs(72));
        let w = first.created_at;
        let first_events = vec![
            event(None, DeploymentState::Received, None, w),
            event(
                Some(DeploymentState::Received),
                DeploymentState::Pulling,
                None,
                w + s(1),
            ),
            event(
                Some(DeploymentState::Pulling),
                DeploymentState::Switching,
                None,
                w + s(64),
            ),
            event(
                Some(DeploymentState::Switching),
                DeploymentState::LiveWithWarnings,
                Some("the old api container did not stop within 30 s and was killed"),
                w + s(72),
            ),
        ];
        // Waiting behind the running deployment.
        let mut queued =
            Self::deployment("notes", 8, DeploymentState::Queued, Duration::from_secs(5));
        queued.source = DeploymentSource::Poller;
        // Refused before anything ran.
        let mut rejected = Self::deployment(
            "notes",
            9,
            DeploymentState::Rejected,
            Duration::from_secs(2),
        );
        rejected.revision = None;
        rejected.generation = None;
        rejected.target = DigestSet::default();
        rejected.finished_at = Some(rejected.created_at);
        rejected.error = Some("stack file: service `api` has no image".into());
        // blog's: cache, stopped, is created but never started, and named as kept stopped.
        let blog = Self::blog_kept_stopped();
        let b = blog.created_at;
        let blog_events = vec![
            event(None, DeploymentState::Received, None, b),
            event(
                Some(DeploymentState::Received),
                DeploymentState::Pulling,
                None,
                b + s(1),
            ),
            event(
                Some(DeploymentState::Pulling),
                DeploymentState::Starting,
                None,
                b + s(6),
            ),
            event(
                Some(DeploymentState::Starting),
                DeploymentState::Starting,
                Some("creating cache without starting it: it is stopped"),
                b + s(6),
            ),
            event(
                Some(DeploymentState::Starting),
                DeploymentState::Starting,
                Some("starting web"),
                b + s(6),
            ),
            event(
                Some(DeploymentState::Starting),
                DeploymentState::Switching,
                None,
                b + s(12),
            ),
            event(
                Some(DeploymentState::CleaningUp),
                DeploymentState::CleaningUp,
                Some("cache: deployed, kept stopped (stopped by @octocat on 2026-12-19T09:30:00Z)"),
                b + s(13),
            ),
            event(
                Some(DeploymentState::CleaningUp),
                DeploymentState::Live,
                None,
                b + s(14),
            ),
        ];
        vec![
            (first, first_events),
            (queued, Vec::new()),
            (rejected, Vec::new()),
            (noop, Vec::new()),
            (cancelled, Vec::new()),
            (live, live_events),
            (failed, failed_events),
            (superseded, Vec::new()),
            (running, running_events),
            // shop's last good deployment, which its Redeploy queues behind the running one.
            (
                Self::deployment("shop", 14, DeploymentState::Live, DAY),
                Vec::new(),
            ),
            (blog, blog_events),
        ]
    }

    /// The event log: one event of each severity, with and without a page or a meta line.
    fn events() -> Vec<Event> {
        let event = |id: i64, age: Duration, kind, severity, message: &str| Event {
            id: EventId::from(id),
            at: ago(age),
            kind,
            severity,
            stack: None,
            subject: None,
            message: message.into(),
            meta: None,
        };
        vec![
            // The service actions (ADR-0077), in the words of `StackEvents` and
            // `StoppedEvents`.
            Event {
                stack: Some("blog".into()),
                subject: Some("/stacks/blog".into()),
                meta: Some("check failed · by @octocat".into()),
                ..event(
                    11,
                    Duration::from_secs(20),
                    EventKind::ServiceRestarted,
                    Severity::Warning,
                    "Restarted worker of blog, but its check did not pass: GET /healthz on container port 8080 answered 503 Service Unavailable",
                )
            },
            Event {
                stack: Some("crm".into()),
                subject: Some("/stacks/crm".into()),
                meta: Some("check passed · by @lhelge".into()),
                ..event(
                    10,
                    Duration::from_secs(30),
                    EventKind::ServiceStarted,
                    Severity::Info,
                    "Started db of crm; its check passed",
                )
            },
            Event {
                stack: Some("crm".into()),
                subject: Some("/stacks/crm".into()),
                meta: Some("by @lhelge".into()),
                ..event(
                    9,
                    2 * HOUR,
                    EventKind::ServiceStillStopped,
                    Severity::Warning,
                    "crm: db has been stopped for 24 hours (stopped by @lhelge)",
                )
            },
            Event {
                stack: Some("blog".into()),
                subject: Some("/stacks/blog".into()),
                meta: Some("stopped cache · by @octocat".into()),
                ..event(
                    8,
                    3 * HOUR,
                    EventKind::ServiceStopped,
                    Severity::Info,
                    "Stopped cache of blog",
                )
            },
            Event {
                stack: Some("crm".into()),
                subject: Some("/stacks/crm".into()),
                meta: Some("stopped db, app, worker · by @lhelge".into()),
                ..event(
                    7,
                    26 * HOUR,
                    EventKind::ServiceStopped,
                    Severity::Info,
                    "Stopped db of crm and its dependents app, worker",
                )
            },
            Event {
                stack: Some("notes".into()),
                subject: Some("/stacks/notes/deployments/41".into()),
                meta: Some("a91f3c2 · webhook · ghcr.io/acme/notes-api".into()),
                ..event(
                    6,
                    Duration::from_secs(40),
                    EventKind::DeployStarted,
                    Severity::Info,
                    "notes deploy started",
                )
            },
            Event {
                stack: Some("shop".into()),
                subject: Some("/stacks/shop".into()),
                meta: Some("generation 7 · attempt 4".into()),
                ..event(
                    5,
                    11 * Duration::from_secs(60),
                    EventKind::ContainerRestarted,
                    Severity::Warning,
                    "Restarted shop/web: OOM-killed (limit 256MiB)",
                )
            },
            Event {
                subject: Some("/certificates".into()),
                meta: Some("HTTP-01 · next try in 1 h".into()),
                ..event(
                    4,
                    2 * HOUR,
                    EventKind::CertificateFailed,
                    Severity::Error,
                    "Renewing the certificate for wiki.example.net failed",
                )
            },
            Event {
                stack: Some("notes".into()),
                subject: Some("/stacks/notes/deployments/40".into()),
                meta: Some("4e0b7d1 · webhook · 41 s".into()),
                ..event(
                    3,
                    5 * HOUR,
                    EventKind::DeploySucceeded,
                    Severity::Success,
                    "notes deployed",
                )
            },
            Event {
                subject: Some("/system".into()),
                meta: Some("v0.4.0".into()),
                ..event(
                    2,
                    DAY,
                    EventKind::HosterStarted,
                    Severity::Info,
                    "hoster started",
                )
            },
            event(
                1,
                3 * DAY,
                EventKind::SecretSet,
                Severity::Info,
                "octocat set the secret notes/db",
            ),
        ]
    }

    /// Valid, due for renewal, expiring, failing to renew a certificate that expires soon,
    /// failing behind a DNS mismatch while backing off without a certificate, and not attempted
    /// yet.
    fn certificates() -> CertOverview {
        let now = SystemTime::now();
        let status = |set: &dyn Fn(&mut CertStatus)| {
            let mut status = CertStatus::default();
            set(&mut status);
            status
        };
        let stack = |name: &str| CertOwner::Stacks(vec![name.to_owned()]);
        let issued = |host: &str, owner: CertOwner, left: Duration| CertRow {
            host: host.into(),
            issuer: Some("Let's Encrypt R11".into()),
            validity: Some(Validity {
                not_before: now + left - 90 * DAY,
                not_after: now + left,
            }),
            details: Some(super::certificates::tests::details(host, now)),
            status: status(&|s| s.dns_checked = true),
            backoff: None,
            owner,
        };
        CertOverview {
            source: "the A/AAAA records of admin.example.com".into(),
            public: ["192.0.2.1".parse().unwrap(), "2001:db8::1".parse().unwrap()].into(),
            hosts: vec![
                issued("admin.example.com", CertOwner::Admin, 61 * DAY),
                CertRow {
                    status: status(&|s| {
                        s.error = Some(
                            "urn:ietf:params:acme:error:rateLimited: too many failed authorizations recently".into(),
                        );
                        s.retry_at = Some(now + 2 * HOUR);
                        s.dns_checked = true;
                    }),
                    backoff: Some(Backoff {
                        failures: 4,
                        retry_at: now + 2 * HOUR,
                    }),
                    ..issued("blog.example.com", stack("blog"), 3 * DAY)
                },
                issued("docs.example.com", stack("docs"), 21 * DAY),
                issued("acme.example.com", stack("docs"), 44 * DAY),
                CertRow {
                    host: "shop.example.com".into(),
                    issuer: None,
                    validity: None,
                    details: None,
                    status: status(&|s| {
                        s.error = Some(
                            "urn:ietf:params:acme:error:connection: <connection refused>".into(),
                        );
                        s.retry_at = Some(now + HOUR);
                        s.dns_mismatch = Some(DnsMismatch {
                            host: "shop.example.com".into(),
                            observed: vec!["203.0.113.9".parse().unwrap()],
                            expected: vec![
                                "192.0.2.1".parse().unwrap(),
                                "2001:db8::1".parse().unwrap(),
                            ],
                        });
                        s.dns_checked = true;
                    }),
                    backoff: Some(Backoff {
                        failures: 3,
                        retry_at: now + HOUR,
                    }),
                    owner: stack("shop"),
                },
                CertRow {
                    host: "wiki.example.com".into(),
                    issuer: None,
                    validity: None,
                    details: None,
                    status: CertStatus::default(),
                    backoff: None,
                    owner: stack("wiki"),
                },
                issued("www.blog.example.com", stack("blog"), 5 * DAY),
            ],
            directory: AcmeDirectory::LetsEncryptStaging,
        }
    }

    fn route(stack: &str, service: &str, prefix: &str) -> RouteEntry {
        RouteEntry {
            owner: Owner::Route(RouteOwner {
                stack: stack.parse().unwrap(),
                service: service.parse().unwrap(),
            }),
            prefix: prefix.parse().unwrap(),
            prefix_str: prefix.into(),
            strip_prefix: false,
            target: Target::Unavailable {
                retry_after: Some(Duration::from_secs(1)),
            },
            timeouts: RouteTimeouts::default(),
            hsts: None,
        }
    }

    /// Requests of every status class, slow and fast, plus the dashboard's other statistics.
    fn statistics(app: &TestApp) {
        let ms = Duration::from_millis;
        for (host, prefix, stack, service, requests) in [
            (
                "notes.example.com",
                "/",
                "notes",
                "api",
                vec![(200, 12, 180), (304, 3, 12), (404, 8, 6)],
            ),
            (
                "blog.example.com",
                "/",
                "blog",
                "web",
                vec![(200, 40, 640), (301, 9, 30), (502, 900, 4)],
            ),
            (
                "www.blog.example.com",
                "/",
                "blog",
                "web",
                vec![(200, 15, 60), (301, 2, 41)],
            ),
            (
                "shop.example.com",
                "/",
                "shop",
                "storefront",
                vec![(200, 85, 90), (500, 1200, 2), (429, 2, 11)],
            ),
            (
                "acme.example.com",
                "/docs",
                "docs",
                "site",
                vec![(200, 4, 30)],
            ),
            // A removed stack's route, counted before it went: the dashboard's note.
            (
                "forum.example.com",
                "/",
                "forum",
                "web",
                vec![(200, 12, 9), (502, 30, 2)],
            ),
        ] {
            let route = Self::route(stack, service, prefix);
            for (status, latency, count) in requests {
                for i in 0..count {
                    app.traffic.route(host, &route).finish(RequestOutcome {
                        status: Some(status),
                        latency: ms(latency + (i % 7) * latency / 3),
                        upstream_error: status == 502,
                    });
                }
            }
        }
        // hoster's own admin UI, and requests that matched no route: the dashboard's note.
        let admin = RouteEntry {
            owner: Owner::Reserved("admin UI"),
            ..Self::route("blog", "web", "/")
        };
        for i in 0..57 {
            app.traffic
                .route("admin.example.com", &admin)
                .finish(RequestOutcome {
                    status: Some(if i % 19 == 0 { 401 } else { 200 }),
                    latency: ms(3 + i % 5),
                    upstream_error: false,
                });
        }
        for i in 0..23 {
            app.traffic.unrouted().finish(RequestOutcome {
                status: Some(if i % 4 == 0 { 400 } else { 404 }),
                latency: ms(1),
                upstream_error: false,
            });
        }
        // One request still in flight; its guard is never dropped, so it stays counted.
        std::mem::forget(
            app.traffic
                .route("blog.example.com", &Self::route("blog", "web", "/")),
        );
        let outcome = |stack: &str, state, count, mean, max| DeploymentOutcome {
            stack: stack.into(),
            state,
            count,
            mean: Duration::from_secs(mean),
            max: Duration::from_secs(max),
        };
        app.stats.deployments.lock().unwrap().extend([
            outcome("forum", DeploymentState::Live, 2, 18, 20),
            outcome("forum", DeploymentState::Failed, 1, 9, 9),
            outcome("notes", DeploymentState::Live, 7, 14, 31),
            outcome("notes", DeploymentState::Failed, 1, 66, 66),
            outcome("blog", DeploymentState::Live, 12, 22, 58),
            outcome("blog", DeploymentState::Noop, 3, 1, 2),
            outcome("shop", DeploymentState::Live, 4, 41, 95),
            outcome("wiki", DeploymentState::Failed, 2, 61, 64),
        ]);
        let now = SystemTime::now();
        app.stats.certificates.lock().unwrap().extend(
            [
                ("admin.example.com", 61 * DAY),
                ("blog.example.com", 5 * DAY),
                ("www.blog.example.com", 5 * DAY),
                ("notes.example.com", 44 * DAY),
                ("docs.example.com", 60 * DAY),
            ]
            .map(|(host, left)| CertExpiry {
                host: host.into(),
                not_after: now + left,
            }),
        );
    }

    fn registries(app: &TestApp) {
        app.registries.stored.lock().unwrap().extend([
            (
                "ghcr.io".parse().unwrap(),
                RegistryCredential::new("acme-bot", "never-shown"),
            ),
            (
                "registry.example.com".parse().unwrap(),
                RegistryCredential::new("deploy", "never-shown"),
            ),
        ]);
        app.registries
            .checks
            .lock()
            .unwrap()
            .push(("ghcr.io".into(), Ok(RegistryCheck::Authenticated)));
    }

    /// The stacks' containers: notes' api (with stdout and stderr lines) next to its draining
    /// previous generation and an internal storage, blog's web with an exited worker, and
    /// shop's storefront with the next generation starting, and one left behind by a removed
    /// `legacy` stack. Routed services publish a loopback port; each has been up for a while.
    /// A stored hour of notes: api's two generations, storage's stderr, hoster's own records
    /// and a rate-cap marker (ADR-0067, ADR-0068).
    async fn logs(app: &TestApp) {
        use crate::store::{Level, LogBatch, LogRecord, Stream};
        let now = Timestamp::now();
        let record =
            |ago: u64, service: &str, generation: u32, level: Option<Level>, message: &str| {
                LogRecord {
                    time: now - Duration::from_millis(ago),
                    stack: Some("notes".into()),
                    service: service.into(),
                    generation: Some(generation),
                    stream: if service == "hoster" {
                        Stream::Hoster
                    } else {
                        Stream::Stdout
                    },
                    level,
                    message: message.into(),
                    fields: None,
                    cut: false,
                    marker: false,
                    trace_id: None,
                    span_id: None,
                    received: None,
                }
            };
        let mut records = vec![
            record(
                2_400_000,
                "api",
                1,
                Some(Level::Info),
                "listening on 0.0.0.0:8080",
            ),
            record(
                2_100_000,
                "storage",
                2,
                None,
                "RustFS 1.0.0 serving on :9000",
            ),
            record(
                1_800_000,
                "api",
                1,
                Some(Level::Info),
                "GET /notes 200 in 14ms",
            ),
            record(
                1_500_000,
                "hoster",
                2,
                Some(Level::Info),
                "deploying generation 2 of api",
            ),
            record(
                1_480_000,
                "api",
                2,
                Some(Level::Info),
                "listening on 0.0.0.0:8080",
            ),
            record(
                1_470_000,
                "hoster",
                2,
                Some(Level::Warn),
                "health check of api failed once: connection refused",
            ),
            record(
                1_200_000,
                "api",
                2,
                Some(Level::Warn),
                "slow query: 1204 ms",
            ),
            record(900_000, "storage", 2, None, "disk usage 81% on /data"),
            record(
                600_000,
                "api",
                2,
                Some(Level::Error),
                "upstream S3 returned 503",
            ),
            record(
                300_000,
                "api",
                2,
                Some(Level::Debug),
                "cache miss for note 42",
            ),
            record(
                60_000,
                "api",
                2,
                Some(Level::Info),
                "GET /notes/42 200 in 9ms",
            ),
        ];
        records[7].stream = Stream::Stderr;
        let mut marker = record(
            450_000,
            "api",
            2,
            None,
            "dropped 312 lines: more than 200 lines a second",
        );
        marker.marker = true;
        records.push(marker);
        // Other stacks' records and hoster's own without a stack, for the Telemetry page.
        let other = |ago: u64, stack: Option<&str>, service: &str, level, message: &str| {
            let mut r = record(ago, service, 4, level, message);
            r.stack = stack.map(str::to_owned);
            r.generation = stack.map(|_| 4);
            r
        };
        records.extend([
            other(
                780_000,
                Some("blog"),
                "web",
                Some(Level::Info),
                "GET /posts/hello 200 in 3ms",
            ),
            other(
                720_000,
                Some("shop"),
                "storefront",
                Some(Level::Error),
                "payment provider timed out after 30s",
            ),
            other(
                540_000,
                None,
                "hoster",
                Some(Level::Info),
                "certificate for shop.example.com renewed",
            ),
            other(
                420_000,
                Some("blog"),
                "worker",
                None,
                "rebuilt 14 pages in 2.1s",
            ),
            other(
                240_000,
                Some("shop"),
                "db",
                Some(Level::Warn),
                "checkpoint took 4.2s",
            ),
            other(
                120_000,
                None,
                "hoster",
                Some(Level::Warn),
                "the update check could not reach ghcr.io",
            ),
        ]);
        records.sort_by_key(|r| r.time);
        app.logs
            .append(&LogBatch {
                records,
                ..LogBatch::default()
            })
            .await
            .unwrap();
    }

    /// The Traces tab's last 15 minutes (epic qnh): requests whose apps exported spans (one
    /// failing in its database call), one whose app exports nothing, one hoster answered
    /// itself, and a job an app started on its own; and the mockup's `t1` (trace 6), a
    /// statement timeout under a document read, with database and process calls tagged, a
    /// span whose parent was lost, and the failing statement's attributes, resource, exception
    /// and log records for its details.
    async fn traces(app: &TestApp) {
        use crate::store::{
            Level, LogBatch, LogRecord, MicroTimestamp, RequestRow, Span, SpanId, SpanKind,
            SpanStatus, Stream, TraceId,
        };
        let now = Timestamp::now();
        let id = |n: u8, k: u8| SpanId::from([n, k, 0x5e, 0, 0, 0, 0, 1]);
        let request =
            |n: u8, ago_ms: u64, stack: &str, service: &str, line: (&str, &str, u16), ms: u64| {
                let time = now - Duration::from_millis(ago_ms);
                RequestRow {
                    time,
                    host: format!("{stack}.example.com"),
                    prefix: "/".into(),
                    stack: stack.into(),
                    service: service.into(),
                    method: line.0.into(),
                    path: line.1.into(),
                    status: line.2,
                    to_header: Some(Duration::from_millis(ms.saturating_sub(1))),
                    total: Duration::from_millis(ms),
                    bytes: 2_048,
                    client: std::net::IpAddr::from([203, 0, 113, 7]),
                    upstream_failed: false,
                    request_id: TraceId::from([n; 16]),
                    server_span: Some(id(n, 0)),
                    client_span: Some(id(n, 1)),
                    upstream_start: Some(MicroTimestamp::from(time + Duration::from_millis(1))),
                }
            };
        let span = |n: u8,
                    k: u8,
                    parent: Option<u8>,
                    (stack, service): (&str, &str),
                    name: &str,
                    (ago_ms, ms): (u64, u64),
                    status: SpanStatus| Span {
            trace_id: TraceId::from([n; 16]),
            span_id: id(n, k),
            parent: parent.map(|p| id(n, p)),
            stack: stack.into(),
            service: service.into(),
            name: name.into(),
            kind: if parent.is_some_and(|p| p > 1) {
                SpanKind::Client
            } else {
                SpanKind::Server
            },
            start: MicroTimestamp::from(now - Duration::from_millis(ago_ms)),
            duration: Duration::from_millis(ms),
            status,
            status_message: None,
            attributes: None,
            resource: None,
            events: None,
            received: now,
        };
        let mut answered = request(4, 400_000, "notes", "api", ("GET", "/healthz", 503), 2);
        answered.client_span = None;
        answered.upstream_start = None;
        let notes = ("notes", "api");
        let shop = ("shop", "storefront");
        let calls = |span: Span, attributes: serde_json::Value| Span {
            attributes: Some(attributes.to_string()),
            ..span
        };
        let pg = || serde_json::json!({ "db.system": "postgresql", "db.namespace": "notes" });
        let ok = SpanStatus::Unset;
        // The statement that timed out, with everything its details show: a status message,
        // attributes (error.type in red), a resource, an exception with its stack, and two log
        // records made inside it.
        let s8 = span(
            6,
            8,
            Some(6),
            notes,
            "SELECT revisions",
            (49_948, 1_800),
            SpanStatus::Error,
        );
        let thrown = s8.start + Duration::from_micros(1_800_400);
        let timed_out = Span {
            status_message: Some("canceling statement due to statement timeout".into()),
            attributes: Some(
                serde_json::json!({
                    "db.system": "postgresql",
                    "db.namespace": "notes",
                    "db.query.text": "SELECT r.* FROM revisions r WHERE r.document_id = $1 ORDER BY r.created_at DESC",
                    "db.response.status_code": "57014",
                    "error.type": "QueryCanceledError",
                    "server.address": "postgres:5432",
                })
                .to_string(),
            ),
            resource: Some(
                serde_json::json!({
                    "service.name": "api",
                    "service.version": "0.81.1",
                    "telemetry.sdk.language": "nodejs",
                    "telemetry.sdk.name": "opentelemetry",
                    "service.namespace": "notes",
                    "hoster.generation": "4",
                })
                .to_string(),
            ),
            events: Some(
                serde_json::json!([{
                    "name": "exception",
                    "time_us": thrown.as_micros(),
                    "attributes": {
                        "exception.type": "SequelizeDatabaseError",
                        "exception.message": "canceling statement due to statement timeout",
                        "exception.stacktrace": "at Query.formatError (node_modules/sequelize/lib/dialects/postgres/query.js:386:16)\nat Query.run (node_modules/sequelize/lib/dialects/postgres/query.js:87:18)\nat async Revision.findAll (server/models/Revision.ts:112:5)\nat async documents.info (server/routes/api/documents.ts:418:22)",
                    },
                }])
                .to_string(),
            ),
            ..s8
        };
        let in_span = |ms: u64, level, message: &str| LogRecord {
            time: Timestamp::from_millis(thrown.as_micros() / 1000) + Duration::from_millis(ms),
            stack: Some("notes".into()),
            service: "api".into(),
            generation: Some(4),
            stream: Stream::Otlp,
            level: Some(level),
            message: message.into(),
            fields: None,
            cut: false,
            marker: false,
            trace_id: Some(TraceId::from([6; 16])),
            span_id: Some(id(6, 8)),
            received: Some(now),
        };
        let span_records = vec![
            in_span(
                0,
                Level::Error,
                "SequelizeDatabaseError: canceling statement due to statement timeout",
            ),
            in_span(
                1,
                Level::Warn,
                "documents.info failed, rolling back the transaction",
            ),
        ];
        let documents = vec![
            span(
                6,
                2,
                Some(1),
                notes,
                "POST /api/documents.info",
                (49_997, 1_905),
                SpanStatus::Error,
            ),
            span(6, 3, Some(2), notes, "authenticate", (49_995, 18), ok),
            calls(
                span(6, 4, Some(3), notes, "GET", (49_994, 2), ok),
                serde_json::json!({ "db.system": "redis" }),
            ),
            calls(
                span(6, 5, Some(3), notes, "SELECT users", (49_990, 9), ok),
                pg(),
            ),
            span(
                6,
                6,
                Some(2),
                notes,
                "documents.info",
                (49_976, 1_880),
                SpanStatus::Error,
            ),
            calls(
                span(6, 7, Some(6), notes, "SELECT documents", (49_974, 14), ok),
                pg(),
            ),
            timed_out,
            calls(
                span(6, 9, Some(6), notes, "ROLLBACK", (48_146, 3), ok),
                pg(),
            ),
            calls(
                span(6, 10, Some(6), notes, "pdftotext", (48_400, 120), ok),
                serde_json::json!({ "process.command": "pdftotext" }),
            ),
            span(
                6,
                11,
                Some(0x7f),
                ("notes", "worker"),
                "flush metrics",
                (49_900, 5),
                ok,
            ),
        ];
        // Background traffic for the duration scatter: 200 requests to notes over the 15
        // minutes, as the mockup spreads them (half under 60 ms, a few slower than a second,
        // some of the slowest failing), so the newest page is marked on many dots behind.
        let mut seed: u64 = 11;
        let mut rnd = move || {
            seed = seed * 16_807 % 2_147_483_647;
            (seed - 1) as f64 / 2_147_483_646.0
        };
        let background: Vec<RequestRow> = (0..200u16)
            .map(|i| {
                let ago_ms = 1_000 + (rnd() * 898_000.0) as u64;
                let r = rnd();
                let ms = if r < 0.5 {
                    6.0 + rnd() * 50.0
                } else if r < 0.82 {
                    60.0 + rnd() * 260.0
                } else if r < 0.96 {
                    320.0 + rnd() * 900.0
                } else {
                    1_300.0 + rnd() * 1_000.0
                } as u64;
                let failed = (ms > 1_700 && rnd() < 0.5) || rnd() < 0.015;
                let path = format!("/api/notes/{}", 100 + i % 37);
                let status = if failed { 500 } else { 200 };
                let [hi, lo] = i.to_be_bytes();
                let mut row = request(0, ago_ms, "notes", "api", ("GET", &path, status), ms);
                row.request_id =
                    TraceId::from([0xb0, hi, lo, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
                row.server_span = Some(SpanId::from([0xb0, hi, lo, 0, 0, 0, 0, 1]));
                row.client_span = Some(SpanId::from([0xb0, hi, lo, 0, 0, 0, 0, 2]));
                row
            })
            .collect();
        app.logs
            .append(&LogBatch {
                records: span_records,
                requests: vec![
                    request(
                        6,
                        50_000,
                        "notes",
                        "api",
                        ("POST", "/api/documents.info", 500),
                        1_912,
                    ),
                    request(
                        1,
                        80_000,
                        "notes",
                        "api",
                        ("GET", "/api/notes/42", 200),
                        182,
                    ),
                    request(
                        2,
                        190_000,
                        "shop",
                        "storefront",
                        ("POST", "/checkout", 500),
                        1_911,
                    ),
                    request(3, 300_000, "blog", "web", ("GET", "/posts/hello", 200), 3),
                    answered,
                ]
                .into_iter()
                .chain(background)
                .collect(),
                spans: vec![
                    span(
                        1,
                        2,
                        Some(1),
                        notes,
                        "GET /api/notes/{id}",
                        (79_998, 178),
                        SpanStatus::Unset,
                    ),
                    span(
                        1,
                        3,
                        Some(2),
                        notes,
                        "SELECT notes",
                        (79_990, 41),
                        SpanStatus::Unset,
                    ),
                    span(
                        1,
                        4,
                        Some(2),
                        ("notes", "storage"),
                        "GET /blobs/42",
                        (79_940, 120),
                        SpanStatus::Unset,
                    ),
                    span(
                        2,
                        2,
                        Some(1),
                        shop,
                        "POST /checkout",
                        (189_998, 1_905),
                        SpanStatus::Error,
                    ),
                    span(
                        2,
                        3,
                        Some(2),
                        shop,
                        "SELECT cart",
                        (189_990, 12),
                        SpanStatus::Unset,
                    ),
                    span(
                        2,
                        4,
                        Some(2),
                        ("shop", "payments"),
                        "POST /charge",
                        (189_970, 1_880),
                        SpanStatus::Error,
                    ),
                    span(
                        5,
                        2,
                        None,
                        ("notes", "worker"),
                        "nightly export",
                        (600_000, 4_100),
                        SpanStatus::Unset,
                    ),
                    span(
                        5,
                        3,
                        Some(2),
                        ("notes", "worker"),
                        "upload export",
                        (597_000, 1_000),
                        SpanStatus::Unset,
                    ),
                ]
                .into_iter()
                .chain(documents)
                .collect(),
                ..LogBatch::default()
            })
            .await
            .unwrap();
    }

    async fn containers(app: &TestApp) -> String {
        let runtime = &app.runtime;
        let mut first = None;
        for (stack, service, generation, n, state, port, up) in [
            (
                "notes",
                "api",
                2,
                1,
                ContainerState::Running,
                Some(20_014),
                2 * HOUR + 240 * Duration::from_secs(1),
            ),
            (
                "notes",
                "api",
                1,
                9,
                ContainerState::Running,
                Some(20_003),
                3 * DAY,
            ),
            (
                "notes",
                "storage",
                2,
                0xaa,
                ContainerState::Running,
                None,
                12 * DAY + 6 * HOUR,
            ),
            (
                "blog",
                "worker",
                4,
                3,
                ContainerState::Exited(Some(1)),
                None,
                HOUR,
            ),
            (
                "blog",
                "web",
                4,
                2,
                ContainerState::Running,
                Some(20_007),
                5 * HOUR,
            ),
            (
                "shop",
                "storefront",
                7,
                4,
                ContainerState::Running,
                Some(20_011),
                DAY,
            ),
            (
                "shop",
                "storefront",
                8,
                5,
                ContainerState::Running,
                Some(20_015),
                Duration::from_secs(12),
            ),
            (
                "legacy",
                "web",
                3,
                6,
                ContainerState::Exited(Some(0)),
                None,
                40 * DAY,
            ),
            // Stopped by the operator (ADR-0077), then deployed: created, never started.
            ("blog", "cache", 5, 0xcd, ContainerState::Created, None, DAY),
            (
                "crm",
                "db",
                3,
                0x32,
                ContainerState::Exited(Some(0)),
                None,
                5 * DAY,
            ),
            (
                "crm",
                "app",
                3,
                0x31,
                ContainerState::Exited(Some(0)),
                Some(20_021),
                5 * DAY,
            ),
            (
                "crm",
                "worker",
                3,
                0x33,
                ContainerState::Exited(Some(0)),
                None,
                5 * DAY,
            ),
        ] {
            let generation = ServiceGeneration {
                stack: stack.parse().unwrap(),
                service: service.parse().unwrap(),
                generation,
            };
            let image = format!("ghcr.io/acme/{service}@{}", digest(n));
            let mut spec =
                ContainerSpec::new(&generation, DeploymentId::from(1), image.parse().unwrap());
            spec.ports = port
                .map(|host_port| PortBinding {
                    container_port: 8080,
                    host_port,
                })
                .into_iter()
                .collect();
            runtime
                .ensure_network(&NetworkSpec::for_stack(&generation.stack))
                .await
                .unwrap();
            runtime.pull_image(&spec.image).await.unwrap();
            let id = runtime.create_container(&spec).await.unwrap();
            runtime.start(&id).await.unwrap();
            runtime.set_started_at(&id, SystemTime::now() - up);
            runtime.set_state(&id, state);
            if first.is_none() {
                first = Some(spec.name.clone());
                let t = |s: &str| Some(humantime::parse_rfc3339(s).unwrap());
                for (stream, time, text) in [
                    (
                        LogStream::Stdout,
                        "2026-11-08T12:00:00Z",
                        "notes-api 1.4.1 starting",
                    ),
                    (
                        LogStream::Stdout,
                        "2026-11-08T12:00:00Z",
                        "listening on 0.0.0.0:8080",
                    ),
                    (
                        LogStream::Stdout,
                        "2026-11-08T12:00:03Z",
                        "GET /healthz 200 0.4ms",
                    ),
                    (
                        LogStream::Stderr,
                        "2026-11-08T12:00:09Z",
                        "warning: <no config> using defaults",
                    ),
                    (
                        LogStream::Stdout,
                        "2026-11-08T12:01:12Z",
                        "POST /api/notes 201 12.8ms user=4711 note=\"a very long line that wraps inside the log box instead of widening the page at narrow widths\"",
                    ),
                    (
                        LogStream::Stderr,
                        "2026-11-08T12:02:40Z",
                        "error: upstream db timed out after 5s, retrying",
                    ),
                ] {
                    runtime.push_log(
                        &id,
                        LogLine {
                            stream,
                            time: t(time),
                            text: text.into(),
                        },
                    );
                }
            }
        }
        first.unwrap()
    }
}

/// Traffic history (ADR-0062) for the dashboard's range picker: 60 days of hour buckets, and
/// minute buckets for the last 12 hours (all the minute ranges and their previous periods
/// read), each route with its own daily wave. shop has a 5xx spike 10 hours ago, blog's 502s
/// follow its crash-looping worker, forum (removed) went quiet 3 days ago, wiki only came up 7
/// minutes ago (the stack pages' mostly empty hour), docs (not deployed) has none, and hoster's
/// own admin UI and unrouted requests feed the note under the stacks table.
impl Fixtures {
    /// A number from 0 to 1 that looks random but is the same on every run.
    fn noise(seed: u64) -> f64 {
        (seed.wrapping_mul(2_654_435_761) % 1_000) as f64 / 1_000.0
    }

    /// The bucket of `series` at `start` with `requests` requests, `latency` ms typical.
    fn bucket(
        start: Timestamp,
        (host, stack, service): (&str, &str, &str),
        requests: u64,
        latency: f64,
        errors: (u64, u64),
    ) -> TrafficBucket<Histogram> {
        let (client, server) = errors;
        let redirects = requests / 30;
        let ok = requests.saturating_sub(redirects + client + server);
        let mut histogram = Histogram::default();
        // A sample of the requests is enough for the percentiles; most are fast, a few slow.
        let samples = requests.min(120);
        for j in 0..samples {
            let tail = (j as f64 / samples as f64).powi(6);
            histogram.record(Duration::from_secs_f64(
                latency * (0.6 + 5.0 * tail) / 1_000.0,
            ));
        }
        TrafficBucket {
            start,
            series: TrafficSeries {
                host: host.into(),
                prefix: if host.is_empty() { "" } else { "/" }.into(),
                stack: stack.into(),
                service: service.into(),
            },
            counts: TrafficCounts {
                s2xx: ok,
                s3xx: redirects,
                s4xx: client,
                s5xx: server,
                upstream_errors: if stack == "blog" || stack == "forum" {
                    server
                } else {
                    0
                },
                ..TrafficCounts::default()
            },
            latency: histogram,
        }
    }

    fn history(app: &TestApp) {
        let now = Timestamp::now();
        let minute = Duration::from_secs(60);
        let newest = Resolution::Minute.bucket(now);
        let minutes_from = Resolution::Hour.bucket(now) - 12 * HOUR;
        let oldest = minutes_from - 60 * DAY;
        // (series, requests a minute at the daily peak, typical latency in ms, 4xx and 5xx
        // per mille)
        let routes = [
            (("notes.example.com", "notes", "api"), 40.0, 14.0, 12, 1),
            (("blog.example.com", "blog", "web"), 24.0, 38.0, 4, 6),
            (("www.blog.example.com", "blog", "web"), 5.0, 30.0, 2, 0),
            (("shop.example.com", "shop", "storefront"), 60.0, 85.0, 9, 2),
            (("forum.example.com", "forum", "web"), 8.0, 20.0, 5, 3),
            (("admin.example.com", "", "admin UI"), 2.0, 4.0, 15, 0),
            (("", "", ""), 0.8, 1.0, 1_000, 0),
        ];
        let mut rows = Vec::new();
        let mut push = |start: Timestamp, span: Duration| {
            let ago = Duration::from_millis((now.as_millis() - start.as_millis()).unsigned_abs());
            let day = DAY.as_secs_f64();
            let phase = (start.as_millis() as f64 / 1_000.0 % day) / day;
            let wave = 0.3 + 0.7 * (0.5 - 0.5 * (phase * std::f64::consts::TAU).cos());
            let minutes = span.as_secs_f64() / 60.0;
            for (n, &(series, peak, latency, client, server)) in routes.iter().enumerate() {
                // forum was removed 3 days ago.
                if series.1 == "forum" && ago < 3 * DAY {
                    continue;
                }
                let seed = start.as_millis().unsigned_abs() / 60_000 + n as u64 * 7_919;
                let rate = peak * wave * (0.8 + 0.4 * Self::noise(seed));
                let requests = (rate * minutes).round() as u64;
                if requests == 0 {
                    continue;
                }
                // shop's incident, 10 hours ago: an hour of 5xx and slow responses.
                let incident = series.1 == "shop" && ago >= 10 * HOUR && ago < 11 * HOUR;
                let server = if incident { 160 } else { server };
                let latency = if incident { latency * 4.0 } else { latency };
                let client = requests * client / 1_000;
                let server = if server == 0 {
                    0
                } else {
                    (requests * server).div_ceil(1_000).min(requests - client)
                };
                rows.push(Self::bucket(
                    start,
                    series,
                    requests,
                    latency,
                    (client, server),
                ));
            }
        };
        let mut start = oldest;
        while start < minutes_from {
            push(start, HOUR);
            start = start + HOUR;
        }
        while start < newest {
            push(start, minute);
            start = start + minute;
        }
        // wiki's first deploy went live 7 minutes ago, before the redeploy that failed: its
        // hour is mostly empty bars, a few of its minutes with 5xx.
        for back in 1..=7u32 {
            let requests = 6 + u64::from(back % 3) * 4;
            rows.push(Self::bucket(
                newest - minute * back,
                ("wiki.example.com", "wiki", "app"),
                requests,
                120.0,
                (1, u64::from(back % 2) * 3),
            ));
        }
        *app.stats.traffic.lock().unwrap() = rows;
    }
}

/// Resource usage (ADR-0066), an hour of samples: the sidebar's host card with CPU busy enough
/// to warn, memory a third used with a gap the sampler could not read, the disk nearly full; and
/// the containers' CPU and memory for the stack overviews. notes' api runs close to its memory
/// limit, its draining generation idles, storage (no limits) holds a large cache, blog's worker
/// stopped ten minutes ago and shop's new storefront has only just started. The empty app's
/// pages show the card before the first tick.
impl Fixtures {
    async fn resources(app: &TestApp) {
        const GIB: u64 = 1024 * 1024 * 1024;
        let n = crate::stats::ResourceUsage::HISTORY;
        let listed = app.runtime.list_managed().await.unwrap();
        for i in 0..n {
            let cpu = 30.0 + 50.0 * Self::noise(i as u64 + 7) + Self::wave(i, n, 0.0, 10.0) as f64;
            let gap = (200..212).contains(&i);
            let at = ago(Duration::from_secs(10 * (n - i) as u64));
            let containers = listed
                .iter()
                .enumerate()
                .map(|(k, info)| {
                    let figures = |i| Self::container_figures(info, k, i, n);
                    // A container's first reading has no CPU figure (ADR-0066 §7).
                    let earlier = i.checked_sub(1).and_then(figures);
                    let now = figures(i);
                    crate::stats::ContainerReading::from((
                        info,
                        crate::stats::ContainerSample {
                            at,
                            cpu: now.zip(earlier).map(|((cpu, _), _)| cpu),
                            memory: now.map(|(_, memory)| memory),
                        },
                    ))
                })
                .collect();
            app.resources.record(
                crate::stats::HostSample {
                    at,
                    // The first tick has no CPU figure (ADR-0066 §7).
                    cpu: (i > 0).then_some(cpu),
                    memory: (!gap).then_some(crate::stats::Usage {
                        used: 10 * GIB + Self::wave(i, n, 0.0, 2.0 * GIB as f64),
                        total: 32 * GIB,
                    }),
                    disk: Some(crate::stats::Usage {
                        used: 76 * GIB,
                        total: 80 * GIB,
                    }),
                },
                Some(containers),
            );
        }
    }

    /// The CPU (percent of one core) and memory of the `k`th listed container at sample `i` of
    /// `n`; `None` while it does not run.
    fn container_figures(
        info: &crate::runtime::ContainerInfo,
        k: usize,
        i: usize,
        n: usize,
    ) -> Option<(f64, u64)> {
        const MIB: u64 = 1024 * 1024;
        let label = |name| info.labels.get(name).map_or("", String::as_str);
        // A slow swing of its own per container, with a little noise on it.
        let swing = 0.5 - 0.5 * ((i as f64 / 23.0) + k as f64).cos();
        let jitter = 0.8 * swing + 0.2 * Self::noise((i * 31 + k * 977) as u64);
        let latest = label(label::GENERATION) == "8" || label(label::GENERATION) == "2";
        match (label(label::STACK), label(label::SERVICE)) {
            // Rising towards its 512 MiB limit: past 80 % by now.
            ("notes", "api") if latest => Some((
                20.0 + 40.0 * jitter,
                300 * MIB + (140 * MIB) * i as u64 / n as u64,
            )),
            ("notes", "api") => Some((0.5 + jitter, 180 * MIB)),
            ("notes", "storage") => Some((
                3.0 + 6.0 * jitter,
                1024 * MIB + Self::wave(i, n, 0.0, 400.0 * MIB as f64),
            )),
            ("blog", "worker") => (i < n - 60).then_some((80.0 + 60.0 * jitter, 90 * MIB)),
            ("shop", "storefront") if latest => (i >= n - 2).then_some((140.0, 210 * MIB)),
            _ if info.state.is_running() => Some((2.0 + 8.0 * jitter, 120 * MIB)),
            _ => None,
        }
    }
}

/// The traffic charts (ADR-0062 §9) on a page of their own, with fixture series: a day with a
/// 5xx spike, an hour, a week, an empty series and a single spike, and the sparklines in each
/// tone, beside the pages that draw them from history (the dashboard).
impl Fixtures {
    /// Requests in bar `i` of `n`: a daily wave between `low` and `high`.
    fn wave(i: usize, n: usize, low: f64, high: f64) -> u64 {
        let phase = i as f64 / n as f64 * std::f64::consts::TAU;
        (low + (high - low) * (0.5 - 0.5 * phase.cos())) as u64
    }

    /// Bars of `n` with a wave of traffic, a little 3xx and 4xx, and a 5xx spike at `spike`.
    fn status_bars(n: usize, high: f64, spike: Option<usize>) -> Vec<StatusCounts> {
        (0..n)
            .map(|i| {
                let total = Self::wave(i, n, high / 4.0, high);
                let errors = if Some(i) == spike {
                    total / 6
                } else {
                    total / 400
                };
                [
                    (
                        StatusClass::Success,
                        total - total / 40 - total / 60 - errors,
                    ),
                    (StatusClass::Redirection, total / 40),
                    (StatusClass::ClientError, total / 60),
                    (StatusClass::ServerError, errors),
                    (StatusClass::NoResponse, total / 2_000),
                ]
                .into_iter()
                .collect()
            })
            .collect()
    }

    /// p50 and p95 following the wave, slower at `spike`, with no samples in `gap`.
    fn latency_points(n: usize, spike: usize, gap: std::ops::Range<usize>) -> Vec<Percentiles> {
        (0..n)
            .map(|i| {
                if gap.contains(&i) {
                    return Percentiles::default();
                }
                let load = Self::wave(i, n, 0.0, 100.0);
                let p95 = if i == spike { 412 } else { 150 + load };
                Percentiles {
                    p50: Some(Duration::from_millis(30 + load / 5)),
                    p95: Some(Duration::from_millis(p95)),
                }
            })
            .collect()
    }

    fn charts() -> String {
        let card = |title: &str, note: &str, legend: &str, chart: &str| {
            format!(
                "<section class=\"card\"><div class=\"card-head\"><h2>{title} \
                 <span class=\"card-note\">· {note}</span></h2>{legend}</div>\
                 <div class=\"card-body\">{chart}</div></section>"
            )
        };
        let bars = |range: Range, bars: Vec<StatusCounts>, title: &str, note: &str| {
            let chart = StackedBars::new(Timeline::from(range), bars).of("all stacks");
            card(title, note, &chart.legend().to_string(), &chart.to_string())
        };
        let lines = |range: Range, points: Vec<Percentiles>, title: &str, note: &str| {
            let chart = LineChart::new(Timeline::from(range), points);
            card(title, note, &chart.legend().to_string(), &chart.to_string())
        };
        let mut single = vec![StatusCounts::default(); 24];
        single[14] = [
            (StatusClass::Success, 800),
            (StatusClass::ServerError, 1_203),
        ]
        .into_iter()
        .collect();
        let mut lone = vec![Percentiles::default(); 24];
        lone[14] = Percentiles {
            p50: Some(Duration::from_millis(48)),
            p95: Some(Duration::from_millis(612)),
        };

        let mut html = String::from("<div class=\"card-pair\">");
        html += &bars(
            Range::Day,
            Self::status_bars(24, 90_000.0, Some(14)),
            "Responses by status",
            "24h · a 5xx spike 10h ago",
        );
        html += &lines(
            Range::Day,
            Self::latency_points(24, 14, 5..7),
            "Response time",
            "24h · no samples 19h to 17h ago",
        );
        html += &bars(
            Range::Hour,
            Self::status_bars(60, 1_400.0, Some(50)),
            "Responses by status",
            "1h · 60 x 1 min",
        );
        html += &lines(
            Range::Hour,
            Self::latency_points(60, 50, 0..0),
            "Response time",
            "1h",
        );
        html += &bars(
            Range::Week,
            Self::status_bars(56, 300_000.0, None),
            "Responses by status",
            "7d · 56 x 3 h",
        );
        html += &lines(
            Range::ThirtyDays,
            Self::latency_points(30, 3, 20..30),
            "Response time",
            "30d · nothing in the last 10 days",
        );
        html += &bars(Range::Day, Vec::new(), "Responses by status", "24h · empty");
        html += &lines(Range::Day, Vec::new(), "Response time", "24h · empty");
        html += &bars(
            Range::Day,
            single,
            "Responses by status",
            "24h · a single spike",
        );
        html += &lines(Range::Day, lone, "Response time", "24h · a single bucket");
        // A few requests now and then, as on a quiet host: runs, lone samples and gaps.
        let mut sporadic = vec![Percentiles::default(); 60];
        for (minute, p50, p95) in [(29, 1, 20), (30, 1, 1), (31, 3, 3), (34, 5, 5), (51, 1, 1)] {
            sporadic[minute] = Percentiles {
                p50: Some(Duration::from_millis(p50)),
                p95: Some(Duration::from_millis(p95)),
            };
        }
        html += &lines(Range::Hour, sporadic, "Response time", "1h · sporadic load");
        html += "</div>";

        // The severity histogram of the Telemetry logs (epic psq): a wave of info with error
        // spikes, a week, a level filter, an unfiltered chart and an empty range.
        let now = crate::store::Timestamp::from_millis(1_794_598_211_000);
        let severity = |length: Duration, levels: &[crate::store::Level]| {
            let buckets = Buckets::covering((now - length)..(now + Duration::from_secs(1)));
            let n = (length.as_secs() / buckets.bucket().as_secs()) as usize + 1;
            let first = (now - length).floor(buckets.bucket());
            let bars = (0..n).map(|i| {
                let info = Self::wave(i, n, 20.0, 60.0);
                let spike = i == n * 3 / 4 || i == n - 3;
                let keeps = |level| levels.is_empty() || levels.contains(&level);
                (
                    first + buckets.bucket() * i as u32,
                    SeverityCounts {
                        info: if levels.is_empty() { info } else { 0 },
                        warn: if keeps(crate::store::Level::Warn) {
                            if spike { 8 } else { (i % 4) as u64 }
                        } else {
                            0
                        },
                        error: if keeps(crate::store::Level::Error) {
                            if spike { 18 } else { u64::from(i % 9 == 0) }
                        } else {
                            0
                        },
                        unleveled: if levels.is_empty() { info / 3 } else { 0 },
                    },
                )
            });
            SeverityBars::new(buckets, bars.collect::<Vec<_>>(), levels)
                .of("all stacks")
                .linked(|_, _| "#".to_owned())
        };
        let severity_card = |chart: SeverityBars, note: &str| {
            let unfiltered = if chart.is_unfiltered() {
                " · unfiltered by grep and fields"
            } else {
                ""
            };
            card(
                "Log records by severity",
                &format!("{} buckets{unfiltered} · {note}", chart.bucket_label()),
                &chart.legend().to_string(),
                &chart.to_string(),
            )
        };
        let minute = Duration::from_secs(60);
        html += "<div class=\"card-pair\">";
        html += &severity_card(severity(15 * minute, &[]), "15m, error spikes");
        html += &severity_card(severity(7 * 24 * 60 * minute, &[]), "7d");
        html += &severity_card(
            severity(
                60 * minute,
                &[crate::store::Level::Warn, crate::store::Level::Error],
            ),
            "1h, level warn+",
        );
        html += &severity_card(severity(5 * minute, &[]).unfiltered(), "5m, grep");
        html += &severity_card(
            SeverityBars::new(
                Buckets::covering((now - 6 * 60 * minute)..now),
                Vec::new(),
                &[],
            ),
            "6h, empty",
        );
        html += "</div>";

        html += "<section class=\"card\"><div class=\"card-head\"><h2>Sparklines</h2></div>\
                 <div class=\"table-scroll\"><table class=\"list\"><thead><tr><th>Series</th>\
                 <th>Tone</th><th>Sparkline</th></tr></thead><tbody>";
        let wave: Vec<u64> = (0..24).map(|i| Self::wave(i, 24, 100.0, 900.0)).collect();
        let mut spike = vec![3; 60];
        spike[42] = 300;
        for (series, values, tone) in [
            ("a day of traffic", wave.clone(), Tone::Ok),
            ("deploying", wave.clone(), Tone::Progress),
            ("degraded", wave.clone(), Tone::Warn),
            ("failed", wave, Tone::Fail),
            ("a single spike", spike, Tone::Ok),
            ("all zero", vec![0; 24], Tone::Ok),
            ("stopped, no data", Vec::new(), Tone::Neutral),
        ] {
            let _ = write!(
                html,
                "<tr><td>{series}</td><td class=\"mono\">{tone}</td><td>{}</td></tr>",
                Sparkline::new(values, tone)
            );
        }
        html += "</tbody></table></div></section>";

        let mut page = String::from(
            "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
             <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
             <title>Charts · UI preview · hoster</title>",
        );
        let _ = writeln!(
            page,
            "<link rel=\"stylesheet\" href=\"{}\"></head><body><main class=\"content\">\
             <h1>Charts</h1>{html}</main></body></html>",
            Assets::get().stylesheet.url()
        );
        page
    }
}

/// The preview being written: its pages and the list `pages.html` links.
struct Preview {
    dir: PathBuf,
    index: Vec<(String, String)>,
}

impl Preview {
    fn new(dir: PathBuf) -> Self {
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        for asset in Assets::get().all() {
            std::fs::write(dir.join("assets").join(asset.hashed_name()), asset.bytes()).unwrap();
        }
        Self {
            dir,
            index: Vec::new(),
        }
    }

    /// Writes `html` at `file` (relative to the preview), and lists it as `label`.
    fn write(&mut self, file: &str, label: &str, html: &str) {
        let path = self.dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            Self::without_streams(html)
                .replace(Self::LIVE_CHECK, "")
                .replace(Self::HOST_POLL, ""),
        )
        .unwrap();
        self.index.push((file.to_owned(), label.to_owned()));
    }

    /// The stack editor's live check request (ADR-0060), left out like the streams: a static
    /// server cannot answer the POST. The states below show its panel filled in instead.
    const LIVE_CHECK: &str = " hx-post=\"/apply/check\"";

    /// The sidebar host card's poll, left out for the same reason.
    const HOST_POLL: &str = " hx-get=\"/shell/host\" hx-trigger=\"every 10s\"";

    /// `html` without its `hx-sse:connect` attributes: a static server has no streams, and
    /// htmx would swap the server's 404 page into the element.
    fn without_streams(html: &str) -> String {
        const ATTRIBUTE: &str = " hx-sse:connect=\"";
        let mut out = String::with_capacity(html.len());
        let mut rest = html;
        while let Some(at) = rest.find(ATTRIBUTE) {
            out.push_str(&rest[..at]);
            let value = &rest[at + ATTRIBUTE.len()..];
            rest = &value[value.find('"').map_or(value.len(), |end| end + 1)..];
        }
        out.push_str(rest);
        out
    }

    /// The file a page at `url` is written to, so that serving the directory resolves the
    /// page's links.
    fn file_of(prefix: &str, url: &str) -> String {
        let path = url.split('?').next().unwrap().trim_matches('/');
        match (prefix, path) {
            ("", "") => "index.html".to_owned(),
            ("", path) => format!("{path}/index.html"),
            (prefix, "") => format!("{prefix}/index.html"),
            (prefix, path) => format!("{prefix}/{path}/index.html"),
        }
    }

    fn finish(self) {
        let mut html = String::from(
            "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
             <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
             <title>UI preview · hoster</title>",
        );
        let _ = write!(
            html,
            "<link rel=\"stylesheet\" href=\"{}\"></head><body><main><h1>UI preview</h1><ul>",
            Assets::get().stylesheet.url()
        );
        for (file, label) in &self.index {
            let _ = write!(
                html,
                "<li><a href=\"/{file}\">{label}</a> <code>{file}</code></li>"
            );
        }
        html.push_str("</ul></main></body></html>\n");
        std::fs::write(self.dir.join("pages.html"), html).unwrap();
        println!(
            "UI preview: {} pages in {}",
            self.index.len(),
            self.dir.display()
        );
    }
}

/// A signed-in browser on a [`TestApp`].
struct Session<'a> {
    app: &'a TestApp,
    browser: Browser,
}

impl Session<'_> {
    async fn text(response: axum::response::Response) -> String {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    /// `GET url` as the signed-in admin; asserts the expected status.
    async fn get(&self, url: &str, expect: StatusCode) -> String {
        let response = self.app.get(url, Some(&self.browser.cookie)).await;
        assert_eq!(response.status(), expect, "GET {url}");
        Self::text(response).await
    }

    /// An htmx form post's answer.
    async fn post(&self, url: &str, fields: &[(&str, &str)]) -> String {
        let response = self
            .app
            .send(post(url, &self.browser, FORM, encoded(fields)))
            .await;
        Self::text(response).await
    }

    /// The data of a finished SSE stream, every event's lines joined.
    async fn stream(&self, url: &str) -> String {
        let request = Request::get(url)
            .header("cookie", &self.browser.cookie)
            .body(Body::empty())
            .unwrap();
        let response = self.app.send(request).await;
        assert_eq!(response.status(), StatusCode::OK, "GET {url}");
        let mut body = response.into_body();
        let mut text = String::new();
        let read = async {
            while let Some(Ok(frame)) = body.frame().await {
                if let Ok(data) = frame.into_data() {
                    text.push_str(std::str::from_utf8(&data).unwrap());
                }
                if text.contains("event: end") {
                    break;
                }
            }
        };
        let _ = tokio::time::timeout(Duration::from_secs(2), read).await;
        text.lines()
            .filter_map(|line| line.strip_prefix("data: ").or(line.strip_prefix("data:")))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// `page` with the content of the `<div>` whose id is `id` replaced by `fragment`, as an
    /// htmx `innerHTML` swap does.
    fn replace_div(page: &str, id: &str, fragment: &str) -> String {
        let at = page
            .find(&format!("<div id=\"{id}\""))
            .unwrap_or_else(|| panic!("no div#{id} in the page"));
        let start = at + page[at..].find('>').unwrap() + 1;
        let mut depth = 1;
        let mut pos = start;
        while depth > 0 {
            let open = page[pos..].find("<div").map(|i| pos + i);
            let close = pos + page[pos..].find("</div>").expect("an unclosed div");
            match open {
                Some(open) if open < close => {
                    depth += 1;
                    pos = open + 4;
                }
                _ => {
                    depth -= 1;
                    pos = close + 6;
                }
            }
        }
        let end = pos - "</div>".len();
        format!("{}{fragment}{}", &page[..start], &page[end..])
    }

    /// [`replace_div`](Self::replace_div) for a response that ends in one
    /// `hx-swap-oob="innerHTML"` element: its content goes into the element with its id, the
    /// rest replaces the content of `div#id`.
    fn swap_with_oob(page: &str, id: &str, response: &str) -> String {
        let Some(at) = response
            .find(" hx-swap-oob=\"innerHTML\">")
            .and_then(|oob| response[..oob].rfind("<div id=\""))
        else {
            return Self::replace_div(page, id, response);
        };
        let (main, oob) = response.split_at(at);
        let oob_id = oob["<div id=\"".len()..].split('"').next().unwrap();
        let inner = &oob[oob.find('>').unwrap() + 1..oob.trim_end().len() - "</div>".len()];
        Self::inject(&Self::replace_div(page, id, main), oob_id, inner)
    }

    /// `page` with the `<section>` whose id is `id` replaced by `fragment`, as an htmx
    /// `outerHTML` swap does. The section holds no nested sections.
    fn replace_section(page: &str, id: &str, fragment: &str) -> String {
        let marker = format!(" id=\"{id}\"");
        let at = page
            .find(&marker)
            .and_then(|at| page[..at].rfind("<section"))
            .unwrap_or_else(|| panic!("no section#{id} in the page"));
        let end = at + page[at..].find("</section>").unwrap() + "</section>".len();
        format!("{}{}{}", &page[..at], fragment.trim_end(), &page[end..])
    }

    /// `page` with `text`, HTML-escaped, in the `<textarea>` whose id is `id`: what someone
    /// typed or uploaded into it before the htmx request.
    fn fill_textarea(page: &str, id: &str, text: &str) -> String {
        let at = page
            .find(&format!("<textarea id=\"{id}\""))
            .unwrap_or_else(|| panic!("no textarea#{id} in the page"));
        let start = at + page[at..].find('>').unwrap() + 1;
        let end = start + page[start..].find("</textarea>").unwrap();
        let escaped = text
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        format!("{}{escaped}{}", &page[..start], &page[end..])
    }

    /// `page` after a service action's answer (ADR-0077): its message in the region beside
    /// the services card, and the card it carries out of band in place of the page's.
    fn swap_card(page: &str, response: &str) -> String {
        const CARD: &str = "<section class=\"card\" id=\"services\"";
        let Some(at) = response.find(CARD) else {
            return Self::inject(page, "service-result", response);
        };
        let (message, card) = response.split_at(at);
        let card = card.replace(" hx-swap-oob=\"outerHTML\"", "");
        let start = page.find(CARD).expect("the services card");
        let end = start + page[start..].find("</section>").unwrap() + "</section>".len();
        let page = format!("{}{}{}", &page[..start], card.trim_end(), &page[end..]);
        Self::inject(&page, "service-result", message)
    }

    /// `page` with `fragment` as the content of the element whose id is `id`.
    fn inject(page: &str, id: &str, fragment: &str) -> String {
        let at = page
            .find(&format!("id=\"{id}\""))
            .unwrap_or_else(|| panic!("no #{id} in the page"));
        let end = at + page[at..].find('>').unwrap() + 1;
        format!("{}{fragment}{}", &page[..end], &page[end..])
    }
}

#[tokio::test]
#[ignore = "writes the UI preview to target/ui-preview; run with --ignored"]
async fn ui_preview() {
    let mut preview = Preview::new(out_dir());

    // The full app: every state the fixtures have.
    let mut app = TestApp::new().await;
    *app.stacks.stacks.lock().unwrap() = Fixtures::stacks();
    *app.stacks.deployments.lock().unwrap() = Fixtures::deployments();
    *app.stacks.log.lock().unwrap() = Fixtures::events();
    // A volume of shop's that an earlier revision declared and the active one dropped.
    *app.stacks.earlier_volumes.lock().unwrap() = vec!["hoster-shop-redis".into()];
    // notes' storage: its tag moved, and a minor and a major are out (ADR-0061).
    app.stacks
        .updates
        .lock()
        .unwrap()
        .insert("notes".into(), Fixtures::updates());
    // notes' secrets: set some days ago, so their rows say when.
    for secret in app.stacks.secrets.lock().unwrap().iter_mut() {
        if secret.updated_at.is_some() {
            secret.updated_at = Some(ago(3 * DAY));
        }
    }
    *app.certificates.overview.lock().unwrap() = Some(Fixtures::certificates());
    app.certificates.dns.lock().unwrap().extend(
        [
            "admin.example.com",
            "blog.example.com",
            "www.blog.example.com",
            "docs.example.com",
            "acme.example.com",
            "wiki.example.com",
        ]
        .map(|host| (host.to_owned(), DnsVerdict::Matches))
        .into_iter()
        .chain([(
            "shop.example.com".to_owned(),
            DnsVerdict::Mismatch(DnsMismatch {
                host: "shop.example.com".into(),
                observed: vec!["203.0.113.9".parse().unwrap()],
                expected: vec!["192.0.2.1".parse().unwrap(), "2001:db8::1".parse().unwrap()],
            }),
        )]),
    );
    app.certificates
        .backing_off
        .lock()
        .unwrap()
        .insert("shop.example.com".into(), SystemTime::now() + HOUR);
    Fixtures::statistics(&app);
    Fixtures::history(&app);
    Fixtures::registries(&app);
    let container = Fixtures::containers(&app).await;
    Fixtures::resources(&app).await;
    Fixtures::logs(&app).await;
    Fixtures::traces(&app).await;
    let schema: i64 = crate::store::Store::expected_schema_version().into();
    let host = Host::new(&[("0.1.2", schema), ("0.1.3", schema)]).await;
    let mut releases = FakeReleases::default().publish_binary("0.2.0", script("0.2.0", schema));
    releases.releases[0].notes =
        "## Features\n- Stack pages share one header and tab bar\n- JetBrains Mono for machine-derived text\n\n## Fixes\n- <script> in notes is escaped".into();
    releases.releases[0].published = Some(SystemTime::now() - 2 * DAY);
    releases.releases[0].page = Some(
        "https://github.com/LHelge/hoster/releases/tag/v0.2.0"
            .parse()
            .unwrap(),
    );
    // The images and storage section's inventory, changed for its failed state below.
    let storage = std::sync::Arc::new(FakeStorage::sample());
    app.app.system = System::new(
        host.updater(releases, env!("CARGO_PKG_VERSION")),
        ShutdownRequest::default(),
        std::sync::Arc::new(Facts::sample()),
    )
    .with_logs(std::sync::Arc::new(LogHealth::Open(Box::new(
        LogFigures::sample(SystemTime::now()),
    ))))
    .with_storage(storage.clone(), app.resources.clone())
    .started_at(SystemTime::now() - (9 * DAY + 4 * HOUR));
    let browser = app.sign_in().await;
    let session = Session { app: &app, browser };

    let logs = format!("/containers/{container}/logs?tail=100&since=&follow=on");
    for (url, label) in [
        ("/", "Dashboard"),
        ("/stacks", "Stacks"),
        ("/stacks/notes", "Stack: notes (healthy, refused webhook)"),
        (
            "/stacks/blog",
            "Stack: blog (crash looping, one service stopped)",
        ),
        (
            "/stacks/crm",
            "Stack: crm (every service stopped, Start held back by db)",
        ),
        ("/stacks/shop", "Stack: shop (deploying, queued)"),
        ("/stacks/wiki", "Stack: wiki (deploy failed)"),
        (
            "/stacks/docs",
            "Stack: docs (not deployed, stripped prefix with timeouts)",
        ),
        ("/stacks/notes/environment", "Environment of notes"),
        ("/stacks/notes/deployments", "Deployments of notes"),
        ("/stacks/notes/deployments/3", "Deployment: live"),
        (
            "/stacks/notes/deployments/4",
            "Deployment: failed webhook deploy",
        ),
        ("/stacks/notes/deployments/7", "Deployment: in progress"),
        (
            "/stacks/notes/deployments/1",
            "Deployment: older live with warnings (roll back)",
        ),
        ("/stacks/notes/deployments/9", "Deployment: rejected"),
        ("/stacks/notes/deployments/8", "Deployment: queued"),
        (
            "/stacks/blog/deployments/10",
            "Deployment: live, a stopped service kept stopped",
        ),
        ("/apply", "Apply a stack file"),
        ("/certificates", "Certificates"),
        ("/settings/general", "Settings: general"),
        (
            "/settings/notifications",
            "Settings: notifications, not configured",
        ),
        ("/settings/registries", "Settings: registries"),
        ("/settings/webhook", "Settings: deploy webhook"),
        ("/settings/proxy", "Settings: reverse proxy"),
        ("/settings/certificates", "Settings: certificates (ACME)"),
        ("/system", "System"),
        ("/activity", "Events"),
        (
            "/containers/hoster-legacy-web-g3/logs",
            "Container logs: leftover of a removed stack",
        ),
        (
            "/stacks/notes/logs",
            "Logs of notes: every service, the last hour",
        ),
        ("/stacks/docs/logs", "Logs of docs: no records"),
        ("/telemetry/traces", "Telemetry: traces of every stack"),
        ("/telemetry/logs", "Telemetry: logs of every stack"),
    ] {
        let mut html = session.get(url, StatusCode::OK).await;
        if url == "/system" {
            // The images and storage section loads after the page, which a static server
            // cannot answer: the page is written with the section loaded.
            let section = session.get(StorageSection::PATH, StatusCode::OK).await;
            html = Session::replace_section(&html, StorageSection::ID, &section);
        }
        preview.write(&Preview::file_of("", url), label, &html);
    }

    // The dashboard on its other ranges.
    for range in Range::ALL {
        let html = session
            .get(&format!("/?range={range}"), StatusCode::OK)
            .await;
        preview.write(
            &format!("states/dashboard-{range}.html"),
            &format!("Dashboard: the last {range}"),
            &html,
        );
    }

    // The stacks list filtered to one status.
    let html = session.get("/stacks?status=degraded", StatusCode::OK).await;
    preview.write(
        "states/stacks-degraded.html",
        "Stacks: degraded only",
        &html,
    );

    // The Events page filtered to one stack's warnings and worse.
    let html = session
        .get("/activity?stack=shop&severity=warning", StatusCode::OK)
        .await;
    preview.write(
        "states/events-shop-warnings.html",
        "Events: shop, warnings and worse",
        &html,
    );

    // The stored logs of one service over a longer range.
    let html = session
        .get("/stacks/notes/logs?service=api&since=6h", StatusCode::OK)
        .await;
    preview.write(
        "states/stack-logs-api.html",
        "Logs of notes: api over 6 hours",
        &html,
    );

    // The Telemetry page's traces: the slowest in error with one selected, a waterfall with a
    // span selected, the same collapsed to services (the selected span hidden, so no details)
    // and with its critical path highlighted, and an id that expired.
    for (query, file, label) in [
        (
            "status=error&sort=slowest&trace=02020202020202020202020202020202",
            "telemetry-traces-errors",
            "Telemetry: traces in error, slowest first, one selected",
        ),
        (
            "trace=06060606060606060606060606060606&span=06085e0000000001",
            "telemetry-traces-waterfall",
            "Telemetry: the waterfall of a statement timeout, its failing call's details open",
        ),
        (
            "trace=06060606060606060606060606060606&collapsed=06025e0000000001",
            "telemetry-traces-collapsed",
            "Telemetry: the waterfall collapsed to services, its failing call hidden",
        ),
        (
            "trace=06060606060606060606060606060606&span=none&crit=on",
            "telemetry-traces-critical",
            "Telemetry: the waterfall with its critical path highlighted",
        ),
        (
            "trace=77777777777777777777777777777777",
            "telemetry-traces-expired",
            "Telemetry: a trace that expired",
        ),
    ] {
        let html = session
            .get(&format!("/telemetry/traces?{query}"), StatusCode::OK)
            .await;
        preview.write(&format!("states/{file}.html"), label, &html);
    }

    // The Telemetry page's logs of one stack, and of hoster's own records.
    for (query, file, label) in [
        (
            "stack=shop&since=1h",
            "telemetry-logs-shop",
            "Telemetry: logs of shop over an hour",
        ),
        (
            "stack=_hoster",
            "telemetry-logs-hoster",
            "Telemetry: hoster's own records",
        ),
        (
            "trace=06060606060606060606060606060606",
            "telemetry-logs-trace",
            "Telemetry: the records of one trace, as the waterfall's logs in trace links them",
        ),
    ] {
        let html = session
            .get(&format!("/telemetry/logs?{query}"), StatusCode::OK)
            .await;
        preview.write(&format!("states/{file}.html"), label, &html);
    }

    // Live parts, with their first content in place.
    let page = session.get(&logs, StatusCode::OK).await;
    let lines = session
        .stream(&format!("/containers/{container}/logs/stream?tail=100"))
        .await;
    preview.write(
        &Preview::file_of("", &logs),
        "Live log of a container: following",
        // Still following: the closing notice has not arrived.
        &Session::inject(
            &page,
            "log",
            lines.split("<span class=\"log-notice\">").next().unwrap(),
        ),
    );

    // htmx results, each in the page that asks for it.
    let apply = session.get("/apply", StatusCode::OK).await;
    let edited = NOTES.replace("port = 8080", "port = 9090");
    // blog's cache is stopped (ADR-0077): a new image for it and web, then an edge to it.
    let kept_stopped = BLOG
        .replace("redis:7\"", "redis:7.4\"")
        .replace("port = 8080\n\n[[", "port = 8081\n\n[[");
    let on_stopped = BLOG.replace(
        "depends_on = [\"web\"]",
        "depends_on = [\"web\", \"cache\"]",
    );
    for (file, label, toml, changed) in [
        (
            "states/apply-preview.html",
            "Apply: preview with diff",
            edited.as_str(),
            &["api"][..],
        ),
        (
            "states/apply-new-stack.html",
            "Apply: a new stack with a warning",
            "version = 1\nname = \"links\"\n\n[services.web]\nimage = \"docker.io/library/nginx:1.27\"\nvolumes = { data = \"/usr/share/nginx/html\" }\n\n[[services.web.routes]]\nhost = \"links.example.com\"\nport = 80\n\n[services.cache]\nimage = \"docker.io/library/redis:7\"\n",
            &["cache", "web"],
        ),
        (
            "states/apply-problems.html",
            "Apply: problems in the file",
            "version = 1\nname = \"Not Valid\"\n[services.web]\nimage = 3\n",
            &[],
        ),
        (
            "states/apply-preview-kept-stopped.html",
            "Apply: preview redeploying a stopped service, which stays stopped",
            &kept_stopped,
            &["cache", "web"],
        ),
        (
            "states/apply-stopped-dependency.html",
            "Apply: a service would depend on a stopped one",
            &on_stopped,
            &["worker"],
        ),
    ] {
        *app.stacks.changed.lock().unwrap() = changed.iter().map(|&s| s.to_owned()).collect();
        let result = session.post("/apply/preview", &[("toml", toml)]).await;
        let live = session.post("/apply/check", &[("toml", toml)]).await;
        let typed = Session::inject(
            &Session::fill_textarea(&apply, "stack-toml", toml),
            "apply-check",
            &live,
        );
        preview.write(
            file,
            label,
            &Session::swap_with_oob(&typed, "apply-result", &result),
        );
    }
    // Editing the active revision: the file as applied, checked as the page loads; then the
    // preview once another revision became active meanwhile.
    *app.stacks.changed.lock().unwrap() = vec!["api".into()];
    let notes = app.stacks.current("notes").expect("the notes stack");
    let opened = notes.revision.revision.to_string();
    let edit = session.get("/apply?stack=notes", StatusCode::OK).await;
    let live = session
        .post("/apply/check", &[("toml", &notes.revision.toml)])
        .await;
    let edit = Session::inject(&edit, "apply-check", &live);
    preview.write("states/apply-edit.html", "Apply: editing notes", &edit);
    app.stacks
        .set_revision("notes", notes.revision.revision + 1);
    let stale = session
        .post(
            "/apply/preview",
            &[
                ("toml", &edited),
                ("base_stack", "notes"),
                ("base_revision", &opened),
            ],
        )
        .await;
    app.stacks.set_revision("notes", notes.revision.revision);
    preview.write(
        "states/apply-edit-stale.html",
        "Apply: editing notes, another revision became active",
        &Session::swap_with_oob(
            &Session::fill_textarea(&edit, "stack-toml", &edited),
            "apply-result",
            &stale,
        ),
    );
    // The diagnostics while typing, before Check: an unknown key, on its line.
    let typing = "version = 1\nname = \"links\"\n\n[services.web]\nimage = \"docker.io/library/nginx:1.27\"\nvolumes = { data = \"/usr/share/nginx/html\" }\n\n[[services.web.routes]]\nhost = \"links.example.com\"\nport = 80\nstrip = true\n";
    let live = session.post("/apply/check", &[("toml", typing)]).await;
    preview.write(
        "states/apply-typing.html",
        "Apply: diagnostics while typing",
        &Session::inject(
            &Session::fill_textarea(&apply, "stack-toml", typing),
            "apply-check",
            &live,
        ),
    );
    *app.stacks.changed.lock().unwrap() = vec!["api".into()];
    let stack = session.get("/stacks/notes", StatusCode::OK).await;
    let reresolve = session.post("/stacks/notes/reresolve/preview", &[]).await;
    preview.write(
        "states/stack-reresolve.html",
        "Stack: re-resolve preview",
        &Session::inject(&stack, "reresolve-result", &reresolve),
    );
    let update = session
        .post(
            "/stacks/notes/updates/preview",
            &[("updates", "storage:minor")],
        )
        .await;
    preview.write(
        "states/stack-update.html",
        "Stack: update preview",
        &Session::inject(&stack, "update-result", &update),
    );
    let deploy = session
        .post("/stacks/notes/deploy", &[("digest.api", &digest(0x42))])
        .await;
    preview.write(
        "states/stack-deployed.html",
        "Stack: manual deploy result",
        &Session::inject(&stack, "deploy-result", &deploy),
    );
    let remove = session
        .post("/stacks/notes/remove", &[("confirm", "note")])
        .await;
    preview.write(
        "states/stack-remove-refused.html",
        "Stack: removal without the name typed",
        &Session::inject(&stack, "remove-result", &remove),
    );
    // Deleting shop's kept volume: refused without its name typed, then deleted.
    let shop = session.get("/stacks/shop", StatusCode::OK).await;
    let refused = session
        .post(
            "/stacks/shop/volumes/delete",
            &[("volume", "hoster-shop-redis"), ("confirm", "redis")],
        )
        .await;
    preview.write(
        "states/stack-volume-delete-refused.html",
        "Stack: kept volume delete without its name typed",
        &Session::inject(&shop, "volume-result", &refused),
    );
    let deleted = session
        .post(
            "/stacks/shop/volumes/delete",
            &[
                ("volume", "hoster-shop-redis"),
                ("confirm", "hoster-shop-redis"),
            ],
        )
        .await;
    preview.write(
        "states/stack-volume-deleted.html",
        "Stack: kept volume deleted",
        &Session::inject(&shop, "volume-result", &deleted),
    );
    // The service actions (ADR-0077): the confirmations, a check that did not pass, the
    // refusals, and a busy stack.
    let blog = session.get("/stacks/blog", StatusCode::OK).await;
    let confirm = session.post("/stacks/blog/services/web/stop", &[]).await;
    preview.write(
        "states/stack-stop-confirm.html",
        "Stack: confirming a Stop that takes a dependent along",
        &Session::inject(&blog, "service-result", &confirm),
    );
    let confirm = session
        .post("/stacks/notes/services/api/restart", &[])
        .await;
    preview.write(
        "states/stack-restart-confirm.html",
        "Stack: confirming a Restart",
        &Session::inject(&stack, "service-result", &confirm),
    );
    *app.stacks.service_check.lock().unwrap() = CheckOutcome::Failed(
        "GET /healthz on container port 8080 answered 503 Service Unavailable".into(),
    );
    let restarted = session
        .post("/stacks/notes/services/api/restart", &[("confirm", "api")])
        .await;
    preview.write(
        "states/stack-restart-failed-check.html",
        "Stack: a Restart whose check did not pass",
        &Session::swap_card(&stack, &restarted),
    );
    let crm = session.get("/stacks/crm", StatusCode::OK).await;
    let refused = session.post("/stacks/crm/services/app/start", &[]).await;
    preview.write(
        "states/stack-start-refused.html",
        "Stack: Start refused while a dependency is stopped",
        &Session::swap_card(&crm, &refused),
    );
    *app.stacks.service_check.lock().unwrap() = CheckOutcome::Passed;
    let started = session.post("/stacks/crm/services/db/start", &[]).await;
    preview.write(
        "states/stack-started.html",
        "Stack: db started; its dependents stay stopped",
        &Session::swap_card(&crm, &started),
    );
    let stopped = session
        .post("/stacks/blog/services/web/stop", &[("confirm", "web")])
        .await;
    preview.write(
        "states/stack-stopped.html",
        "Stack: web stopped, and with it worker",
        &Session::swap_card(&blog, &stopped),
    );
    let shop = session.get("/stacks/shop", StatusCode::OK).await;
    let busy = session
        .post("/stacks/shop/services/storefront/restart", &[])
        .await;
    preview.write(
        "states/stack-action-busy.html",
        "Stack: an action refused while a deployment runs",
        &Session::swap_card(&shop, &busy),
    );
    let response = session
        .app
        .send(
            Request::post("/stacks/notes/services/api/stop")
                .header("cookie", &session.browser.cookie)
                .header("origin", crate::web::auth::tests::ORIGIN)
                .header("content-type", FORM)
                .body(Body::from(encoded(&[("csrf", &session.browser.csrf)])))
                .unwrap(),
        )
        .await;
    let html = Session::text(response).await;
    preview.write(
        "states/stack-stop-confirm-page.html",
        "Stack: the Stop confirmation without JavaScript",
        &html,
    );
    app.runtime.fail_always(
        Operation::ListManaged,
        RuntimeError::Unreachable {
            socket: "/run/user/1000/podman/podman.sock".into(),
            message: "connection refused".into(),
        },
    );
    let html = session.get("/stacks/notes", StatusCode::OK).await;
    preview.write(
        "states/stack-podman-unreachable.html",
        "Stack: containers cannot be listed",
        &html,
    );
    app.runtime.clear_failures();
    let environment = session
        .get("/stacks/notes/environment", StatusCode::OK)
        .await;
    let review = session
        .post(
            "/stacks/notes/environment",
            &[("name", "db"), ("value", "not shown")],
        )
        .await;
    preview.write(
        "states/environment-save-review.html",
        "Environment: reviewing a secret save",
        &Session::inject(&environment, "secret-result", &review),
    );
    let delete = session
        .post("/stacks/notes/environment/delete", &[("name", "db")])
        .await;
    preview.write(
        "states/environment-delete-confirm.html",
        "Environment: deleting a referenced secret",
        &Session::inject(&environment, "delete-result", &delete),
    );
    let refused = session
        .post(
            "/stacks/notes/environment/delete",
            &[("name", "db"), ("confirm", "dbx")],
        )
        .await;
    preview.write(
        "states/environment-delete-refused.html",
        "Environment: deleting with the wrong name typed",
        &Session::inject(&environment, "delete-result", &refused),
    );
    let system = session.get("/system", StatusCode::OK).await;
    // Removing images (ADR-0078 §3, §4): the prune confirmation, a refused Remove of a kept
    // image, and the section after a prune.
    let section = session.get(StorageSection::PATH, StatusCode::OK).await;
    let confirm = session.get(StorageSection::PRUNE, StatusCode::OK).await;
    preview.write(
        "states/system-storage-prune-confirm.html",
        "System: confirming Prune unused",
        &Session::replace_section(
            &system,
            StorageSection::ID,
            &Session::inject(&section, "storage-confirm", &confirm),
        ),
    );
    let refused = session
        .post(StorageSection::REMOVE, &[("image", &"1d02".repeat(16))])
        .await;
    preview.write(
        "states/system-storage-remove-refused.html",
        "System: Remove of a kept image refused",
        &Session::replace_section(&system, StorageSection::ID, &refused),
    );
    let pruned = session.post(StorageSection::PRUNE, &[]).await;
    preview.write(
        "states/system-storage-pruned.html",
        "System: after Prune unused",
        &Session::replace_section(&system, StorageSection::ID, &pruned),
    );
    storage.set(Err(crate::orchestrator::InventoryError::Runtime(
        RuntimeError::Unreachable {
            socket: "/run/user/1000/podman/podman.sock".into(),
            message: "connection refused".into(),
        },
    )));
    let failed = session.get(StorageSection::PATH, StatusCode::OK).await;
    preview.write(
        "states/system-storage-failed.html",
        "System: images and storage could not be read",
        &Session::replace_section(&system, StorageSection::ID, &failed),
    );
    let check = session.post("/system/check", &[]).await;
    preview.write(
        "states/system-update-available.html",
        "System: update available",
        &Session::replace_div(&system, "update-check", &check),
    );
    // Applying it switches the fake layout and asks the (unconnected) shutdown to restart.
    let restarting = session
        .post("/system/update", &[("version", "v0.2.0")])
        .await;
    preview.write(
        "states/system-restarting.html",
        "System: update applied, restarting",
        &Session::replace_div(&system, "update-check", &restarting),
    );
    let blocked = session.post("/system/check", &[]).await;
    preview.write(
        "states/system-update-blocked.html",
        "System: update available but blocked (restarting)",
        &Session::replace_div(&system, "update-check", &blocked),
    );
    let certs = session.get("/certificates", StatusCode::OK).await;
    let retry = session
        .post("/certificates/retry", &[("host", "shop.example.com")])
        .await;
    preview.write(
        "states/certificates-retry-refused.html",
        "Certificates: retry refused while backing off",
        &Session::inject(&certs, "cert-result", &retry),
    );
    let dns_all = session.post("/certificates/dns/all", &[]).await;
    preview.write(
        "states/certificates-dns-all.html",
        "Certificates: after Check all DNS",
        &Session::swap_with_oob(&certs, "cert-body", &dns_all),
    );
    let retry_failing = session.post("/certificates/retry/failing", &[]).await;
    preview.write(
        "states/certificates-retry-failing.html",
        "Certificates: Retry failing, one host backing off",
        &Session::inject(&certs, "cert-result", &retry_failing),
    );
    let registries = session.get("/settings/registries", StatusCode::OK).await;
    let test = session
        .post("/settings/registries/test", &[("host", "ghcr.io")])
        .await;
    preview.write(
        "states/registries-test.html",
        "Registries: test result",
        &Session::inject(&registries, "test-result", &test),
    );
    let invalid = session
        .post(
            "/settings/notifications",
            &[
                ("provider", "resend"),
                ("api_key", ""),
                ("from", "hoster@"),
                ("recipient", ""),
                ("enabled", "on"),
            ],
        )
        .await;
    let notifications = session.get("/settings/notifications", StatusCode::OK).await;
    // The answer replaces the form's card (an `outerHTML` swap).
    let start = notifications.find("<section id=\"notify-form\"").unwrap();
    let end = start + notifications[start..].find("</section>").unwrap() + "</section>".len();
    preview.write(
        "states/notifications-invalid.html",
        "Notifications: field errors on save",
        &format!(
            "{}{invalid}{}",
            &notifications[..start],
            &notifications[end..]
        ),
    );
    session
        .post(
            "/settings/notifications",
            &[
                ("provider", "resend"),
                ("api_key", "re_preview_key"),
                ("from", "hoster@example.com"),
                ("recipient", "ops@example.com"),
                ("enabled", "on"),
            ],
        )
        .await;
    let test = session.post("/settings/notifications/test", &[]).await;
    let configured = session.get("/settings/notifications", StatusCode::OK).await;
    preview.write(
        "states/notifications-test.html",
        "Notifications: configured, test sent",
        &Session::inject(
            &configured,
            "notify-test-result",
            &test[..test.find("<div id=\"notify-status\"").unwrap_or(test.len())],
        ),
    );

    // The error page and the public login page. (Unknown URLs answer a plain-text 404.)
    let html = session.get("/stacks/missing", StatusCode::NOT_FOUND).await;
    preview.write("states/unknown-stack.html", "Error: unknown stack", &html);
    let response = app.get("/auth/login", None).await;
    let html = Session::text(response).await;
    preview.write("auth/login/index.html", "Login", &html);
    let response = app
        .get("/auth/github/callback?error=access_denied", None)
        .await;
    let html = Session::text(response).await;
    preview.write("states/login-denied.html", "Login: denied by GitHub", &html);

    // An app with nothing in it.
    let empty = TestApp::new().await;
    empty.stacks.stacks.lock().unwrap().clear();
    let browser = empty.sign_in().await;
    let session = Session {
        app: &empty,
        browser,
    };
    for (url, label) in [
        ("/", "Empty: dashboard"),
        ("/stacks", "Empty: stacks"),
        ("/certificates", "Empty: certificates"),
        (
            "/settings/general",
            "Empty: settings, public addresses not resolved",
        ),
        ("/settings/registries", "Empty: registries"),
        ("/system", "Empty: system (not an installed layout)"),
        ("/activity", "Empty: no events"),
    ] {
        let html = session.get(url, StatusCode::OK).await;
        preview.write(&Preview::file_of("empty", url), label, &html);
    }
    // A stack with no deployments and no secrets.
    let fresh = TestApp::new().await;
    {
        let mut stacks = fresh.stacks.stacks.lock().unwrap();
        stacks[0].last = None;
        stacks[0].flag = None;
    }
    fresh.stacks.secrets.lock().unwrap().clear();
    let browser = fresh.sign_in().await;
    let session = Session {
        app: &fresh,
        browser,
    };
    for (url, label) in [
        ("/stacks/notes", "Empty: a stack never deployed"),
        ("/stacks/notes/deployments", "Empty: no deployments"),
        ("/stacks/notes/environment", "Empty: no stored secrets"),
    ] {
        let html = session.get(url, StatusCode::OK).await;
        preview.write(&Preview::file_of("empty", url), label, &html);
    }

    // Settings of an instance on staging with configured addresses and its own audience.
    let mut staging = TestApp::new().await;
    let config = EffectiveConfig::sample().with(|config| {
        config.acme.directory_url = "https://acme-staging-v02.api.letsencrypt.org/directory".into();
        config.acme.contact = None;
        config.acme.public_addresses = vec![
            "203.0.113.42".parse().unwrap(),
            "2001:db8::42".parse().unwrap(),
        ];
        config.web.dev_listen = Some("127.0.0.1:8080".parse().unwrap());
        config.podman_socket = Some("/run/user/1001/podman/podman.sock".into());
        config.source = ConfigSource::new(
            "/etc/hoster/hoster.toml",
            [
                "admin_github",
                "acme.directory_url",
                "acme.public_addresses",
            ],
        );
    });
    staging.app.settings = Settings::new(
        config,
        staging.certificates.clone(),
        staging.registries.clone(),
        staging.instance.clone(),
        staging.notifications.clone(),
    );
    let browser = staging.sign_in().await;
    let session = Session {
        app: &staging,
        browser,
    };
    for (slug, label) in [
        ("general", "Settings: configured addresses, dev listener"),
        ("certificates", "Settings: ACME staging, no contact"),
    ] {
        let html = session
            .get(&format!("/settings/{slug}"), StatusCode::OK)
            .await;
        preview.write(
            &format!("states/settings-{slug}-staging.html"),
            label,
            &html,
        );
    }

    // The traffic charts (ADR-0062 §9) with fixture series of every shape.
    preview.write(
        "components/charts.html",
        "Charts: stacked bars, response time lines, sparklines",
        &Fixtures::charts(),
    );

    // Notification mails (ADR-0058 §10): each variant's HTML part, with its plain-text part
    // beside it.
    let letterhead = Letterhead::new(
        "srv-01".parse().unwrap(),
        "https://hoster.example.com".parse().unwrap(),
    );
    let problem = crate::notify::mail_fixtures::problem();
    let recovery = crate::notify::mail_fixtures::recovery();
    let now = Timestamp::now();
    for (name, label, notice) in [
        ("problem", "Mail: a failed deploy", Notice::from(&problem)),
        (
            "recovery",
            "Mail: a crash loop left",
            Notice::from(&recovery),
        ),
        (
            "reminder",
            "Mail: still failing a day later",
            Notice::Reminder(&problem),
        ),
        (
            "summary",
            "Mail: the hourly cap's summary",
            Notice::Summary { more: 7, at: now },
        ),
        ("test", "Mail: the test message", Notice::Test { at: now }),
    ] {
        let mail = Mail::try_from((&letterhead, notice)).unwrap();
        preview.write(&format!("mail/{name}.html"), label, &mail.html);
        preview.write(
            &format!("mail/{name}.txt"),
            &format!("{label} (plain text)"),
            &mail.text,
        );
    }

    preview.finish();
}
