# ADR-0076: An operator terminal into a running container over a WebSocket, with single-file transfer through podman's archive API

- Status: Accepted (resolves OQ-48; amends ADR-0021, ADR-0054, ADR-0055, ADR-0060)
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
   It also needs a size, and stdout and stderr arrive as one raw stream with no multiplexing
   header.
2. **stdin.** `AttachStdin: true`, and the start request's upgraded connection carries the
   operator's input.
3. **A long-lived stream** that the browser holds open across the proxy, ended by the
   operator, by the container or by the connection dropping, and never by a probe deadline.

Two spikes checked the draft of this ADR against rootless podman 6.2.1 and xterm.js 6.0.0
(`docs/spikes/terminal-exec.md`, `docs/spikes/xterm-csp.md`; the facts are in architecture
§1.10). Two of their findings shaped the decision below. Nothing hangs up a TTY exec: closing stdin
and dropping the attach connection leave it running, for root and non-root alike, so every
ending needs a signal. And xterm.js injects `<style>` elements, which hoster's CSP blocks.

## Decision

### 1. Scope

- A terminal runs `exec` in a **running, hoster-managed container** (found by labels, ADR-0063),
  never on the host, never in an unmanaged container, and never with `Privileged`.
- One opens it for a stack's **service**, from the service's row on the stack overview and from
  the Containers page. When more than one generation runs (a deploy's overlap window), the page
  lists each generation and preselects the current one.
- **`sh` is required.** hoster ends every terminal with a `sh` inside the container (§5). Before
  a session opens, hoster therefore runs a short probe exec, `["sh", "-c", "exit 0"]` with no TTY
  or stdin, as the session's user. Unless it exits 0, no session opens. An image without `sh`
  (distroless, `scratch`) gets "this image has no `sh`, which a terminal needs; file transfer
  still works", recognised by architecture §5.5's cannot-run detection. Every other failure (an
  unknown user, a stopping container) gets its own message. The rule holds for root and non-root
  users and for the default command and an operator-given one alike. File transfer (§8) needs no
  `sh`.
- **Command.** The default is `["/bin/sh", "-c", "command -v bash >/dev/null 2>&1 && exec bash ||
  exec sh"]`, so bash where the image has it and sh otherwise, in one exec and one process group.
  The operator may instead give a command line. It is split into argv like POSIX shell words
  (quotes and backslashes, no expansion) and run without a shell, as `health.exec` is. A command
  podman cannot run ends the session at once with architecture §5.5's cannot-run message.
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
- **The first size.** Podman refuses a resize before the exec has started, so the first size has
  to be the exec's `ConsoleSize` at create. The browser's first frame is therefore a `resize`, and
  hoster creates the exec only when it arrives, with that size. Any other first frame ends the
  session with `error: …`, and so does no `resize` within 10 s of the handshake (§6).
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
   the target and runs §1's `sh` probe, which leaves nothing running. It starts no terminal yet.
   It returns a **ticket**: 256 random bits, held in memory only, bound to the login session's
   token hash, usable once, valid for 30 s.
2. **The handshake** needs a live login session, the ticket, which must belong to that session,
   and an `Origin` header that is present and equals the admin origin exactly. A missing or
   foreign `Origin` is a 403. The ticket keeps the handshake URL from being something another page
   can construct.
3. **While it runs**, the session's login must stay valid. hoster checks every 60 s that the
   session is live (not logged out, revoked or past its 12 h expiry) and ends the terminal with
   "signed out" if it is not. The open terminal counts as activity, as a followed log does: each
   check refreshes the session's idle timer, so a terminal that only prints outlives the login's
   idle timeout, and its own idle timeout (§6) ends one nobody uses.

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
  hoster does not offer RFC 8441 extended CONNECT. The spike saw this in Chromium (Pingora 0.9.1
  does not advertise the setting); Firefox was not observed. Nothing is built for it.
- The per-address connection cap (ADR-0065) counts the terminal's connection like any other.

### 5. Lifecycle: nothing is left running

A session ends for one of these reasons, each with its own message:

