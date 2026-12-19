---
id: mt8.6e
title: Remove an unused image and "Prune unused" from the System page (ADR-0078)
status: done
priority: P3
created: "2026-12-19T10:14:38.186771798Z"
updated: "2026-12-19T12:06:50.076839454Z"
tags:
  - web
  - runtime
depends_on:
  - mt8.2d
  - mt8.ca
attempts: 1
---

## Summary
Add the design's removal controls to the "Images & storage" section, as ADR-0078 §2–§6 decides:

- **Remove** on each image that is neither kept nor in use (states "not kept" and "not hoster's"). A confirmation names the image. Not forced: podman's `InUse` refusal is shown. A recorded image removed this way is forgotten in the `images` table, as GC does.
- **"Prune unused"**: one confirmation listing every image it will remove and the total size, then (1) one GC pass now (`Orchestrator::collect_garbage`), then (2) every image hoster did not pull that no container uses, unforced. Deferred like GC while a deployment is active; the page says so. Shows what was removed, what failed and what was deferred. The button names the count and bytes (from the inventory).
- Kept and in-use images have no Remove, and the server refuses them too (never trust the form).
- The daily GC pass is unchanged: it still removes only recorded images.
- Each Remove and each Prune is an operator event (ADR-0055, new kinds; no stack) with who, the images removed, the bytes freed and failures. The inventory cache is dropped after any removal.
- POSTs are CSRF-checked like the other System page actions.

## Acceptance Criteria
- [x] A kept or in-use image can never be removed from the UI, even by a crafted POST (test)
- [x] Prune removes not-kept recorded images and unused images hoster did not pull, and nothing else (test with the fake runtime covering all four states)
- [x] Refusals (deployment active, in use, not found) shown inline
- [x] Event kinds added to the event log and the Events page filter
- [x] The daily GC pass still ignores unrecorded images (gc_tests unchanged)

## References
- ADR-0078, ADR-0041, ADR-0055, ADR-0077 §7 (the volume delete flow to mirror)
- `src/orchestrator/gc.rs`, `src/web/system.rs`, `src/orchestrator/event_log.rs`