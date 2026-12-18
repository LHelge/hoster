---
id: nqr.by
title: "Web: file download and upload for a container"
status: done
priority: P2
created: "2026-12-18T10:03:56.794698410Z"
updated: "2026-12-18T21:51:29.371901013Z"
tags:
  - web
depends_on:
  - nqr.t3
  - nqr.8w
  - nqr.sa
attempts: 1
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
- [x] Tests with the fake runtime: download headers and streaming, upload spool cleanup on success, failure and startup, the cap, overwrite refusal, events, CSRF/origin refusals
- [ ] Manual: a 2 GiB file down and up through the real proxy. Not done: it is left to the owner on a deployed hoster (a real hoster could not run here, since its reconciler would remove other `hoster-e2e-*` containers on this machine). What ran instead:
  - For real, without the proxy: the real admin router and `PodmanRuntime` over plain HTTP, with curl and a 2 GiB random file. Up in 10 s, into a volume; down in 4 s with an equal sha256; a second upload without overwrite answered 409 (after spooling it: the pre-spool check came later, see the tests); the spool peaked at one 2 GiB file and was empty afterwards; process RSS grew by 8 MiB; one `file_uploaded` and one `file_downloaded`, and none for two abandoned downloads.
  - Automated, the proxy alone: `proxy::tests::admin_file_transfers_stream_and_outlive_the_default_read_timeout` streams 256 MiB up and 256 MiB down through Pingora to an app on the admin route's Unix socket, each answered only after a silence longer than the proxy's default read timeout, with bounded memory. No body limit or timeout in the proxy got in the way.
- [x] clippy clean

## References
- ADR-0076 §8; ADR-0031; `docs/architecture.md` §14
- `src/web/logs/download.rs` (a streamed download), `src/web/mod.rs` (`DefaultBodyLimit`)