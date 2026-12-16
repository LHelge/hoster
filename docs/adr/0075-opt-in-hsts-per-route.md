# ADR-0075: HSTS is opt-in per route, sent by the proxy

- Status: Accepted
- Date: 2026-12-16

## Context

hoster serves every routed host over HTTPS only and answers plain HTTP with a redirect
(ADR-0032). That first plain-HTTP request can be intercepted. `Strict-Transport-Security` (HSTS,
[RFC 6797](https://www.rfc-editor.org/rfc/rfc6797)) makes a browser skip it for `max-age` seconds
after its last visit.

Until now hoster sent the header for its own admin host only and left it to the apps for theirs.
That does not help a third-party image whose headers cannot be changed.

Browsers keep one policy per host, while the routes of one host can have different prefixes and
belong to different stacks (ADR-0012). They also keep the policy after the header is gone, until
`max-age` runs out.

## Decision

1. **Field.** A route (`[[services.<name>.routes]]`) has an optional `hsts`, a duration that
   becomes the header's `max-age`: `hsts = "365d"` sends
   `Strict-Transport-Security: max-age=31536000`. It must be whole seconds, because `max-age` has
   no fractions. Unset sends nothing, so nothing changes for existing stacks.
2. **Zero.** `hsts = "0s"` is valid and sends `max-age=0`, which makes browsers forget the policy.
3. **The app wins.** If the app's response has a `Strict-Transport-Security` header, the proxy
   leaves it as it is and adds none, also when `hsts` is `"0s"`.
4. **`max-age` only.** There is no way to ask for `includeSubDomains` or `preload`: they affect
   names beyond the route's host.
5. **hoster's own error pages** for a matched route with `hsts` carry the header too, such as the
   503 of a stop-first gap and a 502 or 504.
6. **One value per host in a stack.** Two routes of the same host in one stack, in the same
   service or in different ones, with different `hsts` values are a validation error. Durations
   are compared, not their spelling: `"365d"` and `"8760h"` are equal. A route that leaves `hsts`
   unset does not conflict, and it does not take the value of the other route: it sends nothing.
7. **Other stacks are not compared.** Stacks are applied one at a time, so once two of them set a
   value for the same host, a check across stacks would reject any new value for it. If their
   values differ, the browser keeps the one it saw last.

The owner chose points 1 to 5 on 2026-12-16. The whole-seconds rule and points 6 and 7 were
settled in planning: they follow from the header's format and from browsers keeping one policy per
host.

## Alternatives considered

- **On by default**: browsers remember the policy after the header is gone, so an upgrade would
  commit existing apps to something they did not ask for and cannot quickly take back.
- **A host-level table in the stack file**: matches how HSTS works and needs no conflict rule, but
  hosts are not a concept in the stack format, and one field does not justify adding it.
- **Leaving it to the app**: no help for third-party images.
- **General response header rules per route**: more than is needed.

## Consequences

- Setting, changing or removing `hsts` changes the service's config hash (ADR-0029) and so
  redeploys the service, as `timeouts` does. The value is hashed only when it is set, so existing
  stacks keep their hashes and upgrading hoster redeploys nothing.
- Removing the field does not clear the policy in browsers. `"0s"` does, for each browser that
  visits while it is served.
- The policy covers the whole host in the browser, including routes that leave `hsts` unset and
  routes of other stacks.
- The header needs a matched route. A 404 for an unmatched prefix and a 421 have none, and neither
  does anything on `:80`, where browsers ignore it.
- The admin host is not a route of a stack. It keeps sending its own fixed header.
