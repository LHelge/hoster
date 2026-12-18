---
id: nqr.8w
title: "Event log: terminal and file transfer event kinds"
status: done
priority: P2
created: "2026-12-18T10:03:25.317023792Z"
updated: "2026-12-18T19:23:20.848070022Z"
tags:
  - store
  - web
depends_on:
  - nqr.nz
attempts: 1
---

## Summary
Add `terminal_opened`, `terminal_closed`, `file_downloaded` and `file_uploaded` to the event log, in the operator group, with the messages ADR-0076 §7 specifies.

## Do
- `EventKind` variants, severities (closed is `warning` for `error` and `hoster restarted`), and typed constructors that take the GitHub login, stack, service, generation, argv, user, reason, exit code, duration, path and size, so callers cannot get the format wrong. The login is optional: the startup sweep's `terminal_closed` (`hoster restarted`) has none (ADR-0076 §5 "After a crash").
- Command redaction with the stack's secret values (4+ characters), reusing the §5.5 redactor.
- The Events page's `operator` filter group includes them. The notifier ignores them.
- No migration (kind is text); confirm with the store tests.

## Acceptance
- [x] Tests: message and meta for each kind, redaction, filter grouping, the notifier skips them
- [x] clippy clean

## References
- ADR-0076 §7; ADR-0055; ADR-0058
- `docs/architecture.md` §11
- `src/store/` (EventKind), `src/web/events.rs`, `src/notify/`