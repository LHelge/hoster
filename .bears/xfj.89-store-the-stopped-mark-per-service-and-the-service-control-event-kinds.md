---
id: xfj.89
title: "Store: the stopped mark per service, and the service-control event kinds"
status: done
priority: P1
created: "2026-12-18T23:06:09.750367648Z"
updated: "2026-12-18T23:41:38.754637238Z"
tags:
  - store
depends_on:
  - xfj.92
attempts: 1
---

## Summary
The durable half of a stop: which services of a stack the operator stopped, since when and by whom, kept in SQLite so it survives a hoster restart and a reboot, with what the 24-hour reminder needs, and the event kinds the new operator actions write. No behaviour yet.

## Do
- A reversible migration (`sqlx migrate add -r stopped_services`, the next number after `0013_traffic_history`): one row per stopped (stack, service) with `stopped_at` (ms since the epoch, like every timestamp), the operator's login as the event log stores it, and a nullable `reminded_at`. Its own `STRICT` table cascading from `stacks`, not a column on `services`: the pointer row is rewritten by the commit-point transaction of every deployment, a deployment now replaces a stopped service's pointer (ADR-0077 §3), and neither the mark nor its `stopped_at` may change then. The `.down.sql` restores the previous schema exactly (after a downgrade the stopped services simply run again; say so in a comment).
- `Store` methods, narrow and typed: mark a set of services stopped and write the event in one transaction (the `*_recorded` pattern of `remove_stack_recorded` and `commit_recorded`), all with the same `stopped_at`; clear one mark with its event; read the stopped services of a stack (with since and by, for the UI). Marking an already stopped service keeps its first `stopped_at` and `reminded_at`.
- For the reminder (ADR-0077 §6, built in `xfj.vv`): read the marks stopped before a given time and not yet reminded, across stacks; and set `reminded_at` together with the reminder's event in one transaction, so a crash between the two can neither lose the reminder nor send it twice. Clearing the mark at Start removes the row, which is what cancels a pending reminder; a later stop is a new row and a new 24 hours.
- No pending target is stored: under ADR-0077 §3 the deployment commits the stopped service's pointer, so `services` and `deployment_targets` already hold the newest target.
- The mark goes with the service: `commit`/`commit_recorded` drops the mark of a service the committed deployment removes from the stack, in the same transaction, and keeps every other mark untouched; `remove_stack` drops all (the cascade).
- `EventKind` (`src/store/types.rs`): `service_stopped`, `service_started`, `service_restarted`, `service_still_stopped` (the reminder, severity `warning`), and `volume_deleted` unless the existing kind behind `OperatorEvents::volumes_deleted` is reused; each with its text form and severity. The first three and the volume kind are in the Events page's `operator` group (`src/web/events/page.rs`); put the reminder where ADR-0077 says, else with the container kinds. Every exhaustive `match` on the kind must compile with a deliberate arm: in `src/notify/notifier/triage.rs` stop, start, restart and the volume kind join the "Never" set of ADR-0058 §7, and `service_still_stopped` gets a placeholder arm that `xfj.vv` replaces.

## Acceptance
- [x] Store tests: marking, re-marking (first `stopped_at` kept), clearing, reading; the marks survive reopening the store; a commit that replaces a stopped service's pointer keeps its mark and `stopped_at`; a commit that removes the service drops it; removing the stack drops all; the event and the mark are written together or not at all
- [x] Store tests for the reminder: the due query returns only marks older than the cut-off with no `reminded_at`; setting `reminded_at` and writing the event is one transaction; a reminded mark is never due again; a cleared and re-set mark is due again 24 h after the new stop
- [x] The migration round-trips: the store tests that enforce reversible migrations pass, and the schema after `down` equals the schema before `up`
- [x] The new kinds parse and display and appear under their filter; stop, start, restart and volume delete never send mail (triage test)
- [x] `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test` pass

## References
- ADR-0077 §1, §3, §6; ADR-0022; ADR-0052 (reversible migrations); ADR-0055; ADR-0058 §6–§8
- `docs/architecture.md` §5.1 (the `services` pointer and the commit point), §5.6 (the stopped mark), §11
- `migrations/0001_initial.up.sql` (`services`, `deployment_targets`), `migrations/0010_notifications.up.sql`, `src/store/mod.rs` (`services`, `commit_recorded`, `remove_stack_recorded`), `src/store/types.rs` (`ServicePointer`, `EventKind`), `src/store/events.rs`, `src/store/notifications.rs`, `src/store/tests.rs`