---
id: 7yy
title: "Flaky: requests_are_counted_in_the_route_statistics reads the in-flight gauge too early"
status: proposed
priority: P2
created: "2026-12-16T10:28:27.144011Z"
updated: "2026-12-16T10:28:27.197823Z"
tags:
  - test
  - proxy
---

## Summary

`proxy::tests::requests_are_counted_in_the_route_statistics` failed once in six repeated runs of the proxy tests (2026-12-16, Linux container): `h.traffic.in_flight().hosted()` was 1 instead of 0.

The test waits until all five requests are counted and then asserts at once that none is in flight. `TrackedRequest::finish` counts the request, but the in-flight gauge only falls when the `TrackedRequest` is dropped a moment later (`src/stats/traffic.rs`), so the test can look in between. hoster itself is correct.

## Do

- Wait for the gauge to reach 0 with a deadline, instead of asserting it once. Check whether other tests read `in_flight()` the same way.

## Acceptance

- [ ] The test passes in repeated parallel runs of the proxy tests
