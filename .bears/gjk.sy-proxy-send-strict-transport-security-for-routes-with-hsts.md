---
id: gjk.sy
title: "Proxy: send Strict-Transport-Security for routes with hsts"
status: done
priority: P2
created: "2026-12-16T08:45:30.999166Z"
updated: "2026-12-16T09:52:41.564988Z"
tags:
  - proxy
  - security
  - docs
depends_on:
  - gjk.9c
attempts: 1
---

## Summary

The proxy adds the header for a matched route that has `hsts`, on the app's responses and on hoster's own error pages, and the user guide describes the field.

## Do

- `src/proxy/router.rs`, `response_filter`: insert the header when the route has `hsts` and the app's response has no `Strict-Transport-Security` of its own.
- `ErrorPage` responses for a matched route carry it: the 503 of a stop-first gap (`request_filter`) and the 502/504 pages (`fail_to_proxy`, which has the route in its context). Not the 404 and 421 without a route.
- The `:80` service (`src/proxy/plain.rs`) does not send it: browsers ignore HSTS over plain HTTP (RFC 6797 §8.1). It shares `ErrorPage`, so keep the header out of the page's defaults.
- `site/content/wiki/stack-format.md` §2.3: a table row for `hsts`, and replace the paragraph that says hoster does not add the header. Cover: start with a short value, `"0s"` to undo it, the app's header wins, one value per host and what happens across stacks, no `includeSubDomains`/`preload`, and that a change redeploys the service.
- `docs/architecture.md`: `RouteEntry` in §6.1, and the response header next to §6.3.

## Acceptance

- [x] Tests over the proxy: header added; the app's own header kept, with no duplicate; `"0s"` gives `max-age=0`; no header without `hsts`
- [x] Tests: 503 and 502 of a route with `hsts` carry it; a 404 for an unmatched prefix and the `:80` redirect do not
- [x] The guide and architecture.md are updated and `aphid build` in `site/` passes

## References

- The ADR from `gjk.bm`; `docs/adr/0032-proxy-edge-behaviour.md`
- `docs/architecture.md` §6.1, §6.3, §7.2
- `site/content/wiki/stack-format.md` §2.3
