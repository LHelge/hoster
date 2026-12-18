# Spike: TTY exec sessions in rootless podman, and archive transfer

- Task: Bears `nqr.pz`, for draft ADR-0076 §2, §4, §5 and §8 (decision task `nqr.th`)
- Date: 2026-12-18
- Prototype: a throwaway bollard program and throwaway proxy tests, not committed. The
  commands and the calls they made are quoted below, so each finding can be checked again.
- This note is input for the owner's decision, not a decision.

## What weakens or changes ADR-0076 (read this first)

1. **Nothing hangs up a TTY exec.** Closing stdin and then dropping the attach connection does
   **not** end the exec, for container root as much as for a non-root user. Podman (conmon)
   keeps the pty open, the shell gets no `SIGHUP`, and exec inspect still says `Running` with the
   same PID 10 s later (an idle shell and one with a foreground job, as root and as `postgres`;
   the table below lists each run). §5's second step ("closes the attach connection, so the TTY hangs up
   and the shell gets `SIGHUP`") does not happen. The exec cannot be re-attached either: a second
   start answers 500 `can only start created exec sessions`. **Every** ending that is not the
   command's own exit therefore needs a signal.
2. **The signal works for both users.** For container root, `kill(-pgid, SIGHUP)` from hoster's
   uid under the unit's sandbox ends the exec (exit 129), as §5.5 does for `health.exec`. For a
   non-root user it fails with `EPERM`, as expected, but **the in-container fallback works**: a
   second exec as the same user, `["sh", "-c", "kill -HUP -<pgid>"]`, with the pgid read from
   `/proc/<host pid>/status` (`NSpgid`), which hoster can read under the sandbox. The exec ended
   with 129 within 0.5 s. So acceptance point 3 (neither works) does not apply. But the fallback
   is the **normal** path for every non-root terminal, not a rare one, and it needs `sh` in the
   image (see "The fallback's shape" below).
3. **Ending a session by signal can crash-restart Postgres.** When the shell (the exec's process
   and session leader) dies, its foreground job is re-parented to the container's PID 1 and the
   kernel sends that job `SIGHUP`. In the official `postgres` image without `init`, PID 1 is the
   postmaster. It reaps the job, logs `untracked child process (PID 93) was terminated by signal
   1: Hangup`, **terminates every server process and runs crash recovery**. Seen with `sleep 600`
   and with `psql` in the foreground, which is the motivating case (psql or pg_dump open in the db
   container when the tab closes). It does not happen with an idle shell, with `init = true`
   (catatonit as PID 1), or when hoster sends `SIGHUP` to the foreground process group first and
   to the shell 0.5 s later (tried with `psql`). This applies to the root path as much as to the fallback. ADR-0076
   does not cover it; it is a choice for the owner (below).
4. **`resize_exec` before start fails** with 500 `exec session state improper`. `ConsoleSize:
   [rows, cols]` at create sets the first size; resizes after start work. Without either, the TTY
   is 0×0.
5. §4's assumption about HTTP/2 holds: Pingora 0.9.1 does not advertise RFC 8441, and Chromium
   opens the WebSocket on a separate HTTP/1.1 connection. Firefox was not checked.
6. §8's transfer works as drafted, with three details: an upload **silently replaces** an existing
   file (no query flag prevents it), a symlink download yields a regular file under the link's
   name, and the upload must finish within bollard's 120 s client timeout (read in bollard's
   source, not exercised).

### Choices for the owner (for `nqr.th`)

- **How to end a session.** (a) Always the in-container `sh -c "kill -HUP …"` exec, as the
  container's user, for root too: one path. (b) The host `kill(-pgid)` for root and the exec for
  everyone else: two paths, but root works without `sh`. Either way §5's step 2 goes away and the
  `Running` check after 2 s stays.
