//! `GET /stacks/{stack}/services/{service}/terminal`: the terminal page (ADR-0076 §9,
//! architecture §14 "The page").
//!
//! The page lists the service's running generations (the current one preselected, or the one
//! `?generation=` names), a user and a command field, the terminal area and a status line. Its
//! form is disabled in the markup: `assets/terminal.js` enables it, POSTs it to the same path
//! with `fetch`, and opens the socket from the ticket it gets back. Without JavaScript the page
//! says, in a `<noscript>`, that a terminal needs it.
//!
//! The vendored xterm.js, its fit and WebGL addons and `terminal.js` are loaded here and on no
//! other page, and this page alone is served with `style-src 'self' 'unsafe-inline'`
//! ([`InlineStyles`]), since xterm.js injects `<style>` elements and its DOM renderer sets
//! `style` attributes.

use askama::Template;
use axum::extract::{Extension, Path, Query};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use super::transfer::TransferCard;
use super::{OpenError, Running, Terminals};
use crate::web::InlineStyles;
use crate::web::assets::Assets;
use crate::web::auth::Session;
use crate::web::pages::{Layout, Page, Section, Shell};
use crate::web::stacks::Outcome;

/// The query of the terminal page: `?generation=3` (or `g3`) preselects that generation.
#[derive(Debug, Default, Deserialize)]
pub struct PageQuery {
    #[serde(default)]
    generation: String,
}

impl PageQuery {
    /// The generation asked for, when the query names one.
    pub(super) fn generation(&self) -> Option<u32> {
        self.generation.trim().trim_start_matches('g').parse().ok()
    }
}

/// One running generation the page offers.
#[derive(Debug, PartialEq, Eq)]
pub struct GenerationOption {
    pub generation: u32,
    pub container: String,
    /// The generation the orchestrator runs the service at.
    pub current: bool,
    pub selected: bool,
}

/// `GET /stacks/{stack}/services/{service}/terminal`.
#[derive(Template)]
#[template(path = "terminal.html")]
pub struct TerminalPage {
    layout: Layout,
    stack: String,
    service: String,
    generations: Vec<GenerationOption>,
    /// File transfer, in its own card below the terminal.
    transfer: TransferCard,
}

impl Running {
    /// The generations a page offers, newest first, with `wanted` selected when it runs and
    /// else [`Running::preferred`].
    pub(super) fn options(&self, wanted: Option<u32>) -> Vec<GenerationOption> {
        let selected = wanted
            .filter(|&generation| self.position(generation).is_some())
            .or_else(|| self.preferred());
        self.containers
            .iter()
            .rev()
            .map(|(_, container, generation)| GenerationOption {
                generation: generation.generation,
                container: container.clone(),
                current: self.current == Some(generation.generation),
                selected: selected == Some(generation.generation),
            })
            .collect()
    }
}

impl TerminalPage {
    /// The page for `running`, with `wanted` preselected when it runs.
    fn new(
        layout: Layout,
        stack: &str,
        running: &Running,
        wanted: Option<u32>,
        session: &Session,
    ) -> Self {
        Self {
            layout,
            stack: stack.to_owned(),
            service: running.service.clone(),
            generations: running.options(wanted),
            transfer: TransferCard::new(stack, running, wanted, session).beside_terminal(),
        }
    }

    /// The stack's overview.
    pub fn stack_url(&self) -> String {
        format!("/stacks/{}", self.stack)
    }

    /// Where the form POSTs to open a session: the page's own path.
    pub fn action(&self) -> String {
        Terminals::page_url(&self.stack, &self.service)
    }

    /// Why nothing can be opened, when no container of the service runs.
    pub fn problem(&self) -> Option<String> {
        self.generations
            .is_empty()
            .then(|| OpenError::NotRunning(self.service.clone()).to_string())
    }

    pub fn xterm(&self) -> String {
        Assets::get().xterm.url()
    }

    pub fn xterm_css(&self) -> String {
        Assets::get().xterm_css.url()
    }

    pub fn xterm_fit(&self) -> String {
        Assets::get().xterm_fit.url()
    }

    pub fn xterm_webgl(&self) -> String {
        Assets::get().xterm_webgl.url()
    }

    /// hoster's own `terminal.js` (ADR-0060).
    pub fn script(&self) -> String {
        Assets::get().terminal.url()
    }
}

impl Terminals {
    /// The terminal page of `service` in `stack`, which its Terminal actions link to.
    pub fn page_url(stack: &str, service: &str) -> String {
        format!("/stacks/{stack}/services/{service}/terminal")
    }

