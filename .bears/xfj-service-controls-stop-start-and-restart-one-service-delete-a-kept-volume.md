---
id: xfj
title: "Service controls: stop, start and restart one service; delete a kept volume"
type: epic
status: done
priority: P1
created: "2026-12-18T23:05:08.199175226Z"
updated: "2026-12-19T03:59:52.548216795Z"
tags:
  - orchestrator
  - web
  - store
---

Three operator features that ship together, as one pull request, after the container terminal (`nqr`, ADR-0076): stop and start one service of a stack, restart one service, and delete a single kept volume from the UI. The motivating case is the Postgres major upgrade in `site/content/wiki/backup.md`, which today has to say "writes after the dump are lost" (the app cannot be stopped) and "delete the old volume with `podman volume rm` on the host".

Two proposals were accepted into this epic: `xx3` is now `xfj.9v` (stop and start) and `aaf` is now `xfj.ss` (volume delete).

## Decided

All by the owner. Points 1 to 5 in conversation on 2026-12-18/19; points 6 to 15 are the answers of 2026-12-19 to the open points this plan raised (OP-1 to OP-10, task `xfj.rw`, recorded as OQ-49 in `docs/open-questions.md`). They go into a new Accepted ADR-0077 (`xfj.92`), which amends ADR-0028 and ADR-0030, and also ADR-0017, 0032, 0048, 0055, 0056, 0058 and 0070.

