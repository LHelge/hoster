---
id: jjm
title: "Post-quantum key exchange: move TLS from ring to aws-lc-rs"
type: epic
status: done
priority: P2
created: "2026-12-15T09:29:08.716747Z"
updated: "2026-12-15T09:40:53.109962Z"
tags:
  - proxy
  - acme
  - security
---

rustls 0.23.48 deprecated its ring provider because ring has no post-quantum key exchange, and ring has no published plan for it (ring #1685 closed as not planned, #2891 unanswered). The owner chose aws-lc-rs on 2026-12-15.

## Done when

- The proxy negotiates X25519MLKEM768 with clients that offer it and still serves those that do not.
- hoster's own TLS clients offer it too.
- Both musl release targets still build static binaries.
- CI fails if a TLS configuration falls back to ring.

ring stays in the dependency tree because pingora-rustls depends on it. Post-quantum certificates are not included: they depend on the CA.