| Cause | What hoster does | Event `reason` |
|---|---|---|
| The command exits | sends `{"exit":n}`, closes the socket | `exited` (with the code) |
| The operator closes the tab, or the connection drops or misses pings | ends the exec (below) | `disconnected` |
| The operator ends it from the System page's list (§6) | ends the exec | `ended from the System page` |
| The container stops, crashes or is removed (a stop-first replace, a deploy's old generation, the reconciler) | the attached stream ends; hoster sends `{"closed":…}` | `container stopped` or `replaced by g<n>` when a newer generation of the service is running |
| Idle timeout (§6) | ends the exec | `idle` |
| Sign-out, revocation or session expiry | ends the exec | `signed out` |
| hoster stops (shutdown, self-update) | ends every exec on the app's cancellation token, closes sockets with 1001 | `hoster stopping` |
| The session limit is lowered, or something fails | ends the exec | `error: …` |

When the attached stream ends, exec inspect tells the command's exit from the container's end:
exit 137 with the container no longer running, or a 404 for the exec, means the container went
away. A deploy never waits for a terminal. The apply preview and the deploy button say how many
terminals are open in the services the deploy will replace ("1 terminal open in db will end").

**Ending the exec.** Closing stdin and dropping the attach connection do not end a TTY exec
(architecture §1.10), and a running exec cannot be attached again. So every ending but the
command's own exit is a `SIGHUP`, sent from inside the container on **one path for every user,
container root included**:

1. While exec inspect shows the session `Running`, hoster reads its host PID and, with
   architecture §5.5's pidfd guard against a reused PID, two process groups from `/proc`: the
   shell's (`/proc/<pid>/status` `NSpgid`, the container's value) and the terminal's foreground
   group (`tpgid` in `/proc/<pid>/stat`, mapped to the container's numbering through
   `/proc/<tpgid>/status` `NSpid`). That file exists only while the foreground group's leader
   lives (in `cmd1 | cmd2` with `cmd1` exited, it is gone). When it cannot be read, hoster skips
   the foreground step and goes on with the shell's group; step 3's `SIGKILL` round covers what is
   left.
2. hoster signals the foreground group first, when a job runs there (its group is not the
   shell's), and the shell's group 0.5 s later. Each signal is a short exec as the session's user,
   with no TTY or stdin: `["sh", "-c", "kill -HUP -<pgid>"]`. With an idle shell, only the shell's
   group is signalled.
3. Success is judged by exec inspect, never by the kill's exit code. The shell's `kill` builtin
   is the portable one (procps-ng's binary exits 1 even when it signalled). If the session still
   shows `Running` 2 s after the last signal, hoster sends `SIGKILL` to the same groups the same
   way. If it still runs after that, hoster logs a warning, and the process ends with the
   container.

The host's `kill(-pgid)` of architecture §5.5 is not used for terminals. It works only for
container root, and one path behaves the same for every user. §1's `sh` check is what makes this
path always available.

**Why the foreground group goes first.** When the shell dies first, its foreground job is
re-parented to the container's PID 1 and gets `SIGHUP` there. A postmaster running as PID 1 (the
`postgres` image without `init`) takes that orphan's death for a crash, ends every server process
and runs crash recovery. Signalling the foreground group first avoided this with `psql` in the
spike. A foreground job's own children and background jobs can still be orphaned, so the guide
also recommends `init = true` (ADR-0059) for database services. Both measures apply.

**A container that is stopping or gone** needs no signal. The kill exec's create then fails
(`container state improper`, or a 404), and the attached stream ends by itself once the
container's processes are gone. hoster waits for that end and treats the session as the table's
container row.

**Children that detach** (`setsid`, `nohup … &`) leave the exec's process group on purpose. They
are not ended, and they stop with the container. The guide says so.

**After a crash.** hoster keeps no session table. At startup, after the reconcile and **before
the admin app accepts a terminal open**, hoster inspects each exec session that container inspect
lists in `ExecIDs`, for each running managed container. `ExecIDs` also lists sessions that have
exited, so only one with `Running` and `ProcessConfig.tty` true is a leftover. That listing is all
that happens before the app starts. The leftovers' ids are then ended in the background, as
above and as the user exec inspect reports, and only those ids: an exec is in `ExecIDs` from
create, so a session opened after the restart would otherwise match too. One `terminal_closed`
event with reason `hoster restarted` is written per leftover. It names no login, because only the
lost session knew it. When the container is stopping or gone by then, nothing is signalled, and
the event is still written. Health-check execs never use a TTY, so they are never matched. A
`podman exec -t` that someone runs by hand on the host cannot be told apart, and is ended too.

Finished sessions are removed through libpod, as architecture §5.5 does, best effort.

### 6. Limits (constants first, as ADR-0065 and ADR-0066)

- **At most 4 sessions open at once** across hoster. A fifth open gets "4 terminals are already
  open" and a link to the list of open sessions on the System page, where each can be ended. A
  session counts from its handshake, before its exec exists.
- **First frame within 10 s** of the handshake (§2), or the session ends with `error: …`.
- **Idle timeout 30 min**: no input **and** no output for that long. Output counts, so a
  `pg_restore -v` or a `tail -f` stays open while it prints. A silent long job does not count,
  and the guide recommends `-v` or a progress option. A `{"warning":…}` banner 2 min before
  the timeout is cleared by any key.
- **No absolute cap** beyond the login session's 12 h (ADR-0031, §3 above).
- **Transfers** (§8): one at a time per direction, uploads at most 4 GiB.

### 7. Audit events (amends ADR-0055)

New kinds in the **operator** group, written by the terminal manager (and the transfer handlers,
§8) through `EventLog` with the stack set, the stack's page as subject (services have no page of
their own) and the service and generation named in the message:

