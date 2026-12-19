---
id: 4k9
title: "ADR-0078: record two refinements made while implementing mt8"
status: done
priority: P3
created: "2026-12-19T12:19:32.840519849Z"
updated: "2026-12-19T14:02:03.958273811Z"
tags:
  - docs
  - decision
---

## Summary
Found in epic mt8 (2026-12-19). Two places where the implementation reads ADR-0078 differently from its letter; the owner should confirm, and if so record them as a dated Correction (or amend before the ADR merges):

1. **Unrecorded but kept images are not removable.** ADR-0078 §1 makes "kept" require an `images` row; §3/§4 offer removal of every "not hoster's" image. The implementation also refuses (Remove, Prune, reclaimable total) an unrecorded image whose digest a retention set still names (e.g. a rollback image pulled before the `images` table existed), and shows it "kept by …", to keep §2's promise of an offline rollback. See docs/architecture.md §15.1.
2. **`system df` is read with a raw GET, not bollard `df`.** §7 says "bollard `df`"; bollard 0.22 decodes only API 1.52's layout, so podman's answer under the negotiated /v1.44 comes back empty (architecture §1.11). ADR-0002 allows the raw call.

## Acceptance Criteria
- [ ] Owner confirms or overrules 1; ADR-0078 says what was decided
- [ ] §7's wording no longer names bollard `df`

## References
- ADR-0078, ADR-0002, docs/architecture.md §1.11, §15.1