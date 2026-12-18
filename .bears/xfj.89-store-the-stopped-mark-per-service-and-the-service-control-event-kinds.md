---
id: xfj.89
title: "Store: the stopped mark per service, and the service-control event kinds"
status: open
priority: P1
created: "2026-12-18T23:06:09.750367648Z"
updated: "2026-12-18T23:06:09.750367648Z"
tags:
  - store
depends_on:
  - xfj.92
---

## Summary
The durable half of a stop: which services of a stack the operator stopped, kept in SQLite so it survives a hoster restart and a reboot, and the event kinds the new operator actions write. No behaviour yet.

## Do
- A reversible migration (`sqlx migrate add -r stopped_services`, the next number after `0013_traffic_history`): the stopped mark per (stack, service) with when and by whom (the operator's login, as the event log stores it). Prefer its own `STRICT` table cascading from `stacks` over a column on `services`: the pointer row is rewritten by the commit-point transaction and must not lose the mark, and ADR-0077's deploy mechanism may need the mark for a service whose pointer is being replaced. The `.down.sql` restores the previous schema exactly (stopped services simply run again after a downgrade; say so in a comment).
- `Store` methods, narrow and typed: mark a set of services stopped and write its event in one transaction (the `*_recorded` pattern of `remove_stack_recorded` and `commit_recorded`); clear one mark with its event; read the stopped services of a stack. Marking is idempotent. Whatever ADR-0077 §3 needs stored for a stopped service's newest target goes here too if it is a column or table (not if `deployment_targets` already answers it).
- The mark goes with the service: `commit`/`commit_recorded` drops the mark of a service the committed deployment removes from the stack, in the same transaction; `remove_stack` drops all (the cascade).
- `EventKind` (`src/store/types.rs`): the kinds ADR-0077 §5 names (expected: `service_stopped`, `service_started`, `service_restarted`, and `volume_deleted` unless the existing kind behind `OperatorEvents::volumes_deleted` is reused), with their text form, severity and the Events page's `operator` group (`src/web/events/page.rs`). Every exhaustive `match` on the kind must compile with a deliberate arm: in `src/notify/notifier/triage.rs` they join the "Never" set of ADR-0058 §7 (the notifier's other behaviour is `xfj`'s notifier task).

## Acceptance
- [ ] Store tests: marking, idempotent re-marking, clearing, reading; the mark survives reopening the store; it is dropped with its service at a commit that removes the service and with its stack; the event and the mark are written together or not at all
- [ ] The migration round-trips: the store tests that enforce reversible migrations pass, and the schema after `down` equals the schema before `up`
- [ ] The new kinds parse and display, appear under the `operator` filter, and never send mail (triage test)
- [ ] `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test` pass

## References
- ADR-0077 §1, §3, §5; ADR-0022; ADR-0052 (reversible migrations); ADR-0055; ADR-0058 §7
- `docs/architecture.md` §5.1 (the `services` pointer and the commit point), §11
- `migrations/0001_initial.up.sql` (`services`, `deployment_targets`), `src/store/mod.rs` (`services`, `commit_recorded`, `remove_stack_recorded`), `src/store/types.rs` (`ServicePointer`, `EventKind`), `src/store/events.rs`, `src/store/tests.rs`