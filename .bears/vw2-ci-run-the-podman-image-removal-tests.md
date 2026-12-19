---
id: vw2
title: "CI: run the podman image-removal tests"
status: done
priority: P3
created: "2026-12-19T12:19:26.185022999Z"
updated: "2026-12-19T14:02:55.941671966Z"
tags:
  - ci
  - runtime
attempts: 1
---

## Summary
Found in epic mt8 (2026-12-19). `runtime::podman::tests::removing_an_image_by_id_on_real_podman` (new in mt8.6e) and `removing_an_image_a_container_uses_is_in_use_on_real_podman` are not in the podman test list of `.github/workflows/ci.yml`. They guard two podman quirks `remove_image_by_id` works around (unforced removal by ID of a multi-name image is a 500; a bare 64-hex ID that names nothing is a 500, not 404). Add them, and `disk_usage_on_real_podman`.

## Acceptance Criteria
- [ ] The three tests run in CI against podman 5.4 and pass

## References
- `.github/workflows/ci.yml`, docs/architecture.md §1.11, §15.1