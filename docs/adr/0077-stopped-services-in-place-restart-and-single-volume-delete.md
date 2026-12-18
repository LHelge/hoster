# ADR-0077: The operator can stop a service until Start, restart it in place, and delete a single kept volume

- Status: Accepted (resolves OQ-49; amends ADR-0017, ADR-0028, ADR-0030, ADR-0032, ADR-0038, ADR-0048, ADR-0055, ADR-0056, ADR-0058, ADR-0070)
- Date: 2026-12-19

## Context

hoster cannot stop one service of a stack. The reconciler starts any exited container of the
current generation again within about 15 s (ADR-0028), so a container stopped by hand does not
stay stopped. The Postgres major upgrade in the backup guide shows the cost: the app keeps writing
after `pg_dump`, and the guide has to say those writes are lost. There is also no way to restart
one service short of a redeploy. A volume kept from an earlier revision (ADR-0030) can be deleted
only together with the whole stack, or with `podman volume rm` on the host.

The owner accepted the proposals for stop/start and for single-volume delete on 2026-12-18 and
added Restart. The decisions below are the owner's, made in conversation on 2026-12-18/19: five
points first, then ten answers to the open points OP-1 to OP-10 that the plan of epic `xfj`
raised. OQ-49 lists them by number, and each section below names the points it covers.

**Four details were filled in by the plan and its review, not put to the owner.** They follow
from the answers, and are marked **(default)** where they appear (§1, §4 and §6), so they can be
changed in review without touching anything the owner decided. Everything else that is not a
numbered point either applies existing ADRs to the new actions (the slot of ADR-0040, the event
log of ADR-0055, the dependency order of ADR-0056) or is a detail of an event, such as its
severity and group.

## Decision

### 1. Stopped services (OQ-49 points 1, 7, 13)

- **Stop is persistent until Start.** Stopping a service writes a **stopped mark** for it in
  the database, with when and by whom (the operator's GitHub login). Only the operator's Start
  clears it. The mark survives a hoster restart and a reboot.
- The reconciler (ADR-0028), its startup pass included, and the health monitor (ADR-0038) leave
  a stopped service alone: no start, no restart record, no backoff, no probe.
- **(default)** A stopped service's container found **running** (a crash in the middle of a
  Stop, or a `podman start` by hand) is stopped again by the reconciler's next pass, dependents
  first, without a restart record: the stop lasts until Start, whatever started the container.
- **Stop keeps the container, exited.** Start and Restart use that same container.
- **Its routes answer a plain 503, without `Retry-After`**, for as long as it is stopped: a stop
  has no known end. The stop-first gap keeps its 503 with `Retry-After` (ADR-0032, ADR-0048).
- Only a service that has been deployed (it has a current pointer) can be stopped. Stop uses each
  service's `stop_timeout`. The mark goes with the service: a committed deployment that removes the
  service from the stack drops it, and so does removing the stack. A service added again later
  starts as new.

### 2. Dependents (OQ-49 points 3, 9, 10)

- **Stopping a service also stops every service that depends on it**, transitively, and marks
  each of them stopped. Dependents stop first, in reverse dependency order (ADR-0056).
  Dependencies are those of the last committed deployment's revision, as the reconciler reads
  them. The confirmation names the dependents.
- **Start never starts the dependents.** Each is started on its own.
- **Start is refused while one of the service's own dependencies is stopped**, naming it ("db is
  stopped; start it first"). Nothing changes then.
- **A revision that makes a running or new service depend on a stopped one is rejected**, at
  apply (and in its preview) and again at `Validating` (→ `Rejected`). The check at `Validating`
  covers what apply does not see: a rollback or redeploy of an older revision with such an edge
  is rejected the same way.
- Together these keep one invariant: **every dependent of a stopped service is stopped.**

### 3. Deploys of a stopped service (OQ-49 points 2, 6, 15)

- **A deploy while a service is stopped deploys it and keeps it stopped.** The stopped service
  stays in the deployment's plan. The deployment pulls its image and creates the new
  generation's container, but **never starts or probes it**. It commits that container as
  current with the rest of the stack, and removes the old container. The routes keep answering
  the stopped 503. Other services deploy as always. The deployment says the service was skipped
  as stopped.
- The same holds for every deploy source: the webhook, the poller (ADR-0043), auto-updates
  (ADR-0061), a manual deploy, a redeploy and a rollback (ADR-0041). None of them starts a
  stopped service.
- **Start is always "start the current container, then health-check it"** within its
  `start_period`, as a deployment probes. A failed check is reported and nothing rolls back.
  After a deploy while stopped, the current container is the newest target, created and never
  started.
- **The accepted catch:** a bad image shows only at Start, as a failed check or a crash loop,
  and nothing rolls back by itself. The operator rolls back and starts again.
- **CI** (ADR-0070): a deployment that kept a stopped service stopped ends `Live`. The status
  JSON gains an additive `skipped` array of service names, always present and empty when nothing
  was skipped. The deploy action, with `wait`, prints a notice naming them and exits 0.

