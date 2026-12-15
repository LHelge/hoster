---
id: pxk
title: "Drop ring: upgrade Pingora once a release uses aws-lc-rs"
status: blocked
priority: P3
created: "2026-12-15T13:33:20.695393Z"
updated: "2026-12-15T13:33:20.741092Z"
tags:
  - deps
  - proxy
  - security
  - pingora
  - upstream
---

ring is in hoster's dependency tree only because `pingora-rustls` depends on it (ADR-0074). Pingora replaced it with aws-lc-rs on `main` on 2026-12-03 (commit 34bda86c92b486ed09f8fc8b37719b7fdbcaff7d, "Use the aws-lc-rs crypto provider in pingora-rustls"). The latest release, 0.9.1 (2026-11-03), does not have it. No release date is known.

## How to check

Look at https://github.com/cloudflare/pingora/releases for a version after 0.9.1 and confirm that its `pingora-rustls/Cargo.toml` lists aws-lc-rs and not ring. Until then, leave this task blocked and do not depend on Pingora's git `main`.

## Acceptance criteria

- [ ] Pingora is upgraded to the first release with that commit
- [ ] `cargo tree --target all -i ring` finds no ring; if something else pulls it in, say what in this task
- [ ] `tls::Provider::install_default()` still runs first in `main`: hoster's own clients need a process default too
- [ ] The key exchange test in `src/proxy/tests.rs` and the supervisor tests pass
- [ ] Comments and docs that say Pingora installs ring follow: `src/tls.rs`, `src/main.rs`, the workflows' musl-tools comments, architecture §1.1 and §7.1, and a dated note in ADR-0074
- [ ] The new release is checked against the Pingora facts in architecture §1.1, and against the upgrade race in task 8vv

## References

ADR-0074; architecture §1.1, §7.1; task 8vv