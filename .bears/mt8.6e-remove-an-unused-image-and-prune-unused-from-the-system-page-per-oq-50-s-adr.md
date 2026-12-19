---
id: mt8.6e
title: Remove an unused image and "prune unused" from the System page (per OQ-50's ADR)
status: open
priority: P3
created: "2026-12-19T10:14:38.186771798Z"
updated: "2026-12-19T10:14:47.526377735Z"
tags:
  - web
  - runtime
depends_on:
  - mt8.2d
  - mt8.ca
---

## Summary
Add the design's removal controls to the "Images & storage" section, **as the ADR resolving OQ-50 decides**. Update this body once it is written. The recommendation, as a starting point:

- **"Prune unused"** runs one GC pass now (`Orchestrator::collect_garbage`), deferred like the daily pass while a deployment is active, and shows its report (removed, failed, deferred). The button names how many images and bytes it would free (the inventory's "not kept" total).
- **Remove** on a single "not hoster's" image that no container uses, after a confirmation that names it. Not forced: podman's `InUse` refusal is shown. Kept images have no remove.
- Each action is an operator event (ADR-0055, new kinds) with who did it and the bytes freed. The inventory cache is dropped after any removal.
- POSTs are CSRF-checked like the other System page actions.

## Acceptance Criteria
- [ ] Matches the ADR resolving OQ-50
- [ ] A kept image can never be removed from the UI (test)
- [ ] Refusals (deployment active, in use, not found) shown inline
- [ ] Event kinds added to the event log and the Events page filter
- [ ] Wiki updated (see the docs task)

## References
- ADR resolving OQ-50; ADR-0041, ADR-0055, ADR-0077 §7 (the volume delete flow to mirror)
- `src/orchestrator/gc.rs`, `src/web/system.rs`, `src/orchestrator/event_log.rs`