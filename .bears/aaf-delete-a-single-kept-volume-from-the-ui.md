---
id: aaf
title: Delete a single kept volume from the UI
status: proposed
priority: P3
created: "2026-12-18T22:27:20.341645657Z"
updated: "2026-12-18T22:27:20.388875068Z"
tags:
  - web
  - ui
---

## Summary
A volume kept from an earlier revision (ADR-0030) can only be deleted from the UI together with the whole stack. After a Postgres major upgrade onto a new volume (the walkthrough in `site/content/wiki/backup.md`), removing the old one needs `podman volume rm` on the host as the hoster user. ADR-0030 describes deleting volumes in the UI with a typed-name confirmation; a per-volume delete in the stack's danger zone would close the gap.

Found while writing the terminal guide (epic `nqr`, task `nqr.6u`). Proposed, not planned: the owner decides whether it is worth doing.

## References
- ADR-0030; `templates/stack.html` (danger zone); `site/content/wiki/backup.md`