//! The notifier with a real store and a fake provider.

use std::collections::VecDeque;
use std::sync::Mutex;

use reqwest::StatusCode;
use tempfile::TempDir;

use super::*;
use crate::secrets::SecretKey;
use crate::store::{EventKind, EventQuery, NewEvent, NotificationSettings, Severity};

/// A provider that records what it is asked to send and answers from a script, then `Ok`.
#[derive(Debug, Default)]
struct FakeProvider {
    sent: Mutex<Vec<Message>>,
    answers: Mutex<VecDeque<Result<Delivery, DeliveryError>>>,
    /// Answer every request after the script with this, instead of `Ok`.
    always_fail: Mutex<Option<fn() -> DeliveryError>>,
}

impl FakeProvider {
    fn answering(answers: impl IntoIterator<Item = Result<Delivery, DeliveryError>>) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers.into_iter().collect()),
            ..Self::default()
        })
    }

    fn failing(error: fn() -> DeliveryError) -> Arc<Self> {
        Arc::new(Self {
            always_fail: Mutex::new(Some(error)),
            ..Self::default()
        })
    }

    fn subjects(&self) -> Vec<String> {
        let sent = self.sent.lock().unwrap();
        sent.iter().map(|m| m.subject.clone()).collect()
    }

    fn attempts(&self) -> usize {
        self.sent.lock().unwrap().len()
    }
}

impl Provider for FakeProvider {
    fn send<'a>(&'a self, message: &'a Message) -> BoxFuture<'a, Result<Delivery, DeliveryError>> {
        self.sent.lock().unwrap().push(message.clone());
        let answer = self.answers.lock().unwrap().pop_front();
        let result = match answer {
            Some(answer) => answer,
            None => match *self.always_fail.lock().unwrap() {
                Some(error) => Err(error()),
                None => Ok(Delivery {
                    id: Some(format!("mail-{}", self.attempts())),
                }),
            },
        };
        async move { result }.boxed()
    }
}

/// Hands out the one fake provider.
struct FakeMailer(Arc<FakeProvider>);

impl Mailer for FakeMailer {
    fn provider(
        &self,
        _kind: ProviderKind,
    ) -> BoxFuture<'_, Result<Arc<dyn Provider>, DeliveryError>> {
        let provider: Arc<dyn Provider> = self.0.clone();
        async move { Ok(provider) }.boxed()
    }
}

fn unavailable() -> DeliveryError {
    DeliveryError::Unavailable {
        provider: ProviderKind::Resend,
        status: StatusCode::SERVICE_UNAVAILABLE,
        code: None,
        message: Some("try later".into()),
        retry_after: None,
    }
}

fn rejected() -> DeliveryError {
    DeliveryError::Rejected {
        provider: ProviderKind::Resend,
        status: StatusCode::FORBIDDEN,
        code: Some("validation_error".into()),
        message: Some("API key is invalid".into()),
    }
}

/// Short waits, so the retry tests take milliseconds.
const FAST: Retry = Retry {
    first: Duration::from_millis(1),
    max: Duration::from_millis(2),
    window: Duration::from_millis(50),
};

struct Harness {
    _dir: TempDir,
    store: Store,
    log: EventLog,
    ui_events: broadcast::Sender<UiEvent>,
    instance: Instance,
}

impl Harness {
    async fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let store = Store::open(dir.path()).await.unwrap();
        let (ui_events, _) = broadcast::channel(16);
        let log = EventLog::detached(store.clone(), ui_events.clone());
        let instance = Instance::with_default(store.clone(), "srv-01".parse().unwrap())
            .await
            .unwrap();
        Self {
            _dir: dir,
            store,
            log,
            ui_events,
            instance,
        }
    }

    /// The harness with notifications switched on.
    async fn enabled() -> Self {
        let harness = Self::new().await;
        harness.enable(true).await;
        harness
    }

    async fn enable(&self, enabled: bool) {
        self.store
            .set_notification_settings(&NotificationSettings {
                provider: ProviderKind::Resend,
                from: Some("hoster@example.com".parse().unwrap()),
                recipient: Some("ops@example.com".parse().unwrap()),
                enabled,
                also_successes: false,
            })
            .await
            .unwrap();
    }

    fn notifier_with(&self, mailer: Arc<dyn Mailer>) -> Notifier {
        Notifier::new(
            self.store.clone(),
            self.log.clone(),
            mailer,
            self.instance.clone(),
            "https://hoster.example.com".parse().unwrap(),
            self.ui_events.subscribe(),
        )
        .with_timing(FAST, Duration::from_secs(3600))
    }

    fn notifier(&self, provider: &Arc<FakeProvider>) -> Notifier {
        self.notifier_with(Arc::new(FakeMailer(provider.clone())))
    }

    async fn record(&self, event: NewEvent) {
        self.log.record(event).await;
    }

    async fn failure_events(&self) -> Vec<Event> {
        let query = EventQuery {
            kinds: [EventKind::NotificationFailed].into(),
            ..EventQuery::default()
        };
        self.store.event_page(&query).await.unwrap().events
    }

    async fn newest_id(&self) -> crate::store::EventId {
        let page = self.store.event_page(&EventQuery::default()).await.unwrap();
        page.events[0].id
    }
}

