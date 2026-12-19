---
id: xfj.xg
title: "Web and CI: show services a deployment skipped as stopped (deployment page, apply preview, status endpoint)"
status: done
priority: P2
created: "2026-12-18T23:08:05.185135232Z"
updated: "2026-12-19T03:43:52.516250636Z"
tags:
  - web
  - ui
  - webhook
depends_on:
  - xfj.3q
  - xfj.t2
attempts: 1
---

## Summary
When a deployment deploys a stopped service without starting it, the operator and CI should see that, before and after: in the apply preview and deploy confirmation, on the deployment page, and in the status CI reads.

## Do
- **Deployment page** (`src/web/stacks/deployments.rs`, `templates/deployment.html`, `deployment_status.html`): a line per skipped service ("db: deployed, kept stopped. Start it to run sha256:…"), from what `xfj.3q` exposes, not by parsing event text; the service's plan step shows it as skipped rather than started and probed. The live status partial shows it while the deployment runs.
- **Apply preview and plan** (`src/web/stacks/apply.rs`, `templates/apply_preview.html`, `plan_step.html`, `update_preview.html`, `reresolve_preview.html`): a changed service that is stopped gets the note "stopped: deployed, not started"; the order lines leave it out of the start waves; a revision in which a running or new service would depend on a stopped one is a check error in the editor's check and the preview, with no Apply button (the orchestrator rejects it, `xfj.3q`; ADR-0077 §2). The manual deploy form, redeploy and rollback confirmations say which services are stopped and will stay so.
- **Stack overview:** when a stopped service's pointer is newer than what last ran, the row says so ("g9 deployed while stopped, never started"), since the current container is then a `Created` one.
- **CI status** (ADR-0070, `src/web/webhook.rs`): per ADR-0077 §3 the state stays `Live`, and the JSON gains `skipped`, an array of service names, always present and usually empty (additive; nothing else changes). `actions/deploy` prints a notice naming them when `wait` is on and still exits 0. Update the action's README section and its tests if it has any.

## Acceptance
- [x] Web tests: the deployment page and its status partial name a skipped service; the apply, update and re-resolve previews note a stopped changed service, and show the dependency-on-a-stopped-service error without an Apply button; redeploy and rollback confirmations name stopped services
- [x] Webhook tests (`src/web/webhook/tests.rs`): the status JSON of a deployment that skipped a service is `Live` with the service in `skipped`, has an empty `skipped` otherwise, and is unchanged in every other respect for deployments that skipped nothing; a foreign run still gets the one 404
- [x] The deploy action handles a response with and without the new field (an older hoster)
- [x] `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test` pass

## References
- ADR-0077 §2, §3; ADR-0070; ADR-0049; ADR-0042
- `docs/architecture.md` §5.1
- `src/web/stacks/deployments.rs`, `src/web/stacks/apply.rs`, `src/web/stacks/updates.rs`, `src/web/webhook.rs`, `src/web/webhook/tests.rs`, `templates/deployment.html`, `templates/apply_preview.html`, `actions/deploy/`