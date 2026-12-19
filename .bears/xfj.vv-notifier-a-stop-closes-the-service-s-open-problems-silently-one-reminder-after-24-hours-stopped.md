---
id: xfj.vv
title: "Notifier: a stop closes the service's open problems silently; one reminder after 24 hours stopped"
status: done
priority: P2
created: "2026-12-18T23:07:35.903080709Z"
updated: "2026-12-19T01:55:49.871739542Z"
tags:
  - notify
depends_on:
  - xfj.9v
attempts: 1
---

## Summary
A service the operator stopped on purpose is not a problem (ADR-0077 §6): the stop sends no mail, and a problem that was open for the service (a crash loop, an unhealthy check) closes without a recovery mail and stops its 24-hour problem reminders. But a routed service forgotten after maintenance is an outage nobody is told about, so the owner chose one reminder: if the service is still stopped 24 hours after the stop, one mail says so. Once per stop, never repeated, cancelled by Start.

## Do
- **Silent close.** When a `service_stopped` event passes the cursor, close the open problem keys of ADR-0058 §8 for that stack and each service the event names (`CrashLoopEntered`, `HealthChanged`), in the same transaction as the cursor, with no recovery mail. The event must carry the stopped services, dependents included, in a form triage reads without parsing prose (the subject/meta conventions of `src/store/events.rs`; adjust the event `xfj.9v` writes if needed). After Start a problem is a new problem: the first unhealthy or crash-loop event opens a key and mails as usual.
- **The reminder.** "Stopped since" is the mark's `stopped_at` in the store (`xfj.89`), not a timer in memory, so it survives a hoster restart. On the notifier's existing wake-ups (the `ui_events` nudge and the one-minute timer, ADR-0058 §6) ask the store for marks stopped more than 24 h ago with no `reminded_at`; for each, write one `service_still_stopped` event and set `reminded_at` in one transaction (the store method), then mail that event like any mailed event: subject `[<instance>] <the event's line>` ("shop: api has been stopped for 24 hours (stopped by @x)"), the button linking to the stack. It goes through the ordinary path, so the 20-mails-an-hour cap, the retry and `NotificationFailed` of §8–§9 apply, and a delivery that fails for good is not tried again later (the event is in the feed either way).
- One reminder per service, each 24 h after its own mark; a stop that took dependents along reminds for each. A deploy while stopped changes nothing (the mark keeps its `stopped_at`). Start deletes the mark, so nothing is due; a later stop starts a new 24 hours. The 24 hours is a constant next to the notifier's other ones.
- With notifications off or not configured, no event is written and nothing is marked reminded; marks that are already older than 24 h when notifications are switched on are skipped (set `reminded_at` without an event), in the spirit of §6's "enabling sends no stale mail". Likewise ADR-0058's one-hour staleness rule must not swallow a reminder that became due while hoster was down: the reminder event is written when the notifier next runs, so it is fresh by construction; add the test.
- Triage: `service_still_stopped` is in a mailed set of its own (not a problem key: it has no recovery and no 24 h repeat); replace the placeholder arm from `xfj.89`.
- Deploy mails are unchanged: a deployment that kept a stopped service stopped is a `DeploySucceeded`. A failed check after Start or Restart reaches the notifier only through the monitor's ordinary `HealthChanged`.

## Acceptance
- [x] Notifier tests (`src/notify/notifier/tests.rs`, `triage/tests.rs`), silent close: stop, start and restart events send nothing; a crash-loop problem mailed before a stop gets no 24 h problem reminder and no recovery mail after it; stopping `db` with dependent `api` closes `api`'s keys too; a new crash loop after Start mails again; the cursor and the closed keys move in one transaction
- [x] Reminder, with the test clock: nothing at 23 h 59 min; exactly one mail and one `service_still_stopped` event after 24 h; none at 48 h or later (not repeated); Start before 24 h cancels it; stop, start, stop again reminds 24 h after the second stop; `db` and `api` stopped together give one reminder each; a deploy of the stopped service in between does not move or repeat it
- [x] Reminder across a restart: a notifier rebuilt over the same store neither sends a second reminder for a reminded mark nor loses one that became due while it was down; a crash between the event and the mail does not produce two events
- [x] Notifications disabled: no event, no mail; enabling later sends nothing for marks already older than 24 h; the hourly cap and a failed delivery behave as for any mail
- [x] `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test` pass

## References
- ADR-0077 §6; ADR-0058 §6–§10; ADR-0055
- `docs/architecture.md` §11
- `src/notify/notifier/triage.rs`, `src/notify/notifier/tests.rs`, `src/notify/mail.rs`, `templates/mail_notice.html`, `src/store/notifications.rs` (`ProblemKey`), the stopped-mark methods of `xfj.89` in `src/store/`, `src/orchestrator/event_log.rs` (`OperatorEvents`)