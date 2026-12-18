---
id: nqr.by
title: "Web: file download and upload for a container"
status: open
priority: P2
created: "2026-12-18T10:03:56.794698410Z"
updated: "2026-12-18T10:03:56.794698410Z"
tags:
  - web
depends_on:
  - nqr.t3
  - nqr.8w
  - nqr.sa
---

## Summary
Download a file from, and upload one into, a running container of a stack, from the terminal page and from a small page of its own, without JavaScript.

## Do
- `GET …/files/download?container=&path=`: stream with `Content-Disposition`, `application/octet-stream`; errors as a page (not a file, not running, not found). A download is a GET that reads, but it is audited: require a same-origin `Sec-Fetch-Site` when sent, as the guard does for POSTs.
- `POST …/files/upload` (multipart, CSRF): spool to a temp file under the state dir (cleaned up afterwards and at startup), 4 GiB `DefaultBodyLimit` on this route only, target directory, overwrite checkbox. The response says whether the path is in a volume or in the layer, which a redeploy discards.
- One transfer at a time per direction (the manager from `nqr.sa`, or its own small limit).
- `file_downloaded` / `file_uploaded` events.
- The form on the terminal page (`nqr.5v`) beside the terminal, and a standalone page linked from the Containers page.

## Acceptance
- [ ] Tests with the fake runtime: download headers and streaming, upload spool cleanup on success, failure and startup, the cap, overwrite refusal, events, CSRF/origin refusals
- [ ] Manual: a 2 GiB file down and up through the real proxy
- [ ] clippy clean

## References
- ADR-0076 §8; ADR-0031; `docs/architecture.md` §14
- `src/web/logs/download.rs` (a streamed download), `src/web/mod.rs` (`DefaultBodyLimit`)