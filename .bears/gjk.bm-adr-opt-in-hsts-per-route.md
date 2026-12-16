---
id: gjk.bm
title: "ADR: opt-in HSTS per route"
status: done
priority: P2
created: "2026-12-16T08:45:14.034440Z"
updated: "2026-12-16T09:06:16.900301Z"
tags:
  - docs
  - proxy
attempts: 1
---

## Summary

Record the owner's decision of 2026-12-16 (the epic's body, `gjk`) as the next free ADR, 0075 at the time of planning. The decision is made; don't reopen it as an open question.

## Do

- Write `docs/adr/0075-opt-in-hsts-per-route.md` in the format of its neighbours: context, decision, alternatives, consequences.
- Decision: every point of the epic's two decision sections, including the same-stack conflict rule and why other stacks are not compared.
- Alternatives: on by default (browsers remember the policy after the header is gone, so an upgrade must not commit existing apps to it); a host-level table (matches how HSTS works, but is a new concept in the stack format); leaving it to the app (no help for third-party images); general response header rules (more than needed).
- Consequences: setting or changing `hsts` changes the service's config hash and so redeploys it, as `timeouts` does. Removing the field does not clear the policy in browsers; `"0s"` does. The header is sent only on a matched route, so a 404 for an unmatched prefix and a 421 have none.
- Add the line to `docs/adr/README.md`.

## Acceptance

- [x] The ADR covers every decided point and is in the index

## References

- `docs/adr/0010-prefix-preservation-and-forwarded-headers.md`, `docs/adr/0012-*.md`, `docs/adr/0032-proxy-edge-behaviour.md`
- `docs/adr/0073-p384-certificate-keys.md` for the format
