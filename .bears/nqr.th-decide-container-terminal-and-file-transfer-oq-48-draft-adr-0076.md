---
id: nqr.th
title: "Decide: container terminal and file transfer (OQ-48, draft ADR-0076)"
status: done
priority: P1
created: "2026-12-18T10:02:56.302305276Z"
updated: "2026-12-18T18:14:47.115798083Z"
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
- From spike `nqr.pz` (details and recommendations: `docs/spikes/terminal-exec.md`, "Choices for the owner"):
  - §5 step 2 does not happen: neither closing stdin nor dropping the attach connection ends a TTY exec, for root or non-root. Every ending but the command's own exit needs a signal, so §5's three-step sequence must be rewritten.
  - How to end a session: one in-container `sh -c "kill -HUP -<pgid>"` exec as the container's user for everyone, or the host `kill(-pgid)` for root plus that exec for non-root. Either way success is judged by exec inspect, not the kill's exit code.
  - The PID-1 hazard: signalling a session whose foreground job is then re-parented to a postmaster running as PID 1 crash-restarts Postgres. Options: signal the foreground group first, recommend `init = true` in the guide, or both. Spike recommends both.
  - Non-root terminals in images without `sh`: the in-container signal cannot be delivered. Refuse them, or accept a leftover process that ends with the container.
  - §8: `PUT …/archive` silently replaces an existing file whatever the flags, so "overwrite only when ticked" needs hoster's own existence check (`HEAD` stat). The upload's podman leg sits under bollard's 120 s client timeout (read in bollard's source, not run).
  - §2/§5: `resize_exec` before start fails; the first size must come from `ConsoleSize` at create.

## Outcome (owner, 2026-12-18)
Draft ADR-0076 is accepted with these amendments, recorded in OQ-48; `nqr.nz` writes them into the ADR.
- Ending a session: one in-container `sh -c "kill -HUP -<pgid>"` exec as the session's user, for root and non-root; no host kill for terminals; no hang-up step.
- PID-1 hazard: both. Signal the foreground group first, then the shell's group 0.5 s later; the guide recommends `init = true` for database services.
- Images without `sh`: refuse every terminal (root and non-root), checked before a session opens. File transfer stays available.
- xterm.js: `style-src 'self' 'unsafe-inline'` on the terminal page only; vendored files unmodified.
- Renderer: WebGL (addon vendored) with the DOM renderer as fallback without WebGL2 and on context loss; `nqr.5v` verifies the DOM renderer under the relaxed policy.
- Accepted as drafted: transport and auth (§2, §3), exec user and limits (§1, §6), file transfer (§8), out of scope (§10).

## Acceptance
- [x] The owner has accepted or amended each point
- [x] OQ-48 records the outcome and points to ADR-0076

## References
- `docs/adr/0076-container-terminal-and-file-transfer.md`, `docs/open-questions.md` OQ-48
- `docs/spikes/terminal-exec.md`, `docs/spikes/xterm-csp.md` (from `nqr.pz`, `nqr.et`)