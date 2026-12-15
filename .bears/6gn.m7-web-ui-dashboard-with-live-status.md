---
id: 6gn.m7
title: Web UI dashboard with live status
status: done
priority: P2
created: "2026-11-07T14:45:17.379437087Z"
updated: "2026-11-08T03:14:19.452309479Z"
tags:
  - web
  - observability
depends_on:
  - 6gn.8u
  - 6gn.5t
  - mdd.wf
  - 52q.md
attempts: 1
---

## Summary
The landing page: every stack/service with digest, health, last deploy, cert expiry; live-updating via HTMX SSE.

## Acceptance Criteria
- [ ] Dashboard renders server-side; partial updates on `ui_events`
- [ ] Warning badges: failing health, crash loop, cert expiring < 14 days, failed last deploy. This is the only alerting surface in v1 (ADR-0045)

## Testing
- Template and handler tests
- `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test` pass

## References
- spec.md §5.4
- ADR-0021