### 4. Restart (OQ-49 points 4, 12)

- **Restart is in place:** the same generation and container are stopped (with the service's
  `stop_timeout`) and started again, then health-checked within `start_period`. A
  zero-downtime replacement of a running, unchanged service is not something hoster offers
  today, and it is not part of this decision: a deployment replaces a service only when it
  changes it (a new digest or changed configuration), without a gap when it is start-first
  (see the Correction below).
- **Requests in the gap get 503 with `Retry-After`**, like a stop-first gap (ADR-0048).
- **It is not a crash.** No reconciler restart record and no crash-loop count. The service's
  backoff and its monitor status are reset, as a (re)start resets them (ADR-0056).
- **A check that does not pass** within `start_period` is reported. Nothing is rolled back, and
  the running container is left to the monitor and the reconciler.
- **(default)** A failed check **ends the gap all the same**: the routes point at the container
  again, which may then answer 502. A 503 with `Retry-After` must not last indefinitely.
- **Dependents are not restarted**, as a dependency going down never stops its dependents
  (ADR-0056).
- Restart is refused for a stopped service; Start is the action for it.

### 5. Against a deployment (OQ-49 point 11)

- Stop, Start, Restart and volume delete (§7) are **refused with the stack-busy error while a
  deployment of the stack is active**.
- Each action holds the stack's slot while it runs, as a reconcile pass does. A deployment
  submitted meanwhile waits for it, as it waits for a reconcile pass (ADR-0040).

### 6. Status, events and mail (OQ-49 point 8)

- **"Stopped" is a neutral state of its own, not a problem.** The service shows "stopped", its
  stack "N stopped". Neither counts among the dashboard's problems.
