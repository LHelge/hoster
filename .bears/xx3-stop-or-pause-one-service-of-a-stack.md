---
id: xx3
title: Stop or pause one service of a stack
status: proposed
priority: P3
created: "2026-12-18T22:27:20.367096248Z"
updated: "2026-12-18T22:27:20.415742208Z"
tags:
  - orchestrator
  - ui
---

## Summary
hoster cannot stop or pause a single service. During a dump-and-restore database upgrade (`site/content/wiki/backup.md`) the app keeps writing after the dump is taken, so those writes are lost, and it sees an empty database until the restore ends. A way to stop the app service (or scale it to zero) for the duration would make such maintenance clean.

This is an architecture question (how a stopped service interacts with the reconciler, ADR-0028, and deploys), so it would start as an open question for the owner. Found while writing the terminal guide (epic `nqr`, task `nqr.6u`). Proposed, not planned.

## References
- ADR-0028, ADR-0017; `site/content/wiki/backup.md`