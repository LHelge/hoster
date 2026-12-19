---
id: 5w7
title: Stack removal's "also delete these volumes" does not check the volume's hoster.stack label
status: open
priority: P2
created: "2026-12-19T03:54:59.598473004Z"
updated: "2026-12-19T03:54:59.598473004Z"
tags:
  - orchestrator
  - runtime
---

## Summary
The single kept-volume delete (ADR-0077 §7, `src/orchestrator/volumes.rs`) refuses a volume that does not carry the stack's `hoster.stack` label. The older path that deletes a removed stack's volumes (`remove_volumes` / `remove_leftover_volumes`) deletes by name without that check. Found by the implementer of xfj.ss, which was told to leave that path unchanged.

## Do
- Decide whether the whole-stack path should refuse (or skip, with a message) a volume whose label names another stack or none, as the single delete does, and make the two paths agree.
- Consider recording these deletes with the `volume_deleted` event kind rather than `StackRemoved` (`OperatorEvents::volumes_deleted`).

## Acceptance
- [ ] A volume not labelled for the stack is not deleted by the whole-stack path, with a test
- [ ] ADR-0030's text and `docs/architecture.md` §8 agree with the behaviour

## References
- ADR-0030, ADR-0077 §7; `docs/architecture.md` §8
- `src/orchestrator/volumes.rs`, `VolumeSpec::labelled_for`