- `terminal_opened` (info): "`lhelge` opened a terminal in db (g7) as postgres: `bash`". `meta`
  is the session's short id and the container name.
- `terminal_closed` (info; `warning` for `error` and `hoster restarted`): "terminal in db (g7)
  closed after 12m 04s: exited 0". `meta` is the short id, the exit code and the reason.
- `file_downloaded` / `file_uploaded` (info): "`lhelge` downloaded /tmp/b3.dump (1.2 GiB) from
  db (g7)".

Each event carries who (the session's GitHub login, when known: the startup sweep's
`terminal_closed` has none), the stack, service and generation. `terminal_opened` carries the
command as argv (escaped and joined); `terminal_closed` is tied to it by the session's short id
in both metas, and the session's start and end are the `at` of the two events, with the duration
in the closing message. File events carry the path and size, and no command. The command line,
and the text of an `error: …` reason, are redacted for the stack's secret values of 4 or more
characters, as architecture §5.5 redacts exec output. **Nothing typed or shown is
recorded.** Not in the event log, the log store (ADR-0067) or hoster's own tracing, which logs
session ids and lifecycle only. The notifier (ADR-0058) mails none of these kinds.

### 8. File transfer: in this epic, as separate tasks

The motivating upgrade cannot be done without moving the dump, and base64 through the terminal
does not scale to gigabytes. So transfer is in the same epic, as a feature that also stands on its
own (no WebSocket, and no `sh` in the image):

- **Download**: a path (a single regular file, or a symlink to one) in a running managed
  container. hoster reads `GET /containers/{id}/archive?path=` and streams the one file in the
  tar out as `application/octet-stream` with its name. A symlink arrives as a regular file with
  the target's content under the link's name. A directory is refused ("make an archive in the
  terminal first"). No size cap, and nothing is spooled.
- **Upload**: a multipart POST (CSRF as usual) with a target directory. The body is spooled to a
  temporary file in the state directory, then sent as a one-entry tar with
  `PUT /containers/{id}/archive?path=<dir>&noOverwriteDirNonDir=true`. The owner is the
  container's user (`copyUIDGID=true`, as ADR-0057's second tar) and the mode is `0644`.
  Uploads are capped at 4 GiB (`DefaultBodyLimit` on that route only). The spool is deleted
  afterwards and at startup.
- **Overwrite.** Podman's `PUT` replaces an existing file whatever the flags. So "replace only
  when overwrite is ticked" is hoster's own check: it stats the target path first (the archive
  stat of architecture §1.7) and refuses an existing file unless the box is ticked. A file created
  between the check and the `PUT` is replaced.
- **The upload's timeout.** Podman answers the `PUT` only after it has written the whole body, so
  that request runs under a timeout of its own, sized for a 4 GiB upload, not under the 120 s
  client timeout of hoster's bollard client.
- A path inside a volume mount writes to the volume, and a path elsewhere to the container's
  layer, which a redeploy discards. The page says which one the path is, from the container's
  mounts.
- Both work without JavaScript (a form and a link), on the terminal page and as their own small
  page for a container.

### 9. The browser terminal (amends ADR-0054 and ADR-0060)

A terminal emulator good enough for psql, less and vi is not something to write in-house.
**xterm.js 6** (`@xterm/xterm`, MIT) and two of its addons, fit (`@xterm/addon-fit`) and WebGL
(`@xterm/addon-webgl`), are **vendored unmodified** as their prebuilt files (`lib/xterm.js`,
`css/xterm.css`, `lib/addon-fit.js`, `lib/addon-webgl.js`). They are listed in
`assets/VENDORED.md` with the licence, served content-hashed and loaded only on the terminal
page. hoster's own `assets/terminal.js` follows ADR-0060's rules. It opens the socket, encodes
the control messages, watches resize with a `ResizeObserver`, and sets the theme from the
Catppuccin custom properties of `hoster.css` (Mocha or Latte, ADR-0054), again when the colour
scheme changes. Its pure parts are tested by `node --test`. The page needs JavaScript, and says
so in a `<noscript>`. That is the one exception to progressive enhancement, because a terminal
has no form equivalent. File transfer keeps working without it.

