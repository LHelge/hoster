---
id: nqr.6y
title: "Proxy: pin WebSockets on the admin route over the Unix socket"
status: done
priority: P2
created: "2026-12-18T10:03:25.333618025Z"
updated: "2026-12-18T19:34:14.530807555Z"
tags:
  - proxy
  - test
depends_on:
  - nqr.nz
attempts: 1
---

## Summary
A proxy test that a WebSocket to the admin app on its Unix socket upgrades, carries frames both ways, and survives a silence longer than the proxy's default read timeout, as `admin_sse_streams_outlive_the_default_read_timeout` does for SSE.

## Do
- Extend the proxy test harness's admin app with a WebSocket echo handler (axum `ws`, already a dev-dependency).
- Test: upgrade, echo, a 1 s silence under a 300 ms default read timeout, echo again, then close. Also: when the admin app closes the socket, the client sees the close.
- If no behaviour change is needed, note in architecture §9.1 that terminals ride on `RESERVED_TIMEOUTS`.

## Acceptance
- [x] The test passes reliably (run 50 times locally); if it flakes with `early eof`, link Bears `8vv` instead of investigating

## References
- ADR-0076 §4; ADR-0033; `docs/architecture.md` §9.1
- `src/proxy/tests.rs` (`admin_sse_streams_outlive_the_default_read_timeout`, `websockets_pass_through`), `src/routing/table.rs` (`RESERVED_TIMEOUTS`)