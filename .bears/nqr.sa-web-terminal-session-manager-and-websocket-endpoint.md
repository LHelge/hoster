---
id: nqr.sa
title: "Web: terminal session manager and WebSocket endpoint"
status: open
priority: P1
created: "2026-12-18T10:03:37.082289602Z"
updated: "2026-12-18T10:03:37.082289602Z"
tags:
  - web
  - security
depends_on:
  - nqr.b5
  - nqr.8w
  - nqr.6y
---

## Summary
The server side of a terminal: opening a session behind a CSRF-checked POST, the ticketed WebSocket, the bridge between socket and exec, limits, every way a session ends, and the audit events.

## Do
- `axum` `ws` feature into `[dependencies]` (`cargo add axum -F ws`).
- A `Terminals` manager (one per app, behind a narrow API): the open sessions, the in-memory ticket map (256-bit, one use, 30 s, bound to the session token hash), the 4-session cap, the 30 min idle timer on input and output with a warning 2 min before, a 60 s login-liveness check, and shutdown on the app's cancellation token (close 1001).
- `POST /stacks/{stack}/services/{service}/terminal`: resolve the container (labels; a generation picker value), argv (default shell probe, or a command line split into POSIX words), user. Return the ticket, or a clear error: not running, cap reached, unknown service.
- `GET /terminal/sessions/{ticket}/socket`: session, ticket and **exact `Origin`** checks (a 403 otherwise; extend `Auth::guard` with a WebSocket access kind rather than special-casing the handler). The frame protocol of ADR-0076 §2, 64 KiB input cap, pings every 30 s with a 90 s timeout, and backpressure through a bounded channel. Input refreshes the login's idle timer, throttled.
- End reasons and messages exactly as §5's table. `replaced by g<n>` when a newer generation of the service runs. Write `terminal_opened`/`terminal_closed` through `EventLog`.
- At startup, after the runtime is up: the runtime sweep, writing a `terminal_closed` (`hoster restarted`) per leftover.
- The open-session list on the System page with an End button (POST). The count of open terminals for the services a deploy will replace, for the apply preview and the deploy confirmation.

## Acceptance
- [ ] Tests with the fake runtime: ticket reuse, expiry, another session's ticket and a foreign or missing `Origin` are refused; the cap; idle timeout and warning; sign-out ends a session; container stop and replacement messages; app shutdown closes with 1001; events written with the right fields and no content
- [ ] No input or output bytes reach tracing, the log store or the event log (assert on a test subscriber)
- [ ] clippy clean

## References
- ADR-0076 §2–§7; ADR-0031; `docs/architecture.md` §14, §11
- `src/web/auth/mod.rs` (`Access`, guard), `src/web/mod.rs` (router, `closing_with`), `src/web/logs.rs` (a streaming handler)