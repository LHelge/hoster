---
id: xfj.yr
title: "Orchestrator: restart one service in place"
status: done
priority: P1
created: "2026-12-18T23:07:06.638714516Z"
updated: "2026-12-19T01:29:34.548054620Z"
tags:
  - orchestrator
  - reconciler
depends_on:
  - xfj.9v
  - xfj.3q
attempts: 1
---

## Summary
Restart stops and starts the same container of the same generation: a short gap, then the service's health check. It is the quick way to make a service re-read its state. The zero-downtime replacement already exists as Redeploy and is not touched.

## Do
- `Orchestrator::restart_service(stack, service)` and the same on `Acting`. It holds the stack's slot like stop and start, and is refused with the stack-busy error while a deployment of the stack is active (ADR-0077 §5); a deployment submitted during the restart waits for it.
- Sequence: publish the service's routes as unavailable with `Retry-After` (the stop-first gap overlay of `routes.rs`, since this gap is short), stop the container with the service's `stop_timeout`, start the same container, probe it with its check within `start_period` as a deployment's probe does (`probe_one`, the exec slots of §5.5), then end the gap. Return a typed outcome: passed, or did not pass with the probe's reason.
- A failed check or a container that exits after the start is not rolled back (there is nothing to roll back to): the gap ends all the same (the routes point at the container again; a 503 with `Retry-After` must not last), and the service is left to the reconciler and monitor, with the outcome saying so (ADR-0077 §4).
- Counters (ADR-0077 §4): an operator restart writes no reconciler restart record, does not count toward the crash-loop budget, and resets the service's backoff and its monitor status to `Unknown`, as a (re)start does under ADR-0056. Restarting a service that sits exited in backoff starts it now.
- Dependents are not restarted (ADR-0056: a dependency going down never stops its dependents). Restart of a stopped service is refused with a message pointing at Start. A service with no pointer or no container is refused like Stop.
- One `service_restarted` operator event with the outcome. Open terminals in the container end with `container stopped` by themselves.

## Acceptance
- [x] Orchestrator tests with the fake runtime: the container id and generation are the same before and after; the stop and start happen in that order with the gap overlay on in between and off after; the outcome reports a pass and a failed check; no restart record and no crash-loop entry from operator restarts, also five in a row; the backoff of a crash-looping service is reset; dependents keep running and are not restarted; a stopped service, an unknown service and a busy stack are refused with their errors; a deployment submitted during a restart waits for it and then runs; the event carries the operator and the outcome
- [x] `TEST_HOSTER_PODMAN=1`: restart a real container, same id, new start time, check passes; its route answers 503 with `Retry-After` during the gap
- [x] `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test` pass

## References
- ADR-0077 §4, §5; ADR-0028; ADR-0048 (the gap); ADR-0056 Decision 3; ADR-0038
- `docs/architecture.md` §5.6 (Stopped services, Start and Restart), §5.5 (grep the headings)
- `src/orchestrator/reconcile.rs` (`Restarts`, `keep_running`, `seen_running`), `src/orchestrator/engine.rs` (`probe_one`, `replace_stop_first` as the model of stop, start, probe under a gap), `src/orchestrator/routes.rs` (`gaps`), `src/orchestrator/monitor.rs`, `src/orchestrator/mod.rs` (the stop and start of `xfj.9v`)