**Renderer.** The WebGL renderer, loaded before the terminal opens, where the browser has WebGL2.
Without WebGL2, and after a WebGL context loss (the addon is disposed), the DOM renderer is the
fallback. xterm.js 6 has no canvas renderer.

**CSP.** xterm.js's core always injects one `<style>` element (its scrollbar colours), and the
DOM renderer injects two more and sets `style` attributes. ADR-0054's `style-src 'self'` blocks
all of them, which leaves console errors with WebGL and a broken DOM renderer. So the **terminal
page alone** is served with `style-src 'self' 'unsafe-inline'`. Its other directives, and the
whole policy of every other page, stay as ADR-0054 has them. Scripts stay `'self'` only. The
spike ran the DOM renderer only under the strict policy, so its rendering under the relaxed one
is verified when the page is built.

### 10. Left out for now

- A shell on the host, in any form.
- Recording or replaying sessions, and any record of input or output.
- Reattaching after a disconnect (no tmux-like resume), and sharing a session between tabs.
- Terminals in **stopped** services: a throwaway debug container with the service's image and
  volumes would help with a db that will not start. It is a follow-up with its own ADR.
- Terminals in images without `sh` (§1).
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
- **Ending a session by hanging up the TTY** (closing stdin, then the attach connection), as the
  draft planned: the spike found that it never ends the exec.
- **The host `kill(-pgid)` for root and the in-container kill for everyone else**: root
  terminals would then work without `sh`, but there would be two paths to keep right, and the
  PID-1 hazard is the same on both.
- **Signalling only the shell, or relying on `init = true` alone**: the first crash-restarts a
  Postgres running as PID 1 when psql is open; the second depends on every stack setting it.
- **Allowing terminals without `sh` and leaving their process to end with the container**: a
  session hoster cannot end would leave its process running until the container stops, against
  §5's promise that nothing is left running.
- **A persisted sessions table** for crash recovery: exec inspect's `ProcessConfig.tty` and
  `Running` find leftovers without one.
- **An idle timeout on input only**: it would cut a long `pg_restore`, the case this exists for.
- **Running every terminal as container root**: differs from `podman exec` and puts root files
  in volumes. The in-container kill works for every user, so it is not needed.
- **Keeping the strict CSP on the terminal page**: works with WebGL only, with two console errors
  per open and per theme change and the scrollbar rules copied into `hoster.css`, and leaves no
  renderer for a browser without WebGL2.
- **Patching the vendored `xterm.js`** to use a constructable stylesheet: a hand-edited file to
  redo on every upgrade, and the DOM renderer would still be blocked.
- **xterm.js 5.5 with its canvas addon**: works under the strict CSP, but it is the previous
  major line, and the canvas addon has no release for 6.
- **Transfer as a follow-up**: the upgrade it was asked for would wait for it.

## Consequences

- hoster can now run arbitrary commands in containers on the operator's behalf. The admin login
  (ADR-0031) is the only gate, so a stolen admin session now means code execution inside every
  stack's containers. Before, it meant redeploying arbitrary images, which was already the same
  power.
- Images without `sh` get no terminal. File transfer still works there.
- Ending a terminal while a job runs can still orphan its children to PID 1. The guide
  recommends `init = true` for database services.
- The terminal page allows inline styles. Inline scripts stay blocked, so an injection there could
  restyle the page but not run code. Every other page keeps the strict policy.
- The first vendored library since HTMX, and a large one: about 745 kB of JavaScript and CSS,
  served uncompressed once per version and only on the terminal page. Upgrading xterm.js is
  deliberate, as for HTMX (ADR-0021).
- A deploy or a crash can end a terminal session. The UI warns before a deploy, and the guide
  tells operators to write long jobs' output to a file or keep them verbose.
- New event kinds appear in the Events page's operator group. No migration is needed, since
  `kind` is text.
- `axum`'s `ws` feature enters the release binary.

## Correction (2026-12-18)

§1 names "the Containers page" as the second place to open a terminal from. There is no such
page: ADR-0054 folded the containers into the stack pages, and `GET /containers` redirects to
`/stacks`. The second entry point is each running container row of another generation (a deploy's
overlap window) in the services table of the stack overview, which opens the terminal page with
that generation picked (`?generation=`). The first entry point, the running service row, is as
stated.
