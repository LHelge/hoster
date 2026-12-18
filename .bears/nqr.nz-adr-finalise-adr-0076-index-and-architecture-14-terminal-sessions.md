---
id: nqr.nz
title: "ADR: finalise ADR-0076, index and architecture §14 Terminal sessions"
status: done
priority: P1
created: "2026-12-18T10:03:02.163513331Z"
updated: "2026-12-18T18:22:13.877607425Z"
tags:
  - docs
depends_on:
  - nqr.th
attempts: 1
---

## Summary
Turn the draft into the accepted record, following the owner's decision in `nqr.th`, and describe the design in architecture.md for the implementation tasks.

## Do
- `docs/adr/0076-…`: status Accepted; apply the owner's changes. Replace "the spike finds…" passages with the spikes' results.
- Status notes on ADR-0021, ADR-0055 and ADR-0060 ("amended by 0076"). Add the index line in `docs/adr/README.md`.
- OQ-48 resolved → ADR-0076 (table row and entry).
- `docs/architecture.md`: a new `## 14. Terminal sessions` covering the session manager, ticket, frame protocol, end sequence, startup sweep, limits and events. Add rows to §9 (Admin → containers) and §2 (component overview).

## Acceptance
- [x] ADR accepted and indexed; amended ADRs carry a status note
- [x] architecture §14 written; OQ-48 resolved

## References
- `nqr.th`, draft ADR-0076, `docs/spikes/terminal-exec.md`, `docs/spikes/xterm-csp.md`
- `docs/adr/0075-opt-in-hsts-per-route.md` for the format