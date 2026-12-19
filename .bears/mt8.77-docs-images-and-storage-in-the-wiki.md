---
id: mt8.77
title: "Docs: images and storage in the wiki"
status: open
priority: P3
created: "2026-12-19T10:14:38.200428085Z"
updated: "2026-12-19T10:14:47.555024918Z"
tags:
  - docs
depends_on:
  - mt8.6e
  - mt8.eq
---

## Summary
Describe the "Images & storage" section in the user-facing wiki: what the four image states mean, that hoster keeps the current image and the last 3 successful ones per service for an offline rollback, that it removes only images it pulled (daily), what the UI lets you remove (ADR-0078: Remove on any unused image that is not kept; "Prune unused" also removes unused images hoster did not pull, so warn about images pulled by hand for later), and volume sizes on the stack overview. `site/content/wiki/overview.md` already mentions the pruning; extend it there or in the page that best fits, and link from the backup guide where it talks about kept volumes. `aphid build` in `site/` must pass.

## Acceptance Criteria
- [ ] Wiki describes the section and the four states
- [ ] Removal described as decided
- [ ] `aphid build` passes

## References
- `site/content/wiki/overview.md`, `site/content/wiki/backup.md`
- ADR-0041, ADR-0078