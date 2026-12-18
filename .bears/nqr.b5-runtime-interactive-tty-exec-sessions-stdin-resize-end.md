---
id: nqr.b5
title: "Runtime: interactive TTY exec sessions (stdin, resize, end)"
status: open
priority: P1
created: "2026-12-18T10:03:25.279992040Z"
updated: "2026-12-18T10:03:25.279992040Z"
tags:
  - runtime
depends_on:
  - nqr.nz
---

## Summary
`ContainerRuntime` gains an interactive exec next to the check exec: a session with a TTY whose input and output hoster streams, which can be resized, and which hoster can end without leaving anything running.

## Do
- A narrow API on the trait, e.g. `open_terminal(container, TerminalSpec { argv, user }) -> TerminalSession`, where the session exposes an output stream, an input sink, `resize(cols, rows)`, `end()`, and its exit (code or reason). Keep bollard and libpod details inside `src/runtime/`.
- `Env: TERM=xterm-256color`, `Tty`, `AttachStdin`. Never `Privileged`.
- `end()` follows ADR-0076 §5 as finalised: stdin closed, attach dropped, the inspect check after 2 s, then the §5.5 pidfd kill or the spike's in-container fallback. Session removal through libpod (reuse the §5.5 remover).
- "Cannot run" and "container stopping" reported as in §5.5, reusing `ExecOutcome::finished`'s detection.
- A sweep that lists running TTY execs of managed containers and ends them (for startup).
- Fake runtime: a scriptable terminal session (echoes input, scripted exit, scripted container stop).

## Acceptance
- [ ] Unit tests with the fake; `TEST_HOSTER_PODMAN=1` tests: echo round trip, resize visible via `stty size`, Ctrl-C, exit code, container stop ends the session, `end()` leaves no process for a root **and** a non-root user, the sweep finds and ends a leftover session
- [ ] `cargo clippy --all-targets -- -D warnings` clean

## References
- ADR-0076 §1, §5; ADR-0056
- `docs/architecture.md` §1.6, §5.5, §14 (grep headings)
- `src/runtime/mod.rs`, `src/runtime/exec.rs`, `src/runtime/podman.rs`, `src/runtime/fake.rs`