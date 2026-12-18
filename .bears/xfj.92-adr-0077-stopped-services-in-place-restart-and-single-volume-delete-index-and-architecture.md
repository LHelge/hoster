---
id: xfj.92
title: "ADR-0077: stopped services, in-place restart and single volume delete; index and architecture"
status: done
priority: P1
created: "2026-12-18T23:05:44.960686590Z"
updated: "2026-12-18T23:24:51.242296331Z"
tags:
  - docs
depends_on:
  - xfj.rw
attempts: 1
---

## Summary
Writes the owner's decisions down as one **Accepted** ADR, the next number after 0076 (0077 unless taken), and brings `docs/architecture.md` in line, so the code tasks have something to cite. Every point is decided: the epic body's "Decided" 1 to 15 and OQ-49 in `docs/open-questions.md` are the source. No code.

## Do
- `docs/adr/0077-<slug>.md`, Status Accepted, dated 2026-12-19, resolving OQ-49. Decision sections, each short (the numbers in brackets are the epic's "Decided" points):
  1. **Stopped services** [1, 7, 13]. A persisted stopped mark per service, with when and by whom. The reconciler and the health monitor leave a stopped service alone; it survives a hoster restart and a reboot; only Start clears it. Stop keeps the container, exited. Its routes answer a plain 503 without `Retry-After`.
  2. **Dependents** [3, 9, 10]. Stop also stops and marks every service that depends on it, transitively, dependents first. Start never starts dependents, and is refused while one of the service's own dependencies is stopped, naming it. A revision that makes a running or new service depend on a stopped one is rejected at apply and at `Validating` (a rollback included). Hence the invariant: every dependent of a stopped service is stopped.
  3. **Deploys** [2, 6, 15]. A stopped service stays in the plan: the deployment pulls its image, creates the new generation's container, never starts or probes it, commits it as current with the stack and removes the old container; it says the service was skipped as stopped. The same for webhook, poller, auto-update, manual deploy, redeploy and rollback. Start is "start the current container, then health-check"; a failed check is reported and nothing rolls back (the accepted catch: a bad image shows only at Start). CI: the deployment ends `Live`, the status JSON gains an additive `skipped` array, and the deploy action prints a notice and exits 0.
  4. **Restart** [4, 12]. In place: same generation and container, stop then start, 503 with `Retry-After` in the gap, then the service's check. No restart record and no crash-loop count; backoff and monitor status reset; a failed check is reported and the container left to the monitor and reconciler, with the gap ended; dependents are not restarted. Refused for a stopped service.
  5. **Against a deployment** [11]. Stop, Start, Restart and volume delete are refused while a deployment of the stack is active; a deployment submitted during the action waits for it.
  6. **Status, events, mail** [8]. The neutral stopped state of a service and of its stack; the operator event kinds; no mail for stop, start and restart; an open crash-loop or unhealthy problem of the service closes silently at the stop; one reminder mail when a service is still stopped 24 hours after its stop, once per stop, cancelled by Start. Write in the three details of the epic body's "Details the ADR task settles" (the `service_still_stopped` event as the reminder's vehicle, one reminder per service, the cap) unless the owner changed them.
  7. **Volume delete** [5, 14]. One kept volume at a time behind its typed podman name; only a volume that neither the active revision nor the last committed deployment's revision declares; never forced; refused while podman reports it in use.
  8. **Not in this decision:** pause/unpause, scaling, stopping a whole stack in one action, a CLI or API for these, scheduled stops, automatic rollback after a failed Start.
- Alternatives considered: the rejected option of each of OP-1 to OP-10 as OQ-49 lists them, and for the five earlier decisions at least: a stop that lasts only until the next deploy, a zero-downtime restart (that is Redeploy), leaving dependents running, and deleting volumes the stack still mounts.
- Consequences, at least: a deployment can now commit a container that never passed a check (an exception to ADR-0017's start, health-check, swap and to ADR-0048's commit); ADR-0028's startup pass no longer starts every current container; a mail about a state that is not a problem (ADR-0058 §7 and §8 gain a reminder that is not tied to a problem key).
- Update the **Status** lines (only those, per `docs/adr/README.md`) of the ADRs it amends: 0017, 0028, 0030, 0032, 0048, 0055, 0056, 0058, 0070.
- `docs/adr/README.md`: the index row for 0077, and the parenthetical notes on the amended rows, in the style of the existing rows.
- `docs/open-questions.md`: make OQ-49's pointer a link to the ADR file once it exists.
- `docs/architecture.md`: a new subsection of §5 for stopped services, Start and Restart (what each does step by step, which slot it holds, what the reconciler and monitor skip), and the deploy table of §5.1 where a stopped service changes a state's work (`Validating`, `Starting`, `HealthChecking`, `Replacing`, `Switching`, `Draining`, `CleaningUp`, `Aborting`); §5.4 (crash recovery: the mark is in the store, so `recover()` skips it; a never-started `Created` current container is normal for a stopped service); §6.1/§6.4 (the stopped overlay and its plain 503 next to the gap); §8 (volume delete beside stack removal); §11 (the new event kinds and their producers, the reminder event included).

## Acceptance
- [x] ADR-0077 is Accepted, states each of the epic's 15 decided points and the three settled details, and lists the rejected alternatives
- [x] The index row exists and the amended ADRs carry a status note; no other text of an accepted ADR changed
- [x] `docs/architecture.md` §5, §6, §8 and §11 describe the behaviour the code tasks implement, with no contradiction left in §5.1's table
- [x] OQ-49 links to the ADR
- [x] No code changed; nothing under `site/` changed

## References
- Epic `xfj` body ("Decided", "Details the ADR task settles", "Assumptions"); OQ-49 in `docs/open-questions.md` (read only that entry)
- ADR-0028, ADR-0030, ADR-0056, ADR-0048, ADR-0017 (read each); ADR-0058 §6–§8, ADR-0070, ADR-0055, ADR-0032, ADR-0076 §5 for the parts named above
- `docs/architecture.md` §5.1, §5.4, §6.1, §6.4, §8, §11 (grep the headings; not the whole file)
- `docs/adr/0076-container-terminal-and-file-transfer.md` as the model for length and form