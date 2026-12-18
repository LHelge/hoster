---
id: xfj
title: "Service controls: stop, start and restart one service; delete a kept volume"
type: epic
status: open
priority: P1
created: "2026-12-18T23:05:08.199175226Z"
updated: "2026-12-18T23:09:07.623856987Z"
tags:
  - orchestrator
  - web
  - store
---

Three operator features that ship together, as one pull request, after the container terminal (`nqr`, ADR-0076): stop and start one service of a stack, restart one service, and delete a single kept volume from the UI. The motivating case is the Postgres major upgrade in `site/content/wiki/backup.md`, which today has to say "writes after the dump are lost" (the app cannot be stopped) and "delete the old volume with `podman volume rm` on the host".

Two proposals were accepted into this epic: `xx3` is now `xfj.9v` (stop and start) and `aaf` is now `xfj.ss` (volume delete).

## Decided (owner, in conversation, 2026-12-18/19)

1. **Stop is persistent until Start.** A stopped mark per service in the database. The reconciler (ADR-0028) leaves a stopped service alone; it survives a hoster restart and a reboot; only the operator's Start clears it. Its routes answer 503 meanwhile.
2. **A deploy while a service is stopped deploys it but keeps it stopped.** The deployment records the new target for the service without starting its container; Start later brings up the newest target. Other services deploy normally. The deployment page says the service was skipped as stopped.
3. **Stopping a service also stops the services that depend on it** (`depends_on`, ADR-0056) and marks them stopped. Start on the dependency does not bring the dependents back. The confirmation names them.
4. **Restart is in place:** the same generation and container are stopped and started again, with a short gap, then health-checked. The zero-downtime replacement already exists as Redeploy.
5. **Volume delete covers only volumes no longer in the current revision** (those "from an earlier revision" in the stack's danger zone), each behind typing the volume's name. A volume the current stack file still mounts cannot be deleted from the UI.

These go into a new Accepted ADR (0077) that amends ADR-0028 and ADR-0030, and others as the open points fall.

## Open points (for the owner, before any code; task `xfj.rw`)

Each is an architecture choice no ADR covers. "Blocks" names the tasks that cannot be written without the answer; all of them block the ADR task `xfj.92`.

**OP-1. How a deployment carries a stopped service.** Decision 2 fits two mechanisms.
- (a) *Create, do not start (recommended).* The stopped service stays in the plan. The deployment pulls its image, creates the new generation's container, never starts or probes it, commits its pointer with the stack, and removes the old stopped container. Start is always "start the current container, then probe". Idempotency, the poller's and update checker's edge rule, rollback and garbage collection work unchanged because the pointer moves. Cost: the new image's first start is not covered by a deployment, so a bad image shows as a failed check or crash loop after Start, with no automatic way back (the operator rolls back and starts again).
- (b) *Leave it out; Start is a deployment.* The pointer and old container stay; the newest target is remembered; Start runs a deployment for the service when it is behind, with the usual health check and abort. Cost: a stack that is permanently "behind", a remembered pending target (`Plan` keeps none today, ADR-0056), and special cases in the `Noop` test, the poller edge rule and every later plan, which would otherwise see the service as changed each time.
- Blocks: `xfj.3q`, the Start half of `xfj.9v`, `xfj.89` (what is stored), `xfj.xg`.

**OP-2. Does Stop keep the container or remove it?**
- (a) *Keep it, exited (recommended).* Restart and Start need the same container; its logs stay readable; the reconciler never recreates a missing container today ("the current generation has no container; redeploy"). Consequence: a kept volume that the stopped container still mounts is "in use" for OP-9.
- (b) Remove it and recreate at Start: frees its resources, but Start becomes a create with port allocation and file upload, i.e. half a deployment.
- Blocks: `xfj.9v`, `xfj.yr`.

**OP-3. What a stopped service means for status and mail (ADR-0058).**
- (a) *Its own neutral state (recommended).* The service shows "stopped", the stack "N stopped", not counted among problems on the dashboard. Stop, start and restart events never send mail. A problem that was open for the service (crash loop, unhealthy) is closed silently at the stop: no recovery mail, no 24 h reminder. A problem after Start is a new problem.
- (b) As (a), plus one reminder mail when a service has been stopped for 24 h (a forgotten stop after maintenance is an outage nobody is told about).
- (c) Treat a stopped routed service as a problem (warning tone, mailed).
- Blocks: `xfj.vv`, `xfj.t2`, the status part of `xfj.9v`.

**OP-4. Start when one of its dependencies is stopped** (stop `db`, which stops `api`; then Start `api`).
- (a) *Refuse, naming the dependency (recommended):* "db is stopped; start it first". Keeps the rule that every dependent of a stopped service is stopped, so the reconciler's gate and the deploy engine need no new case, and matches decision 3 (no start cascades).
- (b) Start the stopped dependencies too, in order.
- (c) Start it anyway (it is held "waiting for db" or crashes).
- Blocks: `xfj.9v`, `xfj.t2`.

**OP-5. A deployment that makes a running service depend on a stopped one** (a new revision adds `depends_on = ["db"]`, or adds a new service depending on stopped `db`). Unchanged revisions cannot get here if OP-4 is (a).
- (a) *Reject at apply and at `Validating` (recommended):* "api depends on db, which is stopped; start db or apply without the edge". It only arises when the operator applies a revision, so they are at the UI.
- (b) Deploy the dependent, keep it stopped and mark it stopped too (an apply then silently takes a running service down).
- (c) Ignore the edge, as for a never-run dependency (ADR-0056 Decision 2.5).
- Blocks: `xfj.3q`, `xfj.xg`.

**OP-6. Stop, Start and Restart against an active or queued deployment.**
- (a) *Refuse while a deployment of the stack is active, with the stack-busy error (recommended);* the operator cancels the deployment first if it hangs (ADR-0040). A deployment submitted while the action runs waits for it, as it does for a reconcile pass. Same rule as self-update and leftover-volume deletion.
- (b) Queue the action behind the deployment.
- (c) Stop cancels the deployment.
- Blocks: `xfj.9v`, `xfj.yr`, `xfj.ss` (same rule for volume delete).

**OP-7. Restart: counters, a failed check, dependents.**
- Recommended: an operator restart writes no reconciler restart record and does not count toward the crash-loop budget; it resets the service's backoff and its monitor status to `Unknown` (as any (re)start under ADR-0056). If the check does not pass within `start_period`, Restart reports it and leaves the running container to the monitor and reconciler; nothing is rolled back. Dependents are not restarted (ADR-0056: a dependency going down never stops its dependents). The gap answers 503 with `Retry-After` like a stop-first gap (ADR-0048).
- Alternatives: count operator restarts like crashes; restart the dependents after the service passes; mark the service stopped when its check fails.
- Blocks: `xfj.yr`.

**OP-8. The 503 of a stopped service's routes (ADR-0032, ADR-0017/0048).** Today's only 503 is the stop-first gap, with `Retry-After`.
- (a) *A plain 503 without `Retry-After` (recommended):* a stop has no known end, and well-behaved clients would otherwise retry every few seconds for days. HSTS and the access-log row as on other hoster-made errors.
- (b) Reuse the gap's 503 with `Retry-After` (no routing change at all).
- (c) Drop the routes (404, and the host's certificate handling changes): not recommended.
- Blocks: `xfj.fv`.

**OP-9. Which volumes may be deleted, and "in use".** "No longer in the current revision" has an edge: after a failed deploy the active revision and the last committed revision differ, and the running containers come from the committed one.
- (a) *Deletable only when neither the active revision nor the last committed deployment's revision declares it, never forced, refused while a deployment is active (recommended).* If podman still reports it in use (a leftover container of an old generation, or a stopped service's kept container), the delete is refused naming the volume and container. The typed name is the podman name the UI shows (`hoster-shop-pgdata`).
- (b) Active revision only, and force-remove what blocks it.
- Blocks: `xfj.ss`.

**OP-10. CI's deployment status (ADR-0070) when a deployment skipped a stopped service.**
- (a) *`Live` as today, plus an additive `skipped` array of service names in the JSON; the deploy action prints a notice and exits 0 (recommended).* The deployment did what hoster was asked to do, and a red CI run for an operator's deliberate stop would be noise.
- (b) No change to the JSON at all (visible only in the UI).
- (c) A failing or distinct terminal state when the pushed service itself was skipped.
- Blocks: `xfj.xg`.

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

1. `xfj.rw` Decide the open points. 2. `xfj.92` ADR-0077, index, architecture.
3. `xfj.89` Store; `xfj.fv` Routing and proxy.
4. `xfj.9v` Stop and start. 5. `xfj.3q` Deploys of a stopped service; `xfj.yr` Restart; `xfj.vv` Notifier.
6. `xfj.ss` Volume delete (needs only the ADR and the store's event kind; any time after step 3).
7. `xfj.t2` UI actions and states; `xfj.xg` Skipped services in previews, the deployment page and CI status.
8. `xfj.4e` User docs.

One Rust task at a time. `xfj.3q` and `xfj.yr` both change `src/orchestrator/engine.rs` and `routes.rs`; do `xfj.3q` first.

## Done when

- From a service's row on the stack overview the operator stops it (its dependents with it, named in the confirmation), sees its routes answer 503, restarts hoster and the host and finds it still stopped, and starts it again.
- A CI push for a stopped service ends `Live`, the service stays stopped, the deployment page says it was skipped, and Start runs the pushed digest.
- Restart stops and starts the same container, with a short 503, and reports the health check.
- A volume from an earlier revision is deleted from the danger zone by typing its name; a mounted one cannot be.
- ADR-0077 is accepted and indexed, `docs/architecture.md` matches, and the Postgres walkthrough uses Stop, Start and the UI volume delete.

Not included: pause/unpause, scaling to several replicas, stopping or starting a whole stack in one action, scheduled stops, a CLI or API for these, deleting volumes the current stack file mounts, a version bump or release post.