- **The PID-1 hazard.** (a) Signal the foreground process group first (`tpgid`, field 8 of
  `/proc/<host pid>/stat`, mapped to the container's numbering through
  `/proc/<tpgid>/status` `NSpid`), wait briefly, then the shell. This avoided the restart for
  `psql`, but a foreground job's own children and background jobs can still be orphaned.
  (b) The guide recommends `init = true` for any service whose PID 1 treats unknown children as
  crashes (Postgres is the known one). (c) Both. The spike recommends (c).
- **Images without `sh`.** The default command needs `/bin/sh` anyway. A non-root terminal with
  an operator-given command in an image without `sh` could not be ended before the container
  stops. Refuse it, or accept a leftover process that ends with the container (§5's last
  sentence).

## Setup

- Arch Linux, kernel 7.3.7, systemd 262, **podman 6.2.1** rootless with **crun 1.31** and overlay
  (the task says 6.1.x; this machine has 6.2.1, and runc is not installed, so runc was not
  checked), compat API `/v1.44` through bollard 0.22.0 (`negotiate_version`), Pingora 0.9.1,
  Chromium 158.
- Containers: `alpine:3.22` (`sleep infinity`, busybox `sh`), `postgres:18` (Debian, bash,
  `POSTGRES_PASSWORD` set, no `init`), the same with `--init`, and `alpine:3.22` with
  `-u 1000:1000 -v nqrpz-vol:/data` for the archive checks.
- **"Under the unit"**: the spike program ran under `systemd-run --user --pipe --wait` with every
  `[Service]` hardening property of `deploy/systemd/hoster.service`: `NoNewPrivileges`,
  `PrivateUsers=yes` (its `/proc/self/uid_map` read `1000 1000 1`), `PrivateTmp`, `PrivateIPC`,
  `KeyringMode=private`, `ProtectSystem=strict`, `ProtectHome=read-only`,
  `ProtectKernelTunables`, `ProtectControlGroups`, `ProtectHostname`, `RestrictNamespaces`,
  `RestrictRealtime`, `RestrictSUIDSGID`, `LockPersonality`, `MemoryDenyWriteExecute`,
  `RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6`, `SystemCallArchitectures=native`,
  `SystemCallFilter=@system-service ~@privileged`. Not verified: the installed unit running a real
  hoster binary, and a host with `kernel.apparmor_restrict_unprivileged_userns=1` (Ubuntu), where
  systemd skips the namespace directives.
- The exec calls, as the program made them (bollard):

  ```rust
  docker.create_exec(container, ExecConfig {
      attach_stdin: Some(true), attach_stdout: Some(true), attach_stderr: Some(true),
      tty: Some(true),
      env: Some(vec!["TERM=xterm-256color".into()]),
      cmd: Some(vec!["/bin/sh".into(), "-c".into(),
          "command -v bash >/dev/null 2>&1 && exec bash || exec sh".into()]),
      user: Some("postgres".into()),            // or None for the container's user
      console_size: Some(vec![40, 100]),        // only in the ConsoleSize run
      ..Default::default()
  });
  docker.start_exec(&id, Some(StartExecOptions { detach: false, tty: true, output_capacity: None }));
  docker.resize_exec(&id, ResizeExecOptions { height: 50, width: 132 });
  // ending: input.shutdown(), then drop input and output (the upgraded connection)
  ```

## Findings: the exec

### Input, output and resize