fn crash_loop(service: &str) -> NewEvent {
    NewEvent::new(
        EventKind::CrashLoopEntered,
        Severity::Error,
        format!("notes/{service} is crash looping"),
    )
    .stack("notes")
    .subject("/stacks/notes")
}

fn crash_loop_left(service: &str) -> NewEvent {
    NewEvent::new(
        EventKind::CrashLoopLeft,
        Severity::Success,
        format!("notes/{service} stopped crash looping"),
    )
    .stack("notes")
    .subject("/stacks/notes")
}

async fn pass(notifier: &mut Notifier) {
    notifier.pass(&CancellationToken::new()).await.unwrap();
}

#[tokio::test]
async fn a_problem_then_its_recovery_send_one_mail_each() {
    let h = Harness::enabled().await;
    let provider = FakeProvider::answering([]);
    let mut notifier = h.notifier(&provider);

    h.record(crash_loop("web")).await;
    h.record(crash_loop("web")).await;
    pass(&mut notifier).await;
    assert_eq!(provider.subjects(), ["[srv-01] notes/web is crash looping"]);
    assert_eq!(h.store.notified_problems().await.unwrap().len(), 1);
    let message = provider.sent.lock().unwrap()[0].clone();
    assert_eq!(message.from.as_ref(), "hoster@example.com");
    assert_eq!(message.to.as_ref(), "ops@example.com");
    assert!(
        message
            .idempotency_key
            .as_ref()
            .starts_with("hoster-event-")
    );

    h.record(crash_loop_left("web")).await;
    pass(&mut notifier).await;
    assert_eq!(
        provider.subjects()[1..],
        ["[srv-01] notes/web stopped crash looping"]
    );
    assert!(h.store.notified_problems().await.unwrap().is_empty());
    assert_eq!(
        h.store.notifier_cursor().await.unwrap(),
        h.newest_id().await
    );
    let last = h.store.last_delivery().await.unwrap().unwrap();
    assert_eq!(
        last.outcome,
        DeliveryOutcome::Sent {
            id: Some("mail-2".into())
        }
    );
}

#[tokio::test]
async fn subjects_use_the_current_instance_name() {
    let h = Harness::enabled().await;
    let provider = FakeProvider::answering([]);
    let mut notifier = h.notifier(&provider);
    h.instance.set(&"prod-eu".parse().unwrap()).await.unwrap();
    h.record(crash_loop("web")).await;
    pass(&mut notifier).await;
    assert_eq!(
        provider.subjects(),
        ["[prod-eu] notes/web is crash looping"]
    );
}

#[tokio::test]
async fn a_retryable_error_is_retried_until_it_succeeds() {
    let h = Harness::enabled().await;
    let provider = FakeProvider::answering([Err(unavailable()), Err(unavailable())]);
    let mut notifier = h.notifier(&provider);
    h.record(crash_loop("web")).await;
    pass(&mut notifier).await;
    assert_eq!(provider.attempts(), 3);
    let keys: Vec<_> = provider
        .sent
        .lock()
        .unwrap()
        .iter()
        .map(|m| m.idempotency_key.clone())
        .collect();
    assert!(
        keys.windows(2).all(|w| w[0] == w[1]),
        "one key for every try"
    );
    assert_eq!(h.store.notified_problems().await.unwrap().len(), 1);
    assert!(h.failure_events().await.is_empty());
}

