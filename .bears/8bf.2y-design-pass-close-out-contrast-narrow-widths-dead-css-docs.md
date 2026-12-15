---
id: 8bf.2y
title: "Design pass close-out: contrast, narrow widths, dead CSS, docs"
status: done
priority: P2
created: "2026-11-08T18:21:30.066090727Z"
updated: "2026-11-09T00:16:30.219693850Z"
tags:
  - web
  - ui
  - docs
depends_on:
  - 8bf.ad
  - 8bf.2e
  - 8bf.5k
  - 8bf.wa
  - 8bf.ca
  - 8bf.83
  - 8bf.dk
  - 8bf.45
  - 8bf.8g
  - 8bf.p8
  - 8bf.aj
attempts: 1
---

Final check across all pages before the epic PR.

- Run the app (`/run` skill or a local dev setup) and look at every page in **Mocha and Latte**, at 1440 px and at **375 px**: the sidebar stacks, wide tables scroll inside their card, no page-level horizontal scroll, primary actions at least 44 px.
- Contrast: check text, pills and muted text at 4.5:1 or more in both flavours (a script over the tokens is fine). Visible focus rings on every interactive element; icon-only buttons have `aria-label`s.
- Remove CSS rules no template uses any more, and leftover `badge-*` / `state-failed` usages.
- Check that the epic's "nothing lost" criterion holds: every link, form and endpoint the pre-epic UI had is reachable (compare with `git diff main -- templates/`).
- Update user-facing docs that describe the UI (`site/content/wiki/`, `spec.md`): the Containers page is gone, stack tabs, settings sections. Run `aphid build` in `site/`. Screenshots are optional.

References: ADR-0054, epic 8bf acceptance criteria, `assets/hoster.css`, `site/content/wiki/`.