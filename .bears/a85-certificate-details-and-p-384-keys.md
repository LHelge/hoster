---
id: a85
title: Certificate details and P-384 keys
type: epic
status: open
priority: P2
created: "2026-12-15T07:25:00.123877Z"
updated: "2026-12-15T07:25:00.123877Z"
tags:
  - acme
  - web
---

Let's Encrypt recommends that ACME clients default to P-384 ECDSA keys, and Chrome encourages sites to leave P-256 (both 2026-12-03). Chrome's block from 2027-03-15 is only for P-256 **CA** keys, which Let's Encrypt's chains do not have, so nothing served today breaks.

## Done when

- New certificates have P-384 keys.
- A row on the Certificates page expands to the certificate's details, its key type and chain among them.
- A certificate can be renewed on request from there, guarded against the CA's rate limits. Otherwise P-256 certificates move at their normal renewal (owner's choice, 2026-12-15).

Not included: X25519MLKEM768 key exchange (ring lacks it, ADR-0037).