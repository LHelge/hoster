---
id: hj4
title: "Podman 6.2 with crun: cannot-run detection and stopped-container stats differ from what the tests expect"
status: open
priority: P2
created: "2026-12-18T19:13:26.877306482Z"
updated: "2026-12-18T19:13:26.877306482Z"
tags:
  - runtime
  - bug
  - test
---

## Summary
Three podman-gated tests fail on podman 6.2.1 with crun 1.31 (found during epic `nqr`, on the base commit too, so not caused by it): `orchestrator::tests::exec_checks_on_real_podman`, `runtime::podman::tests::exec_reports_exit_codes_output_and_cannot_run` and `runtime::podman::tests::stats_and_storage_root_on_real_podman`.

## Observed
- crun's message for a missing executable is "executable file \`pg_isready\` not found"; the tests expect runc's "executable file not found".
- podman 6.2.1 answers one-shot stats of a stopped container with 409 "container is stopped"; the test expects 6.1.4's HTTP 200 error body.

## Do
- First find out whether this is only the tests' wording or also production behaviour: does `ExecOutcome::finished`'s cannot-run detection (architecture §5.5) recognise crun's wording, so a `health.exec` with a missing binary and a terminal's `TerminalExit::CannotRun` are reported as cannot-run on a crun host? Does the resource sampler (ADR-0066) handle the 409?
- The terminal's `sh` probe (`ShProbe::from(&ExecOutcome)`, epic `nqr`) relies on the same cannot-run detection to tell "no `sh`" from other failures. It fails safe (every failure refuses the terminal), but on a crun host the operator may see podman's raw text instead of "This image has no `sh`…". Cover it here.
- Fix the detection and the sampler if they miss it, and make the tests accept both runtimes.
- Record the facts in architecture §1 ("Verified against").

## Acceptance
- [ ] The three tests pass on podman 6.2.x with crun and still on 6.1.x with runc (CI)
- [ ] architecture §1 notes the crun wording and the 409

## References
- `docs/architecture.md` §1.6, §5.5; ADR-0056, ADR-0066
- `src/runtime/exec.rs`, `src/runtime/podman.rs`