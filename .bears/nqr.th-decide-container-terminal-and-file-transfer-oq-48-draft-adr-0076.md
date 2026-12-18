---
id: nqr.th
title: "Decide: container terminal and file transfer (OQ-48, draft ADR-0076)"
status: open
priority: P1
created: "2026-12-18T10:02:56.302305276Z"
updated: "2026-12-18T10:02:56.302305276Z"
tags:
  - decision
  - web
  - security
depends_on:
  - nqr.pz
  - nqr.et
---

## Summary
The owner reviews draft ADR-0076 with the two spikes' results and accepts or changes it. The points that most need a decision are below.

## Points for the owner
- Transport and auth: WebSocket + single-use ticket from a POST + exact `Origin` (§2, §3).
- Exec user: the container's user by default, with an optional field. The fallback is root-only terminals if the spike finds a non-root exec cannot be ended (§5).
- Limits: 4 sessions, 30 min idle on input **and** output, no absolute cap beyond the login (§6).
- xterm.js vendored, and what to do if it needs injected styles (§9).
- File transfer in this epic: single files, 4 GiB upload cap, spooled in the state dir (§8).
- Out of scope list (§10), especially terminals in stopped services as a follow-up.

## Acceptance
- [ ] The owner has accepted or amended each point
- [ ] OQ-48 records the outcome and points to ADR-0076

## References
- `docs/adr/0076-container-terminal-and-file-transfer.md`, `docs/open-questions.md` OQ-48
- `docs/spikes/terminal-exec.md`, `docs/spikes/xterm-csp.md` (from `nqr.pz`, `nqr.et`)