---
id: nqr.t3
title: "Runtime: single-file download and upload through podman's archive API"
status: open
priority: P2
created: "2026-12-18T10:03:25.298400237Z"
updated: "2026-12-18T10:03:25.298400237Z"
tags:
  - runtime
depends_on:
  - nqr.nz
---

## Summary
Stream one regular file out of a running container, and put one file into it, through `GET`/`PUT /containers/{id}/archive`, without holding either in memory.

## Do
- Download: stream the tar, check it holds exactly one regular file (follow one symlink at the path through `HEAD …/archive` `linkTarget`, as ADR-0057 does), and yield its name, size and a byte stream. A directory or other type is a typed error.
- Upload: from a file on disk (the web layer spools it), build a one-entry tar stream and PUT it with `noOverwriteDirNonDir=true` and `copyUIDGID=true`, mode `0644`. Overwrite only when asked: check first with `HEAD`.
- Report whether a path is inside one of the container's volume mounts (from inspect `Mounts`), for the UI's hint.
- Reuse what `src/runtime/files.rs` already does for config files where it fits; keep the API narrow.

## Acceptance
- [ ] Unit tests for the tar handling; podman-gated tests: round trip of a file over 1 GiB (memory stays flat), into a volume and into the layer, ownership as the container user, refusal of a directory and of an existing file without overwrite
- [ ] clippy clean

## References
- ADR-0076 §8; ADR-0057 (archive uploads); `docs/architecture.md` §8 "Config files", §1.7, and the spike's archive notes
- `src/runtime/files.rs`, `src/runtime/files/`