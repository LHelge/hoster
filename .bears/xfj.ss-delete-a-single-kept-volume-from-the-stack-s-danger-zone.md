---
id: xfj.ss
title: Delete a single kept volume from the stack's danger zone
status: open
priority: P2
created: "2026-12-18T22:27:20.341645657Z"
updated: "2026-12-18T23:08:05.151863260Z"
tags:
  - orchestrator
  - runtime
  - web
  - ui
depends_on:
  - xfj.89
---

## Summary
A volume kept from an earlier revision (ADR-0030) can today only be deleted together with the whole stack; after a Postgres major upgrade onto a new volume the old one needs `podman volume rm` on the host. The stack's danger zone gets a delete per kept volume, behind typing the volume's name. A volume the current stack file still mounts cannot be deleted from the UI.

(Accepted from the proposal `aaf`, found while writing the terminal guide in `nqr.6u`. Orchestrator and UI are one task because each half is small.)

## Do
- **Orchestrator:** `delete_volume(stack, volume, confirmation)` on `Orchestrator` and `Acting`, next to `remove`/`remove_leftover_volumes`. It deletes only a volume that is deletable by ADR-0077 §6 (OP-9; recommended: a volume some revision of the stack declared, that neither the active revision nor the last committed deployment's revision declares), checks the typed name like `RemoveStack::check` does for the stack name, holds the stack's slot so no deployment can start mounting it meanwhile (the `Removal`/reconcile-claim pattern), and is refused while a deployment is active. It never forces: podman's "in use" (`RuntimeError::InUse`, e.g. a leftover container of an old generation, or a stopped service's kept container that still mounts it) becomes a typed error naming the volume and, where podman's message has it, the container. A volume that does not exist is reported as already gone, not as an error page. The name is the podman name shown in the UI (`hoster-<stack>-<volume>`); it must belong to this stack by `Orchestrator::volumes` and by its `hoster.stack` label (`VolumeSpec`'s label rule, ADR-0063), so a crafted name cannot delete another stack's or an unmanaged volume.
- **Runtime:** only if needed, a way to tell which of the kept volumes still exist (and their labels), so the danger zone lists existing volumes instead of every name any revision ever declared; real and fake runtime. `remove_volume`'s doc comment ("Only stack removal …") is updated.
- **Event:** the operator event with the volume's name (the kind the store task settled), written through `OperatorEvents`.
- **Web:** `POST /stacks/{name}/volumes/delete` (CSRF-checked like `Stacks::remove`), and in `templates/stack.html`'s danger zone a row per kept volume ("from an earlier revision") with a name field and a Delete button, the result in an `aria-live` region; volumes the active revision mounts are listed as now, without a button and with the reason. The volumes card's "listed in the danger zone" links keep working. Works without JavaScript like the remove form. Errors map through the existing `OrchestratorError` to message mapping in `src/web/stacks.rs`.
- The whole-stack removal with "also delete these volumes" is unchanged.

## Acceptance
- [ ] Orchestrator tests with the fake runtime: a kept volume is deleted and the event written; a volume of the active revision, of the committed-but-not-active revision, of another stack, an unlabelled or unknown name, and a wrong confirmation are each refused with their own error and nothing is deleted; "in use" is reported and nothing is forced; refused while a deployment is active; an already missing volume is not an error
- [ ] Web tests (`src/web/stacks/tests.rs`): the danger zone shows a delete form only for kept volumes; the POST needs the CSRF token and the typed name; success and each refusal render their message; the page after a delete no longer lists the volume
- [ ] `TEST_HOSTER_PODMAN=1`: create a stack with a volume, apply a revision without it, delete the kept volume and see it gone from `podman volume ls`; with a container still mounting it the delete is refused and the volume stays
- [ ] `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test` pass

## References
- ADR-0077 §6; ADR-0030; ADR-0063; ADR-0055
- `docs/architecture.md` §8 (grep the heading)
- `src/orchestrator/mod.rs` (`remove_by`, `remove_leftover_volumes`, `volumes`, `remove_volumes`, `RemoveStack`), `src/runtime/mod.rs` (`remove_volume`, `VolumeSpec`, `VolumeMount`), `src/runtime/podman.rs`, `src/runtime/fake.rs`, `src/web/stacks.rs` (`Stacks::remove`, the `StackApi`-style trait with `volumes`), `src/web/stacks/overview.rs` (`VolumeView`), `templates/stack.html` (`#danger`), `src/web/mod.rs` (routes)