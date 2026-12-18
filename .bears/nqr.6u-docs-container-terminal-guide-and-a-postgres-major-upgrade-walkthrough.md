---
id: nqr.6u
title: "Docs: container terminal guide and a Postgres major-upgrade walkthrough"
status: open
priority: P2
created: "2026-12-18T10:04:03.008059084Z"
updated: "2026-12-18T10:04:03.008059084Z"
tags:
  - docs
depends_on:
  - nqr.5v
  - nqr.by
---

## Summary
User-facing docs for the terminal and file transfer, plus the dump-and-restore procedure that motivated them.

## Do
- `site/content/wiki/terminal.md`: opening a terminal, choosing a generation, user and command; what ends a session (ADR-0076 §5 in plain words), the limits, detached children, long jobs (`-v`, or output to a file), what is and is not recorded, and why there is no host shell.
- File transfer: download, upload, volume vs layer.
- `site/content/wiki/backup.md`: replace "use the app's own dump tool" with the walkthrough. `pg_dump -Fc` in the old db container, download, deploy the new major on a new volume (stop-first; the old volume kept by ADR-0030), upload, `pg_restore`, check, and when to delete the old volume.
- Link it from where the site lists features; `aphid build` in `site/` passes.

## Acceptance
- [ ] Pages written, linked with `[[slug]]`, and `aphid build` passes

## References
- ADR-0076; ADR-0030
- `site/content/wiki/backup.md`, `site/content/wiki/stack-format.md`