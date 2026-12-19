---
id: mt8.eq
title: "Stack overview: volume sizes on the Volumes card and the kept volumes"
status: done
priority: P3
created: "2026-12-19T10:14:38.172566326Z"
updated: "2026-12-19T11:32:56.978510536Z"
tags:
  - web
depends_on:
  - mt8.9t
attempts: 1
---

## Summary
Show each volume's size on the stack overview: the Volumes card and the kept volumes in the danger zone (`VolumeView` in `src/web/stacks/overview.rs`), so the operator sees what deleting a kept volume (ADR-0077 §7) frees. Sizes come from the cached inventory; unknown shows `—` (ADR-0066). Loaded so a slow `df` does not delay the overview (lazy fragment, or only the cached value with `—` until it is read).

## Acceptance Criteria
- [x] Sizes on both lists, `—` when unknown or not yet read
- [x] The overview never waits on `df`
- [x] Tests for a known, an unknown and a missing size

## References
- ADR-0078 §7, ADR-0030, ADR-0066, ADR-0077 §7
- `src/web/stacks/overview.rs`, `src/web/stacks/volumes.rs`