---
id: mt8.9t
title: "Orchestrator: image inventory with in use / kept / not kept / not hoster's, cached"
status: done
priority: P3
created: "2026-12-19T10:14:38.143554900Z"
updated: "2026-12-19T10:56:26.827794832Z"
tags:
  - runtime
depends_on:
  - mt8.9z
attempts: 1
---

## Summary
Join the runtime's disk usage with what hoster knows into one image inventory for the System page:

- **In use:** a container uses it. Name the stacks/services for managed containers (from `list_managed`); count others as "other containers".
- **Kept:** recorded in the `images` table and in some service's retention set. Name the services (and whether it is current or a rollback image).
- **Not kept:** recorded, in no retention set; the next GC pass removes it.
- **Not hoster's:** not recorded (pulled by hand, before the `images` table existed, or a dangling `<none>` image).

Reuse `Retention` from `src/orchestrator/gc.rs` (extend it to say *which* services keep a digest rather than adding a second notion of "kept"). Match images to records by repo digest (`repository@digest`).

Also give totals: bytes of images per state (counting shared layers once; say how in the doc comment), bytes of volumes, and the reclaimable total that "prune unused" would free.

Cache the result for 60 s (ADR-0078 §7), dropped after any removal, with the time it was read, so the page can say how old it is. A failed read is an error the page shows, not an empty list.

## Acceptance Criteria
- [x] One orchestrator method returns the inventory; the classification is unit-tested with the fake runtime for all four states, including an image both in use and kept, and a digest kept by two services
- [x] `Retention` stays the only definition of "kept"; GC behaviour unchanged (gc_tests pass)
- [x] Cache with a 60 s lifetime; concurrent callers share one `df`
- [x] No removal in this task

## References
- ADR-0078 §1 and §7, ADR-0041 (with its correction: the `images` table), ADR-0066 (cached reads, `—` for unknown)
- `src/orchestrator/gc.rs`, `src/orchestrator/gc_tests.rs`, `migrations/0007_images.up.sql`