//! Stop, Start and Restart of one service from the services card of a stack's overview
//! (ADR-0077): `POST /stacks/{name}/services/{service}/stop`, `/start` and `/restart`.
//!
//! What may be done, and every refusal, is the orchestrator's (`orchestrator/controls.rs`):
//! these handlers ask it through [`StackControl`](super::StackControl), done by the signed-in
//! operator, and say what came of it.
//!
//! - **Stop** and **Restart** are confirmed first, in the pattern of the environment tab's
//!   confirmations: a post without `confirm` answers with what the action will do, and the
//!   confirmation's form posts again with `confirm` set to the service's name. Stop names the
//!   dependents it stops along (they stay stopped until each is started, §2) and the routes that
//!   answer 503 until Start (§1); Restart says the service is down for a moment (§4); both name
//!   the open terminals they end (ADR-0076 §5). A stopped service needs no confirmation to
//!   stop, and one that is stopped cannot be restarted: the first post says so.
//! - **Start** needs no confirmation. The card shows it disabled while a dependency is stopped;
//!   a post all the same is refused with the orchestrator's reason ("db is stopped; start it
//!   first").
//! - Start and Restart report the health check that follows: passed, or did not pass with the
//!   reason (a warning; nothing is rolled back).
//! - All three are refused while a deployment of the stack is active or queued (§5), already at
//!   the confirmation.
//!
//! The action runs to its end once begun, and the request waits for it: a Stop can take every
//! stopped container's `stop_timeout`, a Start or Restart its `start_period`. The card's forms
//! disable their button meanwhile and set no client timeout.
//!
//! With HTMX, the confirmation and the result go into the region beside the services card,
//! which is `aria-live`, and the result comes with the card again (`hx-swap-oob`), so the row
//! shows the new state. Without JavaScript the forms post normally, the CSRF token in the form's
//! `csrf` field (the guard leaves that check to these handlers, as for a file upload; see
//! `auth/`): the confirmation is a page of its own, a refusal is the error page, and an action
//! done redirects to the stack's overview, which shows the new state and the action's event.

use std::fmt;

use askama::Template;
use axum::Extension;
use axum::extract::{Form, Path};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use serde::Deserialize;

use super::overview::Controls;
use super::{Outcome, StackView, Stacks};
use crate::orchestrator::{
    CheckOutcome, OrchestratorError, ServiceState, StackStatus, StartOutcome, StopOutcome,
};
use crate::stack::Stack;
use crate::stats::Stats;
use crate::web::auth::{Auth, Session};
use crate::web::containers::Containers;
use crate::web::icons::Icon;
use crate::web::pages::{FlashKind, Layout, Page, Section, Shell};
use crate::web::terminals::Terminals;

/// The form of an action: the CSRF token when no header carries it (without JavaScript), and
/// the service's name once the confirmation was shown.
#[derive(Debug, Default, Deserialize)]
pub struct ControlForm {
    csrf: Option<String>,
    confirm: Option<String>,
}

/// One of the three actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Stop,
    Start,
    Restart,
}

impl Action {
    /// Whether the action is confirmed before it is done.
    fn confirms(self) -> bool {
        matches!(self, Self::Stop | Self::Restart)
    }

    /// The last segment of its route.
    fn path(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Start => "start",
            Self::Restart => "restart",
        }
    }

    fn icon(self) -> Icon {
        match self {
            Self::Stop => Icon::Stop,
            Self::Start => Icon::Start,
            Self::Restart => Icon::Restart,
        }
    }
}

/// `stop`, `start`, `restart`: the verb of the refusals' "Cannot stop db: …".
impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.path())
    }
}

/// What a handler has of the request it answers.
struct Control {
    stacks: Stacks,
    session: Session,
    containers: Containers,
    stats: Stats,
    terminals: Terminals,
    /// The page layout, for the answers without JavaScript.
    layout: Layout,
    /// Whether HTMX sent the request, so a partial answers it.
    htmx: bool,
    /// Whether the CSRF header carried the session's token.
    csrf_header: bool,
    stack: String,
    service: String,
}

