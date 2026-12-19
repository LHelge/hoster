---
id: mt8.ca
title: "Decide: removing images from the admin UI (OQ-50)"
status: open
priority: P3
created: "2026-12-19T10:14:02.795689638Z"
updated: "2026-12-19T10:14:02.795689638Z"
tags:
  - decision
---

## Summary
The System page's image list (epic mt8) shows four states per image: in use, kept for rollback, recorded but not kept (the next GC pass removes it) and not hoster's (never recorded, so GC never removes it). No ADR says which of these the UI may remove. See docs/open-questions.md OQ-50 for the questions (images hoster did not pull, kept images, what "prune unused" does, events, how sizes are read) and the recommendation (single confirmed removal of unused images hoster did not pull, never kept ones; "prune unused" = one GC pass now; operator events; sizes loaded lazily and cached 60 s).

The read-only listing tasks of mt8 do not wait for this; only the removal task does.

## Acceptance Criteria
- [ ] Owner decides; ADR written and indexed in docs/adr/README.md; ADR-0041 and ADR-0055 amended as decided
- [ ] OQ-50 marked resolved with a pointer to the ADR
- [ ] The removal task of mt8 updated to match the decision

## References
- docs/open-questions.md OQ-50
- ADR-0041, ADR-0055, ADR-0077 (the volume delete is the closest precedent)