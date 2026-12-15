---
id: jjm.gy
title: Use aws-lc-rs as the TLS provider (ADR-0074)
status: done
priority: P2
created: "2026-12-15T09:29:08.784239Z"
updated: "2026-12-15T09:40:53.088107Z"
depends_on:
  - jjm.hp
attempts: 1
---

## Acceptance criteria
- [ ] ADR-0074 supersedes ADR-0037; index, architecture and code comments follow
- [ ] aws-lc-rs is the process default before anything can install ring
- [ ] Proxy tests: X25519MLKEM768 with a client that offers it, a classical group with one that does not
- [ ] The CI check guards the new rule; no direct use of ring and no lint exception left

## References
ADR-0014, ADR-0037; architecture §1.1, §1.2, §7.1