| Check | Result |
|---|---|
| Input reaches the process | Yes. `stty size; echo TERM=$TERM; id; tty` printed `TERM=xterm-256color`, `uid=999(postgres)` with `User: postgres`, root without `User`, `/dev/pts/0`. |
| Output framing | Raw. `curl -i -H 'Connection: Upgrade' -H 'Upgrade: tcp' -d '{"Detach":false,"Tty":true}' …/exec/<id>/start` answers `101 UPGRADED` with `Content-Type: application/vnd.docker.raw-stream`, and the bytes after the head are the terminal's (`hi\r\n`), no 8-byte header. bollard yields `LogOutput::Console` items with the chunks as read, not split at newlines: a prompt without a newline (`postgres@…:/$ `) arrives at once. |
| Line endings, escapes | The TTY's own: `\r\n`, bash's bracketed paste (`\e[?2004h`), busybox `sh`'s cursor query `\e[6n` after each prompt. The browser terminal answers that query. |
| `resize_exec` before start | **500** `cannot resize … exec session … as it is not running: exec session state improper`. |
| `ConsoleSize` at create | Honoured: `[40, 100]` gives `stty size` `40 100` at once (sh and bash). |
| No size at all | 0×0: busybox `stty size` fails (`stty: standard input`), bash reports `0 0`. |
| `resize_exec` after start | Works: `stty size` then shows `50 132`. psql's pager uses the new size. |
| A session idle for 130 s | Still works ("Long session" below). |

### Ctrl-C and psql

- `sleep 100; echo not-interrupted`, then `\x03` 1 s later: the TTY echoes `^C`, the prompt
  comes back, `echo rc=$?` prints `rc=130`, and `not-interrupted` never appears. Same in busybox
  `sh` as root and in bash as `postgres`.
- `psql` as `postgres` (Cmd `["psql"]`, resized to 20×80): `select generate_series(1,100)`
  switches to the alternate screen (`\e[?1049h`), shows rows 1–17 and a `:` prompt; a space
  pages to 36; `q` leaves the pager (`\e[?1049l`) back to `postgres=# `; `\q` ends the exec with
  exit 0 and a clean end of stream.

### What ends a running TTY exec

The program opened the default shell, optionally typed `sleep 600` (or `psql`) into it, read the
exec's host PID from exec inspect, then: `input.shutdown()` (a write half-close), 2 s, then
dropped both halves of the upgraded connection, then exec inspect and `ps -eo
pid,pgid,sid,user,stat,args` in the container every second for 10 s.

| User | Foreground | After stdin close (2 s) | After the connection dropped (10 s) |
|---|---|---|---|
| root (alpine, `sh`) | idle prompt | `Running`, same PID, no output | `Running`, same PID; `sh` still in `ps` |
| root (alpine, `sh`) | `sleep 600` | the same | the same; `sh` and `sleep 600` in `ps` |
| `postgres` (bash) | `sleep 600` | the same | the same; `bash` (`Ss`) and `sleep 600` (`S+`) in `ps` |
| `postgres` (bash) | idle prompt / `psql` | (connection dropped without closing stdin first) | `Running`; `bash`, `psql` and its backend in `ps` |

So neither step ends anything. The exec is its own session and process-group leader (`NSpid`,
`NSpgid` and `NSsid` are equal), and a foreground job is a separate group in the same session.

**Signals that did end it** (each run under the sandbox, after the 10 s above):

- **Root, from the host.** `getpgid(<host pid>)` then `kill(-pgid, SIGHUP)`: `Ok`, and exec
  inspect shows `Running: false`, exit **129** 1 s later. The foreground `sleep` is gone too
  (`Z` under PID 1).
