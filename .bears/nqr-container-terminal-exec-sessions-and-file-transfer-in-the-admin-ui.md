---
id: nqr
title: "Container terminal: exec sessions and file transfer in the admin UI"
type: epic
status: done
priority: P1
created: "2026-12-18T10:02:32.898406785Z"
updated: "2026-12-18T22:27:25.724528960Z"
tags:
  - web
  - runtime
  - security
---

The operator needs a terminal inside a running container (psql, inspecting volumes, debugging) and a way to move files in and out, without any shell on the host. The motivating case is a Postgres 18 → 19 upgrade for one stack: `pg_dump` in the old db container, download, deploy the new major on a fresh volume, upload, `pg_restore`.

## Design

Draft **ADR-0076** (`docs/adr/0076-container-terminal-and-file-transfer.md`, status Proposed) and OQ-48. It is **not accepted yet**: the decision task waits on the two spikes and the owner's review.

In short: a WebSocket on the admin app, opened with a single-use ticket from a CSRF-checked POST and an exact `Origin`; exec with a TTY and stdin as the container's user; vendored xterm.js; at most 4 sessions, a 30-minute idle timeout on input and output; `terminal_opened`/`terminal_closed`/`file_*` events with no record of input or output; single-file download and upload through podman's archive API.

## Order

1. Spikes: TTY exec lifecycle in rootless podman, and xterm.js under hoster's CSP.
2. Owner accepts (or changes) ADR-0076; the ADR is finalised.
3. Runtime TTY exec and archive transfer; event kinds; proxy test.
4. Terminal manager and socket; terminal page; file transfer UI.
5. User guide, including the Postgres major-upgrade walkthrough.

## Done when

- From a running service's row on the stack overview (or a running container row of another generation there; there is no Containers page, ADR-0076 Correction), the operator opens a terminal into a running container, with resize, Ctrl-C and psql working.
- Closing the tab, a container stop or replace, the idle timeout, sign-out and a hoster stop each end the exec, and nothing is left running (tested against real podman where gated).
- Every session and transfer is in the event log with who, stack, service, generation, command, times and exit code.
- A multi-GiB file can be downloaded from and uploaded into a container.

Not included: anything on the host, session recording, reattach, terminals in stopped services (a follow-up), a file browser.