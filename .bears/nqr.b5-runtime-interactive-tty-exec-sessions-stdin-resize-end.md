---
id: nqr.b5
title: "Runtime: interactive TTY exec sessions (stdin, resize, end)"
status: done
priority: P1
created: "2026-12-18T10:03:25.279992040Z"
updated: "2026-12-18T18:59:35.549830827Z"
tags:
  - runtime
depends_on:
  - nqr.nz
attempts: 1
---

## Summary
`ContainerRuntime` gains an interactive exec next to the check exec: a session with a TTY whose input and output hoster streams, which can be resized, and which hoster can end without leaving anything running.

## Do
- A narrow API on the trait, e.g. `open_terminal(container, TerminalSpec { argv, user, size })` -> `TerminalSession`, where the session exposes an output stream, an input sink, `resize(cols, rows)`, `end()`, and its exit (code or reason). Keep bollard and libpod details inside `src/runtime/`.
- `Env: TERM=xterm-256color`, `Tty`, `AttachStdin`, and the first size as `ConsoleSize: [rows, cols]` at create (`resize_exec` fails before start, architecture §1.10). Never `Privileged`.
- The `sh` probe of ADR-0076 §1: `["sh", "-c", "exit 0"]` as the session's user, no TTY or stdin, with a typed result (ok / no `sh` by §5.5's cannot-run detection / other failure with podman's message).
- `end()` follows ADR-0076 §5 "Ending the exec" and architecture §14 "How it ends": no hang-up step and no host `kill(-pgid)`; the foreground group first and the shell's group 0.5 s later, each by an in-container `["sh", "-c", "kill -HUP -<pgid>"]` exec as the session's user (pgids from `/proc` behind §5.5's pidfd guard; when `/proc/<tpgid>/status` cannot be read, skip the foreground step); success judged by exec inspect, `SIGKILL` the same way if still `Running` 2 s later. A container that is stopping or gone gets no signal; its stream just ends. Session removal through libpod (reuse the §5.5 remover).
- "Cannot run" and "container stopping" reported as in §5.5, reusing `ExecOutcome::finished`'s detection. When the stream ends, tell the command's exit from the container's end (exit 137 with the container not running, or 404).
- A sweep in two steps (for startup, architecture §14 "Startup sweep"): list the leftover ids, running TTY execs of managed containers (`ExecIDs` lists exited ones too: only `Running` with `ProcessConfig.tty`), then end only those ids as above, as the user exec inspect reports. The caller lists before the app accepts opens and ends in the background, since a session opened after the restart is in `ExecIDs` too.
- Fake runtime: a scriptable terminal session (echoes input, scripted exit, scripted container stop) and a scriptable `sh` probe.

## Acceptance
- [x] Unit tests with the fake; `TEST_HOSTER_PODMAN=1` tests: echo round trip, the first size from `ConsoleSize` and a resize visible via `stty size`, Ctrl-C, exit code, container stop ends the session, `end()` leaves no process for a root **and** a non-root user with an idle shell and with a foreground job, a `postgres` container without `init` is not crash-restarted when a session with `psql` in the foreground is ended (no "untracked child process" in its log), the probe refuses an image without `sh`, the sweep finds and ends a leftover session
- [x] `cargo clippy --all-targets -- -D warnings` clean

## References
- ADR-0076 §1, §5; ADR-0056
- `docs/architecture.md` §1.6, §1.10, §5.5, §14 (grep headings)
- `src/runtime/mod.rs`, `src/runtime/exec.rs`, `src/runtime/podman.rs`, `src/runtime/fake.rs`