---
id: pmp
title: Rollback to 0.14.0 leaves terminal and file-transfer events it cannot read
status: done
priority: P1
created: "2026-12-19T08:38:01.601244870Z"
updated: "2026-12-19T08:38:09.553222166Z"
tags:
  - bug
  - store
attempts: 1
---

The four event kinds of the container terminal epic (terminal_opened, terminal_closed, file_downloaded, file_uploaded; commit 69f3b4c, 'No migration: kind is text') are not removed by any down migration. 0.14.0 decodes events.kind into EventKind and fails on a kind it does not know, so after `hoster rollback` from 0.15.0 its Events page and dashboard feed fail as soon as one such event exists. 0014_stopped_services.down.sql already deletes its own five kinds for the same reason.

Fix: delete the four kinds in 0014_stopped_services.down.sql too (0014 is not in any release; sqlx checksums only the up script), and extend store::tests::undoing_a_populated_database_keeps_it_consistent.

References: ADR-0052, ADR-0076 §7, migrations/0010 (precedent).