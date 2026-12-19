---
id: mt8.9z
title: "Runtime: read podman's disk usage (images, volumes) through bollard df"
status: done
priority: P3
created: "2026-12-19T10:14:38.127854755Z"
updated: "2026-12-19T10:43:43.077895901Z"
tags:
  - runtime
attempts: 1
---

## Summary
Add one call to `ContainerRuntime` (`src/runtime/mod.rs`) that returns what podman's store holds and how big it is, from the compat `GET /system/df` (bollard `Docker::df`):

- **Images:** id, repo tags, repo digests, size, shared size, created, and how many containers use it (any container, managed or not).
- **Volumes:** name, labels and size (`UsageData.Size`; podman may report `-1` when it is unknown, so keep that as unknown, not 0).

Return a typed snapshot (e.g. `DiskUsage { images: Vec<ImageUsage>, volumes: Vec<VolumeUsage> }`), not bollard's types. Implement it in the podman runtime and the fake (`src/runtime/fake.rs`): the fake derives images from what it pulled, plus setters for sizes and for images it did not pull.

`df` can take seconds on a large store; this call does no caching (the inventory task caches it).

## Acceptance Criteria
- [x] `ContainerRuntime` gains the call, documented like the others (what fails how)
- [x] Podman implementation, with sizes as bytes and unknown sizes kept as unknown
- [x] Fake implementation and setters for the tests of the following tasks
- [x] Live podman test (gated like the existing ones) that pulls an image, creates a volume and finds both with a size
- [x] Check what podman 5.4 (the minimum, ADR-0057) returns for volume sizes and note it in docs/architecture.md §1

## References
- ADR-0002 (bollard), ADR-0066 (storage root via `DockerRootDir`)
- docs/architecture.md §1 (verified against), §8 (podman conventions)
- `src/runtime/mod.rs`, `src/runtime/podman.rs`, `src/runtime/fake.rs`