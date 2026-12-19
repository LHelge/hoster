---
id: xfj.9v
title: "Orchestrator: stop and start one service (persistent, with its dependents)"
status: done
priority: P1
created: "2026-12-18T22:27:20.367096248Z"
updated: "2026-12-19T00:16:35.226596711Z"
tags:
  - orchestrator
  - reconciler
depends_on:
  - xfj.89
  - xfj.fv
attempts: 1
---

## Summary
The operator can stop one service of a stack and start it again. A stop lasts until Start: the reconciler and the health monitor leave the service alone, across a hoster restart and a reboot, and its routes answer 503. Stopping a service also stops everything that depends on it. This is the core of the epic; deploys of a stopped service and Restart build on it.

(Accepted from the proposal `xx3`, "Stop or pause one service of a stack", found while writing the terminal guide in `nqr.6u`. Pausing is not part of it.)

## Do
- `Orchestrator::stop_service(stack, service)` and `start_service(stack, service)`, and the same on `Acting` (`orchestrator.by(&operator)`) so the event names who did it. Typed errors in `OrchestratorError` for: unknown stack or service, a service with no pointer (never deployed; nothing to stop), the stack being removed, a Start whose dependency is stopped (naming it), and the stack-busy case: all of these actions are refused while a deployment of the stack is active (ADR-0077 §5), and a deployment submitted while one runs waits for it.
- **Stop.** Hold the stack's slot as a reconcile pass does (`reconcile_claim` / `Slot::reconciling`), so a deployment and the reconciler never touch the containers at once. Work out the service and its transitive dependents from the last committed deployment's definition (`committed_definition`, `Stack::dependencies`). Write the marks and the event in one transaction (store task) **before** stopping anything, so a crash in between leaves services marked and the reconciler finishes nothing by starting them. Publish the route table with the stopped overlay, then stop the current containers, dependents first in reverse dependency order, each with its service's `stop_timeout`. The container is kept, exited (ADR-0077 §1); Restart and Start use it. Already stopped services are skipped; the call is idempotent. Return what was stopped so the UI can say it.
- **Start.** Refused while one of the service's own dependencies is stopped, naming it ("db is stopped; start it first", ADR-0077 §2); nothing changes then. Otherwise clear the mark of that one service only (dependents stay stopped), start its current container, health-check it within `start_period` as a deployment's probe does, and replace the stopped overlay with its upstream. Return a typed outcome: passed, or did not pass with the probe's reason. A failed check is reported and nothing is rolled back: the mark stays cleared, the routes point at the container, and the service is left to the monitor and the reconciler (ADR-0077 §3). Start is always "start the current container": a deployment that ran while the service was stopped has already made its new container the current one (next task), which may be a `Created`, never started one.
- **Reconciler** (`src/orchestrator/reconcile.rs`): `recover()` and `pass_stack` skip a stopped service's current container (no start, no restart record, no backoff, no "waiting for"), still retire its old generations, and do not warn or count it. A current container in state `Created` is normal for a stopped service. Every dependent of a stopped service is stopped (ADR-0077 §2: the stop cascade, the refused Start and the rejected apply keep it so), so the gate never meets a running service's stopped dependency; if it does all the same (a mark edited by hand), it holds the dependent as for a dependency that is not running and logs why.
- **Monitor and watchlist** (`monitor.rs`): a stopped service is not probed and reports no health change; an open unhealthy or crash-loop state ends without an event of its own (the notifier task handles the mail side).
- **Routes** (`routes.rs`): the stopped services of a stack as an overlay like `gaps`, restored at startup by `restore_routes` from the store, and kept across a commit of the stack.
- **Status:** `ServiceState::Stopped { generation, digest, .. }` in `Orchestrator::status`, with since when and by whom, and a stack-level count of stopped services: a neutral state of its own, not a problem and not a flag (ADR-0077 §6). `UiEvent` nudges so open pages update.
- **Events** through `OperatorEvents` (`event_log.rs`): one stop event naming the service and the dependents it took along, in a form the notifier can read without parsing prose (`xfj.vv` closes their open problems from it); one start event with the check's outcome.
- Open terminals in a stopped container end by themselves with `container stopped` (ADR-0076 §5); nothing to add here beyond a test.

## Acceptance
- [x] Orchestrator tests with the fake runtime: stop marks and stops the service and its transitive dependents, dependents first; the reconciler leaves them exited over several passes and after `recover()` on a new orchestrator over the same store (a restart); routes are the plain 503 and come back on Start; Start starts one service, reports its check and leaves dependents stopped; a failed check after Start is reported, the mark stays cleared and nothing is rolled back; Start with a stopped dependency is refused naming it and changes nothing; stop and start are idempotent; unknown, never-deployed and removing cases return their typed errors; each action is refused while a deployment is active, and a deployment submitted during one waits and then runs; a crash between the mark and the container stop is finished by the next pass (the container ends stopped, not restarted); no restart record or crash-loop count from a stop; the events carry the operator and the dependents
- [x] The health monitor writes no `HealthChanged` for a stopped service
- [x] `TEST_HOSTER_PODMAN=1`: stop a real container of a two-service stack with `depends_on`, see both exited and still exited after a reconcile pass; Start brings one back and it passes its check
- [x] `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test` pass

## References
- ADR-0077 §1, §2, §3 (Start), §5, §6; ADR-0028; ADR-0056 Decision 3; ADR-0050; ADR-0076 §5
- `docs/architecture.md` §5.6 (Stopped services, Start and Restart), §5.4, §6.1, §6.4 (grep the headings)
- `src/orchestrator/mod.rs` (`Slot`, `ReconcileClaim`, `Acting`, `status`, `ServiceState`, `remove_by` as the model of an operator action), `src/orchestrator/reconcile.rs` (`pass_stack`, `gate`, `keep_running`, `recover`), `src/orchestrator/monitor.rs`, `src/orchestrator/routes.rs` (`gaps`, `restore_routes`), `src/orchestrator/event_log.rs` (`OperatorEvents`), `src/orchestrator/reconcile_tests.rs`