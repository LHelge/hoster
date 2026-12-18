---
id: nqr.6u
title: "Docs: container terminal guide and a Postgres major-upgrade walkthrough"
status: done
priority: P2
created: "2026-12-18T10:04:03.008059084Z"
updated: "2026-12-18T22:09:47.078501089Z"
tags:
  - docs
depends_on:
  - nqr.5v
  - nqr.by
attempts: 1
---

## Summary
User-facing docs for the terminal and file transfer, plus the dump-and-restore procedure that motivated them.

## Do
- `site/content/wiki/terminal.md`: opening a terminal, choosing a generation, user and command; what ends a session (ADR-0076 §5 in plain words), the limits, detached children, long jobs (`-v`, or output to a file), what is and is not recorded, and why there is no host shell.
- Say that a terminal needs `sh` in the image: images without it (distroless, `scratch`) get no terminal, root or not, while file transfer still works (ADR-0076 §1).
- Recommend `init = true` (stack format, ADR-0059) for database services, and say why: ending a session while a job runs can orphan its children to PID 1, and a postmaster as PID 1 then crash-restarts (ADR-0076 §5).
- File transfer: download, upload, volume vs layer, and that an existing file is replaced only when overwrite is ticked.
- `site/content/wiki/backup.md`: replace "use the app's own dump tool" with the walkthrough. `pg_dump -Fc` in the old db container, download, deploy the new major on a new volume (stop-first; the old volume kept by ADR-0030), upload, `pg_restore`, check, and when to delete the old volume.
- Link it from where the site lists features; `aphid build` in `site/` passes.

## Acceptance
- [x] Pages written, linked with `[[slug]]`, and `aphid build` passes

## References
- ADR-0076; ADR-0030; ADR-0059 (`init`)
- `site/content/wiki/backup.md`, `site/content/wiki/stack-format.md`