- **Non-root, from the host.** `kill(-pgid, SIGHUP)` → `EPERM` (`Operation not permitted`).
- **Non-root, in-container fallback.** `/proc/<host pid>/status` is readable under the sandbox
  (`Uid: 65534 …`, the overflow uid, since the subuid is not mapped; `NSpid: 1947671 92`,
  `NSpgid: 1947671 92`, `NSsid: 1947671 92`; the last value is the container's). A second exec
  as the same user, `["sh", "-c", "kill -HUP -92"]`, without TTY or stdin: exit 0, and the
  terminal exec shows `Running: false`, exit **129** within 0.5 s. Same with `psql` in the
  foreground.

**The fallback's shape.** The first attempt used argv `["kill", "-HUP", "-92"]`. It worked but
procps-ng's `/usr/bin/kill` (postgres image) **exits 1 even when it delivered the signal**
(`kill -HUP -121; echo rc=$?` → `rc=1`, the group gone). busybox `kill` rejects `--`
(`kill: invalid number '--'`). `debian:trixie-slim` has **no `kill` binary** at all, only the
shell builtin. `sh -c "kill -HUP -<pgid>"` uses the builtin, works in dash, bash and busybox, and
exits 0. hoster should judge success by exec inspect, not by the kill's exit code.

**The PID-1 hazard** (finding 3 above). With `nqrpz-pg` (postmaster as PID 1), the fallback with
`sleep 600` or `psql` in the foreground was followed in the container log by:

```text
LOG:  untracked child process (PID 93) was terminated by signal 1: Hangup
LOG:  terminating any other active server processes
LOG:  all server processes terminated; reinitializing
LOG:  database system was not properly shut down; automatic recovery in progress
```

and every background worker had a new PID. With an idle shell, nothing was logged. With the same
image and `--init` (`/run/podman-init` as PID 1, postmaster as PID 2), `psql` in the foreground:
nothing logged, workers unchanged. With `nqrpz-pg` again and the foreground group signalled first,
`["sh", "-c", "kill -HUP -161; sleep 0.5; kill -HUP -160"]` (161 from `tpgid` in
`/proc/<host pid>/stat`, 1953638 on the host, mapped through `/proc/1953638/status` `NSpid`):
exit 129, nothing logged. The alpine container shows the same re-parenting: the killed foreground
`sleep` stays as a zombie under `sleep infinity` (PID 1), which never reaps it.

### Exec inspect and `ExecIDs` (for the startup sweep)

- Compat exec inspect reports `ProcessConfig.tty: true` (also `user`, `entrypoint`,
  `arguments`) before start, while running and after exit. A `health.exec`-style exec reports
  `tty: false`.
- Container inspect lists the session in `ExecIDs` **from create on**, while it runs, and **after
  it has exited** until it is removed (a finished session from an earlier run was still listed).
  The sweep must therefore inspect each ID and act only on `Running: true` with `tty: true`.
- `Pid` is the host PID while running and 0 after; `ExitCode` is 0 until the exec ends.

### Container stop and removal during a session

A session with `sleep 600` in the foreground, then a call through bollard:

| Call | Took | The attached stream | Exec inspect afterwards |
|---|---|---|---|
| `stop_container` `t=10` (alpine, PID 1 `sleep infinity` ignores SIGTERM) | 10.1 s | clean end of stream (no error) when stop returned | `Running: false`, exit **137** |
| `stop_container` `t=10` (postgres, as `postgres`) | 0.12 s | clean end of stream | exit **137** |
| `remove_container` `force=true` (alpine) | 10.1 s | clean end of stream | **404** `no such exec session` |

So the stream's end alone does not tell a container stop from the command's exit. Exit 137 with
the container no longer running, or a 404, means the container went away.

### Long session

A shell left idle for 130 s through bollard (whose 120 s client timeout covers a request only
until its response head, here the `101`): `echo still-here` then printed `still-here`, and
`exit` ended the exec with 0 and a clean end of stream. The timeout does not limit a session.

## Findings: the proxy and the browser

Throwaway tests in `src/proxy/tests.rs`, using its harness (not committed):

- **WebSocket on a Unix-socket admin route.** `admin.example.com` is a reserved host
  (`Reserved::with_unix_host`, "admin UI") whose upstream is an Axum app on a Unix socket with a
  WebSocket echo at `/ws`. A handshake through `:443` (HTTP/1.1, with `Origin`) got `101` with
  `sec-websocket-accept`, a masked text frame came back, and so did another after 3 s of silence.
  Three runs, all passed. Not checked: hoster's real admin app (it has no WebSocket route yet) and
  a silence longer than the read timeout (the epic's proxy test).
- **h2 SETTINGS.** The server's SETTINGS frame on an h2 connection to `hoster.example.com` (and
  to a stack host) is `[(MAX_CONCURRENT_STREAMS, 100), (INITIAL_WINDOW_SIZE, 65536)]`: no
  `SETTINGS_ENABLE_CONNECT_PROTOCOL` (0x8), so no RFC 8441.
- **Chromium 158** (headless, `--host-resolver-rules=MAP admin.example.com 127.0.0.1:<port>`,
  `--ignore-certificate-errors`, `--log-net-log`) loaded a page from `admin.example.com` whose
  script opened `wss://admin.example.com/ws`. The page reported `page:h2 ws-open ws-echo:ping`.
  The net log shows the page on an `h2` session and the WebSocket job on a **new TLS socket with
  `next_proto: "http/1.1"`**.
- **Firefox: not verified** (not installed here). The fallback is the same in principle (no
  extended CONNECT advertised), but it was not observed.

## Findings: the archive API

`curl --unix-socket … /v1.44/containers/nqrpz-arch/archive?path=…` on a running container with
`User 1000:1000` and a named volume at `/data` (bollard's `download_from_container` and
`upload_to_container_streaming` send the same requests; they were read in its source, not run):

- **Download** (`GET`) answers `application/x-tar` with `X-Docker-Container-Path-Stat`:
  - a file in the volume (`/data/v.txt`) or the layer (`/tmp/f.txt`): one entry, named by the
    base name, with the file's owner and mode;
  - **a symlink** (`/tmp/link` → `/tmp/f.txt`): one **regular file** entry named `link` with the
    target's content. The stat header describes the link (`mode` with Go's symlink bit
    134217728, `size` 10, `linkTarget` `/tmp/f.txt`, `name` `f.txt`);
  - a directory (`/tmp/d`): the whole tree (`d/`, `d/a`); the stat has `isDir: true`;
  - a missing path: 404 JSON.