- **Events** (amends ADR-0055). New kinds in the operator group, each naming the operator's
  login: `service_stopped` (naming the dependents it took along), `service_started` and
  `service_restarted` (each with its check's outcome, `warning` when it did not pass), and
  `volume_deleted` (§7, `warning`). The reminder below adds `service_still_stopped` (`warning`),
  recorded by the notifier, in the same group as the stop it reminds of.
- **Mail** (amends ADR-0058 §7 and §8):
  - Stop, start, restart and volume delete send **no mail**.
  - A crash-loop or unhealthy problem that was open for a service **closes silently at its
    stop**: no recovery mail, and no further 24 h problem reminder. This holds for each
    dependent the stop took along. A problem after Start is a new problem.
  - **One reminder mail** is sent when a service is still stopped 24 hours after its stop:
    once per stop, never repeated, cancelled by Start. A routed service left stopped after
    maintenance is otherwise an outage nobody is told about.
- **(default) The reminder's vehicle.** The notifier mails from events past its cursor
  (ADR-0058 §6). So when a mark is 24 hours old, the notifier records one
  `service_still_stopped` event and sets the mark's `reminded_at` in one transaction, then mails
  that event as it mails any other. The reminder is therefore also in the feed, and "sent once" is
  the persisted `reminded_at`. It is in a mailed set of its own: it is not a problem key, so it
  has no recovery and no 24 h repeat. It counts toward the cap of 20 mails an hour (ADR-0058 §8).
  A reminder whose delivery fails, or that falls beyond the hourly cap, is not retried: ADR-0058
  §8–§9 apply to it as to any mail, and the event stays in the feed. While notifications are off,
  nothing is recorded or marked, and when they are switched on, marks already older than
  24 hours are marked reminded without an event, as enabling sends no stale mail (ADR-0058 §6).
- **(default) One reminder per service**, keyed by (stack, service), each 24 hours after its own
  mark. A stop that took dependents along therefore reminds for each of them: the same minute,
  separate mails. A deploy while stopped does not restart the 24 hours.

### 7. Deleting a single kept volume (OQ-49 points 5, 14)

- The stack's danger zone gets a delete for **one kept volume at a time**, behind typing the
  volume's **podman name**, the name the UI shows (`hoster-shop-pgdata`). Removing a whole stack,
  with its "also delete these volumes" behind the stack name (ADR-0030), is unchanged.
- **Only a volume that neither the active revision nor the last committed deployment's revision
  declares** can be deleted: one "from an earlier revision". A volume the current stack file
  still mounts cannot be deleted from the UI.
- The volume must belong to the stack: declared by one of its revisions and labelled for it
  (ADR-0063), so a crafted name cannot delete another stack's or an unmanaged volume.
- **Never forced.** It is refused while a deployment of the stack is active (§5), and while
  podman reports the volume in use, naming the volume and the container. A stopped service's
  kept container (§1) that mounts it counts as in use.
- A volume that no longer exists is reported as already gone, not as an error.

### 8. Not in this decision

Pause and unpause; scaling a service to several replicas; stopping or starting a whole stack in
one action; scheduled stops; a CLI, API or webhook for any of these (they are CSRF-checked
actions of the admin UI only); automatic rollback when Start fails; deleting a volume the current
stack file mounts; a terminal in a stopped service (ADR-0076 §10).

## Alternatives considered

- **A stop that lasts only until the next deploy or the next hoster restart:** the deploy or the
  restart would bring back a service the operator stopped on purpose, in the middle of a
  maintenance.
- **A deploy that starts a stopped service, or one that skips it and forgets the target:** the
  first undoes the stop; the second loses the digest CI pushed.
- **(OP-1) Leaving the stopped service out of the plan, and making Start a deployment of its own
  with a remembered pending target:** a bad image would show in a deployment, but it needs a
  pending target per service, which `Plan` does not keep (ADR-0056), and a second way to deploy.
- **(OP-2) Removing the container at Stop and recreating it at Start:** Start would then be a
  create too, and the container's layer (uploaded files, ADR-0076 §8) would be lost.
- **Leaving dependents running:** they would fail or crash-loop against a dependency that the
  operator stopped on purpose.
- **(OP-3) No reminder at all,** or **a stopped routed service as a problem:** the first leaves a
  forgotten stop unnoticed; the second makes every planned stop an alert.
- **(OP-4) Starting the stopped dependencies too, or starting the service anyway:** the first
  undoes stops the operator made; the second breaks the invariant of §2.
- **(OP-5) Deploying the dependent and marking it stopped, or ignoring the edge** as for a
  never-run dependency: the first stops a service the operator did not stop; the second starts a
  service against a dependency that will not come.
- **(OP-6) Queueing the action behind the deployment, or letting Stop cancel it:** a button that
  acts minutes later surprises; cancelling a deployment is its own action (ADR-0040).
- **Restart as a zero-downtime replacement** (a new container of the same target started next to
  the old one, then swapped): not chosen; the owner chose Restart in place. hoster has no such
  replacement for an unchanged service today (see the Correction below).
- **(OP-7) Counting an operator restart like a crash, restarting the dependents, or marking the
  service stopped when its check fails:** the first pushes a service into crash loop by
  operator clicks; the second goes against ADR-0056; the third turns a failed check into a stop
  nobody asked for.
- **(OP-8) Reusing the gap's 503 with `Retry-After`, or dropping the routes:** a stop has no
  known end to announce, and without routes the host answers 404, as if it did not exist.
- **Deleting any volume, mounted ones included,** and **(OP-9) checking the active revision only
  and force-removing what still uses the volume:** after a failed or rejected deploy the active
  revision is not the one running, and a forced removal destroys data a container still uses.
- **(OP-10) No change to the status JSON, or a failing or distinct terminal state:** CI could
  not tell a skipped service from a deployed one, or a correct deployment would fail the job.

## Consequences

- **A deployment can now commit a container that never passed a check.** This is an exception to
  ADR-0017's start, health-check, swap sequence and to ADR-0048's commit of healthy services. It
  is confined to stopped services, whose routes already answer 503, and it is the accepted catch
  of §3.
- **ADR-0028's startup pass no longer starts every current container**: it skips stopped ones.
  A never-started, `Created` current container is normal for a stopped service.
- **ADR-0038's monitor no longer probes every live service**: it skips stopped ones, and Start
  and Restart reset its status to `Unknown` as a (re)start does.
- **ADR-0030's volume delete gains a second form** behind the podman name instead of the stack
  name.
- **ADR-0032 has a second kind of 503**: plain for a stopped service, with `Retry-After` for a
  gap, a Restart's included.
- **ADR-0056 gains the stop cascade and two refusals** (Start with a stopped dependency, and a
  revision with an edge to a stopped service).
- **ADR-0058 gains a silent close of a problem key, and a mail about a state that is not a
  problem**: the reminder is not tied to a problem key and needs its own mailed set in §7 and
  its own rule beside §8.
- **ADR-0055 and ADR-0070** gain the event kinds of §6 and the `skipped` array of §3. Neither
  needs a schema change for the events (`kind` is text); the mark needs its own table and a
  reversible migration.
- A routed service can now be down on purpose for a long time, with the reminder as its only
  alert.
- Stop and Restart end open terminals in the container with ADR-0076's `container stopped`
  reason, and their confirmations warn first.
- The backup guide's Postgres upgrade no longer loses writes after the dump, and no longer needs
  a shell on the host to delete the old volume.

## Correction (2026-12-19)

§4 and "Alternatives considered" first said that "the zero-downtime replacement already exists as
Redeploy" and, of Restart as a zero-downtime replacement, "that is Redeploy". That overstated
Redeploy. `Plan::with_presence` keeps a service whose digest and config hash are unchanged and
whose current container exists, so redeploying the same deployment replaces nothing. A new
container comes only with a deployment that changes the service (a new digest or changed
configuration), and that one replaces a start-first service without a gap. Both places now say
so. The decision is unchanged: Restart is in place, as the owner chose. The owner made that
choice with the original wording in front of them (OQ-49 point 4 repeats it), so the pull
request raises it with the owner.