#[tokio::test]
async fn a_retryable_error_past_the_window_drops_the_mail_and_records_the_failure() {
    let h = Harness::enabled().await;
    let provider = FakeProvider::failing(unavailable);
    let mut notifier = h.notifier(&provider);
    h.record(crash_loop("web")).await;
    pass(&mut notifier).await;
    assert!(provider.attempts() > 1, "retried");
    // Not mailed, so not recorded: a repeat is mailed as new.
    assert!(h.store.notified_problems().await.unwrap().is_empty());
    let failures = h.failure_events().await;
    assert_eq!(failures.len(), 1);
    assert_eq!(
        failures[0].meta.as_deref(),
        Some("Resend answered 503 Service Unavailable: try later")
    );
    let last = h.store.last_delivery().await.unwrap().unwrap();
    assert!(matches!(last.outcome, DeliveryOutcome::Failed { .. }));
    // The failure event itself is read past and never mailed.
    let attempts = provider.attempts();
    pass(&mut notifier).await;
    assert_eq!(provider.attempts(), attempts);
    assert_eq!(
        h.store.notifier_cursor().await.unwrap(),
        h.newest_id().await
    );
}

#[tokio::test]
async fn a_permanent_error_drops_at_once_and_writes_one_failure_event_an_hour() {
    let h = Harness::enabled().await;
    let provider = FakeProvider::failing(rejected);
    let mut notifier = h.notifier(&provider);
    h.record(crash_loop("web")).await;
    h.record(crash_loop("worker")).await;
    pass(&mut notifier).await;
    assert_eq!(provider.attempts(), 2, "one try each, no retry");
    let failures = h.failure_events().await;
    assert_eq!(failures.len(), 1, "not one per event");
    assert!(
        failures[0]
            .meta
            .as_deref()
            .unwrap()
            .contains("API key is invalid")
    );
}

#[tokio::test]
async fn a_restart_between_events_keeps_the_cursor_and_the_open_problems() {
    let h = Harness::enabled().await;
    let provider = FakeProvider::answering([]);
    h.record(crash_loop("web")).await;
    pass(&mut h.notifier(&provider)).await;

    // A new notifier, as after a restart: nothing is sent twice, the repeat is held back
    // and the recovery is mailed.
    let mut restarted = h.notifier(&provider);
    pass(&mut restarted).await;
    h.record(crash_loop("web")).await;
    pass(&mut restarted).await;
    assert_eq!(provider.attempts(), 1);
    h.record(crash_loop_left("web")).await;
    pass(&mut restarted).await;
    assert_eq!(
        provider.subjects(),
        [
            "[srv-01] notes/web is crash looping",
            "[srv-01] notes/web stopped crash looping"
        ]
    );
}

#[tokio::test]
async fn nothing_is_sent_while_not_configured_or_disabled() {
    let h = Harness::new().await;
    let provider = FakeProvider::answering([]);
    let mut notifier = h.notifier(&provider);
    h.record(crash_loop("web")).await;
    pass(&mut notifier).await;
    h.enable(false).await;
    h.record(crash_loop("worker")).await;
    pass(&mut notifier).await;
    assert_eq!(provider.attempts(), 0);

    // Switched on, the events of the disabled period are skipped.
    h.enable(true).await;
    pass(&mut notifier).await;
    assert_eq!(provider.attempts(), 0);
    h.record(crash_loop("db")).await;
    pass(&mut notifier).await;
    assert_eq!(provider.subjects(), ["[srv-01] notes/db is crash looping"]);

    // Disabled and enabled again: the cursor moves to the newest event.
    h.enable(false).await;
    h.record(crash_loop("cache")).await;
    h.enable(true).await;
    pass(&mut notifier).await;
    assert_eq!(provider.attempts(), 1);
}

#[tokio::test]
async fn events_older_than_an_hour_are_not_mailed() {
    let h = Harness::enabled().await;
    let provider = FakeProvider::answering([]);
    let mut notifier = h.notifier(&provider);
    h.store
        .record_event_at(
            &crash_loop("web"),
            Timestamp::now() - Triage::STALE - Duration::from_secs(60),
        )
        .await
        .unwrap();
    pass(&mut notifier).await;
    assert_eq!(provider.attempts(), 0);
    assert_eq!(
        h.store.notifier_cursor().await.unwrap(),
        h.newest_id().await
    );
}

