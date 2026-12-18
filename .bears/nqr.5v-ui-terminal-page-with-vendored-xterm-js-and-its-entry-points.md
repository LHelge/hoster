---
id: nqr.5v
title: "UI: terminal page with vendored xterm.js and its entry points"
status: done
priority: P1
created: "2026-12-18T10:03:56.775469567Z"
updated: "2026-12-18T21:15:34.050069925Z"
tags:
  - web
  - ui
depends_on:
  - nqr.sa
attempts: 1
---

## Summary
The browser half: vendor xterm.js with its fit and WebGL addons, write `assets/terminal.js`, add the terminal page and link it from the service rows and the Containers page.

## Do
- Vendor, unmodified, `@xterm/xterm` 6.0.0 (`lib/xterm.js`, `css/xterm.css`), `@xterm/addon-fit` 0.11.0 (`lib/addon-fit.js`) and `@xterm/addon-webgl` 0.19.0 (`lib/addon-webgl.js`) into `assets/` with licences and `assets/VENDORED.md` entries (versions and SHA-256 in `docs/spikes/xterm-csp.md`), served content-hashed (`src/web/assets.rs`) and loaded only on the terminal page.
- CSP (ADR-0076 §9): the terminal page alone gets `style-src 'self' 'unsafe-inline'`, every other directive unchanged; every other page keeps ADR-0054's policy.
- `assets/terminal.js` (ADR-0060 rules): opens the socket from the ticket, sends a `resize` as the first frame (it becomes the exec's `ConsoleSize`), then binary input and JSON resize (`ResizeObserver` + fit), handles `exit`/`closed`/`warning`. Renderer: the WebGL addon loaded before `open()` where `canvas.getContext('webgl2')` works; the DOM renderer without WebGL2 and on the addon's `onContextLoss` (dispose the addon). Theme from `hoster.css` custom properties (Mocha/Latte); `hoster.css` has no ANSI palette, so the 16 colours need their own custom properties or constants (Catppuccin's terminal palettes); a `matchMedia('(prefers-color-scheme: dark)')` listener sets the theme again on a scheme change. Await `document.fonts.load()` of JetBrains Mono before `open()` (WebGL measures its glyph atlas at open). Pure parts (message encoding and decoding, the theme map) exported and tested in `assets/terminal.test.mjs`, added to the CI `node --test` step.
- Page `/stacks/{stack}/services/{service}/terminal`: generation picker (current preselected), user and command fields, Open (POST, HTMX), the terminal area, a status line (container, generation, user, command, elapsed), and a `<noscript>` note. The open's refusals (no `sh` in the image, cap reached, not running) are shown as messages. After the session ends: the reason and a Reopen button.
- A "Terminal" action (Lucide `square-terminal`, add to the `Icon` enum) on each running service row of the stack overview and on the Containers page.
- Askama tests for the hooks; a manual check with psql, less and vi, and resize.

## Acceptance
- [x] `node --test` passes; the CSP test in `src/web/tests.rs` still passes for every other page, and a test pins the terminal page's relaxed `style-src`
- [x] Manual run against a real stack (the `run` skill): psql works full screen, Ctrl-C interrupts, resizing reflows, closing the tab ends the exec; with WebGL and with the DOM renderer (e.g. Chromium `--disable-3d-apis`), each rendering colours, cursor and spacing correctly under the relaxed policy (the spike ran the DOM renderer only under the strict one), with no CSP violation in the console and the socket allowed by `connect-src 'self'`
- [x] clippy clean

## References
- ADR-0076 §1, §2, §9; ADR-0053 (icons), ADR-0054 (design, CSP), ADR-0060
- `docs/architecture.md` §14 "The page", "Frames"
- `docs/spikes/xterm-csp.md`; `assets/editor.js` and `assets/copy.js` as models; `src/web/stacks/overview.rs`, `src/web/containers.rs`