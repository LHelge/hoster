---
id: nqr.et
title: "Spike: vendored xterm.js under hoster's CSP"
status: open
priority: P1
created: "2026-12-18T10:02:50.570085014Z"
updated: "2026-12-18T10:02:50.570085014Z"
tags:
  - spike
  - web
---

## Summary
Check whether the current `@xterm/xterm` release and `@xterm/addon-fit` run under hoster's unchanged CSP (`style-src 'self'`, `script-src 'self'`, no inline). The answer is needed before ADR-0076 §9 is accepted.

## Do
- Take the prebuilt files from the npm tarballs (`npm pack` in the scratchpad, no install in the repo). Serve them from a throwaway page with hoster's exact CSP header (`src/web/mod.rs`, `CSP`).
- Try the DOM renderer and the canvas/WebGL addons. Record every CSP violation in the console. In particular: does xterm inject `<style>` elements, and can that be avoided by options?
- Check the theme can be set from JS options, using colours read from `hoster.css` custom properties.
- Note the file sizes, raw and gzip.

## Acceptance
- [ ] `docs/spikes/xterm-csp.md`: the version tried, violations found, the renderer that works, sizes
- [ ] If none works without `'unsafe-inline'`, the two options (per-page relaxation vs patched vendored file) are written up in OQ-48 for the owner

## References
- Draft ADR-0076 §9; ADR-0054 (CSP), ADR-0060 (own scripts), `assets/VENDORED.md`