#[tokio::test]
async fn the_hourly_cap_holds_back_a_burst() {
    let h = Harness::enabled().await;
    let provider = FakeProvider::answering([]);
    let mut notifier = h.notifier(&provider);
    for i in 0..HourlyCap::LIMIT + 5 {
        h.record(crash_loop(&format!("web{i}"))).await;
    }
    pass(&mut notifier).await;
    assert_eq!(provider.attempts(), HourlyCap::LIMIT);
    assert_eq!(
        h.store.notified_problems().await.unwrap().len(),
        HourlyCap::LIMIT,
        "the held-back problems were not mailed"
    );
    assert_eq!(
        h.store.notifier_cursor().await.unwrap(),
        h.newest_id().await
    );
}

#[tokio::test]
async fn a_missing_api_key_is_a_delivery_failure() {
    let h = Harness::enabled().await;
    let secrets = SecretStore::new(h.store.clone(), &SecretKey::generate());
    let mut notifier = h.notifier_with(Arc::new(secrets));
    h.record(crash_loop("web")).await;
    pass(&mut notifier).await;
    let failures = h.failure_events().await;
    assert_eq!(failures.len(), 1);
    assert_eq!(
        failures[0].meta.as_deref(),
        Some("cannot set up the Resend client: no API key is stored")
    );
}

#[tokio::test]
async fn a_recorded_event_wakes_the_running_notifier() {
    let h = Harness::enabled().await;
    let provider = FakeProvider::answering([]);
    let cancel = CancellationToken::new();
    let task = tokio::spawn(h.notifier(&provider).run(cancel.clone()));
    // The timer is an hour: only the broadcast can wake it.
    h.record(crash_loop("web")).await;
    let sent = async {
        while provider.attempts() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), sent)
        .await
        .expect("woken by ui_events");
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("cancel stops the notifier")
        .unwrap();
}

#[tokio::test]
async fn shutdown_during_a_retry_wait_ends_promptly() {
    let h = Harness::enabled().await;
    let provider = FakeProvider::failing(unavailable);
    let slow = Retry {
        first: Duration::from_secs(60),
        max: Duration::from_secs(60),
        window: Duration::from_secs(300),
    };
    let notifier = h
        .notifier(&provider)
        .with_timing(slow, Duration::from_secs(3600));
    h.record(crash_loop("web")).await;
    let cancel = CancellationToken::new();
    let task = tokio::spawn(notifier.run(cancel.clone()));
    let tried = async {
        while provider.attempts() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), tried)
        .await
        .unwrap();
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("the retry wait ends on cancel")
        .unwrap();
    // The mail was in flight: the cursor stays, so the next start tries it again.
    assert!(h.store.notifier_cursor().await.unwrap() < h.newest_id().await);
    assert!(h.failure_events().await.is_empty());
}

#[tokio::test]
async fn an_open_problem_is_reminded_of_without_a_repeat() {
    let h = Harness::enabled().await;
    let provider = FakeProvider::answering([]);
    let mut notifier = h.notifier(&provider);
    h.record(crash_loop("web")).await;
    pass(&mut notifier).await;
    pass(&mut notifier).await;
    assert_eq!(provider.attempts(), 1, "not due yet");

    // The last mail went out a day ago, as a new notifier reads it from the store.
    let problem = h.store.notified_problems().await.unwrap().remove(0);
    let day_ago = Timestamp::now() - Triage::REMINDER;
    let step = Triage::reminded(&problem, day_ago);
    h.store.advance_notifier(&step).await.unwrap();
    let mut notifier = h.notifier(&provider);
    pass(&mut notifier).await;
    assert_eq!(
        provider.subjects()[1..],
        ["[srv-01] notes/web is crash looping"]
    );
    let message = provider.sent.lock().unwrap()[1].clone();
    assert!(
        message
            .idempotency_key
            .as_ref()
            .starts_with("hoster-reminder-")
    );
    assert!(message.text.contains("still failing"));
    let reminded = h.store.notified_problems().await.unwrap();
    assert_eq!(reminded[0].event, problem.event);
    assert!(reminded[0].at > day_ago);
    pass(&mut notifier).await;
    assert_eq!(provider.attempts(), 2, "the next one is a day later");
}

/// Switches notifications off when asked for the provider: a settings change made while a
/// pass is mailing.
struct DisablingMailer {
    provider: Arc<FakeProvider>,
    store: Store,
}