1. **Stop is persistent until Start.** A stopped mark per service in the database. The reconciler (ADR-0028) leaves a stopped service alone; it survives a hoster restart and a reboot; only the operator's Start clears it. Its routes answer 503 meanwhile.
2. **A deploy while a service is stopped deploys it but keeps it stopped.** The deployment records the new target for the service without starting its container; Start later brings up the newest target. Other services deploy normally. The deployment page says the service was skipped as stopped.
3. **Stopping a service also stops the services that depend on it** (`depends_on`, ADR-0056) and marks them stopped. Start on the dependency does not bring the dependents back. The confirmation names them.
4. **Restart is in place:** the same generation and container are stopped and started again, with a short gap, then health-checked. The zero-downtime replacement already exists as Redeploy.
5. **Volume delete covers only volumes no longer in the current revision** (those "from an earlier revision" in the stack's danger zone), each behind typing the volume's name. A volume the current stack file still mounts cannot be deleted from the UI.
6. **How a deployment carries a stopped service (OP-1).** The stopped service stays in the plan. The deployment pulls its image, creates the new generation's container, never starts or probes it, commits it as current with the rest of the stack, and removes the old container. Start is always "start the current container, then health-check". Accepted catch: a bad image shows only at Start, as a failed check or a crash loop, and nothing rolls back by itself; the operator rolls back and starts again.
7. **Stop keeps the container, exited (OP-2).** Restart and Start use the same container. A volume it mounts counts as in use for point 14.
8. **Status and mail (OP-3).** "Stopped" is a neutral state of its own, not a problem: the service shows "stopped", the stack "N stopped", and it is not counted among the dashboard's problems. Stop, start and restart events send no mail. A crash-loop or unhealthy problem that was open for the service closes silently at the stop: no recovery mail and no further 24 h problem reminder. **One reminder mail** is sent if the service is still stopped 24 hours after the stop: once per stop, never repeated, cancelled by Start. A problem after Start is a new problem.
9. **Start with a stopped dependency (OP-4)** is refused, naming it: "db is stopped; start it first". So every dependent of a stopped service is stopped, always.
10. **A revision that makes a running or new service depend on a stopped one (OP-5)** is rejected at apply and again at `Validating` (which also covers a rollback to an older revision with such an edge).
11. **Against a deployment (OP-6).** Stop, Start, Restart and volume delete are refused with the stack-busy error while a deployment of the stack is active. A deployment submitted while the action runs waits for it, as it does for a reconcile pass.
12. **Restart (OP-7).** No reconciler restart record and no crash-loop count; the service's backoff and monitor status are reset. A check that does not pass within `start_period` is reported, and the running container is left to the monitor and the reconciler; nothing is rolled back. Dependents are not restarted. Requests in the gap get 503 with `Retry-After`, like a stop-first gap (ADR-0048).
13. **The 503 of a stopped service's routes (OP-8)** is plain, without `Retry-After`: a stop has no known end.
14. **Deletable volumes (OP-9).** Only a volume that neither the active revision nor the last committed deployment's revision declares. Never forced: refused while a deployment is active, and while podman reports the volume in use, naming the volume and the container. The typed name is the podman name the UI shows (`hoster-shop-pgdata`).
15. **CI (OP-10).** A deployment that kept a stopped service stopped ends `Live`. The status JSON of ADR-0070 gains an additive `skipped` array of service names; the deploy action prints a notice and exits 0.

## Details the ADR task settles

They follow from the answers but were not asked; `xfj.92` writes the stated default into ADR-0077 unless the owner objects.

- **The reminder's vehicle.** The notifier mails from events past its cursor (ADR-0058 §6). Default: when a service has been stopped for 24 h, the notifier's timer records one `service_still_stopped` event (severity `warning`) and mails that event, so the reminder is also visible in the feed and "sent once" is the persisted `reminded_at` of the stopped mark. It counts toward the cap of 20 mails an hour.
- **One reminder per service**, keyed by (stack, service), each 24 h after its own mark. A stop that took dependents along therefore reminds for each of them (same minute, separate mails). A deploy while stopped does not restart the 24 hours.
- **A failed check after Restart ends the gap** all the same: the routes point at the container again (it may answer 502), since a 503 with `Retry-After` must not last indefinitely.

## Assumptions (follow from existing ADRs; stated in the task bodies, change them if wrong)

- Stop, start, restart and volume delete are operator actions in the event log (ADR-0055), with the operator's login; new kinds `service_stopped`, `service_started`, `service_restarted` (and a volume kind, or the existing one).
- Every deploy source behaves the same toward a stopped service: webhook, poller (ADR-0043), auto-update (ADR-0061), manual deploy, redeploy and rollback (ADR-0041) all deploy it and keep it stopped. A rollback never starts it.
- The mark goes with the service: a committed deployment that removes the service from the stack, or removing the stack, drops it. A service added again later starts as new.
- Only a service with a pointer (it has been deployed) can be stopped or restarted.
- Stop uses each service's `stop_timeout`, dependents first in reverse dependency order (ADR-0056), and takes dependencies from the last committed deployment's definition, like the reconciler.
- The health monitor does not probe a stopped service, and the resource sampler shows `—` (ADR-0066).
- Open terminals end with the existing `container stopped` reason; the Stop and Restart confirmations show `Terminals::note` first (ADR-0076 §5). No terminal opens in a stopped service.
- These actions exist in the admin UI only (CSRF-checked POSTs): no CLI, no webhook.

## Order

1. `xfj.rw` Decide the open points (done). 2. `xfj.92` ADR-0077, index, architecture.
3. `xfj.89` Store; `xfj.fv` Routing and proxy.
4. `xfj.9v` Stop and start. 5. `xfj.3q` Deploys of a stopped service; `xfj.yr` Restart; `xfj.vv` Notifier.
6. `xfj.ss` Volume delete (needs only the ADR and the store's event kind; any time after step 3).
7. `xfj.t2` UI actions and states; `xfj.xg` Skipped services in previews, the deployment page and CI status.
8. `xfj.4e` User docs.

One Rust task at a time. `xfj.3q` and `xfj.yr` both change `src/orchestrator/engine.rs` and `routes.rs`; `xfj.3q` goes first.

## Done when

- From a service's row on the stack overview the operator stops it (its dependents with it, named in the confirmation), sees its routes answer 503, restarts hoster and the host and finds it still stopped, and starts it again.
- A CI push for a stopped service ends `Live`, the service stays stopped, the deployment page says it was skipped, and Start runs the pushed digest.
- A service left stopped for 24 hours sends one reminder mail, and none after Start.
- Restart stops and starts the same container, with a short 503, and reports the health check.
- A volume from an earlier revision is deleted from the danger zone by typing its name; a mounted one cannot be.
- ADR-0077 is accepted and indexed, `docs/architecture.md` matches, and the Postgres walkthrough uses Stop, Start and the UI volume delete.

Not included: pause/unpause, scaling to several replicas, stopping or starting a whole stack in one action, scheduled stops, a CLI or API for these, deleting volumes the current stack file mounts, automatic rollback when a Start fails, a version bump or release post.

## Correction (2026-12-19)
Point 4 above says the zero-downtime replacement already exists as Redeploy. That is not so: a redeploy keeps a service whose digest and config are unchanged. See ADR-0077's Correction and the proposal `u2y`.
