# ADR-0076: An operator terminal into a running container over a WebSocket, with single-file transfer through podman's archive API

- Status: Proposed (draft for owner review, 2026-12-18; resolves OQ-48; amends ADR-0021, ADR-0055, ADR-0060)
- Date: 2026-12-18

## Context

The operator has no way to run a command where a service runs. hoster has no break-glass path
(ADR-0031), and the operator often has no shell on the VPS, or wants to avoid using one. They
have needed a terminal for psql, for checking files in a volume and for debugging. The case
behind this ADR is a Postgres 18 → 19 upgrade for one stack: `pg_dump` in the old db container,
the dump moved out, the new major deployed on a fresh volume, the dump moved in and `pg_restore`
run there. ADR-0030 points at "the app's own dump tool" but gives no way to run it.

A shell **on the host** is out of the question. Every stack runs as one user with rootless podman,
so a host shell would expose the secret-store key (ADR-0029), `hoster.db`, every stack's volumes
and the podman socket (ADR-0019, ADR-0064). An exec inside one container reaches only that
container: its processes, its layer, its volumes and its network.

hoster already runs execs for `health.exec` (ADR-0056, architecture §1.6, §5.5). Those are short,
argv-only, with no stdin and no TTY. hoster reads their output into a 4 KiB ring, kills them by
process group at the timeout (which works only for container root, since hoster has no
`CAP_KILL` over subuids under `PrivateUsers=yes`), and removes finished sessions through libpod.
A terminal differs in three ways:

1. **A TTY.** `Tty: true` at create, so full-screen programs (psql, less, vi) and Ctrl-C work.
   It also needs a resize call (`POST /exec/{id}/resize?h=&w=`), and stdout and stderr arrive as
   one raw stream with no multiplexing header.
2. **stdin.** `AttachStdin: true`, and the start request's upgraded connection carries the
   operator's input.
3. **A long-lived stream** that the browser holds open across the proxy, ended by the
   operator, by the container or by the connection dropping, and never by a probe deadline.

## Decision

### 1. Scope

- A terminal runs `exec` in a **running, hoster-managed container** (found by labels, ADR-0063),
  never on the host, never in an unmanaged container, and never with `Privileged`.
- One opens it for a stack's **service**, from the service's row on the stack overview and from
  the Containers page. When more than one generation runs (a deploy's overlap window), the page
  lists each generation and preselects the current one.
- **Command.** The default is `["/bin/sh", "-c", "command -v bash >/dev/null 2>&1 && exec bash ||
  exec sh"]`, so bash where the image has it and sh otherwise, in one exec and one process group.
  An image without `/bin/sh` (distroless) gets podman's "cannot run" message (§5.5's detection)
  and a hint to give a command. The operator may instead give a command line. It is split into
  argv like POSIX shell words (quotes and backslashes, no expansion) and run without a shell, as
  `health.exec` is.
- **User.** The container's user by default, as `podman exec` does. An optional user field
  (`postgres`, `0`, `1000:1000`) sets the exec's `User`.
- **Environment.** The container's, plus `TERM=xterm-256color`. Nothing else is injected.

### 2. Transport: a WebSocket on the admin app

- `GET /terminal/sessions/{ticket}/socket` upgrades to a WebSocket served by Axum (the `ws`
  feature moves from dev-dependencies to dependencies). Pingora already proxies HTTP/1.1
  `Upgrade` (ADR-0033), and the admin route's upstream is the Unix socket (ADR-0031).
- **Frames.** Binary frames carry raw terminal bytes in both directions. Text frames carry small
  JSON control messages. From the browser: `{"resize":{"cols":120,"rows":40}}`. From hoster:
  `{"exit":0}`, `{"closed":"<reason>"}` and `{"warning":"<text>"}` (the idle warning, §6). hoster
  then closes the socket with code 1000. A dropped socket has no reason message.
- **Backpressure.** hoster reads the exec's output only as fast as the socket accepts it, through
  a bounded channel, so `cat` of a large file never buffers in hoster. An input frame over
  64 KiB (a huge paste) is refused and closes the session.
