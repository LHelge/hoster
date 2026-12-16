---
id: gjk
title: "HSTS per route: opt-in Strict-Transport-Security from the proxy"
type: epic
status: open
priority: P2
created: "2026-12-16T08:45:07.924461Z"
updated: "2026-12-16T08:45:07.924461Z"
tags:
  - proxy
  - stack
  - security
---

hoster serves every routed host over HTTPS only, but leaves `Strict-Transport-Security` to the app. That is no help for third-party images whose headers can't be changed. A route can opt in with `hsts = "365d"` and the proxy sends the header.

## Decided by the owner (2026-12-16)

The proxy sends HSTS for a route that asks for it. This replaces the "app's choice only" position of kyn.72 and the stack-format guide.

- `hsts` is an optional duration on `[[services.<name>.routes]]`, the `max-age`. Unset sends nothing, so nothing changes for existing stacks.
- `hsts = "0s"` is valid and sends `max-age=0`, which makes browsers forget the policy. Removing the field does not.
- The app wins: a `Strict-Transport-Security` header in its response is left as it is.
- `max-age` only. No `includeSubDomains` and no `preload`: they affect names beyond the route's host.
- hoster's own error pages for a matched route carry it too.

## Planning detail, to be recorded in the ADR

Browsers keep one policy per host, while routes of one host can have different prefixes. Two routes of the same host **in one stack** with different `hsts` values are a validation error; a route that leaves it unset does not conflict. Routes of the same host in **different stacks** are not compared: stacks are applied one at a time, so a cross-stack check would make the value impossible to change. There the browser keeps the value it saw last.

## Done when

- A route with `hsts` answers with the header, from the app and from hoster's error pages.
- Existing stacks keep their config hashes, so upgrading redeploys nothing.
- ADR, architecture, schema and stack-format guide describe it.

Not included: a hoster-wide default, arbitrary response headers, a field in the admin UI beyond the TOML editor.