impl Mailer for DisablingMailer {
    fn provider(
        &self,
        _kind: ProviderKind,
    ) -> BoxFuture<'_, Result<Arc<dyn Provider>, DeliveryError>> {
        async move {
            let mut settings = self.store.notification_settings().await.unwrap().unwrap();
            settings.enabled = false;
            self.store
                .set_notification_settings(&settings)
                .await
                .unwrap();
            let provider: Arc<dyn Provider> = self.provider.clone();
            Ok(provider)
        }
        .boxed()
    }
}

#[tokio::test]
async fn a_settings_change_during_a_pass_applies_before_the_next_mail() {
    let h = Harness::enabled().await;
    let provider = FakeProvider::answering([]);
    let mut notifier = h.notifier_with(Arc::new(DisablingMailer {
        provider: provider.clone(),
        store: h.store.clone(),
    }));
    h.record(crash_loop("web")).await;
    h.record(crash_loop("worker")).await;
    pass(&mut notifier).await;
    assert_eq!(provider.subjects(), ["[srv-01] notes/web is crash looping"]);
}

/// Stopped services (ADR-0077 §6): the silent close and the 24 h reminder.
mod stopped {
    use super::*;
    use crate::store::{DeploymentSource, NewDeployment, ServicePointer, StoppedService};

    const HOUR: Duration = Duration::from_secs(60 * 60);
    const MINUTE: Duration = Duration::from_secs(60);

    impl Harness {
        /// Deploys `services` of notes, at `generation`, so they can be stopped.
        async fn deploy(&self, services: &[&str], generation: u32) {
            if self.store.stack("notes").await.unwrap().is_none() {
                self.store.add_revision("notes", "x").await.unwrap();
            }
            let deployment = self
                .store
                .create_deployment(&NewDeployment {
                    stack: "notes".into(),
                    revision: None,
                    source: DeploymentSource::Webhook,
                    target: services
                        .iter()
                        .map(|s| ((*s).to_owned(), format!("sha256:{s}{generation}")))
                        .collect(),
                    provenance: None,
                })
                .await
                .unwrap();
            let pointers: Vec<_> = services
                .iter()
                .map(|s| ServicePointer {
                    service: (*s).to_owned(),
                    generation,
                    digest: format!("sha256:{s}{generation}"),
                    config_hash: format!("cfg-{s}"),
                    ports: Default::default(),
                })
                .collect();
            self.store
                .commit(deployment.id, &pointers, &[])
                .await
                .unwrap();
        }

        /// Stops `services` of notes (the stopped one first, then its dependents) as of `ago`
        /// before now, with the event the orchestrator writes.
        async fn stop(&self, services: &[&str], ago: Duration) {
            self.stop_at(services, Timestamp::now() - ago).await;
        }

        /// [`Self::stop`] as of `at`.
        async fn stop_at(&self, services: &[&str], at: Timestamp) {
            let names: Vec<String> = services.iter().map(|s| (*s).to_owned()).collect();
            self.store
                .mark_stopped_at("notes", &names, Some("octocat"), &stop_event(services), at)
                .await
                .unwrap();
        }

        async fn start(&self, service: &str) {
            assert!(self.store.clear_stopped("notes", service).await.unwrap());
            self.record(operator(EventKind::ServiceStarted, service))
                .await;
        }

        async fn marks(&self) -> Vec<StoppedService> {
            self.store.stopped_services("notes").await.unwrap()
        }

        async fn reminder_events(&self) -> Vec<Event> {
            let query = EventQuery {
                kinds: [EventKind::ServiceStillStopped].into(),
                ..EventQuery::default()
            };
            self.store.event_page(&query).await.unwrap().events
        }
    }

    fn stop_event(services: &[&str]) -> NewEvent {
        NewEvent::new(
            EventKind::ServiceStopped,
            Severity::Info,
            format!("Stopped {} of notes", services[0]),
        )
        .stack("notes")
        .subject("/stacks/notes")
        .meta(format!("stopped {} · by @octocat", services.join(", ")))
    }

    fn operator(kind: EventKind, service: &str) -> NewEvent {
        NewEvent::new(kind, Severity::Info, format!("{kind} {service} of notes"))
            .stack("notes")
            .subject("/stacks/notes")
    }

    fn unhealthy(service: &str) -> NewEvent {
        NewEvent::new(
            EventKind::HealthChanged,
            Severity::Warning,
            format!("notes/{service} is unhealthy"),
        )
        .stack("notes")
        .subject("/stacks/notes")
    }

