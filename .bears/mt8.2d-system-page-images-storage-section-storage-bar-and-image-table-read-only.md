---
id: mt8.2d
title: "System page: \"Images & storage\" section (storage bar and image table, read-only)"
status: done
priority: P3
created: "2026-12-19T10:14:38.158215768Z"
updated: "2026-12-19T11:15:16.978713003Z"
tags:
  - web
depends_on:
  - mt8.9t
attempts: 1
---

## Summary
Add the "Images & storage" section of `docs/design/System.dc.html` to the System page (`src/web/system.rs`), without the remove and prune buttons (those are `mt8.6e`), as ADR-0078 §1 and §7 decide:

- **Storage bar:** volumes, images and logs (the log store's size, already on the page via `LogFacts`) as parts of the filesystem holding podman's storage root (the sampler's `statvfs` figure, ADR-0066), with a legend and an `aria-label` as in the design. Leave out the design's "build cache": hoster does not build images (ADR-0003). Logs live in hoster's state dir, which may be on another filesystem; if so, show them beside the bar rather than in it.
- **Image table:** reference (tag, or `<none>`), state (in use by …, kept for rollback by …, not kept: removed at the next daily cleanup, not hoster's), size, pulled/created, short digest. Order: in use, kept, not kept, not hoster's; newest first within each.
- Loaded lazily with an htmx request when the page opens, so a slow `df` never delays the rest of the page; the read time shown, an error shown inline.

Follow the design system (ADR-0054): Catppuccin tokens, JetBrains Mono for machine-derived text, the unused tone from the design for "not kept"/"not hoster's". Add the section to the UI preview fixtures (`src/web/ui_preview.rs`).

## Acceptance Criteria
- [x] Section renders from the inventory; tests for the four states, an empty store and a failed read
- [x] Lazily loaded fragment route behind the same auth as the System page
- [x] UI preview shows the section with fixture data, light and dark
- [x] No remove or prune controls yet

## References
- `docs/design/System.dc.html` ("Images & storage")
- ADR-0078, ADR-0021, ADR-0054, ADR-0066, ADR-0067 (log store size)
- `src/web/system.rs`, `src/web/system/`, `src/web/ui_preview.rs`