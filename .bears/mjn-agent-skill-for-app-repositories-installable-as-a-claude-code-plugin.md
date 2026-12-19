---
id: mjn
title: Agent skill for app repositories, installable as a Claude Code plugin
status: done
priority: P2
created: "2026-12-19T10:25:07.287088279Z"
updated: "2026-12-19T10:30:14.567039916Z"
tags:
  - docs
  - skill
attempts: 1
---

## Goal

An agent working in *another* project can set that project up on hoster: write the stack file,
add the GitHub Actions workflow that builds, pushes and deploys by digest, and tell the user
which steps remain theirs (DNS, GitHub environment, applying the stack and setting secrets in the
admin UI). Users install it from this repository:

```
/plugin marketplace add LHelge/hoster
/plugin install hoster@hoster
```

Chosen by the owner on 2026-12-19: the repository is its own plugin marketplace, the skill's
reference files are generated from the wiki so they cannot drift.

## Scope

- `.claude-plugin/marketplace.json` lists one plugin, `hoster`, at `./plugin`.
- `plugin/.claude-plugin/plugin.json` and `plugin/skills/hoster/SKILL.md` (the procedure, short).
- `plugin/skills/hoster/references/` holds copies of the wiki pages `stack-format`,
  `deploying-from-ci`, `static-sites` and `third-party-images`, and `examples/` the example
  workflows and Dockerfile. A script generates them, rewriting aphid `[[slug]]` links to links
  between the copies or to https://docs.hoster.lhelge.se.
- CI fails when the generated files are stale or the manifests are invalid.
- The plugin's version follows hoster's: `scripts/release.sh prepare` bumps it.
- README and the wiki say how to install the skill.

Kept apart from `.claude/skills/`, which is for work on hoster itself.

## Acceptance criteria

- [ ] `claude plugin validate .` passes, and the skill loads with `claude --plugin-dir plugin`.
- [ ] The sync script's `--check` passes on a fresh checkout and fails after a wiki page or an
      example changes without a re-run.
- [ ] No `[[wiki-link]]` is left in the generated references; TOML `[[tables]]` in code blocks
      are untouched.
- [ ] `scripts/test-release.sh` covers the plugin version bump.
- [ ] `aphid build` in `site/` passes.

## References

- `site/content/wiki/deploying-from-ci.md`, `stack-format.md`, `static-sites.md`,
  `third-party-images.md`
- `examples/github-actions/release.yml`, `examples/static-site/`
- `scripts/release.sh`, `scripts/test-release.sh`, `.github/workflows/ci.yml`
- ADR-0027 (stacks applied via UI), ADR-0047 (OIDC deploy webhook), ADR-0052 (releases)
