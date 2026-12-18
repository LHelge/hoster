---
id: xfj.rw
title: "Decide: open points of the service controls (epic body, OP-1 to OP-10)"
status: done
priority: P1
created: "2026-12-18T23:05:22.124181181Z"
updated: "2026-12-18T23:19:26.176513665Z"
tags:
  - decision
  - orchestrator
---

## Summary
The owner decided the five main points of this epic in conversation (2026-12-18/19; epic body, "Decided"). Reading the code and ADRs left ten gaps that are architecture choices no ADR covers. They are listed in the epic body under "Open points", each with options and a recommendation. This task is the owner's answers to them; nothing else in the epic starts before it.

## Do
- Take OP-1 to OP-10 of the epic body to the owner, one by one, with the options and the recommendation as written there (correct them first if reading more shows one is wrong).
- Record each answer in `docs/open-questions.md` as one resolved question (next free number after OQ-48, "Resolved → ADR-0077"), with the five earlier decisions and their dates, following how OQ-48 is written. The ADR itself is the next task.
- Update the epic body: move each answered point from "Open points" to "Decided", and correct any task body whose stated assumption the answer changes.

## Acceptance
- [x] Every open point has the owner's answer, recorded in `docs/open-questions.md`
- [x] The epic body and the affected task bodies agree with the answers
- [x] No code changed

## References
- Epic `xfj` body ("Decided", "Open points", "Assumptions")
- `docs/open-questions.md` (OQ-48 as the model for a resolved entry; read only that entry)
- ADR-0028, ADR-0030, ADR-0048, ADR-0056, ADR-0058, ADR-0070, ADR-0076 (the ADRs the points amend)