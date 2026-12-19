---
id: p48
title: "Docs: architecture §4 says the reconciler recreates missing containers, but it only warns"
status: open
priority: P3
created: "2026-12-19T03:54:59.555433715Z"
updated: "2026-12-19T03:54:59.555433715Z"
tags:
  - docs
---

## Summary
`docs/architecture.md` §4 startup step 5 says the reconciler "start[s] or recreate[s] missing ones". The code (`src/orchestrator/reconcile.rs`, `warn_missing`) only warns and asks for a redeploy. Found while writing ADR-0077 (xfj.92); it predates that epic.

## Do
- Make §4 step 5 say what the reconciler does with a current pointer whose container is missing.

## Acceptance
- [ ] §4 matches `reconcile.rs`

## References
- `docs/architecture.md` §4; ADR-0028; `src/orchestrator/reconcile.rs`