//! The terminal manager against the fake runtime and the fake orchestrator: opening, the
//! handshake's checks, sessions on an in-memory socket and on a real one, every way one ends,
//! the startup sweep, and that nothing typed or shown is logged or recorded.

use axum::body::Body;
use axum::extract::ws::Message;
use axum::http::{Request, header};
use bytes::Bytes;
use futures_util::{SinkExt, stream};
use http_body_util::BodyExt as _;
use tokio::sync::mpsc;
use tokio_util::sync::PollSender;

use super::bridge::ReadError;
use super::*;
use crate::logging::LogFormat;
use crate::logging::capture::subscriber;
use crate::runtime::fake::FakeTerminal;
use crate::runtime::{
    ContainerRuntime, ContainerSpec, NetworkSpec, TerminalEnding, TerminalExit, TerminalSize,
};
use crate::store::{DeploymentId, DeploymentState, Event, Severity};
use crate::web::auth::tests::{Browser, ORIGIN, TestApp};
use crate::web::stacks::tests::{FORM, SECRET_VALUE, encoded, post};

/// Short limits, so the timers fire within a test.
fn quick() -> Timing {
    Timing {
        ticket: Duration::from_millis(300),
        first_frame: Duration::from_millis(200),
        ping_every: Duration::from_millis(50),
        peer_timeout: Duration::from_millis(150),
        login_check: Duration::from_millis(50),
        idle: Duration::from_millis(400),
        idle_warning: Duration::from_millis(200),
    }
}

/// The ADR's limits, but no idle end, no login check and no ping timeout within a test.
fn steady() -> Timing {
    Timing {
        ticket: Duration::from_secs(30),
        first_frame: Duration::from_secs(10),
        ping_every: Duration::from_secs(3600),
        peer_timeout: Duration::from_secs(7200),
        login_check: Duration::from_secs(3600),
        idle: Duration::from_secs(7200),
        idle_warning: Duration::from_secs(120),
    }
}

/// How long a test waits for a frame that should come.
const PATIENCE: Duration = Duration::from_secs(10);

/// `notes/api` g2 running (the fake orchestrator's current generation), a signed-in browser.
pub(super) struct Harness {
    pub(super) app: TestApp,
    pub(super) browser: Browser,
    pub(super) api: ContainerId,
}

impl Harness {
    pub(super) async fn new() -> Self {
        Self::with(steady()).await
    }

    async fn with(timing: Timing) -> Self {
        Self::on(TestApp::new().await, timing).await
    }

    async fn on(mut app: TestApp, timing: Timing) -> Self {
        app.app.terminals = app.app.terminals.clone().with_timing(timing);
        let browser = app.sign_in().await;
        let api = start(&app, "api", 2).await;
        Self { app, browser, api }
    }

    pub(super) fn terminals(&self) -> &Terminals {
        &self.app.app.terminals
    }

    /// The token hash of the browser's login session.
    fn login(&self) -> String {
        Self::hash(&self.browser)
    }

    fn hash(browser: &Browser) -> String {
        RandomToken::hash(browser.cookie.split_once('=').unwrap().1)
    }

    async fn open(
        &self,
        service: &str,
        fields: &[(&str, &str)],
    ) -> (StatusCode, serde_json::Value) {
        let response = self
            .app
            .send(post(
                &format!("/stacks/notes/services/{service}/terminal"),
                &self.browser,
                FORM,
                encoded(fields),
            ))
            .await;
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn ticket(&self) -> String {
        self.ticket_with(&[]).await
    }

    async fn ticket_with(&self, fields: &[(&str, &str)]) -> String {
        let (status, reply) = self.open("api", fields).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        let ticket = reply["ticket"].as_str().unwrap().to_owned();
        assert_eq!(
            reply["socket"],
            format!("/terminal/sessions/{ticket}/socket")
        );
        ticket
    }

    /// A handshake with a fresh ticket, on an in-memory socket.
    async fn connect(&self) -> Client {
        let ticket = self.ticket().await;
        self.connect_ticket(&ticket)
    }

    fn connect_ticket(&self, ticket: &str) -> Client {
        let admission = self
            .terminals()
            .admit(ticket, Some(&self.login()))
            .expect("admitted");
        Client::run(self.terminals(), admission, &self.login())
    }

    /// A connected session whose exec runs, with its fake terminal.
    async fn running(&self) -> (Client, FakeTerminal) {
        let client = self.connect().await;
        client.resize(80, 24);
        let terminal = client.wait_for_exec(&self.app).await;
        (client, terminal)
    }

    fn events(&self) -> Vec<Event> {
        let mut events = self.app.stacks.log.lock().unwrap().clone();
        events.sort_by_key(|event| event.id);
        events
    }

    pub(super) fn events_of(&self, kind: EventKind) -> Vec<Event> {
        self.events()
            .into_iter()
            .filter(|event| event.kind == kind)
            .collect()
    }
}

/// Starts a container of `notes/<service>` generation `generation`.
pub(super) async fn start(app: &TestApp, service: &str, generation: u32) -> ContainerId {
    let generation = ServiceGeneration {
        stack: "notes".parse().unwrap(),
        service: service.parse().unwrap(),
        generation,
    };
    let image = format!("ghcr.io/acme/notes-{service}@sha256:{}", "ab".repeat(32));
    let spec = ContainerSpec::new(&generation, DeploymentId::from(1), image.parse().unwrap());
    let runtime = &app.runtime;
    runtime
        .ensure_network(&NetworkSpec::for_stack(&generation.stack))
        .await
        .unwrap();
    runtime.pull_image(&spec.image).await.unwrap();
    let id = runtime.create_container(&spec).await.unwrap();
    runtime.start(&id).await.unwrap();
    id
}

/// The browser's end of an in-memory socket, with the session running on the other.
struct Client {
    to_hoster: Option<mpsc::UnboundedSender<Result<Message, ReadError>>>,
    from_hoster: mpsc::Receiver<Message>,
    session: JoinHandle<()>,
}

impl Client {
    fn run(terminals: &Terminals, admission: Admission, login: &str) -> Self {
        let (to_hoster, mut incoming) = mpsc::unbounded_channel();
        let (outgoing, from_hoster) = mpsc::channel(256);
        let rx = stream::poll_fn(move |cx| incoming.poll_recv(cx));
        let bridge = Bridge::new(terminals, admission, login);
        let session = tokio::spawn(bridge.run(PollSender::new(outgoing), rx));
        Self {
            to_hoster: Some(to_hoster),
            from_hoster,
            session,
        }
    }