impl Stacks {
    /// `POST /stacks/{name}/services/{service}/stop`: the confirmation naming what stops with
    /// the service, or, confirmed, stops it until Start.
    #[expect(clippy::too_many_arguments, reason = "an axum handler's extractors")]
    pub async fn stop_service(
        Extension(stacks): Extension<Stacks>,
        Extension(session): Extension<Session>,
        Extension(containers): Extension<Containers>,
        Extension(stats): Extension<Stats>,
        Extension(terminals): Extension<Terminals>,
        shell: Shell,
        headers: HeaderMap,
        Path((stack, service)): Path<(String, String)>,
        Form(form): Form<ControlForm>,
    ) -> Response {
        let control = Control {
            stacks,
            session,
            containers,
            stats,
            terminals,
            layout: shell.layout(Section::Stacks),
            htmx: headers.contains_key("hx-request"),
            csrf_header: false,
            stack,
            service,
        };
        control
            .with_header(&headers)
            .answer(Action::Stop, form)
            .await
    }

    /// `POST /stacks/{name}/services/{service}/start`: starts the stopped service and checks
    /// it.
    #[expect(clippy::too_many_arguments, reason = "an axum handler's extractors")]
    pub async fn start_service(
        Extension(stacks): Extension<Stacks>,
        Extension(session): Extension<Session>,
        Extension(containers): Extension<Containers>,
        Extension(stats): Extension<Stats>,
        Extension(terminals): Extension<Terminals>,
        shell: Shell,
        headers: HeaderMap,
        Path((stack, service)): Path<(String, String)>,
        Form(form): Form<ControlForm>,
    ) -> Response {
        let control = Control {
            stacks,
            session,
            containers,
            stats,
            terminals,
            layout: shell.layout(Section::Stacks),
            htmx: headers.contains_key("hx-request"),
            csrf_header: false,
            stack,
            service,
        };
        control
            .with_header(&headers)
            .answer(Action::Start, form)
            .await
    }

    /// `POST /stacks/{name}/services/{service}/restart`: the confirmation, or, confirmed,
    /// restarts the service in place and checks it.
    #[expect(clippy::too_many_arguments, reason = "an axum handler's extractors")]
    pub async fn restart_service(
        Extension(stacks): Extension<Stacks>,
        Extension(session): Extension<Session>,
        Extension(containers): Extension<Containers>,
        Extension(stats): Extension<Stats>,
        Extension(terminals): Extension<Terminals>,
        shell: Shell,
        headers: HeaderMap,
        Path((stack, service)): Path<(String, String)>,
        Form(form): Form<ControlForm>,
    ) -> Response {
        let control = Control {
            stacks,
            session,
            containers,
            stats,
            terminals,
            layout: shell.layout(Section::Stacks),
            htmx: headers.contains_key("hx-request"),
            csrf_header: false,
            stack,
            service,
        };
        control
            .with_header(&headers)
            .answer(Action::Restart, form)
            .await
    }
}

impl Control {
    /// Notes whether `headers` carry the session's CSRF token.
    fn with_header(mut self, headers: &HeaderMap) -> Self {
        self.csrf_header =
            Auth::csrf_header(headers).is_some_and(|sent| Auth::csrf_matches(&self.session, sent));
        self
    }

    /// Whether the session's CSRF token came, in the header or as the form's `csrf` field.
    fn csrf_ok(&self, form: &ControlForm) -> bool {
        self.csrf_header
            || form
                .csrf
                .as_deref()
                .is_some_and(|sent| Auth::csrf_matches(&self.session, sent))
    }