- **Upload** (`PUT`, one-entry tar, header uid/gid 0, mode 0644):
  - into the volume (`path=/data`) and into the layer (`path=/tmp`), with
    `copyUIDGID=true&noOverwriteDirNonDir=true`: 200, owner **1000:1000**, mode 0644. On the host
    the volume's `_data` holds the file (100999 outside the namespace, 1000 inside `podman
    unshare`), so it really is in the volume;
  - without `copyUIDGID`: owner 0:0, the header's;
  - into a missing directory (`path=/data/newdir`): 200, the directory is created 1000:1000;
  - **over an existing file: 200 and the file is replaced**, whatever the flags;
  - a file over an existing directory with `noOverwriteDirNonDir=true`: 500 `file exists`;
  - `path` naming a file: 500 `… exists but is not a directory`;
  - the file's mtime is the header's (0 gives 1970-01-01).
- **3 GiB each way.** Download: `curl … archive?path=/data/big.bin | tar -xOf - | sha256sum`
  matched the in-container `sha256sum`; 17 s; the podman service's `MemoryPeak` 40 MB.
  Upload: `tar -C <dir> -cf - up.bin | curl -T - -X PUT …` (chunked request body): 200 after
  6.7 s, owner 1000:1000, hash equal. The podman service's cgroup peaked at 21 MiB anonymous
  memory and 2.9 GiB page cache: the write is streamed, but the page cache of what podman writes
  is charged to `podman.service`.
- **bollard's timeout.** bollard wraps each request in its client timeout (hoster's is 120 s)
  until the response head arrives. For a download that is only the start, so a slow browser is not
  cut off. For an upload podman answers after it has written the whole body, so the transfer
  into the container must finish within the timeout (3 GiB took 6.7 s here, from local disk to a
  local volume). From bollard 0.22.0's source (`Docker::execute_request`), not exercised.

## Cleanup

Every container, volume and temporary file named `nqrpz-*` was removed after the runs. Finished
exec sessions went with their containers.
