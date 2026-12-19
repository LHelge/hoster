---
id: xku
title: "Stack page: other open tabs do not show a Stop, Start or Restart until reload"
status: proposed
priority: P3
created: "2026-12-19T03:54:59.675931768Z"
updated: "2026-12-19T03:54:59.726905010Z"
tags:
  - web
  - ui
---

## Summary
A service action's own answer swaps the services card, but the stack page's SSE stream does not re-render the card on `UiEvent::Service`, so another open tab shows the old state until reload (the dashboard does update). Found in xfj.t2.

## Do
- Re-render the services card (and the header's "N stopped" pill) from the stack page's stream on `UiEvent::Service`.
- While there: without JavaScript a Start or Restart outcome is not shown as a message after the 303 (only the event row carries it); the dashboard's "N stopped" counts stacks whose every service is stopped while the stacks list's filter takes any stack with a stopped service. Decide whether to align them.

## References
- ADR-0077 §6; `docs/architecture.md` §5.6 "In the admin UI"; `src/web/stacks/controls.rs`, `src/web/dashboard.rs`, `src/web/stacks/list.rs`