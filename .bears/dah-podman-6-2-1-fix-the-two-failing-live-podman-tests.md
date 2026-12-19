---
id: dah
title: "Podman 6.2.1: fix the two failing live podman tests"
status: done
priority: P3
created: "2026-12-19T12:19:26.140373710Z"
updated: "2026-12-19T14:07:25.245193157Z"
tags:
  - runtime
  - test
attempts: 1
---

## Summary
Found in epic mt8 (2026-12-19). Two `TEST_HOSTER_PODMAN=1` tests fail on rootless podman 6.2.1, also on `main` (996cedb), independent of mt8:

- `runtime::podman::tests::stats_and_storage_root_on_real_podman`: podman 6.2.1 answers stats for a stopped container with HTTP 409 "container is stopped"; the test expects the old HTTP 200 error body. Accept both (and check the runtime maps the 409 sensibly).
- `a_terminal_echoes_resizes_interrupts_and_exits_on_real_podman` (`src/web/.../terminal.rs:685`): assertion `left: 2, right: 1` on the echoed output. Investigate.

CI runs podman 5.4 (ADR-0057), so CI is green; this is about newer podman.

## Acceptance Criteria
- [x] Both pass on podman 6.2.1 and still pass on 5.4

## References
- ADR-0057, docs/architecture.md §1