    fn send(&self, message: Message) {
        let _ = self.to_hoster.as_ref().unwrap().send(Ok(message));
    }

    fn resize(&self, cols: u16, rows: u16) {
        self.send(Message::Text(
            format!(r#"{{"resize":{{"cols":{cols},"rows":{rows}}}}}"#).into(),
        ));
    }

    fn type_bytes(&self, bytes: &[u8]) {
        self.send(Message::Binary(Bytes::copy_from_slice(bytes)));
    }

    /// The browser goes away.
    fn hang_up(&mut self) {
        self.to_hoster = None;
    }

    /// The next frame that is not a ping, within `patience`.
    async fn frame_within(&mut self, patience: Duration) -> Option<Message> {
        tokio::time::timeout(patience, async {
            loop {
                match self.from_hoster.recv().await {
                    Some(Message::Ping(_)) => continue,
                    other => return other,
                }
            }
        })
        .await
        .expect("a frame in time")
    }

    async fn frame(&mut self) -> Option<Message> {
        self.frame_within(PATIENCE).await
    }

    /// The next text frame as JSON, skipping output.
    async fn control(&mut self) -> serde_json::Value {
        loop {
            match self.frame().await {
                Some(Message::Text(text)) => return serde_json::from_str(text.as_str()).unwrap(),
                Some(Message::Binary(_)) => continue,
                other => panic!("expected a control message, got {other:?}"),
            }
        }
    }

    /// The close frame's code, skipping output.
    async fn close_code(&mut self) -> u16 {
        loop {
            match self.frame().await {
                Some(Message::Close(Some(frame))) => return frame.code,
                Some(Message::Binary(_)) => continue,
                other => panic!("expected a close frame, got {other:?}"),
            }
        }
    }

    /// The `closed` reason and the close code that follows it.
    async fn closed(&mut self) -> (String, u16) {
        let control = self.control().await;
        let reason = control["closed"]
            .as_str()
            .unwrap_or_else(|| panic!("not closed: {control}"))
            .to_owned();
        (reason, self.close_code().await)
    }

    /// The output bytes up to `want`'s length.
    async fn output(&mut self, want: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        while bytes.len() < want {
            match self.frame().await {
                Some(Message::Binary(chunk)) => bytes.extend_from_slice(&chunk),
                other => panic!("expected output, got {other:?}"),
            }
        }
        bytes
    }

    /// Waits for the session's exec and returns it.
    async fn wait_for_exec(&self, app: &TestApp) -> FakeTerminal {
        tokio::time::timeout(PATIENCE, async {
            loop {
                if let Some(terminal) = app.runtime.terminals().last() {
                    return terminal.clone();
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the exec opens")
    }

    /// Waits for the session to finish its ending.
    async fn finished(self) {
        tokio::time::timeout(PATIENCE, self.session)
            .await
            .expect("the session ends")
            .unwrap();
    }
}

#[tokio::test]
async fn a_session_starts_its_exec_at_the_first_size_and_bridges_bytes() {
    let h = Harness::new().await;
    let mut client = h.connect().await;
    assert!(
        h.app.runtime.terminals().is_empty(),
        "no exec before the size"
    );
    let listed = h.terminals().open_sessions();
    assert_eq!(listed.len(), 1, "it counts from the handshake");
    assert_eq!(listed[0].session, None);

    client.resize(120, 40);
    let terminal = client.wait_for_exec(&h.app).await;
    assert_eq!(terminal.container(), &h.api);
    assert_eq!(
        terminal.spec().size,
        TerminalSize {
            cols: 120,
            rows: 40
        }
    );
    assert_eq!(terminal.spec().argv, Terminals::DEFAULT_COMMAND);
    assert_eq!(terminal.spec().user, None);
    assert_eq!(
        h.app.runtime.sh_probes(),
        vec![("hoster-notes-api-g2".to_owned(), None)]
    );

    client.type_bytes(b"ls -la\n");
    assert_eq!(client.output(7).await, b"ls -la\n");
    assert_eq!(terminal.input(), b"ls -la\n");
    client.resize(100, 30);
    terminal.push_output(b"total 0\r\n");
    assert_eq!(client.output(9).await, b"total 0\r\n");
    assert_eq!(
        terminal.resizes(),
        [TerminalSize {
            cols: 100,
            rows: 30
        }]
    );
    let listed = h.terminals().open_sessions();
    assert_eq!(listed[0].session.as_deref(), Some(terminal.exec()));
    assert_eq!(listed[0].place, "notes/api (g2)");
    assert_eq!(listed[0].by, "@octocat");

    terminal.exit_with(TerminalExit::Exited { code: 3 });
    assert_eq!(client.control().await, serde_json::json!({ "exit": 3 }));
    assert_eq!(client.close_code().await, 1000);
    client.finished().await;
    assert!(h.terminals().open_sessions().is_empty());
    assert!(!terminal.was_ended(), "an exited command needs no end");

    let opened = h.events_of(EventKind::TerminalOpened);
    let closed = h.events_of(EventKind::TerminalClosed);
    assert_eq!((opened.len(), closed.len()), (1, 1), "{:?}", h.events());
    let (opened, closed) = (&opened[0], &closed[0]);
    assert_eq!(opened.stack.as_deref(), Some("notes"));
    assert_eq!(opened.subject.as_deref(), Some("/stacks/notes"));
    assert_eq!(opened.severity, Severity::Info);
    assert!(
        opened
            .message
            .starts_with("@octocat opened a terminal in api (g2): /bin/sh -c "),
        "{}",
        opened.message
    );
    let short = terminal.exec();
    assert_eq!(
        opened.meta.as_deref(),
        Some(format!("{short} · hoster-notes-api-g2").as_str())
    );
    assert!(
        closed
            .message
            .starts_with("Terminal in api (g2) closed after"),
        "{}",
        closed.message
    );
    assert!(closed.message.ends_with(": exited 3"), "{}", closed.message);
    assert_eq!(
        closed.meta.as_deref(),
        Some(format!("{short} · exit 3 · exited · by @octocat").as_str())
    );
    for event in h.events() {
        let text = format!("{} {:?}", event.message, event.meta);
        assert!(
            !text.contains("ls -la") && !text.contains("total 0"),
            "{text}"
        );
    }
}

#[tokio::test]
async fn nothing_typed_or_shown_reaches_tracing_or_the_events() {
    let (buffer, subscriber) = subscriber(LogFormat::Json, "hoster=info");
    // A current-thread test runtime: the session's tasks log on this thread too.
    let guard = tracing::subscriber::set_default(subscriber);
    let h = Harness::new().await;
    let (mut client, terminal) = h.running().await;
    client.type_bytes(b"echo typed-marker-1\n");
    assert_eq!(client.output(20).await, b"echo typed-marker-1\n");
    terminal.push_output(b"shown-marker-2\r\n");
    assert_eq!(client.output(16).await, b"shown-marker-2\r\n");
    client.hang_up();
    client.finished().await;
    drop(guard);

    let lines = buffer.lines();
    assert!(
        lines.iter().any(|line| line.contains("terminal opened")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("terminal closed")),
        "{lines:?}"
    );
    for line in &lines {
        assert!(
            !line.contains("typed-marker") && !line.contains("shown-marker"),
            "{line}"
        );
    }
    for event in h.events() {
        let text = format!("{} {:?}", event.message, event.meta);
        assert!(
            !text.contains("typed-marker") && !text.contains("shown-marker"),
            "{text}"
        );
    }
}

#[tokio::test]
async fn the_open_takes_a_generation_a_command_line_and_a_user() {
    let h = Harness::new().await;
    // A newer generation runs too, as in a deploy's overlap; the current one is preselected.
    let g3 = start(&h.app, "api", 3).await;
    let ticket = h
        .ticket_with(&[
            ("command", r#"psql -U 'app user' "-c" select\ 1"#),
            ("user", " postgres "),
        ])
        .await;
    let client = h.connect_ticket(&ticket);
    client.resize(80, 24);
    let terminal = client.wait_for_exec(&h.app).await;
    assert_eq!(terminal.container(), &h.api);
    assert_eq!(
        terminal.spec().argv,
        ["psql", "-U", "app user", "-c", "select 1"]
    );
    assert_eq!(terminal.spec().user.as_deref(), Some("postgres"));
    assert_eq!(
        h.app.runtime.sh_probes(),
        vec![(
            "hoster-notes-api-g2".to_owned(),
            Some("postgres".to_owned())
        )]
    );

    let ticket = h.ticket_with(&[("generation", "g3")]).await;
    let client = h.connect_ticket(&ticket);
    client.resize(80, 24);
    tokio::time::timeout(PATIENCE, async {
        while h.app.runtime.terminals().len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(h.app.runtime.terminals()[1].container(), &g3);

    let (status, reply) = h.open("api", &[("generation", "7")]).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(reply["error"], "g7 of api is not running.");
    let (status, reply) = h.open("api", &[("generation", "seven")]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
}

#[tokio::test]
async fn the_open_names_the_container_it_resolved() {
    let h = Harness::new().await;
    let (status, reply) = h.open("api", &[]).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["container"], "hoster-notes-api-g2");
    assert_eq!(reply["generation"], 2);
}

/// The terminal page lists the running generations, the current one preselected or the one
/// the query names; an unknown service is a 404 page.
#[tokio::test]
async fn the_page_offers_the_running_generations() {
    let h = Harness::new().await;
    start(&h.app, "api", 3).await;
    let h = &h;
    let page = |path: &'static str| async move {
        let response = h.app.get(path, Some(&h.browser.cookie)).await;
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    };
    let (status, html) = page("/stacks/notes/services/api/terminal").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains(r#"<option value="2" selected>g2 · hoster-notes-api-g2 (current)</option>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<option value="3">g3 · hoster-notes-api-g3</option>"#),
        "{html}"
    );
    let (_, html) = page("/stacks/notes/services/api/terminal?generation=3").await;
    assert!(
        html.contains(r#"<option value="3" selected>g3 · hoster-notes-api-g3</option>"#),
        "{html}"
    );
    let (status, html) = page("/stacks/notes/services/nope/terminal").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(html.contains("Stack notes has no service nope."), "{html}");
    // A service with no running container: the reason, and nothing to pick.
    let (status, html) = page("/stacks/notes/services/storage/terminal").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("storage is not running."), "{html}");
    assert!(!html.contains("<option"), "{html}");
}

#[tokio::test]
async fn opening_refuses_unknown_and_stopped_services_and_bad_command_lines() {
    let h = Harness::new().await;
    let (status, reply) = h.open("nope", &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(reply["error"], "Stack notes has no service nope.");
    // storage is in the stack but has no container.
    let (status, reply) = h.open("storage", &[]).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(reply["error"], "storage is not running.");
    let response = h
        .app
        .send(post(
            "/stacks/other/services/api/terminal",
            &h.browser,
            FORM,
            "",
        ))
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let (status, reply) = h.open("api", &[("command", "echo 'open")]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply["error"],
        "The command line cannot be split into words: a single quote is not closed."
    );
    h.app
        .runtime
        .stop(&h.api, Duration::from_secs(1))
        .await
        .unwrap();
    let (status, reply) = h.open("api", &[]).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(reply["error"], "api is not running.");
    assert!(h.app.runtime.sh_probes().is_empty(), "nothing was probed");
    assert!(h.terminals().inner.lock().tickets.is_empty());
}

#[tokio::test]
async fn an_image_without_sh_gets_no_terminal() {
    let h = Harness::new().await;
    h.app.runtime.script_sh_probe(
        "api",
        Ok(ShProbe::NoSh {
            reason: "executable file `sh` not found".into(),
        }),
    );
    let (status, reply) = h.open("api", &[("user", "0")]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply["error"],
        "This image has no `sh`, which a terminal needs; file transfer still works."
    );
    // The same for an explicit command, which would not need sh itself.
    let (status, _) = h.open("api", &[("command", "/app/server --version")]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    h.app.runtime.script_sh_probe(
        "api",
        Ok(ShProbe::UnknownUser {
            message: format!(
                "container {}: unable to find user nosuchuser: no matching entries in passwd file (HTTP 500)",
                "ab".repeat(32)
            ),
        }),
    );
    let (status, reply) = h.open("api", &[("user", "nosuchuser")]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    // Podman's text, with the container's id and its HTTP status, stays out of the answer.
    assert_eq!(
        reply["error"], "The container has no user `nosuchuser`.",
        "{reply}"
    );
    h.app.runtime.script_sh_probe(
        "api",
        Ok(ShProbe::Failed {
            message: "sh exited with 2".into(),
        }),
    );
    let (status, _) = h.open("api", &[]).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(h.terminals().inner.lock().tickets.is_empty());
    assert!(h.app.runtime.terminals().is_empty());
}

/// A handshake request as a browser sends it.
fn handshake(ticket: &str, browser: Option<&Browser>, origin: Option<&str>) -> Request<Body> {
    let mut request = Request::get(format!("/terminal/sessions/{ticket}/socket"))
        .header(header::CONNECTION, "upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==");
    if let Some(browser) = browser {
        request = request.header(header::COOKIE, &browser.cookie);
    }
    if let Some(origin) = origin {
        request = request.header(header::ORIGIN, origin);
    }
    request.body(Body::empty()).unwrap()
}

#[tokio::test]
async fn the_handshake_needs_the_login_the_exact_origin_and_an_unused_ticket() {
    let (buffer, subscriber) = subscriber(LogFormat::Json, "hoster=info");
    let guard = tracing::subscriber::set_default(subscriber);
    let h = Harness::new().await;
    let mut tickets = Vec::new();
    let other = h.app.sign_in().await;
    // Without a real connection the upgrade itself fails (426) once every check passed.
    let passed = StatusCode::UPGRADE_REQUIRED;

    let ticket = h.ticket().await;
    let response = h
        .app
        .send(handshake(&ticket, Some(&h.browser), Some(ORIGIN)))
        .await;
    assert_eq!(response.status(), passed);
    let response = h
        .app
        .send(handshake(&ticket, Some(&h.browser), Some(ORIGIN)))
        .await;
    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "a ticket is used once"
    );

    let ticket = h.ticket().await;
    let response = h
        .app
        .send(handshake(&ticket, Some(&other), Some(ORIGIN)))
        .await;
    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "another login's ticket"
    );
    let response = h
        .app
        .send(handshake(&ticket, Some(&h.browser), Some(ORIGIN)))
        .await;
    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "the refused attempt used it up"
    );

    for origin in [None, Some("https://app.example.com"), Some("null")] {
        let ticket = h.ticket().await;
        let response = h
            .app
            .send(handshake(&ticket, Some(&h.browser), origin))
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{origin:?}");
        // The guard's refusal used the ticket up too.
        let response = h
            .app
            .send(handshake(&ticket, Some(&h.browser), Some(ORIGIN)))
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{origin:?}");
        tickets.push(ticket);
    }

    let ticket = h.ticket().await;
    let response = h.app.send(handshake(&ticket, None, Some(ORIGIN))).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN, "not signed in");
    let response = h
        .app
        .send(handshake(&ticket, Some(&h.browser), Some(ORIGIN)))
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN, "used up");
    tickets.push(ticket);
    let response = h
        .app
        .send(handshake("not-a-ticket", Some(&h.browser), Some(ORIGIN)))
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(h.terminals().open_sessions().is_empty());
    assert!(h.terminals().inner.lock().tickets.is_empty());
    drop(guard);
    let lines = buffer.lines();
    assert!(
        lines
            .iter()
            .any(|line| line.contains("terminal handshake refused")),
        "{lines:?}"
    );
    for line in &lines {
        for ticket in &tickets {
            assert!(!line.contains(ticket.as_str()), "{line}");
        }
    }
}

#[tokio::test]
async fn a_ticket_expires() {
    let h = Harness::with(quick()).await;
    let ticket = h.ticket().await;
    tokio::time::sleep(quick().ticket + Duration::from_millis(50)).await;
    let response = h
        .app
        .send(handshake(&ticket, Some(&h.browser), Some(ORIGIN)))
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(h.terminals().inner.lock().tickets.is_empty(), "forgotten");
}

#[tokio::test]
async fn the_first_frame_must_be_a_resize() {
    let h = Harness::new().await;
    let mut client = h.connect().await;
    client.type_bytes(b"ls\n");
    assert_eq!(
        client.closed().await,
        (
            "error: the first frame must be the terminal's size".into(),
            1000
        )
    );
    client.finished().await;

    let mut client = h.connect().await;
    client.send(Message::Text(r#"{"resize":{"cols":0,"rows":24}}"#.into()));
    let (reason, _) = client.closed().await;
    assert_eq!(reason, "error: the first frame must be the terminal's size");
    client.finished().await;

    assert!(h.app.runtime.terminals().is_empty());
    assert!(
        h.events().is_empty(),
        "no session started: {:?}",
        h.events()
    );
}

#[tokio::test]
async fn no_size_within_the_limit_ends_the_session() {
    let h = Harness::with(quick()).await;
    let mut client = h.connect().await;
    assert_eq!(
        client.closed().await,
        ("error: no terminal size within 0 s".into(), 1000)
    );
    client.finished().await;
    assert!(h.app.runtime.terminals().is_empty());
    assert!(h.terminals().open_sessions().is_empty());
}

#[tokio::test]
async fn at_most_four_sessions_counted_from_the_handshake() {
    let h = Harness::new().await;
    let mut held = Vec::new();
    for _ in 0..Terminals::MAX_SESSIONS {
        let ticket = h.ticket().await;
        held.push(h.terminals().admit(&ticket, Some(&h.login())).unwrap());
    }
    assert!(held.iter().all(|a| matches!(a, Admission::Admitted(_))));
    let (status, reply) = h.open("api", &[]).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        reply["error"],
        "4 terminals are already open. End one on the System page first."
    );
    assert_eq!(reply["sessions"], "/system#terminals");

    // Three open: two tickets can be issued, but only one of them starts.
    held.pop();
    let (first, second) = (h.ticket().await, h.ticket().await);
    held.push(h.terminals().admit(&first, Some(&h.login())).unwrap());
    let full = h.terminals().admit(&second, Some(&h.login())).unwrap();
    assert!(matches!(full, Admission::Full));
    let mut client = Client::run(h.terminals(), full, &h.login());
    assert_eq!(
        client.closed().await,
        ("error: 4 terminals are already open".into(), 1000)
    );
    client.finished().await;
    assert_eq!(h.terminals().open_sessions().len(), 4);
    drop(held);
    assert!(h.terminals().open_sessions().is_empty());
}

#[tokio::test]
async fn an_idle_session_is_warned_then_ended() {
    let h = Harness::with(Timing {
        login_check: Duration::from_secs(3600),
        ping_every: Duration::from_secs(3600),
        peer_timeout: Duration::from_secs(7200),
        ..quick()
    })
    .await;
    let (mut client, terminal) = h.running().await;
    let warning = client.control().await;
    assert!(
        warning["warning"]
            .as_str()
            .unwrap()
            .starts_with("This terminal has been idle"),
        "{warning}"
    );
    assert_eq!(client.closed().await, ("idle".into(), 1000));
    client.finished().await;
    assert!(terminal.was_ended());
    let closed = h.events_of(EventKind::TerminalClosed);
    assert!(
        closed[0].message.ends_with(": idle"),
        "{}",
        closed[0].message
    );
    assert!(
        closed[0]
            .meta
            .as_deref()
            .unwrap()
            .contains(&format!("exit {}", FakeTerminal::HANGUP_CODE)),
        "{:?}",
        closed[0].meta
    );
}

#[tokio::test]
async fn output_keeps_a_session_from_idling() {
    let h = Harness::with(Timing {
        login_check: Duration::from_secs(3600),
        ping_every: Duration::from_secs(3600),
        peer_timeout: Duration::from_secs(7200),
        ..quick()
    })
    .await;
    let (mut client, terminal) = h.running().await;
    // A verbose job prints more often than the warning would come.
    for _ in 0..10 {
        terminal.push_output(b".");
        assert_eq!(client.output(1).await, b".");
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    assert!(terminal.is_running());
    assert!(client.control().await["warning"].is_string());
    assert_eq!(client.closed().await.0, "idle");
}

#[tokio::test]
async fn signing_out_ends_a_session() {
    let h = Harness::with(Timing {
        idle: Duration::from_secs(7200),
        ping_every: Duration::from_secs(3600),
        peer_timeout: Duration::from_secs(7200),
        ..quick()
    })
    .await;
    let (mut client, terminal) = h.running().await;
    h.app.store.remove_all_sessions().await.unwrap();
    assert_eq!(client.closed().await, ("signed out".into(), 1000));
    client.finished().await;
    assert!(terminal.was_ended());
    let closed = h.events_of(EventKind::TerminalClosed);
    assert!(
        closed[0].message.ends_with(": signed out"),
        "{}",
        closed[0].message
    );
}

/// A terminal that only prints (`pg_restore -v`) outlives the login's idle timeout: the open
/// session keeps the login alive, while signing out still ends it.
#[tokio::test]
async fn output_alone_keeps_the_login_alive() {
    let app = TestApp::with_idle_timeout(Duration::from_millis(300)).await;
    let h = Harness::on(
        app,
        Timing {
            idle: Duration::from_secs(7200),
            ping_every: Duration::from_secs(3600),
            peer_timeout: Duration::from_secs(7200),
            ..quick()
        },
    )
    .await;
    let (mut client, terminal) = h.running().await;
    for _ in 0..20 {
        terminal.push_output(b".");
        assert_eq!(client.output(1).await, b".");
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    assert!(
        terminal.is_running(),
        "1.2 s of output, past the 300 ms idle timeout"
    );
    h.app.store.remove_all_sessions().await.unwrap();
    assert_eq!(client.closed().await, ("signed out".into(), 1000));
}

#[tokio::test]
async fn a_peer_that_stops_answering_pings_is_disconnected() {
    let h = Harness::with(Timing {
        idle: Duration::from_secs(7200),
        login_check: Duration::from_secs(3600),
        ..quick()
    })
    .await;
    let (mut client, terminal) = h.running().await;
    // The in-memory browser never answers the pings.
    assert_eq!(client.close_code().await, 1000);
    client.finished().await;
    assert!(terminal.was_ended());
    let closed = h.events_of(EventKind::TerminalClosed);
    assert!(
        closed[0].message.ends_with(": disconnected"),
        "{}",
        closed[0].message
    );
}

#[tokio::test]
async fn closing_the_tab_ends_the_exec() {
    let h = Harness::new().await;
    let (mut client, terminal) = h.running().await;
    client.hang_up();
    client.finished().await;
    assert!(terminal.was_ended());
    assert!(!terminal.is_running());
    let closed = h.events_of(EventKind::TerminalClosed);
    assert_eq!(
        closed[0].meta.as_deref(),
        Some(
            format!(
                "{} · exit 129 · disconnected · by @octocat",
                terminal.exec()
            )
            .as_str()
        )
    );
}

#[tokio::test]
async fn a_huge_input_frame_ends_the_session() {
    let h = Harness::new().await;
    let (mut client, terminal) = h.running().await;
    client.type_bytes(&vec![b'x'; 64 * 1024 + 1]);
    assert_eq!(
        client.closed().await,
        ("error: an input frame over 64 KiB".into(), 1000)
    );
    client.finished().await;
    assert!(terminal.was_ended());
    assert!(terminal.input().is_empty());
}

#[tokio::test]
async fn a_frame_too_big_to_read_ends_the_session_the_same_way() {
    let h = Harness::new().await;
    let (mut client, terminal) = h.running().await;
    let _ = client
        .to_hoster
        .as_ref()
        .unwrap()
        .send(Err(ReadError::TooLarge));
    assert_eq!(
        client.closed().await,
        ("error: an input frame over 64 KiB".into(), 1000)
    );
    client.finished().await;
    assert!(terminal.was_ended());
}

/// ADR-0076 §5: a container that is stopping or gone when hoster ends the session is the
/// table's container row, whatever started the ending.
#[tokio::test]
async fn ending_a_session_in_a_stopping_container_names_the_container() {
    let h = Harness::new().await;
    let (mut client, terminal) = h.running().await;
    terminal.script_ending(TerminalEnding::ContainerGone);
    let id = h.terminals().open_sessions()[0].id;
    h.terminals().inner.lock().sessions[&id].end.cancel();
    assert_eq!(client.closed().await, ("container stopped".into(), 1000));
    // Its output ends once the container's processes are gone.
    h.app
        .runtime
        .stop(&h.api, Duration::from_secs(1))
        .await
        .unwrap();
    client.finished().await;
    let closed = h.events_of(EventKind::TerminalClosed);
    assert!(
        closed[0].message.ends_with(": container stopped"),
        "{}",
        closed[0].message
    );
}

#[tokio::test]
async fn a_stopped_or_replaced_container_ends_the_session() {
    let h = Harness::new().await;
    let (mut client, _terminal) = h.running().await;
    h.app
        .runtime
        .stop(&h.api, Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(client.closed().await, ("container stopped".into(), 1000));
    client.finished().await;

    let h = Harness::new().await;
    let (mut client, terminal) = h.running().await;
    start(&h.app, "api", 3).await;
    h.app
        .runtime
        .stop(&h.api, Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(client.closed().await, ("replaced by g3".into(), 1000));
    client.finished().await;
    assert!(
        !terminal.was_ended(),
        "nothing to end in a stopped container"
    );
    let closed = h.events_of(EventKind::TerminalClosed);
    assert_eq!(
        closed[0].meta.as_deref(),
        Some(format!("{} · replaced by g3 · by @octocat", terminal.exec()).as_str())
    );
}

#[tokio::test]
async fn a_command_that_cannot_run_ends_with_an_error() {
    let h = Harness::new().await;
    let ticket = h.ticket_with(&[("command", "psql")]).await;
    let mut client = h.connect_ticket(&ticket);
    client.resize(80, 24);
    let terminal = client.wait_for_exec(&h.app).await;
    terminal.exit_with(TerminalExit::CannotRun {
        code: 127,
        reason: "executable file `psql` not found".into(),
    });
    assert_eq!(
        client.closed().await,
        ("error: cannot run psql".into(), 1000)
    );
    client.finished().await;
    let closed = h.events_of(EventKind::TerminalClosed);
    assert_eq!(closed[0].severity, Severity::Warning);
}

#[tokio::test]
async fn the_system_page_lists_and_ends_sessions() {
    let h = Harness::new().await;
    let ticket = h
        .ticket_with(&[("command", &format!("psql postgres://app:{SECRET_VALUE}@db"))])
        .await;
    let mut client = h.connect_ticket(&ticket);
    client.resize(80, 24);
    let terminal = client.wait_for_exec(&h.app).await;

    let page = h.app.get("/system", Some(&h.browser.cookie)).await;
    let html = crate::web::stacks::tests::body(page).await;
    assert!(html.contains(r#"id="terminals""#), "{html}");
    assert!(html.contains("notes/api (g2)"), "{html}");
    assert!(
        html.contains("postgres://app:&#60;redacted&#62;@db"),
        "{html}"
    );
    assert!(!html.contains(SECRET_VALUE));
    let opened = &h.events_of(EventKind::TerminalOpened)[0];
    assert!(!opened.message.contains(SECRET_VALUE), "{}", opened.message);

    let id = h.terminals().open_sessions()[0].id;
    let response = h
        .app
        .send(post(
            &format!("/system/terminals/{id}/end"),
            &h.browser,
            FORM,
            "",
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        client.closed().await,
        ("ended from the System page".into(), 1000)
    );
    client.finished().await;
    assert!(terminal.was_ended());
    let response = h
        .app
        .send(post(
            &format!("/system/terminals/{id}/end"),
            &h.browser,
            FORM,
            "",
        ))
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn stopping_the_app_closes_with_1001() {
    let mut h = Harness::new().await;
    let stop = CancellationToken::new();
    h.app.app.terminals = h.app.app.terminals.clone().closing_with(stop.clone());
    let mut waiting = h.connect().await;
    let (mut client, terminal) = h.running().await;
    stop.cancel();
    assert_eq!(client.closed().await, ("hoster stopping".into(), 1001));
    assert_eq!(waiting.closed().await, ("hoster stopping".into(), 1001));
    let tasks = h.terminals().tasks();
    tasks.close();
    client.finished().await;
    waiting.finished().await;
    assert!(terminal.was_ended());
    let closed = h.events_of(EventKind::TerminalClosed);
    assert_eq!(closed.len(), 1, "only the started one");
    assert!(
        closed[0].message.ends_with(": hoster stopping"),
        "{}",
        closed[0].message
    );
}

#[tokio::test]
async fn a_session_that_cannot_be_signalled_is_left_to_its_container() {
    let h = Harness::new().await;
    let (mut client, terminal) = h.running().await;
    terminal.script_ending(TerminalEnding::Abandoned);
    client.hang_up();
    client.finished().await;
    assert!(terminal.was_ended());
    let closed = h.events_of(EventKind::TerminalClosed);
    assert_eq!(
        closed[0].meta.as_deref(),
        Some(format!("{} · disconnected · by @octocat", terminal.exec()).as_str())
    );
}

#[tokio::test]
async fn the_sweep_ends_only_the_leftovers_it_listed() {
    let h = Harness::new().await;
    let leftover = h
        .app
        .runtime
        .add_leftover_terminal(&h.api, Some("postgres"), &["psql"]);
    // Its session's opened event, from before the restart.
    h.app
        .stacks
        .record_event(
            TerminalEvents::new(
                &ServiceGeneration::try_from(&h.app.runtime.containers()[0]).unwrap(),
                &leftover,
                Some(&Operator::from("octocat")),
            )
            .opened(
                "hoster-notes-api-g2",
                None,
                &["psql".into()],
                &Redactor::default(),
            ),
        )
        .await;
    let swept = h.terminals().sweep().await;
    // A session opened after the listing, while the sweep still ends the leftovers: podman
    // would list it too now, but the sweep ends only what it listed.
    let opened = ContainerRuntime::open_terminal(
        &*h.app.runtime,
        &h.api,
        &crate::runtime::TerminalSpec {
            argv: vec!["sh".into()],
            user: None,
            size: TerminalSize { cols: 80, rows: 24 },
        },
    )
    .await
    .unwrap();
    swept.await.unwrap();
    assert_eq!(
        h.app.runtime.ended_leftovers(),
        std::slice::from_ref(&leftover)
    );
    let new = h.app.runtime.terminals().pop().unwrap();
    assert!(new.is_running() && !new.was_ended());
    drop(opened);

    let closed = h.events_of(EventKind::TerminalClosed);
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].severity, Severity::Warning);
    assert!(
        closed[0]
            .message
            .starts_with("Terminal in api (g2) closed after"),
        "{}",
        closed[0].message
    );
    assert!(
        closed[0].message.ends_with(": hoster restarted"),
        "{}",
        closed[0].message
    );
    assert_eq!(
        closed[0].meta.as_deref(),
        Some(format!("{leftover} · hoster restarted").as_str()),
        "no login"
    );
}

#[tokio::test]
async fn the_sweep_writes_the_event_when_the_container_is_gone() {
    let h = Harness::new().await;
    let leftover = h.app.runtime.add_leftover_terminal(&h.api, None, &["bash"]);
    let swept = h.terminals().sweep().await;
    h.app
        .runtime
        .stop(&h.api, Duration::from_secs(1))
        .await
        .unwrap();
    swept.await.unwrap();
    assert_eq!(
        h.app.runtime.ended_leftovers(),
        std::slice::from_ref(&leftover)
    );
    let closed = h.events_of(EventKind::TerminalClosed);
    assert_eq!(closed.len(), 1);
    assert!(
        closed[0]
            .message
            .ends_with("closed after 0s: hoster restarted"),
        "{}",
        closed[0].message
    );
}

#[tokio::test]
async fn short_ids_are_a_podman_exec_ids_prefix() {
    let podman = "4f2b8c9e1d3a5b7c9e1f3a5b7c9d1e3f5a7b9c1d3e5f7a9b1c3d5e7f9a1b3c5d";
    assert_eq!(ShortId::from(podman).to_string(), "4f2b8c9e1d3a");
    assert_eq!(
        ShortId::from("terminal-exec-1").to_string(),
        "terminal-exec-1"
    );
}

#[tokio::test]
async fn previews_and_the_deploy_form_count_the_terminals_they_end() {
    let h = Harness::new().await;
    assert_eq!(h.terminals().note("notes", &["api".into()]), None);
    let (_one, _) = h.running().await;
    let _two = h.connect().await;
    assert_eq!(
        h.terminals()
            .note("notes", &["api".into(), "storage".into()])
            .as_deref(),
        Some("2 terminals open in api will end.")
    );
    assert_eq!(h.terminals().note("notes", &["storage".into()]), None);
    assert_eq!(h.terminals().note("other", &["api".into()]), None);

    // The fake's preview redeploys api.
    let response = h
        .app
        .send(post(
            "/apply/preview",
            &h.browser,
            FORM,
            encoded(&[("toml", crate::web::stacks::tests::NOTES)]),
        ))
        .await;
    let html = crate::web::stacks::tests::body(response).await;
    assert!(html.contains("2 terminals open in api will end."), "{html}");
    let page = h.app.get("/stacks/notes", Some(&h.browser.cookie)).await;
    let html = crate::web::stacks::tests::body(page).await;
    assert!(html.contains("2 terminals open in api will end."), "{html}");
}

#[tokio::test]
async fn redeploys_and_rollbacks_warn_of_the_terminals_they_may_end() {
    let h = Harness::new().await;
    assert_eq!(h.terminals().redeploy_note("notes"), None);
    let (_one, _) = h.running().await;
    assert_eq!(
        h.terminals().redeploy_note("notes").as_deref(),
        Some("1 terminal open in api ends if the redeploy replaces its service.")
    );
    assert_eq!(h.terminals().redeploy_note("other"), None);
    *h.app.stacks.deployments.lock().unwrap() =
        [(2, DeploymentState::Live), (3, DeploymentState::Live)]
            .map(|(id, state)| (crate::web::stacks::tests::deployment(id, state), Vec::new()))
            .into();
    let note = "1 terminal open in api ends if the redeploy replaces its service.";

    // The header's Redeploy, on every tab.
    for tab in ["", "/logs", "/environment", "/deployments"] {
        let page = h
            .app
            .get(&format!("/stacks/notes{tab}"), Some(&h.browser.cookie))
            .await;
        let html = crate::web::stacks::tests::body(page).await;
        assert!(
            html.contains(&format!(
                r#"hx-confirm="Redeploy deployment #3? Its digests and stack revision become the running ones again. {note}""#
            )),
            "{tab}: {html}"
        );
    }
    // The history's redeploy and roll back.
    let page = h
        .app
        .get("/stacks/notes/deployments", Some(&h.browser.cookie))
        .await;
    let html = crate::web::stacks::tests::body(page).await;
    assert!(
        html.contains(&format!(
            r#"hx-confirm="Roll back to deployment 2? Its digests and stack revision become the running ones again. {note}""#
        )),
        "{html}"
    );
    // A deployment's own page and its status partial.
    for path in [
        "/stacks/notes/deployments/2",
        "/stacks/notes/deployments/2/status",
    ] {
        let page = h.app.get(path, Some(&h.browser.cookie)).await;
        let html = crate::web::stacks::tests::body(page).await;
        assert!(
            html.contains(&format!(
                r#"hx-confirm="Roll back to deployment 2? Its digests and stack revision become the running ones again. {note}""#
            )),
            "{path}: {html}"
        );
    }
}

#[tokio::test]
async fn saving_or_deleting_a_secret_warns_of_the_terminals_its_redeploy_ends() {
    let h = Harness::new().await;
    h.app
        .stacks
        .secrets
        .lock()
        .unwrap()
        .push(crate::orchestrator::StackSecret {
            name: "token".into(),
            updated_at: Some(crate::store::Timestamp::now()),
            services: vec!["api".into()],
        });
    let confirm = async |path: &str, fields: &[(&str, &str)]| {
        let response = h
            .app
            .send(post(path, &h.browser, FORM, encoded(fields)))
            .await;
        crate::web::stacks::tests::body(response).await
    };
    let save = [("name", "token"), ("value", "s3cret")];
    let delete = [("name", "token")];
    let html = confirm("/stacks/notes/environment", &save).await;
    assert!(html.contains("Save and redeploy 1 service"), "{html}");
    assert!(!html.contains("plan-terminals"), "{html}");

    let (_one, _) = h.running().await;
    let note =
        r#"<p class="plan-hint plan-terminals" role="note">1 terminal open in api will end.</p>"#;
    let html = confirm("/stacks/notes/environment", &save).await;
    assert!(html.contains(note), "{html}");
    let html = confirm("/stacks/notes/environment/delete", &delete).await;
    assert!(html.contains("Delete and redeploy 1 service"), "{html}");
    assert!(html.contains(note), "{html}");
    // Neither confirmation stored or deleted anything.
    assert!(h.app.stacks.calls().is_empty());
}

/// The next message a real client receives.
async fn next_message<S>(socket: &mut S) -> tokio_tungstenite::tungstenite::Message
where
    S: futures_util::Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + Unpin,
{
    tokio::time::timeout(PATIENCE, futures_util::StreamExt::next(socket))
        .await
        .expect("a message in time")
        .expect("the socket is open")
        .expect("a message")
}

/// The whole path over a real socket: the POST, the handshake through the guard and axum's
/// upgrade, the frames.
#[tokio::test]
async fn a_terminal_over_a_real_websocket() {
    use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};

    let h = Harness::new().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = h.app.app.router();
    let server = tokio::spawn(async move { axum::serve(listener, router).await });

    let ticket = h.ticket().await;
    let mut request = format!("ws://{addr}/terminal/sessions/{ticket}/socket")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert(header::ORIGIN, ORIGIN.parse().unwrap());
    request
        .headers_mut()
        .insert(header::COOKIE, h.browser.cookie.parse().unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    socket
        .send(tungstenite::Message::Text(
            r#"{"resize":{"cols":80,"rows":24}}"#.into(),
        ))
        .await
        .unwrap();
    socket
        .send(tungstenite::Message::Binary(Bytes::from_static(b"id\n")))
        .await
        .unwrap();
    assert_eq!(
        next_message(&mut socket).await,
        tungstenite::Message::Binary(Bytes::from_static(b"id\n"))
    );
    let terminal = h.app.runtime.terminals().pop().unwrap();
    terminal.exit_with(TerminalExit::Exited { code: 0 });
    assert_eq!(
        next_message(&mut socket).await,
        tungstenite::Message::Text(r#"{"exit":0}"#.into())
    );
    let tungstenite::Message::Close(Some(frame)) = next_message(&mut socket).await else {
        panic!("not a close frame");
    };
    assert_eq!(u16::from(frame.code), 1000);

    // The ticket was used.
    let mut again = format!("ws://{addr}/terminal/sessions/{ticket}/socket")
        .into_client_request()
        .unwrap();
    again
        .headers_mut()
        .insert(header::ORIGIN, ORIGIN.parse().unwrap());
    again
        .headers_mut()
        .insert(header::COOKIE, h.browser.cookie.parse().unwrap());
    let refused = tokio_tungstenite::connect_async(again).await.unwrap_err();
    let tungstenite::Error::Http(response) = refused else {
        panic!("not an HTTP refusal: {refused:?}");
    };
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // A frame over what the socket reads at all ends the session like one over 64 KiB.
    let ticket = h.ticket().await;
    let mut request = format!("ws://{addr}/terminal/sessions/{ticket}/socket")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert(header::ORIGIN, ORIGIN.parse().unwrap());
    request
        .headers_mut()
        .insert(header::COOKIE, h.browser.cookie.parse().unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    socket
        .send(tungstenite::Message::Text(
            r#"{"resize":{"cols":80,"rows":24}}"#.into(),
        ))
        .await
        .unwrap();
    socket
        .send(tungstenite::Message::Binary(Bytes::from(vec![
            b'x';
            2 * Bridge::MAX_MESSAGE
        ])))
        .await
        .unwrap();
    assert_eq!(
        next_message(&mut socket).await,
        tungstenite::Message::Text(r#"{"closed":"error: an input frame over 64 KiB"}"#.into())
    );
    server.abort();
}

/// Stop and Restart end the terminals open in what they stop (ADR-0077 §1, §4): their
/// confirmations say so, and say nothing while none is open.
#[tokio::test]
async fn stopping_or_restarting_a_service_warns_of_the_terminals_it_ends() {
    let h = Harness::new().await;
    let confirm = async |action: &str| {
        let response = h
            .app
            .send(post(
                &format!("/stacks/notes/services/api/{action}"),
                &h.browser,
                FORM,
                encoded(&[]),
            ))
            .await;
        crate::web::stacks::tests::body(response).await
    };
    for action in ["stop", "restart"] {
        let html = confirm(action).await;
        assert!(html.contains(r#"class="confirm-box"#), "{action}: {html}");
        assert!(!html.contains("plan-terminals"), "{action}: {html}");
    }

    let (_one, _) = h.running().await;
    let note =
        r#"<p class="plan-hint plan-terminals" role="note">1 terminal open in api will end.</p>"#;
    for action in ["stop", "restart"] {
        let html = confirm(action).await;
        assert!(html.contains(note), "{action}: {html}");
    }
    // Neither confirmation stopped or restarted anything.
    assert!(h.app.stacks.calls().is_empty());
}