    /// The answer to `action` posted with `form`: refused without the CSRF token, the
    /// confirmation until it is confirmed, then what the orchestrator made of it.
    async fn answer(self, action: Action, form: ControlForm) -> Response {
        if !self.csrf_ok(&form) {
            tracing::warn!(
                stack = %self.stack,
                service = %self.service,
                %action,
                "a service action without a valid CSRF token refused"
            );
            return (StatusCode::FORBIDDEN, "missing or invalid CSRF token\n").into_response();
        }
        let confirmed = form.confirm.as_deref().map(str::trim) == Some(self.service.as_str());
        if action.confirms() && !confirmed {
            return self.confirm(action).await;
        }
        let by = self.session.login().into();
        let (stack, service) = (self.stack.as_str(), self.service.as_str());
        let done = match action {
            Action::Stop => self
                .stacks
                .0
                .stop_service(stack, service, &by)
                .await
                .map(|outcome| Done::Stopped(service.to_owned(), outcome)),
            Action::Start => self
                .stacks
                .0
                .start_service(stack, service, &by)
                .await
                .map(|outcome| Done::Started(service.to_owned(), outcome)),
            Action::Restart => self
                .stacks
                .0
                .restart_service(stack, service, &by)
                .await
                .map(|outcome| Done::Restarted(service.to_owned(), outcome)),
        };
        match done {
            Ok(done) if self.htmx => self.with_card(Outcome::from(done)).await,
            Ok(_) => self.to_overview(),
            Err(err) => self.refuse(action, err).await,
        }
    }

    /// The confirmation of `action`, or why it cannot be done.
    async fn confirm(self, action: Action) -> Response {
        let status = match self.stacks.find(&self.stack).await {
            Ok(status) => status,
            Err(outcome) => return self.answer_with(outcome),
        };
        let refusal = match status.services.iter().find(|s| s.name == self.service) {
            _ if status.active.is_some() || status.queued.is_some() => {
                Some(OrchestratorError::StackBusy(self.stack.clone()))
            }
            None => Some(OrchestratorError::UnknownService(self.service.clone())),
            Some(service) => match (&service.state, action) {
                (ServiceState::Stopped { .. }, Action::Stop) => {
                    let outcome =
                        Outcome::from(Done::Stopped(self.service.clone(), StopOutcome::default()));
                    return self.answer_with(outcome);
                }
                (ServiceState::Stopped { .. }, _) => Some(OrchestratorError::ServiceStopped {
                    service: self.service.clone(),
                }),
                (ServiceState::NotDeployed | ServiceState::AwaitingFirstDigest, _) => {
                    Some(OrchestratorError::NotDeployed {
                        stack: self.stack.clone(),
                        service: self.service.clone(),
                    })
                }
                (ServiceState::Running { .. }, _) => None,
            },
        };
        if let Some(err) = refusal {
            return self.refuse(action, err).await;
        }
        let dependents = match action {
            Action::Stop => match self
                .stacks
                .0
                .stop_dependents(&self.stack, &self.service)
                .await
            {
                Ok(dependents) => dependents,
                Err(err) => return self.refuse(action, err).await,
            },
            _ => Vec::new(),
        };
        let confirm = Confirm::new(action, &status, &self.service, dependents)
            .ending(&self.terminals)
            .carrying(&self.session, self.htmx);
        // Shown in the region beside the card, or as a page without JavaScript.
        if self.htmx {
            Page(confirm).into_response()
        } else {
            Page(ConfirmPage {
                layout: self.layout,
                stack_url: StackView::url(&self.stack),
                stack: self.stack,
                confirm,
            })
            .into_response()
        }
    }

    /// `err` as the refusal of `action`: "Cannot stop db: …".
    async fn refuse(self, action: Action, err: OrchestratorError) -> Response {
        let message = match &err {
            OrchestratorError::StackBusy(_) => format!(
                "Cannot {action} {} while a deployment of {} is active or queued; try again \
                 once it has finished.",
                self.service, self.stack
            ),
            err => format!("Cannot {action} {}: {err}.", self.service),
        };
        let outcome = Outcome {
            message,
            ..Outcome::from(err)
        };
        if self.htmx {
            self.with_card(outcome).await
        } else {
            outcome.page(self.layout)
        }
    }

