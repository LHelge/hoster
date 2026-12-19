---
id: u2y
title: Replace a running, unchanged service with a new container without downtime
status: proposed
priority: P3
created: "2026-12-19T03:54:59.640786323Z"
updated: "2026-12-19T03:54:59.706267081Z"
tags:
  - orchestrator
  - web
---

## Summary
ADR-0077 made Restart in place (a short gap). Its first text said the zero-downtime replacement "already exists as Redeploy", which was wrong (ADR-0077, Correction 2026-12-19): a redeploy keeps a service whose digest and config are unchanged. hoster has no action that replaces a healthy, unchanged service with a fresh container of the same target without a gap (start-first: new container, health check, swap, drain).

## Do
- Decide whether such an action is wanted (a "Recreate" beside Restart, or a force option on Redeploy), and for which strategies; it is an architecture choice for the owner.

## References
- ADR-0077 §4 and its Correction; ADR-0048; `src/orchestrator/plan.rs` (`Plan::with_presence`)