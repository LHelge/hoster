---
id: xfj.fv
title: "Routing and proxy: a stopped service's routes answer 503"
status: done
priority: P1
created: "2026-12-18T23:06:09.765882903Z"
updated: "2026-12-18T23:51:28.767167408Z"
tags:
  - proxy
  - routing
depends_on:
  - xfj.92
attempts: 1
---

## Summary
The route table can say that a service is stopped, and the proxy answers its routes with 503 for as long as that lasts. Today the only unavailable state is the stop-first gap, which always sends `Retry-After` and is meant to end within seconds. Nothing sets the new state yet; the orchestrator task does.

## Do
- `src/routing/`: a stopped state next to `ServiceState::Gap`, built into the table as an unavailable target. Per ADR-0077 §1 it is a plain 503 **without** `Retry-After` (a stop has no known end), while the gap keeps its `Retry-After` (a restart's gap too, ADR-0077 §4); shape `Target::Unavailable` to carry both rather than adding a second error path. The collision check and the admin route are unaffected: a stopped service still owns its (host, prefix).
- `src/proxy/router.rs`: the 503 page for it (`ErrorPage`), with the route's HSTS as on hoster's other error pages for a route (ADR-0075), and the request counted and logged as any 503 that hoster answers itself (route statistics, access row, ADR-0062/0067). WebSocket upgrades to a stopped route get the same 503.
- A stopped service has no upstream to drain or count in-flight against; check that the in-flight gauge and `old_upstreams`-style readers do not assume a `Loopback` target for every committed route.

## Acceptance
- [x] Routing tests: a stopped service's routes build to the unavailable target; another service of the same stack keeps its upstream; the table's equality/version behaviour holds when a service goes stopped and back
- [x] Proxy tests (the harness in `src/proxy/tests.rs`, next to `a_service_in_its_gap_answers_503_with_retry_after`): a stopped route answers 503 with the body of the gap page and no `Retry-After` header, and a route in its gap still sends one; HSTS is sent when the route has it; the request appears in the route statistics and the access log row with status 503
- [x] `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test` pass

## References
- ADR-0077 §1; ADR-0032, ADR-0048 (the gap's 503), ADR-0075
- `docs/architecture.md` §6.1, §6.4 (grep the headings)
- `src/routing/table.rs` (`Target`, `RouteTable::build`), `src/routing/mod.rs` (`ServiceState`, `DesiredState`), `src/proxy/router.rs` (`ErrorPage::unavailable`), `src/proxy/tests.rs`