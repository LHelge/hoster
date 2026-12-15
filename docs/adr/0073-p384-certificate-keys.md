# ADR-0073: Certificates get P-384 keys; existing ones move at renewal or on request

- Status: Accepted (amends ADR-0015)
- Date: 2026-12-15

## Context

hoster lets instant-acme generate each certificate's key, which was ECDSA P-256 up to 0.8.5. On
2026-12-03 two announcements moved the web away from that curve:

- [Chrome](https://blog.google/security/keeping-https-connections-safe-in-chrome/) blocks
  certificates with a P-256 **CA** key in their chain from 2027-03-15 (Chrome 164). Site keys are
  not affected, but it "strongly encourages" operators to move them off P-256 as well, and says
  subscriber keys may be restricted later. No date is set for that.
- [Let's Encrypt](https://letsencrypt.org/2026/12/03/crypto-algorithms) recommends that ACME
  clients default to P-384 for ECDSA. Its own ECDSA roots and intermediates are P-384, so the
  chains hoster serves have no P-256 CA key and the March block does not touch them.

instant-acme 0.8.6 generates P-384 keys in `Order::finalize`.

## Decision

1. **Key type.** Every new certificate, first or renewed, gets a fresh ECDSA P-384 key. hoster
   requires instant-acme 0.8.6 or later and keeps using `Order::finalize`. There is no setting.
2. **Existing certificates** keep their P-256 key until their normal renewal (ADR-0015). Nothing
   is re-issued because of its key type.
3. **Renew now.** The operator can renew one host's certificate before it is due, from its details
   on the Certificates page. The ACME task refuses while the host backs off (ADR-0035 #5) and
   while the certificate is younger than 48 hours, counted from its `notBefore`. That is at most
   four orders a week for a host, inside Let's Encrypt's five certificates per exact set of names
   in seven days. A requested renewal that fails is retried with the normal backoff until it
   succeeds; the old certificate is served meanwhile.

The owner chose points 2 and 3 on 2026-12-15.

## Alternatives considered

- **Re-issuing every P-256 certificate after the upgrade**: one extra order per host, all at once,
  and code that is needed once, for a recommendation without a deadline.
- **Renewal only, with no button**: the last host moves up to 60 days later, and the operator has
  no way to replace a key early.
- **A `key_type` setting**: no known client of hoster's sites needs P-256. It can be added later.
- **RSA-3072**: larger handshakes, and Let's Encrypt's RSA intermediates are still 2048-bit.
- **Generating the key in hoster and calling `finalize_csr`**: the same result with `rcgen` as a
  direct dependency.

## Consequences

- A signature with a P-384 key costs more CPU than with P-256, once per full handshake.
- TLS clients without P-384 (some embedded stacks) can no longer connect once a host has moved.
- The ACME account key stays P-256 (instant-acme signs with ES256). It is in no certificate.
- A renewal asked for and still failing when hoster restarts is not asked for again by itself:
  the request is kept in memory. The certificate renews when due.
- Hybrid post-quantum key exchange (X25519MLKEM768), which Chrome also encourages, is a separate
  matter: ring does not have it (ADR-0037).
