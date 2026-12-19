---
id: mt8
title: Images and storage on the System page
type: epic
status: open
priority: P3
created: "2026-11-08T18:22:30.041760937Z"
updated: "2026-12-19T10:14:47.568863658Z"
tags:
  - design-followup
  - runtime
  - web
---

The "Images & storage" section of `docs/design/System.dc.html`: a storage breakdown bar, a table of the images in podman's store with what uses or keeps each one, their sizes, removal of unused images, and volume sizes on the stack overview.

## Plan

1. `mt8.9z` Runtime: podman's disk usage through bollard `df`.
2. `mt8.9t` Orchestrator: the image inventory (in use / kept / not kept / not hoster's), cached 60 s, reusing GC's `Retention`.
3. `mt8.2d` System page section, read-only, loaded lazily.
4. `mt8.eq` Volume sizes on the stack overview.
5. `mt8.ca` Decision: what the UI may remove (OQ-50). Only `mt8.6e` waits for it.
6. `mt8.6e` Remove and "prune unused", as the ADR decides.
7. `mt8.77` Wiki.

Steps 1–4 are useful alone (a read-only release) if the decision takes a while.

## Why it wasn't in the design pass

It needs new runtime calls (`system df`, volume usage) and touches image garbage collection (ADR-0041 keeps the current and last 3 successful images per service, and removes only images hoster recorded pulling).

References: ADR-0002, ADR-0030, ADR-0041, ADR-0066, docs/open-questions.md OQ-50, `src/runtime/`, `src/orchestrator/gc.rs`, `src/web/system.rs`.