    /// `outcome` as the answer: the partial with HTMX, the error page (or a page with the
    /// message) without.
    fn answer_with(self, outcome: Outcome) -> Response {
        if self.htmx {
            outcome.into_response()
        } else {
            outcome.page(self.layout)
        }
    }

    /// `outcome` with the services card as it is now, to replace the one on the page; the
    /// outcome alone when the card cannot be read.
    async fn with_card(self, outcome: Outcome) -> Response {
        let status = outcome.status();
        let rendered = |what: &str, html: askama::Result<String>| {
            html.unwrap_or_else(|err| {
                tracing::error!(error = %err, "rendering {what} failed");
                String::new()
            })
        };
        let message = rendered("a service action's outcome", outcome.render());
        let card = match self
            .stacks
            .services_card(&self.stack, &self.containers, &self.stats, &self.session)
            .await
        {
            Ok(card) => rendered("the services card", card.out_of_band().render()),
            Err(_) => String::new(),
        };
        (status, Html(format!("{message}{card}"))).into_response()
    }

    /// The answer to a form posted without JavaScript once the action is done: back to the
    /// overview's services, which show the new state.
    fn to_overview(&self) -> Response {
        (
            StatusCode::SEE_OTHER,
            [(
                header::LOCATION,
                format!("{}#services", StackView::url(&self.stack)),
            )],
        )
            .into_response()
    }
}

/// An action that was done, for its message.
enum Done {
    Stopped(String, StopOutcome),
    Started(String, StartOutcome),
    Restarted(String, CheckOutcome),
}

impl From<Done> for Outcome {
    fn from(done: Done) -> Self {
        match done {
            Done::Stopped(service, StopOutcome { stopped }) => match stopped.as_slice() {
                [] => Outcome::success(format!("{service} is stopped already; nothing changed."))
                    .informing(),
                [only] => Outcome::success(format!(
                    "Stopped {only}. It stays stopped until you start it."
                )),
                [first, dependents @ ..] => Outcome::success(format!(
                    "Stopped {first} and with it {}. They stay stopped until you start each of \
                     them.",
                    And(dependents)
                )),
            },
            Done::Started(service, StartOutcome::NotStopped) => {
                Outcome::success(format!("{service} is not stopped; nothing changed.")).informing()
            }
            Done::Started(service, StartOutcome::Started(check)) => {
                Self::checked("Started", &service, &check)
            }
            Done::Restarted(service, check) => Self::checked("Restarted", &service, &check),
        }
    }
}

impl Outcome {
    /// A Start's or Restart's result: its check passed, or a warning that it did not, with
    /// why; nothing was rolled back either way (ADR-0077 §3, §4).
    fn checked(verb: &str, service: &str, check: &CheckOutcome) -> Self {
        match check.failure() {
            None => Outcome::success(format!("{verb} {service}; {check}.")),
            Some(_) => Outcome {
                kind: FlashKind::Warning,
                ..Outcome::success(format!(
                    "{verb} {service}, but {check}. Nothing was rolled back: it runs, and the \
                     health monitor and the reconciler look after it."
                ))
            },
        }
    }
}

/// Names in a sentence: `api`, `api and worker`, `api, worker and cron`.
struct And<'a>(&'a [String]);

impl fmt::Display for And<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            [] => Ok(()),
            [only] => f.write_str(only),
            [rest @ .., last] => write!(f, "{} and {last}", rest.join(", ")),
        }
    }
}

/// The confirmation of a Stop or a Restart.
#[derive(Debug, Template)]
#[template(path = "service_confirm.html")]
pub struct Confirm {
    action: Action,
    stack: String,
    service: String,
    /// Where the confirmed form posts.
    url: String,
    /// What the action does, a paragraph each.
    lines: Vec<String>,
    /// The services a Stop stops along.
    dependents: Vec<String>,
    /// The open terminals it ends (ADR-0076 §5).
    terminals: Option<String>,
    csrf: String,
    /// Whether the form posts with HTMX into the region beside the services card.
    htmx: bool,
}

