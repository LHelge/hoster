---
id: xfj.9v
title: "Orchestrator: stop and start one service (persistent, with its dependents)"
status: open
priority: P1
created: "2026-12-18T22:27:20.367096248Z"
updated: "2026-12-18T23:06:33.393031281Z"
tags:
  - orchestrator
  - reconciler
depends_on:
  - xfj.89
  - xfj.fv
---

## Summary
The operator can stop one service of a stack and start it again. A stop lasts until Start: the reconciler and the health monitor leave the service alone, across a hoster restart and a reboot, and its routes answer 503. Stopping a service also stops everything that depends on it. This is the core of the epic; deploys of a stopped service and Restart build on it.

(Accepted from the proposal `xx3`, "Stop or pause one service of a stack", found while writing the terminal guide in `nqr.6u`. Pausing is not part of it.)

## Do
- `Orchestrator::stop_service(stack, service)` and `start_service(stack, service)`, and the same on `Acting` (`orchestrator.by(&operator)`) so the event names who did it. Typed errors in `OrchestratorError` for: unknown stack or service, a service with no pointer (never deployed; nothing to stop), the stack being removed, and the busy case of ADR-0077 §4 (OP-6).
- **Stop.** Hold the stack's slot as a reconcile pass does (`reconcile_claim` / `Slot::reconciling`), so a deployment and the reconciler never touch the containers at once. Work out the service and its transitive dependents from the last committed deployment's definition (`committed_definition`, `Stack::dependencies`). Write the marks and the event in one transaction (store task) **before** stopping anything, so a crash in between leaves services marked and the reconciler finishes nothing by starting them. Publish the route table with the stopped overlay, then stop the current containers, dependents first in reverse dependency order, each with its service's `stop_timeout`. The container is kept or removed as ADR-0077 §1 says (OP-2; kept is the recommendation, and what Restart and Start assume). Already stopped services are skipped; the call is idempotent. Return what was stopped so the UI can say it.
- **Start.** Clear the mark of that one service only (dependents stay stopped), remove its overlay once it serves, start its current container and probe it with its check as the reconciler's gate and the monitor would (status `Unknown`, then the first pass); the dependency rule of ADR-0077 §2 (OP-4) when one of its dependencies is stopped. What Start does when the pointer is behind a newer target is the next task; here Start starts the current container.
- **Reconciler** (`src/orchestrator/reconcile.rs`): `recover()` and `pass_stack` skip a stopped service's current container (no start, no restart record, no backoff, no "waiting for"), still retire its old generations, and do not warn or count it. A dependent held by a stopped dependency cannot occur if OP-4/OP-5 keep the invariant "every dependent of a stopped service is stopped"; if the answers do not, say what the gate does.
- **Monitor and watchlist** (`monitor.rs`): a stopped service is not probed and reports no health change; an open unhealthy or crash-loop state ends without an event of its own (the notifier task handles the mail side).
- **Routes** (`routes.rs`): the stopped services of a stack as an overlay like `gaps`, restored at startup by `restore_routes` from the store, and kept across a commit of the stack.
- **Status:** `ServiceState::Stopped { generation, digest, .. }` in `Orchestrator::status`, and what the stack-level status needs for ADR-0077 §5 (OP-3). `UiEvent` nudges so open pages update.
- **Events** through `OperatorEvents` (`event_log.rs`): one stop event naming the service and the dependents it took along; one start event.
- Open terminals in a stopped container end by themselves with `container stopped` (ADR-0076 §5); nothing to add here beyond a test.

## Acceptance
- [ ] Orchestrator tests with the fake runtime: stop marks and stops the service and its transitive dependents, dependents first; the reconciler leaves them exited over several passes and after `recover()` on a new orchestrator over the same store (a restart); routes are 503 and come back on Start; Start starts one service and leaves dependents stopped; Start with a stopped dependency behaves as ADR-0077 §2; stop and start are idempotent; unknown, never-deployed, removing and busy cases return their typed errors; a crash between the mark and the container stop is finished by the next pass (the container ends stopped, not restarted); no restart record or crash-loop count from a stop; the events carry the operator and the dependents
- [ ] The health monitor writes no `HealthChanged` for a stopped service
- [ ] `TEST_HOSTER_PODMAN=1`: stop a real container of a two-service stack with `depends_on`, see both exited and still exited after a reconcile pass; Start brings one back and it passes its check
- [ ] `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test` pass

## References
- ADR-0077 §1, §2, §5; ADR-0028; ADR-0056 Decision 3; ADR-0050; ADR-0076 §5
- `docs/architecture.md` §5 (the stopped-services subsection ADR-0077's task adds), §5.4, §6.4 (grep the headings)
- `src/orchestrator/mod.rs` (`Slot`, `ReconcileClaim`, `Acting`, `status`, `ServiceState`, `remove_by` as the model of an operator action), `src/orchestrator/reconcile.rs` (`pass_stack`, `gate`, `keep_running`, `recover`), `src/orchestrator/monitor.rs`, `src/orchestrator/routes.rs` (`gaps`, `restore_routes`), `src/orchestrator/event_log.rs` (`OperatorEvents`), `src/orchestrator/reconcile_tests.rs`