---
id: xfj.t2
title: "UI: Stop, Start and Restart on the stack overview, and the stopped state everywhere a service is shown"
status: done
priority: P1
created: "2026-12-18T23:08:05.169378894Z"
updated: "2026-12-19T03:04:13.771693357Z"
tags:
  - web
  - ui
depends_on:
  - xfj.9v
  - xfj.yr
attempts: 1
---

## Summary
The operator's side of the three service actions: buttons on each service row of the stack overview, a confirmation that says what will happen, and a stopped state that every page showing a service or a stack understands.

## Do
- Routes in `src/web/mod.rs`, CSRF-checked POSTs like `Stacks::deploy`: `/stacks/{name}/services/{service}/stop`, `/start`, `/restart`, calling the orchestrator through `orchestrator.by(&operator)` (extend the web layer's stack trait in `src/web/stacks.rs` and its test double).
- `templates/stack.html`, the services table's `row-actions` cell: Stop and Restart for a running service, Start for a stopped one, none for a service that never deployed. Icons through the `Icon` enum (ADR-0053), named by meaning. They work without JavaScript and, with HTMX, replace the services card and show the result in an `aria-live` region, as the deploy form does.
- **Confirmation** before Stop and Restart (the pattern of `templates/secret_confirm.html`/`secret_delete_confirm.html`, not a JS `confirm`): Stop names the dependents that stop with it ("Stopping db also stops api and worker. They stay stopped until you start each of them.") and says its routes answer 503 until Start; Restart says the service is down for a moment; both carry `Terminals::note(stack, &services)` when terminals are open there (ADR-0076 §5). Start needs no confirmation; when one of the service's dependencies is stopped, the Start button is shown disabled with the reason, and a POST all the same renders the refusal ("db is stopped; start it first", ADR-0077 §2). Start reports its check like Restart does.
- **State:** the service row shows "stopped" with who and when in the detail, its dependents likewise, no health or "waiting for" text, and the terminal link absent (the container does not run; files stay if `transfer` works on a stopped container today, unchanged otherwise). The stack header, the stacks list (`src/web/stacks/list.rs`, its filters), the dashboard's stack rows and problem list (`src/web/dashboard.rs`) show a stack with stopped services in its own neutral "N stopped" state (ADR-0077 §6): not a problem, not in the dashboard's problem list or its counts, and never hiding a real problem of another service of the stack. Tones through `Tone` in `src/web/ui.rs`; add the states to `src/web/ui_preview.rs` if that page lists service states.
- The overview's SSE stream and the usage cells keep working when a service goes stopped and back (a stopped service has no usage sample: `—`).
- The restart outcome (passed, or did not pass with the reason) and the busy refusal render as messages, mapped from the typed errors in `src/web/stacks.rs`.
- The event rows for the new kinds, the reminder's `service_still_stopped` included, read well on the Events page and the stack's feed (`templates/event_row.html`, `src/web/events.rs`).

## Acceptance
- [x] Web tests (`src/web/stacks/tests.rs`, `src/web/dashboard/tests.rs`): each POST refuses a missing CSRF token and an unknown service; the confirmation names the dependents and the open terminals; the buttons shown match the state (running, stopped, stopped with a stopped dependency, never deployed, stack busy); a stack with a stopped service and a crash-looping one shows both; stopped rows and the stack-level state render on the overview, the stacks list and the dashboard; the restart outcome and each refusal render; no inline script or style is added (CSP unchanged, ADR-0054)
- [x] The pages work with JavaScript off (forms post and redirect)
- [x] `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test` pass; `node --test` unaffected unless a script changed

## References
- ADR-0077 §1, §2, §4, §5, §6; ADR-0021; ADR-0031 (CSRF); ADR-0053; ADR-0054; ADR-0076 §5
- `templates/stack.html` (services table), `templates/stack_header.html`, `templates/secret_confirm.html`, `src/web/stacks.rs`, `src/web/stacks/overview.rs`, `src/web/stacks/list.rs`, `src/web/dashboard.rs`, `src/web/terminals.rs` (`Terminals::note`), `src/web/ui.rs`, `src/web/icons.rs`, `src/web/mod.rs`