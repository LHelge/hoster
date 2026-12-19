---
id: xfj.3q
title: "Orchestrator: a deployment deploys a stopped service and keeps it stopped"
status: done
priority: P1
created: "2026-12-18T23:07:06.622854135Z"
updated: "2026-12-19T01:02:15.872988346Z"
tags:
  - orchestrator
  - deploy
depends_on:
  - xfj.9v
attempts: 1
---

## Summary
A deploy while a service is stopped (a CI webhook with a new digest, an applied revision, the poller, an auto-update, a redeploy or a rollback) records the new target for the service without starting its container. The other services deploy as always, the deployment says the service was skipped as stopped, and Start later brings up the newest target.

## Do
- The mechanism of ADR-0077 §3: the stopped service stays in the `Plan` as a changed service, but the engine **creates** its new generation's container (image pulled, ports allocated, config files uploaded, volumes ensured) and never starts or probes it; the commit writes its pointer with the rest of the stack; `CleaningUp` removes its old, already stopped container; Start (`xfj.9v`) then starts the current container in place, exactly as after a plain stop. The mark and its `stopped_at` are untouched by the commit. The accepted catch is documented, not solved: the new image's first start is not covered by a deployment.
- `src/orchestrator/engine.rs`: `start_new`, `start_waves`, `replace_stop_first`, `restart_unchanged_dependents`, `probe_one`, `drain` and `abort` each handle a stopped service: no start, no probe, no gap overlay toggled off at the commit (the stopped overlay stays), no drain wait for an upstream that never served, and an abort that never starts a stopped container it did not stop. `check_running`/`current_plan` (the `Noop` test of §5.2) must see "already at this target and stopped" as nothing to do.
- Dependencies: a stopped unchanged dependency is not "db (unchanged) is not running" for its dependents, because they are stopped too; a deployment that would make a non-stopped service (running or new) depend on a stopped one is rejected (ADR-0077 §2): by the apply's and the preview's check (`check_file`/`preview`/`apply`), before the revision is stored, and again at `Validating` → `Rejected`, which also covers a rollback or redeploy of an older revision with such an edge. The message names both ("api depends on db, which is stopped; start db or apply without the edge").
- One deployment event per skipped service through `note_run` ("db: deployed, kept stopped (stopped by @x on …)"), so the deployment page and log show it; the `DeployStarted`/`DeploySucceeded` events keep their kinds. Expose the skipped services of a deployment to callers (the web and webhook task reads them).
- Start with a pointer that a deployment moved while the service was stopped: nothing new in the code path of `xfj.9v` (it starts the current container, here a `Created` one, and health-checks it); pin with tests that a failed check is reported and leaves the service to the reconciler and monitor, with no automatic rollback (ADR-0077 §3).
- Rollback and redeploy (`Orchestrator::rollback`, `deploy`), `deploy_webhook`, the poller's and update checker's edge rule (`tracked`, `checkable`, ADR-0043/0061) need no special case if the pointer moves; add tests that pin this, and fix what does not hold.
- A service the deployment removes from the stack loses its mark at the commit (store task); its stopped container is removed with the rest.

## Acceptance
- [x] Orchestrator tests with the fake runtime: a new digest for a stopped service ends `Live`, the service is still stopped, no container of it was started or probed, the deployment's events name it as skipped, and Start then runs the new digest and passes; the same through an applied revision that changes its config, through `rollback`, and through the poller (no second deployment for the same digest afterwards); a mixed deployment (one stopped, one running start-first, one running stop-first) deploys the running ones with zero downtime as before; an abort leaves the stopped service stopped at its old pointer; a deployment targeting only what a stopped service already has is a `Noop`; a revision that drops a stopped service removes its container and mark; an apply, and a rollback, whose revision makes a running or a new service depend on a stopped one is rejected with the message naming both, and nothing is pulled or stored; Start of a new generation whose check fails is reported and not rolled back
- [x] `src/orchestrator/zero_downtime_tests.rs` still passes unchanged for stacks without stopped services
- [x] `TEST_HOSTER_PODMAN=1`: deploy a new digest to a stopped service on real podman, see no running container of it, Start, see the new generation running and healthy and the old container gone
- [x] Crash recovery (§5.4): a hoster restart in every state of such a deployment ends with the stopped service still stopped (extend the existing interrupted-deployment tests)
- [x] `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test` pass

## References
- ADR-0077 §2, §3; ADR-0017; ADR-0048; ADR-0056 Decision 2; ADR-0040; ADR-0041; ADR-0043; ADR-0061 (auto-updates)
- `docs/architecture.md` §5.1 (the state table), §5.2, §5.4 (grep the headings)
- `src/orchestrator/engine.rs` (`start_new`, `replace_stop_first`, `commit`, `clean_up`, `abort`, `note_run`), `src/orchestrator/plan.rs` (`Plan`, `Change`, `Phase`), `src/orchestrator/mod.rs` (`rollback`, `deploy_webhook`, `tracked`), `src/orchestrator/tests.rs`, `src/orchestrator/zero_downtime_tests.rs`, `src/orchestrator/poller_tests.rs`