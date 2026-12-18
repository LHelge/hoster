---
id: nqr.5v
title: "UI: terminal page with vendored xterm.js and its entry points"
status: open
priority: P1
created: "2026-12-18T10:03:56.775469567Z"
updated: "2026-12-18T10:03:56.775469567Z"
tags:
  - web
  - ui
depends_on:
  - nqr.sa
---

## Summary
The browser half: vendor xterm.js and the fit addon, write `assets/terminal.js`, add the terminal page and link it from the service rows and the Containers page.

## Do
- Vendor the files `nqr.et` chose into `assets/` with licences and `assets/VENDORED.md` entries, served content-hashed (`src/web/assets.rs`) and loaded only on the terminal page. Apply the CSP outcome the owner accepted.
- `assets/terminal.js` (ADR-0060 rules): opens the socket from the ticket, sends binary input and JSON resize (`ResizeObserver` + fit), handles `exit`/`closed`/`warning`, themes from `hoster.css` custom properties (Mocha/Latte). Pure parts (message encoding and decoding, the theme map) exported and tested in `assets/terminal.test.mjs`, added to the CI `node --test` step.
- Page `/stacks/{stack}/services/{service}/terminal`: generation picker (current preselected), user and command fields, Open (POST, HTMX), the terminal area, a status line (container, generation, user, command, elapsed), and a `<noscript>` note. After the session ends: the reason and a Reopen button.
- A "Terminal" action (Lucide `square-terminal`, add to the `Icon` enum) on each running service row of the stack overview and on the Containers page.
- Askama tests for the hooks; a manual check with psql, less and vi, and resize.

## Acceptance
- [ ] `node --test` passes; CSP test in `src/web/tests.rs` still passes for the new page
- [ ] Manual run against a real stack (the `run` skill): psql works full screen, Ctrl-C interrupts, resizing reflows, closing the tab ends the exec
- [ ] clippy clean

## References
- ADR-0076 §1, §9; ADR-0053 (icons), ADR-0054 (design, CSP), ADR-0060
- `docs/spikes/xterm-csp.md`; `assets/editor.js` and `assets/copy.js` as models; `src/web/stacks/overview.rs`, `src/web/containers.rs`