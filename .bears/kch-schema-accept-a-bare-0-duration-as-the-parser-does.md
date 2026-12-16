---
id: kch
title: "Schema: accept a bare \"0\" duration as the parser does"
status: done
priority: P3
created: "2026-12-16T09:59:09.965856Z"
updated: "2026-12-16T10:14:44.051742Z"
tags:
  - stack
attempts: 1
---

## Summary

The stack parser accepts a bare `"0"` as a duration, but the pattern in `site/static/stack.schema.json` requires a unit. An editor using the schema therefore flags a value that hoster accepts. It concerns the duration fields where zero is valid: `hsts`, `drain_timeout` and `stop_timeout`.

Found while implementing `gjk.9c`; the mismatch is older than that task. The schema agreement test for `hsts` leaves `"0"` out, with a comment.

## Options

- Let the schema pattern accept a bare `0` (recommended: it changes nothing that is accepted today).
- Reject `"0"` in the parser. This would break stack files that use it.

## Acceptance

- [x] The parser and the schema agree on `"0"` for every duration field, with a test