- **Keepalive.** hoster pings every 30 s. A peer that has not answered for 90 s is treated as
  gone.
- **Rejected alternatives:** SSE for output plus a POST per keystroke batch. Each burst of typing
  costs a request with its CSRF check, ordering needs sequence numbers, and Ctrl-C waits behind
  queued requests. A raw HTTP/2 stream is not usable from browser JavaScript.

### 3. Auth and CSRF for the socket

A WebSocket handshake is a GET, so ADR-0031's POST-only CSRF rule does not cover it. Cookies are
`SameSite=Lax`, so a page on a **sibling subdomain** is same-site and its socket handshake
carries the admin cookie. A stack's own app (`app.example.com` next to `hoster.example.com`) is
such a page. So:

1. **Opening a session is a POST** (`/stacks/{stack}/services/{service}/terminal`) with the CSRF
   token and the guard's `Origin`/`Sec-Fetch-Site` check, as every other state change. It checks
   the target, writes nothing to podman yet, and returns a **ticket**: 256 random bits, held in
   memory only, bound to the login session's token hash, usable once, valid for 30 s.
2. **The handshake** needs a live login session, the ticket, which must belong to that session,
   and an `Origin` header that is present and equals the admin origin exactly. A missing or
   foreign `Origin` is a 403. The ticket keeps the handshake URL from being something another page
   can construct.
3. **While it runs**, the session's login must stay valid. hoster checks every 60 s that the
   session is live (not logged out, revoked or past its 12 h expiry) and ends the terminal with
   "signed out" if it is not. Input counts as activity: it refreshes the session's idle timer,
   throttled as other requests are.

Only the one admin can log in (ADR-0021), so there are no roles. The audit events still name the
GitHub login, so they keep working if more people are ever allowed in.

### 4. Proxy and timeouts

- The admin route's upstream read timeout is 1 h (`RouteEntry::RESERVED_TIMEOUTS`), and the
  downstream timeouts follow the route (architecture §9.1). The 30 s pings keep a quiet terminal
  well inside both, so no proxy setting changes. A proxy test pins this: a WebSocket on the admin
  route over the Unix socket stays open across a silence longer than the default read timeout.
- Admin routes are not stack routes, so deploy drains (ADR-0017) never cut a terminal. The
  container's own end does (§5).
- On an HTTP/2 connection, browsers open a WebSocket over a separate HTTP/1.1 connection, because
  hoster does not offer RFC 8441 extended CONNECT. The spike confirms this; nothing is built for it.
- The per-address connection cap (ADR-0065) counts the terminal's connection like any other.

### 5. Lifecycle: nothing is left running

A session ends for one of these reasons, each with its own message:

