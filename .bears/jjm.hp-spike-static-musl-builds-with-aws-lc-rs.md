---
id: jjm.hp
title: "Spike: static musl builds with aws-lc-rs"
status: done
priority: P2
created: "2026-12-15T09:29:08.759156Z"
updated: "2026-12-15T09:31:15.650987Z"
attempts: 1
---

Build aws-lc-rs for both musl release targets; record the binary size and build time against ring.

## Acceptance criteria
- [ ] aarch64 and x86_64 musl: static, runs, completes an X25519MLKEM768 handshake
- [ ] Figures recorded in the ADR

## References
ADR-0001, ADR-0037, ADR-0052