impl Confirm {
    /// The confirmation of `action` on `status`'s `service`, which stops `dependents` along.
    fn new(action: Action, status: &StackStatus, service: &str, dependents: Vec<String>) -> Self {
        let lines = match action {
            Action::Stop => Self::stopping(status, service, &dependents),
            _ => vec![
                format!(
                    "Restarting {service} stops its container and starts the same one again, \
                     then checks it. It is down for a moment: its routes answer 503 meanwhile."
                ),
                "The services that depend on it keep running.".to_owned(),
            ],
        };
        Self {
            action,
            stack: status.name.clone(),
            service: service.to_owned(),
            url: format!(
                "{}/services/{service}/{}",
                StackView::url(&status.name),
                action.path()
            ),
            lines,
            dependents,
            terminals: None,
            csrf: String::new(),
            htmx: true,
        }
    }

    /// What stopping `service` of `status` with `dependents` does.
    fn stopping(status: &StackStatus, service: &str, dependents: &[String]) -> Vec<String> {
        let mut lines = vec![match dependents {
            [] => format!(
                "{service} stays stopped until you start it again; nothing else depends on it."
            ),
            [one] => {
                format!("Stopping {service} also stops {one}. It stays stopped until you start it.")
            }
            more => format!(
                "Stopping {service} also stops {}. They stay stopped until you start each of \
                 them.",
                And(more)
            ),
        }];
        let stopped: Vec<String> = std::iter::once(service.to_owned())
            .chain(dependents.iter().cloned())
            .collect();
        let routed: Vec<String> = status
            .revision
            .toml
            .parse::<Stack>()
            .map(|stack| {
                stopped
                    .iter()
                    .filter(|name| {
                        stack
                            .services
                            .iter()
                            .any(|(n, s)| n.as_ref() == name.as_str() && !s.routes.is_empty())
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        match routed.as_slice() {
            [] => {}
            [only] if only == service => lines.push(format!(
                "Its routes answer 503 until you start {service} again."
            )),
            routed => lines.push(format!(
                "The routes of {} answer 503 until each is started again.",
                And(routed)
            )),
        }
        lines.push(match dependents {
            [] => "Its container is kept, and a deploy meanwhile keeps it stopped.".to_owned(),
            _ => "The containers are kept, and a deploy meanwhile keeps them stopped.".to_owned(),
        });
        lines
    }

    /// The confirmation with the open terminals the action ends.
    fn ending(mut self, terminals: &Terminals) -> Self {
        let services: Vec<String> = std::iter::once(self.service.clone())
            .chain(self.dependents.iter().cloned())
            .collect();
        self.terminals = terminals.note(&self.stack, &services);
        self
    }

    /// The confirmation's form carrying `session`'s CSRF token, posting with HTMX or not.
    fn carrying(mut self, session: &Session, htmx: bool) -> Self {
        self.csrf = session.csrf_token().to_owned();
        self.htmx = htmx;
        self
    }

    /// The confirm button's label: `Stop db`, `Stop db and 2 dependents`, `Restart db`.
    fn label(&self) -> String {
        match (self.action, self.dependents.len()) {
            (Action::Stop, 0) => format!("Stop {}", self.service),
            (Action::Stop, 1) => format!("Stop {} and 1 dependent", self.service),
            (Action::Stop, n) => format!("Stop {} and {n} dependents", self.service),
            (Action::Start, _) => format!("Start {}", self.service),
            (Action::Restart, _) => format!("Restart {}", self.service),
        }
    }

    fn danger(&self) -> bool {
        self.action == Action::Stop
    }

    fn icon(&self) -> Icon {
        self.action.icon()
    }

    fn result_id(&self) -> &'static str {
        Controls::RESULT
    }
}

/// The confirmation as a page of its own, for a browser without JavaScript.
#[derive(Template)]
#[template(path = "service_confirm_page.html")]
pub struct ConfirmPage {
    layout: Layout,
    stack: String,
    stack_url: String,
    confirm: Confirm,
}
