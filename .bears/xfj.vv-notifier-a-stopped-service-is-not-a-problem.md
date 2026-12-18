---
id: xfj.vv
title: "Notifier: a stopped service is not a problem"
status: open
priority: P2
created: "2026-12-18T23:07:35.903080709Z"
updated: "2026-12-18T23:07:35.903080709Z"
tags:
  - notify
depends_on:
  - xfj.9v
---

## Summary
The notifier (ADR-0058) mails problems and reminds every 24 hours while one stays open. A service the operator stopped on purpose must not be mailed about, and a problem that was open for it (a crash loop, an unhealthy check) must not keep sending reminders while it is stopped. This task makes the notifier follow ADR-0077 §5 (OP-3).

## Do
- The store task already put the new kinds in the "Never" set. Here: when a `service_stopped` event passes the cursor, close the open problem keys of ADR-0058 §8 for that stack and each service the event names (`CrashLoopEntered`, `HealthChanged`), in the same transaction as the cursor, without a recovery mail (recommended), or as the ADR says. The event must therefore carry the stopped services in a form triage can read without parsing prose (the existing subject/meta conventions of `src/store/events.rs`; adjust the event written by `xfj.9v` if needed).
- After Start, a problem is a new problem: the first unhealthy or crash-loop event opens a key and mails as usual.
- Deploy mails are unchanged: a deployment that skipped a stopped service is a `DeploySucceeded`. A failed check after Start or Restart reaches the notifier only through the monitor's ordinary `HealthChanged`.
- If the owner chose a reminder for long-stopped services (an option of OP-3), it is implemented here; otherwise nothing is sent.

## Acceptance
- [ ] Notifier tests (`src/notify/notifier/tests.rs`, `triage/tests.rs`): stop, start and restart events send nothing; a crash-loop problem mailed before a stop gets no 24 h reminder and no recovery mail after the stop; stopping `db` with dependent `api` closes `api`'s keys too; a new crash loop after Start mails again; the cursor and the closed keys move in one transaction
- [ ] `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test` pass

## References
- ADR-0077 §5; ADR-0058 §6–§8; ADR-0055
- `docs/architecture.md` §11
- `src/notify/notifier/triage.rs`, `src/notify/notifier/tests.rs`, `src/store/notifications.rs` (`ProblemKey`), `src/orchestrator/event_log.rs` (`OperatorEvents`)