---
id: gjk.9c
title: "Stack format: the route field hsts"
status: done
priority: P2
created: "2026-12-16T08:45:21.738548Z"
updated: "2026-12-16T09:39:47.553491Z"
tags:
  - stack
  - orchestrator
depends_on:
  - gjk.bm
attempts: 1
---

## Summary

Parse, validate and hash `hsts` on a route and carry it into the route table. The proxy starts using it in the next task.

## Do

- `src/stack/raw.rs`: `hsts` on `RawRoute`, next to `timeouts`. Use `optional_duration`, not `positive_duration`: zero is valid. Reject a value that is not whole seconds, since `max-age` has no fractions.
- `src/stack/mod.rs`: the value on `Route`, as a small type of its own that renders the header value (`max-age=31536000`) through a built-in trait.
- Same-stack conflict: two routes of one host, in the same or different services of the stack, with different set values are an error that names both values. Unset does not conflict; equal durations written differently (`"365d"`, `"8760h"`) do not either.
- `src/orchestrator/plan.rs`, `ConfigHash`: add the value to the route's JSON **only when set**, as `files` and `shm_size` do, so existing hashes stand.
- `src/routing/table.rs`: carry it on `RouteEntry` and compare it in `same_as`, so a change shows in the publish diff. The reserved admin route has none: the admin app sends its own (kyn.72).
- Regenerate `site/static/stack.schema.json`; the schema tests compare it with the code. The field's doc comment becomes its schema description.

## Acceptance

- [x] `"365d"` and `"0s"` parse; `"500ms"` and garbage are reported at the field's span
- [x] Conflicting values for one host in one stack are rejected, within a service and across services
- [x] A test shows that a stack without `hsts` keeps its previous config hash and that setting it changes the hash
- [x] The committed schema has the field and its tests pass

## References

- The ADR from `gjk.bm`; `docs/adr/0029-*.md` (config hash), `docs/adr/0012-*.md` (collisions)
- `docs/architecture.md` §6.1