| Cause | What hoster does | Event `reason` |
|---|---|---|
| The command exits | sends `{"exit":n}`, closes the socket | `exited` (with the code) |
| The operator closes the tab, or the connection drops or misses pings | ends the exec (below) | `disconnected` |
| The container stops, crashes or is removed (a stop-first replace, a deploy's old generation, the reconciler) | the attached stream ends; hoster sends `{"closed":…}` | `container stopped` or `replaced by g<n>` when a newer generation of the service is running |
| Idle timeout (§6) | ends the exec | `idle` |
| Sign-out, revocation or session expiry | ends the exec | `signed out` |
| hoster stops (shutdown, self-update) | ends every exec on the app's cancellation token, closes sockets with 1001 | `hoster stopping` |
| The session limit is lowered, or something fails | ends the exec | `error: …` |

A deploy never waits for a terminal. The apply preview and the deploy button say how many
terminals are open in the services the deploy will replace ("1 terminal open in db will end").

**Ending the exec** happens in three steps. hoster closes stdin. It then closes the attach
connection, so the TTY hangs up and the shell gets `SIGHUP`. If exec inspect still shows the
session `Running` 2 s later, hoster ends the process group with the pidfd sequence of §5.5. That
last step works only for an exec running as container root.

**This is the part to verify first.** §1.6 shows that dropping an attached start request does not
stop the command, but that was before the stream started and without a TTY. The spike (Bears
`nqr.pz`) finds what ends a TTY exec whose attach connection closes, for root and non-root
users, under the shipped unit. It also checks whether exec inspect reports `Tty` (for the startup
sweep below). The outcome is a fact for architecture §1. If a non-root TTY exec survives the hang-up and
hoster cannot signal it, the fallback is to send SIGHUP from inside: a second, short exec as the same
user, `kill -HUP -<pgid>`, with the pgid read from `/proc/<host pid>/status` (`NSpid`/`NSpgid`).
If that also fails, the owner decides between root-only terminals and accepting a leftover
process that ends with the container.

**Children that detach** (`setsid`, `nohup … &`) leave the exec's process group on purpose. They
are not ended, and they stop with the container. The guide says so.

**After a crash.** hoster keeps no session table. At startup, for each running managed
container, hoster inspects the exec sessions that container inspect lists in `ExecIDs`. Each one
with `Tty: true` that is still running is ended as above, and one `terminal_closed` event is
written per such exec with reason `hoster restarted`. Health-check execs never use a TTY, so they
are never matched.

Finished sessions are removed through libpod, as §5.5 does, best effort.

### 6. Limits (constants first, as ADR-0065 and ADR-0066)

- **At most 4 sessions open at once** across hoster. A fifth open gets "4 terminals are already
  open" and a link to the list of open sessions on the System page, where each can be ended.
- **Idle timeout 30 min**: no input **and** no output for that long. Output counts, so a
  `pg_restore -v` or a `tail -f` stays open while it prints. A silent long job does not count,
  and the guide recommends `-v` or a progress option. A `{"warning":…}` banner 2 min before
  the timeout is cleared by any key.
- **No absolute cap** beyond the login session's 12 h (ADR-0031, §3 above).
- **Transfers** (§8): one at a time per direction, uploads at most 4 GiB.

### 7. Audit events (amends ADR-0055)

New kinds in the **operator** group, written by the terminal manager through `EventLog` with the
stack set and the service as subject:

- `terminal_opened` (info): "`lhelge` opened a terminal in db (g7) as postgres: `bash`". `meta`
  is the session's short id and the container name.
- `terminal_closed` (info; `warning` for `error` and `hoster restarted`): "terminal in db (g7)
  closed after 12m 04s: exited 0". `meta` is the short id, the exit code and the reason.
- `file_downloaded` / `file_uploaded` (info): "`lhelge` downloaded /tmp/b3.dump (1.2 GiB) from
  db (g7)".

Each event carries who (the session's GitHub login), the stack, service and generation, the
command as argv (escaped and joined), and the start time and end time (`at` of the two events,
with the duration in the message). The command line is redacted for the stack's secret values
of 4 or more characters, as §5.5 redacts exec output. **Nothing typed or shown is recorded.** Not
in the event log, the log store (ADR-0067) or hoster's own tracing, which logs session ids and
lifecycle only. The notifier (ADR-0058) mails none of these kinds.

### 8. File transfer: in this epic, as separate tasks

The motivating upgrade cannot be done without moving the dump, and base64 through the terminal
does not scale to gigabytes. So transfer is in the same epic, as a feature that also stands on its
own (no WebSocket):

- **Download**: a path (a single regular file, or a symlink to one) in a running managed
  container. hoster reads `GET /containers/{id}/archive?path=` and streams the one file in the
  tar out as `application/octet-stream` with its name. A directory is refused ("make an archive in
  the terminal first"). No size cap, and nothing is spooled.
- **Upload**: a multipart POST (CSRF as usual) with a target directory. The body is spooled to a
  temporary file in the state directory, then sent as a one-entry tar with
  `PUT /containers/{id}/archive?path=<dir>&noOverwriteDirNonDir=true`. The owner is the
  container's user (`copyUIDGID=true`, as ADR-0057's second tar) and the mode is `0644`. An
  existing file is replaced only when "overwrite" is ticked. Uploads are capped at 4 GiB
  (`DefaultBodyLimit` on that route only). The spool is deleted afterwards and at startup.
- A path inside a volume mount writes to the volume, and a path elsewhere to the container's
  layer, which a redeploy discards. The page says which one the path is, from the container's
  mounts.
- Both work without JavaScript (a form and a link), on the terminal page and as their own small
  page for a container.

### 9. The browser terminal (amends ADR-0060)

A terminal emulator good enough for psql, less and vi is not something to write in-house.
**xterm.js** (`@xterm/xterm`, MIT) and its fit addon are **vendored** as their prebuilt files
(`lib/xterm.js`, `css/xterm.css`, `addon-fit`), listed in `assets/VENDORED.md` with the
licence, served content-hashed and loaded only on the terminal page. hoster's own
`assets/terminal.js` follows ADR-0060's rules. It opens the socket, encodes the control messages,
watches resize with a `ResizeObserver`, and sets the theme from the Catppuccin custom properties
of `hoster.css` (Mocha or Latte, ADR-0054). Its pure parts are tested by `node --test`. The page
needs JavaScript, and says so in a `<noscript>`. That is the one exception to progressive
enhancement, because a terminal has no form equivalent. File transfer keeps working without it.

**CSP.** The policy stays as it is if xterm.js runs under `style-src 'self'`. Styles it sets
through CSSOM are allowed, but `<style>` elements it injects are not. A spike (`nqr.et`) checks the DOM and
canvas renderers under the real header. If xterm.js needs injected `<style>`, the owner chooses
between `style-src 'self' 'unsafe-inline'` on the terminal page only (ADR-0054 rejected it
site-wide) and a patched vendored file. This ADR does not decide that in advance.

### 10. Left out for now

- A shell on the host, in any form.
- Recording or replaying sessions, and any record of input or output.
- Reattaching after a disconnect (no tmux-like resume), and sharing a session between tabs.
- Terminals in **stopped** services: a throwaway debug container with the service's image and
  volumes would help with a db that will not start. It is a follow-up with its own ADR.
- A file browser, directory transfer, drag and drop, and copying between containers.
- A `hoster exec` CLI, `Privileged` execs, and extra capabilities.
- WebSockets over HTTP/2 (RFC 8441).

## Alternatives considered

- **A host shell, or a shell as the hoster user**: exposes every stack and hoster itself (Context).
- **SSE + POST**: see §2.
- **A `ttyd`/`gotty`-style sidecar per stack**: a new container type with access to the others,
  against ADR-0019, plus its own auth.
- **An own terminal emulator**: VT100/xterm escape handling for full-screen programs is a large
  and error-prone body of code. Not worth it next to a mature MIT library.
- **hterm**: similar size, less widely used, and it also injects styles.
- **Authorising the handshake by cookie and Origin only, without a ticket**: enough against
  cross-site pages. But a GET that starts a process in a container is the kind of state change
  ADR-0031 puts behind a POST, and the ticket costs nothing.
- **A persisted sessions table** for crash recovery: the `Tty` flag in exec inspect finds
  leftovers without one (to be confirmed by the spike).
- **An idle timeout on input only**: it would cut a long `pg_restore`, the case this exists for.
- **Running every terminal as container root**: makes ending the exec reliable everywhere, but
  differs from `podman exec` and puts root files in volumes. It stays only as the fallback in §5.
- **Transfer as a follow-up**: the upgrade it was asked for would wait for it.

## Consequences

- hoster can now run arbitrary commands in containers on the operator's behalf. The admin login
  (ADR-0031) is the only gate, so a stolen admin session now means code execution inside every
  stack's containers. Before, it meant redeploying arbitrary images, which was already the same
  power.
- The first vendored library since HTMX. Upgrading xterm.js is deliberate, as for HTMX (ADR-0021).
- A deploy or a crash can end a terminal session. The UI warns before a deploy, and the guide
  tells operators to write long jobs' output to a file or keep them verbose.
- New event kinds appear in the Events page's operator group. No migration is needed, since
  `kind` is text.
- `axum`'s `ws` feature enters the release binary.
