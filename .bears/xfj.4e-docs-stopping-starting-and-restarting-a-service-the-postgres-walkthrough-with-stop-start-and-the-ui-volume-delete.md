---
id: xfj.4e
title: "Docs: stopping, starting and restarting a service; the Postgres walkthrough with stop/start and the UI volume delete"
status: done
priority: P2
created: "2026-12-18T23:08:22.409315992Z"
updated: "2026-12-19T03:49:57.632371649Z"
tags:
  - docs
depends_on:
  - xfj.t2
  - xfj.xg
  - xfj.ss
  - xfj.vv
attempts: 1
---

## Summary
The user guides in `site/content/wiki/` describe the three features, and the Postgres major-upgrade walkthrough stops telling the operator that writes after the dump are lost and that the old volume needs `podman volume rm` on the host. No version bump, no release post, no changelog entry: those come with the next release (README "Cutting a release").

## Do
- `overview.md`, "The admin UI": a short section on service controls. What Stop does (the container stops and stays stopped until Start, across hoster restarts and reboots; its routes answer 503; services that depend on it stop too and are started one by one), what a deploy does meanwhile (deployed, kept stopped; the deployment page says so; CI stays green), what Start does (the newest target, then the health check; a new image is first tried here, and if it fails nothing rolls back by itself, so roll back to the earlier deployment and start again; Start is refused while a dependency is stopped), that these buttons are refused while a deployment runs, that a revision making a service depend on a stopped one is rejected, what Restart does (same container, a short 503, then the health check) and when Redeploy is the better choice (zero downtime). What is not there: pausing, stopping a whole stack.
- `backup.md`:
  - "Volumes": "stop the service first" now links to the new section and says how.
  - "Upgrading Postgres to a new major version": rewrite the steps around Stop and Start. Stop the app service (and so nothing writes) before the dump; keep `db` running for `pg_dump`; apply the new major on the new volume while the app is stopped (it is deployed and kept stopped); restore; Start the app. Remove the "Anything it writes after the dump is lost …" caveat and whatever else the stop makes untrue; keep the advice that is still true (`stop-first`, `stop_timeout`, `init`). Replace the `podman volume rm hoster-shop-pgdata` step with deleting the kept volume in the stack's danger zone, and say when the button is absent or refuses (the stack file still mounts it; a container still uses it).
  - Check the walkthrough against a real run if a podman host is at hand (`TEST_HOSTER_PODMAN=1` is not needed; this is a manual read-through of the steps against the UI), and say in the PR whether it was.
- `terminal.md`, "What ends a session": Stop and Restart from the UI end the sessions in that container (`container stopped`), and the confirmation warns first; a terminal cannot be opened in a stopped service. Update the `terminal_closed` reasons table only if a reason was added.
- `deploying-from-ci.md`: the status JSON's `skipped` array and the action's notice. `notifications.md`: stopping a service sends no mail and closes an open problem of it without a recovery mail; one reminder is mailed if it is still stopped after 24 hours, once, and none after Start (add it to the page's table of what is mailed). The overview section says the same in a sentence, and that the proxy's 503 for a stopped service carries no `Retry-After`. `stack-format.md` only if it describes `depends_on` behaviour that the stop cascade extends.
- Link the pages with `[[slug#anchor|text]]`; the events table of the event log, wherever the wiki lists kinds, gets the new ones.

## Acceptance
- [x] `aphid build` in `site/` passes (no broken `[[…]]` link)
- [x] The Postgres walkthrough no longer mentions lost writes or `podman volume rm`, and every step names a control that exists in the UI as built
- [x] Every behaviour stated matches ADR-0077; nothing documents an option the owner rejected
- [x] No file outside `site/content/wiki/` changes (no `Cargo.toml` version, no `site/content/blog/` post), except `spec.md`, included at the orchestrator's request (its Stack row and a behavioural guarantee)

## References
- ADR-0077 (all sections); ADR-0030; ADR-0076 §5
- `site/content/wiki/overview.md`, `backup.md` ("Volumes", "Upgrading Postgres to a new major version"), `terminal.md` ("What ends a session", "What is recorded"), `deploying-from-ci.md`, `notifications.md`
- `nqr.6u` (the task that wrote the walkthrough) for its style