    /// `GET /stacks/{stack}/services/{service}/terminal`: see the module docs. An unknown stack
    /// or service is a 404 page; a service with no running container gets the page with its
    /// form left disabled and the reason said.
    pub async fn page(
        Extension(terminals): Extension<Terminals>,
        Extension(session): Extension<Session>,
        shell: Shell,
        Path((stack, service)): Path<(String, String)>,
        Query(query): Query<PageQuery>,
    ) -> Response {
        let layout = shell.layout(Section::Stacks);
        let running = match terminals.running(&stack, &service).await {
            Ok(running) => running,
            Err(err) => {
                let status = err.status();
                if status.is_server_error() {
                    tracing::warn!(error = %err, "listing a service's containers for its terminal page failed");
                }
                return Outcome::error(status, err.to_string()).page(layout);
            }
        };
        let page = TerminalPage::new(layout, &stack, &running, query.generation(), &session);
        (Extension(InlineStyles), Page(page)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{ContainerId, ServiceGeneration};

    fn running(current: Option<u32>, generations: &[u32]) -> Running {
        Running {
            service: "api".into(),
            current,
            containers: generations
                .iter()
                .map(|&generation| {
                    (
                        ContainerId::from(format!("id{generation}")),
                        format!("notes-api-g{generation}"),
                        ServiceGeneration {
                            stack: "notes".parse().unwrap(),
                            service: "api".parse().unwrap(),
                            generation,
                        },
                    )
                })
                .collect(),
        }
    }

    fn page(running: &Running, wanted: Option<u32>) -> TerminalPage {
        let session = Session::for_tests("octocat", "c0ffee");
        let layout = Layout::new(Section::Stacks, &session);
        TerminalPage::new(layout, "notes", running, wanted, &session)
    }

    fn selected(page: &TerminalPage) -> Vec<u32> {
        page.generations
            .iter()
            .filter(|g| g.selected)
            .map(|g| g.generation)
            .collect()
    }

    #[test]
    fn the_current_generation_is_preselected_and_the_query_can_pick_another() {
        let both = running(Some(2), &[2, 3]);
        let shown: Vec<u32> = page(&both, None)
            .generations
            .iter()
            .map(|g| g.generation)
            .collect();
        assert_eq!(shown, [3, 2], "newest first");
        assert_eq!(selected(&page(&both, None)), [2]);
        assert_eq!(selected(&page(&both, Some(3))), [3]);
        assert_eq!(selected(&page(&both, Some(9))), [2], "not running: ignored");
        // Without a running current generation, the newest is preselected.
        assert_eq!(selected(&page(&running(Some(4), &[2, 3]), None)), [3]);
        assert_eq!(selected(&page(&running(None, &[2, 3]), None)), [3]);
    }

    #[test]
    fn the_query_names_a_generation_with_or_without_its_g() {
        let query = |generation: &str| PageQuery {
            generation: generation.into(),
        };
        assert_eq!(query("3").generation(), Some(3));
        assert_eq!(query("g3").generation(), Some(3));
        assert_eq!(query("").generation(), None);
        assert_eq!(query("three").generation(), None);
    }

    #[test]
    fn the_page_carries_the_hooks_the_script_needs() {
        let html = page(&running(Some(2), &[2, 3]), None).render().unwrap();
        let assets = Assets::get();
        for url in [
            assets.xterm.url(),
            assets.xterm_fit.url(),
            assets.xterm_webgl.url(),
        ] {
            assert!(
                html.contains(&format!(r#"<script src="{url}" defer></script>"#)),
                "{url}: {html}"
            );
        }
        assert!(html.contains(&format!(
            r#"<script type="module" src="{}"></script>"#,
            assets.terminal.url()
        )));
        assert!(html.contains(&format!(
            r#"<link rel="stylesheet" href="{}">"#,
            assets.xterm_css.url()
        )));
        assert!(
            html.contains("<section class=\"card terminal\" data-terminal"),
            "{html}"
        );
        assert!(
            html.contains(r#"action="/stacks/notes/services/api/terminal""#),
            "{html}"
        );
        assert!(
            html.contains("<fieldset class=\"terminal-fields\" disabled>"),
            "{html}"
        );
        assert!(html.contains("data-terminal-screen"), "{html}");
        assert!(html.contains("data-terminal-message"), "{html}");
        assert!(html.contains("data-terminal-status"), "{html}");
        assert!(html.contains("data-terminal-end"), "{html}");
        assert!(html.contains("<noscript>"), "{html}");
        assert!(
            html.contains(r#"<option value="2" selected>g2 · notes-api-g2 (current)</option>"#),
            "{html}"
        );
        assert!(
            html.contains(r#"<option value="3">g3 · notes-api-g3</option>"#),
            "{html}"
        );
        for field in [
            r#"name="user""#,
            r#"name="command""#,
            r#"name="generation""#,
        ] {
            assert!(html.contains(field), "{field}: {html}");
        }
        assert!(!html.contains("style="), "{html}");
        assert!(!html.contains("<script>"), "{html}");
    }

    #[test]
    fn a_service_that_does_not_run_gets_the_reason_and_no_generation() {
        let html = page(&running(None, &[]), None).render().unwrap();
        assert!(html.contains("api is not running."), "{html}");
        assert!(!html.contains("<option"), "{html}");
    }
}