    fn reminder_subject(service: &str) -> String {
        format!("[srv-01] notes: {service} has been stopped for 24 hours (stopped by @octocat)")
    }

    /// The stored open problems as their subjects, sorted.
    async fn open(h: &Harness) -> Vec<String> {
        let mut open: Vec<_> = h
            .store
            .notified_problems()
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.key.subject.unwrap())
            .collect();
        open.sort();
        open
    }

    #[tokio::test]
    async fn stop_start_and_restart_send_nothing() {
        let h = Harness::enabled().await;
        h.deploy(&["db", "api"], 1).await;
        let provider = FakeProvider::answering([]);
        let mut notifier = h.notifier(&provider);
        h.stop(&["db", "api"], Duration::ZERO).await;
        h.start("db").await;
        h.record(operator(EventKind::ServiceRestarted, "db")).await;
        h.record(operator(EventKind::VolumeDeleted, "db")).await;
        pass(&mut notifier).await;
        assert_eq!(provider.attempts(), 0);
        assert_eq!(
            h.store.notifier_cursor().await.unwrap(),
            h.newest_id().await
        );
    }

    #[tokio::test]
    async fn a_stop_closes_its_services_problems_silently_dependents_included() {
        let h = Harness::enabled().await;
        h.deploy(&["db", "api", "web"], 1).await;
        let provider = FakeProvider::answering([]);
        let mut notifier = h.notifier(&provider);
        h.record(crash_loop("db")).await;
        h.record(unhealthy("api")).await;
        h.record(crash_loop("web")).await;
        pass(&mut notifier).await;
        assert_eq!(provider.attempts(), 3);
        assert_eq!(open(&h).await, ["notes/api", "notes/db", "notes/web"]);

        // db stopped, taking its dependent api along: their keys close with the cursor.
        h.stop(&["db", "api"], Duration::ZERO).await;
        pass(&mut notifier).await;
        assert_eq!(provider.attempts(), 3, "no mail for the stop");
        assert_eq!(open(&h).await, ["notes/web"]);
        assert_eq!(
            h.store.notifier_cursor().await.unwrap(),
            h.newest_id().await
        );

        // A day on, as a rebuilt notifier reads the store: only web is reminded of.
        for problem in h.store.notified_problems().await.unwrap() {
            let step = Triage::reminded(&problem, Timestamp::now() - Triage::REMINDER);
            h.store.advance_notifier(&step).await.unwrap();
        }
        let mut notifier = h.notifier(&provider);
        pass(&mut notifier).await;
        assert_eq!(
            provider.subjects()[3..],
            ["[srv-01] notes/web is crash looping"]
        );

        // Recoveries of the stopped services have nothing to recover from.
        h.record(crash_loop_left("db")).await;
        pass(&mut notifier).await;
        assert_eq!(provider.attempts(), 4);
    }

    #[tokio::test]
    async fn a_problem_written_after_the_stop_is_not_opened_and_after_start_it_is_new() {
        let h = Harness::enabled().await;
        h.deploy(&["db", "api"], 1).await;
        let provider = FakeProvider::answering([]);
        let mut notifier = h.notifier(&provider);
        h.record(crash_loop("db")).await;
        pass(&mut notifier).await;

        // A probe that failed as the stop stopped the container, written after the stop
        // (the monitor's race), and a crash loop the same way: neither opens a problem.
        h.stop(&["db", "api"], Duration::ZERO).await;
        h.record(unhealthy("api")).await;
        h.record(crash_loop("db")).await;
        pass(&mut notifier).await;
        assert_eq!(provider.attempts(), 1);
        assert!(open(&h).await.is_empty());

        // Start: the next crash loop is a new problem and mails as usual.
        h.start("db").await;
        h.record(crash_loop("db")).await;
        pass(&mut notifier).await;
        assert_eq!(
            provider.subjects(),
            [
                "[srv-01] notes/db is crash looping",
                "[srv-01] notes/db is crash looping"
            ]
        );
        assert_eq!(open(&h).await, ["notes/db"]);
    }

    #[tokio::test]
    async fn the_reminder_comes_once_24_hours_after_the_stop() {
        let h = Harness::enabled().await;
        h.deploy(&["db"], 1).await;
        let provider = FakeProvider::answering([]);
        let mut notifier = h.notifier(&provider);

        // The reminders fall due against a pinned time, so the 24 hours are exact: a mark is
        // due once it is older than that, to the millisecond.
        let first = Timestamp::now() - 3 * Notifier::STILL_STOPPED;
        h.stop_at(&["db"], first).await;
        notifier.pin(first + Notifier::STILL_STOPPED - MINUTE);
        pass(&mut notifier).await;
        assert_eq!(provider.attempts(), 0, "not at 23 h 59 min");
        notifier.pin(first + Notifier::STILL_STOPPED);
        pass(&mut notifier).await;
        assert_eq!(provider.attempts(), 0, "not at 24 h to the millisecond");
        assert!(h.reminder_events().await.is_empty());

        // Start before the 24 hours cancels it; a new stop is a new 24 hours.
        h.start("db").await;
        let second = first + Notifier::STILL_STOPPED;
        h.stop_at(&["db"], second).await;
        notifier.pin(second + Notifier::STILL_STOPPED - MINUTE);
        pass(&mut notifier).await;
        assert_eq!(provider.attempts(), 0, "the first stop is not reminded of");

        // The second stop, now just over 24 hours old.
        notifier.pin(second + Notifier::STILL_STOPPED + Duration::from_millis(1));
        pass(&mut notifier).await;
        assert_eq!(provider.subjects(), [reminder_subject("db")]);
        let events = h.reminder_events().await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].severity, Severity::Warning);
        assert_eq!(events[0].stack.as_deref(), Some("notes"));
        let message = provider.sent.lock().unwrap()[0].clone();
        assert!(
            message
                .html
                .contains("https://hoster.example.com/stacks/notes")
        );
        assert!(
            message
                .idempotency_key
                .as_ref()
                .starts_with("hoster-event-")
        );
        let marks = h.marks().await;
        assert!(marks[0].reminded_at.is_some());
        assert!(h.store.notified_problems().await.unwrap().is_empty());

        // Not repeated: a reminded mark is never due again, however old it gets (nothing at
        // 48 hours), and the reminder is no open problem with a 24 h repeat of its own.
        pass(&mut notifier).await;
        pass(&mut notifier).await;
        assert!(
            h.store
                .stopped_reminders_due(Timestamp::now() + 2 * Notifier::STILL_STOPPED)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(provider.attempts(), 1);
        assert_eq!(h.reminder_events().await.len(), 1);
    }

    #[tokio::test]
    async fn services_stopped_together_are_reminded_of_one_each() {
        let h = Harness::enabled().await;
        h.deploy(&["db", "api"], 1).await;
        let provider = FakeProvider::answering([]);
        let mut notifier = h.notifier(&provider);
        h.stop(&["db", "api"], Notifier::STILL_STOPPED + MINUTE)
            .await;
        pass(&mut notifier).await;
        let mut subjects = provider.subjects();
        subjects.sort();
        assert_eq!(subjects, [reminder_subject("api"), reminder_subject("db")]);
        assert_eq!(h.reminder_events().await.len(), 2);
    }

    #[tokio::test]
    async fn a_deploy_while_stopped_neither_moves_nor_repeats_the_reminder() {
        let h = Harness::enabled().await;
        h.deploy(&["db"], 1).await;
        let provider = FakeProvider::answering([]);
        let mut notifier = h.notifier(&provider);
        h.stop(&["db"], Notifier::STILL_STOPPED - HOUR).await;
        let stopped_at = h.marks().await[0].stopped_at;
        h.deploy(&["db"], 2).await;
        assert_eq!(h.marks().await[0].stopped_at, stopped_at, "not moved");
        pass(&mut notifier).await;
        assert_eq!(provider.attempts(), 0);

        // Once due, the deploy after the reminder does not make it due again.
        h.start("db").await;
        h.stop(&["db"], Notifier::STILL_STOPPED + MINUTE).await;
        pass(&mut notifier).await;
        h.deploy(&["db"], 3).await;
        pass(&mut notifier).await;
        assert_eq!(provider.subjects(), [reminder_subject("db")]);
    }

    #[tokio::test]
    async fn a_restart_neither_repeats_a_reminder_nor_loses_one() {
        let h = Harness::enabled().await;
        h.deploy(&["db", "api"], 1).await;
        let provider = FakeProvider::answering([]);
        h.stop(&["db"], Notifier::STILL_STOPPED + MINUTE).await;
        pass(&mut h.notifier(&provider)).await;
        assert_eq!(provider.attempts(), 1);

        // hoster was down for two days, past api's 24 hours: a rebuilt notifier sends api's
        // reminder, fresh despite the one-hour staleness rule, and not db's again.
        h.stop(&["api"], 2 * Notifier::STILL_STOPPED).await;
        let mut restarted = h.notifier(&provider);
        pass(&mut restarted).await;
        pass(&mut restarted).await;
        assert_eq!(
            provider.subjects(),
            [reminder_subject("db"), reminder_subject("api")]
        );
        assert_eq!(h.reminder_events().await.len(), 2);
    }

    #[tokio::test]
    async fn a_crash_between_the_event_and_the_mail_records_one_event() {
        let h = Harness::enabled().await;
        h.deploy(&["db"], 1).await;
        let provider = FakeProvider::answering([]);
        h.stop(&["db"], Notifier::STILL_STOPPED + MINUTE).await;
        // The reminder recorded, then hoster went down before its mail.
        let due = h
            .store
            .stopped_reminders_due(Timestamp::now() - Notifier::STILL_STOPPED)
            .await
            .unwrap();
        let mark = due[0].clone();
        h.store
            .remind_stopped_recorded(&mark, &StoppedEvents::still_stopped(&mark))
            .await
            .unwrap()
            .unwrap();

        let mut restarted = h.notifier(&provider);
        pass(&mut restarted).await;
        pass(&mut restarted).await;
        assert_eq!(provider.subjects(), [reminder_subject("db")]);
        assert_eq!(h.reminder_events().await.len(), 1);
    }

    #[tokio::test]
    async fn nothing_is_recorded_while_off_and_enabling_sends_no_stale_reminder() {
        let h = Harness::new().await;
        h.deploy(&["db", "api"], 1).await;
        let provider = FakeProvider::answering([]);
        let mut notifier = h.notifier(&provider);
        h.stop(&["db"], Notifier::STILL_STOPPED + MINUTE).await;
        pass(&mut notifier).await;
        h.enable(false).await;
        pass(&mut notifier).await;
        assert!(h.reminder_events().await.is_empty());
        assert!(
            h.marks().await[0].reminded_at.is_none(),
            "not marked while off"
        );

        // api stopped an hour ago: its reminder is still to come once notifications are on.
        h.stop(&["api"], HOUR).await;
        h.enable(true).await;
        let marks = h.marks().await;
        let reminded = |service: &str| {
            marks
                .iter()
                .find(|m| m.service == service)
                .unwrap()
                .reminded_at
                .is_some()
        };
        assert!(reminded("db"), "skipped without an event");
        assert!(!reminded("api"));
        pass(&mut notifier).await;
        assert_eq!(provider.attempts(), 0);
        assert!(h.reminder_events().await.is_empty());
    }

    #[tokio::test]
    async fn a_reminder_beyond_the_cap_or_failed_is_not_tried_again() {
        let h = Harness::enabled().await;
        h.deploy(&["db"], 1).await;
        let provider = FakeProvider::answering([]);
        let mut notifier = h.notifier(&provider);
        for i in 0..HourlyCap::LIMIT {
            h.record(crash_loop(&format!("web{i}"))).await;
        }
        pass(&mut notifier).await;
        assert_eq!(provider.attempts(), HourlyCap::LIMIT);
        h.stop(&["db"], Notifier::STILL_STOPPED + MINUTE).await;
        pass(&mut notifier).await;
        pass(&mut notifier).await;
        assert_eq!(
            provider.attempts(),
            HourlyCap::LIMIT,
            "held back by the cap"
        );
        assert_eq!(
            h.reminder_events().await.len(),
            1,
            "in the feed all the same"
        );
        assert!(h.marks().await[0].reminded_at.is_some());

        // A delivery that fails for good is dropped like any mail, and not tried again.
        let h = Harness::enabled().await;
        h.deploy(&["db"], 1).await;
        let provider = FakeProvider::failing(rejected);
        let mut notifier = h.notifier(&provider);
        h.stop(&["db"], Notifier::STILL_STOPPED + MINUTE).await;
        pass(&mut notifier).await;
        pass(&mut notifier).await;
        assert_eq!(provider.attempts(), 1);
        assert_eq!(h.failure_events().await.len(), 1);
        assert_eq!(h.reminder_events().await.len(), 1);
    }
}
