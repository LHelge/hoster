# ADR-0074: aws-lc-rs is the TLS crypto provider, for post-quantum key exchange

- Status: Accepted (supersedes ADR-0037)
- Date: 2026-12-15

## Context

ADR-0037 chose ring for every rustls user and said to look again if post-quantum key exchange
became a requirement. Since then:

- Chrome encourages sites to adopt the hybrid key exchange X25519MLKEM768
  ([announcement](https://blog.google/security/keeping-https-connections-safe-in-chrome/),
  2026-12-03). It protects traffic recorded today from being decrypted by a later quantum
  computer.
- ring has no ML-KEM and no published plan for it: ring #1685 was closed as not planned, and
  #2891 (December 2026) has no answer.
- rustls 0.23.48 deprecated its ring provider for that reason. Its aws-lc-rs provider prefers
  X25519MLKEM768.

## Decision

1. **Provider.** Everything in hoster that does TLS uses aws-lc-rs through rustls: the proxy, the
   ACME client, and the registry, GitHub, OIDC and mail clients. Certified keys are built with
   `rustls::crypto::aws_lc_rs::sign::any_supported_type`, and the webhook checks OIDC signatures
   with aws-lc-rs. hoster does not depend on ring directly.
2. **Groups.** rustls's default order: X25519MLKEM768 first, then the classical groups. There is
   no setting, and clients without the hybrid connect as before.
3. **Installed first.** Pingora makes ring the process default when there is none, and ignores
   the error when there is one. `main` therefore installs aws-lc-rs before anything else, and the
   proxy does so before it builds its Pingora server (`src/tls.rs`).
4. **Guard.** Tests replace the CI check that kept aws-lc-rs out of the tree. One checks the group
   the proxy negotiates with clients that do and do not offer the hybrid, and the supervisor
   tests check that every handshake with the real binary is post-quantum. Clippy rejects the
   deprecated ring provider.

The owner chose aws-lc-rs on 2026-12-15.

## Alternatives considered

- **Staying on ring**: no post-quantum key exchange, and an exception to a deprecation lint.
- **ring with ML-KEM from RustCrypto's `ml-kem`**: a hybrid group of hoster's own, so
  security-critical code to maintain, on a provider rustls has deprecated.
- **Waiting for ring**: no date to wait for.

## Consequences

- A larger binary and a longer build: AWS-LC is a C library. In a minimal TLS program for
  aarch64 musl (fat LTO, stripped) it came to 2.95 MB against 1.58 MB with ring, and 23 s against
  13 s to build. The binary stays static (ADR-0001).
- ring stays in the dependency tree, since pingora-rustls depends on it, but handles no TLS.
- A hybrid handshake sends about 1.1 KB more in each direction.
- Certificates are still classical (P-384, ADR-0073). Post-quantum ones depend on the CA.
