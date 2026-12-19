---
id: tr7
title: "Flaky: proxy test a_stopped_route_sends_its_hsts_and_is_counted_and_logged sees one request in flight"
status: open
priority: P3
created: "2026-12-19T15:39:21.532602133Z"
updated: "2026-12-19T15:39:21.532602133Z"
tags:
  - proxy
  - test
---

## Summary
Seen in CI on 2026-12-19 (run 50499536710, a docs-only PR; passed on rerun). `src/proxy/tests.rs:1616` asserts `h.traffic.in_flight().hosted() == 0` after the 503 reply and the drained traffic row, and got 1: the in-flight count is apparently decremented after the client has the response (and after the request row is written), so the test races the proxy's end-of-request accounting.

Find where the in-flight guard is dropped for a stopped route (and for the other early-answer paths), and either wait in the test until in-flight reaches 0 (as `Drained::until` does for totals) or, if the counter is meant to be exact when the reply is sent, fix the ordering in the proxy.

## Acceptance Criteria
- [ ] Cause named (test-only race or proxy ordering)
- [ ] The test no longer fails under load (e.g. 200 runs with `cargo nextest run --stress` or a loop)

## References
- `src/proxy/tests.rs`, the proxy's traffic/in-flight accounting