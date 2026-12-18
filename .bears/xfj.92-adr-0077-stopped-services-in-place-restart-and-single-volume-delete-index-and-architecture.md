---
id: xfj.92
title: "ADR-0077: stopped services, in-place restart and single volume delete; index and architecture"
status: open
priority: P1
created: "2026-12-18T23:05:44.960686590Z"
updated: "2026-12-18T23:05:44.960686590Z"
tags:
  - docs
depends_on:
  - xfj.rw
---

## Summary
Writes the owner's decisions down as one **Accepted** ADR, the next number after 0076 (0077 unless taken), and brings `docs/architecture.md` in line, so the code tasks have something to cite. No code.

## Do
- `docs/adr/0077-<slug>.md`, Status Accepted, dated with the owner's decisions (2026-12-18/19 and the date of `xfj.rw`). Decision sections, each short:
  1. **Stopped services.** A persisted stopped mark per service; the reconciler and the health monitor leave a stopped service alone; it survives a hoster restart and a reboot; only Start clears it; its routes answer 503 (as OP-8 was answered); whether the container is kept (OP-2).
  2. **Dependents.** Stop also stops and marks every service that depends on it, transitively (ADR-0056), dependents first; Start never starts dependents; Start with a stopped dependency (OP-4); a deploy that adds an edge onto a stopped service (OP-5).
  3. **Deploys.** A deployment deploys a stopped service and keeps it stopped, by the mechanism of OP-1; what Start then does; the deployment says the service was skipped as stopped; the same for webhook, poller, auto-update, redeploy and rollback (epic "Assumptions"); CI's status (OP-10).
  4. **Restart.** In place: same generation and container, stop then start, a 503 gap, then the service's check; counters, a failed check and dependents as OP-7 was answered; refused or queued against a deployment as OP-6.
  5. **Status, events, mail.** The stopped state in stack and service status (OP-3); the operator event kinds; what the notifier does (OP-3).
  6. **Volume delete.** One kept volume at a time, typed name, only volumes no revision in use declares (OP-9), never forced.
  7. **Not in this decision:** pause/unpause, scaling, stopping a whole stack in one action, a CLI or API for these, scheduled stops.
- Alternatives considered: at least a stop that lasts only until the next deploy, a zero-downtime restart (that is Redeploy), restarting dependents, deleting mounted volumes, removing the container on stop, and the rejected option of each open point.
- Update the **Status** lines (only those, per `docs/adr/README.md`) of the ADRs it amends: 0028 and 0030, and whichever of 0017, 0032, 0048, 0055, 0056, 0058, 0070, 0076 the answers touch.
- `docs/adr/README.md`: the index row for 0077, and the parenthetical notes on the amended rows, in the style of the existing rows.
- `docs/architecture.md`: a new subsection of §5 for stopped services, Start and Restart (what each does step by step, which slot it holds, what the reconciler and monitor skip), and the deploy table of §5.1 where a stopped service changes a state's work; §5.4 (crash recovery: the mark is in the store, so `recover()` skips it); §6.1/§6.4 (the stopped overlay and its 503); §8 (volume delete beside stack removal); §11 (the new event kinds and their producer).

## Acceptance
- [ ] ADR-0077 is Accepted, names every decision of the epic body and every answered open point, and lists the rejected alternatives
- [ ] The index row exists and amended ADRs carry a status note; no other text of an accepted ADR changed
- [ ] `docs/architecture.md` §5, §6, §8 and §11 describe the behaviour the code tasks implement, with no contradiction left in §5.1's table
- [ ] No code changed; `aphid build` is not affected (nothing under `site/`)

## References
- Epic `xfj` body; `xfj.rw` and its entry in `docs/open-questions.md`
- ADR-0028, ADR-0030, ADR-0056, ADR-0048, ADR-0017 (read each); ADR-0058 §7–§8, ADR-0070, ADR-0076 §5, ADR-0055, ADR-0032 only where an answer touches them
- `docs/architecture.md` §5.1, §5.4, §6.1, §6.4, §8, §11 (grep the headings; not the whole file)
- `docs/adr/0076-container-terminal-and-file-transfer.md` as the model for length and form