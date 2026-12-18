---
id: nqr.pz
title: "Spike: TTY exec sessions in rootless podman (attach, resize, what ends them)"
status: done
priority: P1
created: "2026-12-18T10:02:50.550504513Z"
updated: "2026-12-18T14:38:34.412388133Z"
tags:
  - spike
  - runtime
attempts: 1
---

## Summary
Find out, against podman 6.1.x rootless under the shipped unit (`PrivateUsers=yes`), how a long-lived exec with `Tty: true` and `AttachStdin: true` behaves through bollard and the compat API. Draft ADR-0076 §5 depends on the answers.

## Do
- bollard `create_exec` with `Tty`, `AttachStdin/Stdout/Stderr`, `Env: ["TERM=xterm-256color"]` and an optional `User`; `start_exec` attached. Confirm input reaches the process, output is a raw stream (no multiplex header), and `resize_exec` works before and after start.
- Ctrl-C (`\x03`) interrupts a foreground `sleep` in bash/sh; psql's full-screen pager works.
- **What ends a running TTY exec when hoster closes stdin and then drops the attach connection**, for (a) container root, (b) a non-root user (postgres image, `User: postgres`). Watch exec inspect and `ps` in the container for 10 s.
- If (b) survives: does the in-container `kill -HUP -<pgid>` exec as the same user work, with the pgid read from `/proc/<host pid>/status` (`NSpid`/`NSpgid`)? Can hoster read that file under the unit?
- Does compat exec inspect report `ProcessConfig.tty`? Is it listed in container inspect `ExecIDs` while it runs (for the startup sweep)?
- Container stop and removal during a session: how the attached stream ends, and the exit code.
- Pingora: a WebSocket to an Axum handler on the admin route over the Unix socket works; a browser on an h2 connection to the admin host falls back to HTTP/1.1 for the socket (check with Chrome and Firefox).
- Podman's archive API on a running container: `GET`/`PUT /containers/{id}/archive` into a **volume mount path** and into the layer, `copyUIDGID=true` ownership, and a multi-GiB file streamed both ways.

## Acceptance
- [x] `docs/spikes/terminal-exec.md` records each answer with the commands used
- [x] architecture.md §1 gains a "1.x TTY exec and archive transfer" entry for the verified facts
- [x] If neither hang-up nor the in-container signal ends a non-root exec, OQ-48 and the decision task say so, for the owner (not needed: the hang-up never ends an exec, but the in-container signal does; the spike's top section lists what changes for ADR-0076)

## References
- Draft ADR-0076 §2, §4, §5, §8; ADR-0056
- `docs/architecture.md` §1.6, §5.5 (grep the headings)
- `src/runtime/exec.rs`, `src/runtime/podman.rs` (podman-gated `exec_*` tests as a template)
- Memory: the Pingora WebSocket upgrade race (`8vv`) can make a WebSocket proxy test flake; don't re-investigate it