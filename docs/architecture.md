# hoster — architecture

Status: draft, 2026-11-07. Decisions referenced as **ADR-NNNN** are settled (see [adr/](adr/)).
Items marked **OQ-NN** are open; see [open-questions.md](open-questions.md).

## 1. Verified against

The library behaviour this design depends on was checked against crate sources and live systems on
2026-11-07, not taken from memory.

| Topic | Version checked | How it was checked | Finding |
|---|---|---|---|
| Pingora | `pingora` / `pingora-core` / `pingora-proxy` / `pingora-rustls` **0.9.1** (released 2026-11-03), MSRV 1.85 | crate source | See §1.1. |
| Pingora + rustls dynamic certs | pingora-core 0.9.1, `listeners/tls/rustls/mod.rs` | crate source | `TlsSettings::set_cert_resolver(Arc<dyn ResolvesServerCert>)` exists. When it is set, cert/key paths are ignored. The rustls backend does **not** call `TlsAccept::certificate_callback`; it logs a warning pointing to `ResolvesServerCert`. That callback only works on the OpenSSL/BoringSSL backends. `pingora-rustls` depends on `rustls 0.23` with the **`ring`** provider and installs it as the process default. Current rustls is 0.23.49, which deprecates its `ring` provider. `install_default` does nothing when a default exists, so hoster installs **aws-lc-rs** first (`src/tls.rs`, ADR-0074). |
| instant-acme | **0.8.6** | crate source + `examples/provision.rs` | See §1.2. |
| bollard | **0.22.0** (bollard-stubs `=1.57.0-rc.29.10.0`) | crate source | See §1.3. |
| ghcr tag → digest | registry API, live | `curl` against `ghcr.io` | See §1.4. |
| Rootless podman, 127.0.0.1 publishing | podman **6.1.4**, netavark, pasta 2026_10_02, rootless | live probe through the compat API | See §1.5. |
| Supporting crates | `arc-swap` 1.9.3, `tokio` 1.54.1, `sqlx` 0.9.0 (ADR-0022) | crates.io | Current versions; no API concerns. |
| GitHub Actions OIDC (OQ-29) | discovery document, live | `curl` of `token.actions.githubusercontent.com/.well-known/openid-configuration` | Issuer `https://token.actions.githubusercontent.com`, JWKS at `/.well-known/jwks`, RS256. Claims include `repository_id`, `ref`, `ref_protected`, `environment`, `job_workflow_ref` and `jti`. |
| Admin UI stack (ADR-0021) | `axum` 0.8.9, `askama` 0.16.1, `oauth2` 5.0.0, `tower-sessions` 0.15.0, htmx.org **4.0.1** (npm, 2026-11-01; npm `latest` tag still points at 2.0.11, `next` at 4.0.1) | crates.io / npm registry | Versions noted for the plan. APIs not yet exercised. |
| Pingora Unix-socket upstreams | pingora-core 0.9.1 | crate source | `HttpPeer::new_uds(path, tls, sni)` exists, so the proxy can reach the admin Axum app over a Unix socket (ADR-0031). |
| Exec API, exec session removal, `Healthcheck NONE` (ADR-0056) | podman **6.1.4** (runc, rootless), bollard 0.21.1, checked 2026-11-09 | live, through the compat API and the podman-gated tests in `src/runtime/podman.rs` | See §1.6. |
| Container archive upload (ADR-0057) | podman **6.1.4** (runc, rootless, overlay); 5.7.0 and 5.4.2 rootful (crun); 5.7.0 rootless (CI, `ubuntu-26.04`); bollard 0.21.1 (source), checked 2026-11-10 | live through the compat API (curl); bollard's upload options checked in crate source; CI's live tests | See §1.7. |
| Resource limits, `ShmSize`, `Tmpfs`, `Init`, `OOMKilled` (ADR-0059) | podman **6.1.4** (runc 1.5.2, rootless, cgroup v2, systemd 262); delegation and crun in a throwaway Debian 13 systemd container (systemd 257, podman 5.4.2, crun 1.21); catatonit packages of Debian 13, Ubuntu 22.04/24.04 and Fedora 43; checked 2026-11-10 | live, through the compat and libpod APIs, the CLI and systemctl | See §1.8. |
| Container stats, storage root (ADR-0066) | podman **6.1.4** (rootless, cgroup v2), compat API `/v1.44`, bollard 0.21.1, checked 2026-11-12 | live through the compat API (curl) and the podman-gated `stats_and_storage_root_on_real_podman` test; bollard's stats types in crate source | See §1.9. |
| TTY exec, WebSocket fallback, archive transfer (ADR-0076) | podman **6.2.1** (crun 1.31, rootless, overlay), bollard 0.22.0, Pingora 0.9.1, Chromium 158; the client under the unit's sandbox via `systemd-run --user`; checked 2026-12-18 | live through bollard, the compat API (curl), throwaway proxy tests and headless Chromium | See §1.10 and `docs/spikes/terminal-exec.md`. |
| Disk usage, `system df` (ADR-0078) | podman **6.2.1** (rootless, overlay), compat API `/v1.44` and unversioned, bollard 0.22.0 (source); podman **5.4.2** from its source (`pkg/api/handlers/compat/system.go`, `pkg/domain/infra/abi/system.go`), checked 2026-12-19 | live through the compat API (curl) and the podman-gated `disk_usage_on_real_podman` test | See §1.11. |

### 1.1 Pingora 0.9.1

- **How `Server::run` works.** `Server::run(self, RunArgs)` blocks the calling thread. It builds
  its own tokio runtimes: one per service, sized by `ServerConf::threads` or a per-service
  override, plus a one-thread "Server" runtime for the main loop. It returns after shutdown.
- **Avoid `run_forever`.** `Server::run_forever()` calls `std::process::exit(0)`, and daemon mode
  forks. hoster uses neither.
- **Shutdown is pluggable.** `RunArgs { shutdown_signal: Box<dyn ShutdownSignalWatch> }` takes any
  async `recv() -> ShutdownSignal`, with variants `GracefulUpgrade`, `GracefulTerminate` and
  `FastShutdown`. The default watcher installs SIGQUIT/SIGTERM/SIGINT handlers. hoster supplies a
  channel-backed watcher instead, so signals stay with the orchestrator.
- **Readiness.** `Server::watch_execution_phase()` returns a broadcast receiver of
  `ExecutionPhase` (`Bootstrap` → `Running` → `GracefulTerminate` → … → `Terminated`). hoster uses
  `Running` as its "proxy is up" signal. Caveat (found while implementing): `Running` is sent
  when the main loop starts, *before* the service tasks bind their listeners, and a bind failure
  only panics inside the service task; Pingora keeps running without the listener. hoster
  therefore checks the listen address with a plain `bind` before spawning the thread and, after
  `Running`, waits until a TCP connect to the listener succeeds.
- **The grace period is a fixed sleep.** On `GracefulTerminate` Pingora sleeps the whole
  `grace_period_seconds` (an uninterruptible `thread::sleep`), even with no requests in flight.
  A later `FastShutdown` cannot cut it short, so a fast shutdown waits only briefly for the
  thread and then exits without it.
- **Grace period default.** `grace_period_seconds` defaults to **300 s**, and
  `graceful_shutdown_timeout_seconds` to 5 s. Both must be set explicitly so they fit systemd's
  `TimeoutStopSec`.
- **Running on its own thread is supported.** Nothing in `run` requires the main thread, so
  hoster runs it on a `std::thread` next to the orchestrator's tokio runtime. tokio channels work
  across runtimes.
- **Per-peer timeouts.** `PeerOptions` on `HttpPeer` exposes `connection_timeout`,
  `total_connection_timeout`, `read_timeout`, `write_timeout` and `idle_timeout`.
- **Proxy hooks.** `ProxyHttp` provides `early_request_filter`, `request_filter`, `upstream_peer`,
  `upstream_request_filter`, `response_filter`, `logging` and others. `logging` runs once per
  request on success or fatal error.

### 1.2 instant-acme 0.8.6

- **Flow.** `Account::builder()?.create(&NewAccount{..}, directory_url, None)` returns
  `(Account, AccountCredentials)`. `AccountCredentials` is serde (de)serializable for
  persistence, and `AccountBuilder::from_credentials` restores an account. An order goes
  `account.new_order(&NewOrder::new(&[Identifier::Dns(..)]))` → `order.authorizations()` →
  `authz.challenge(ChallengeType::Http01)`.
- **What to serve for HTTP-01.** The `ChallengeHandle` derefs to `Challenge { token, .. }`, and
  `key_authorization().as_str()` is the response body for
  `/.well-known/acme-challenge/<token>`. Then `set_ready()` → `poll_ready(&RetryPolicy)` →
  `finalize()` → `poll_certificate(&RetryPolicy)`.
- **Key generation needs `rcgen`.** `finalize()` generates the key (ECDSA P-384 since 0.8.6, P-256
  before; ADR-0073) and CSR and returns the private key PEM, but only with the `rcgen` feature.
  `finalize_csr()` takes your own CSR.
- **Renewal info.** ARI (`Account::renewal_info`, RFC 9773) is available behind the `time`
  feature.
- **Crypto provider.** hoster builds it with the `aws-lc-rs` feature (ADR-0074). Its HTTP client
  uses the process default rustls provider, so that must be installed before the account is.

### 1.3 bollard 0.22.0

- **Podman is supported directly.** bollard documents podman as a first-class target.
  `Docker::connect_with_podman_defaults()` probes `$DOCKER_HOST` →
  `$XDG_RUNTIME_DIR/podman/podman.sock` → `/run/user/$UID/podman/podman.sock` → system socket.
  `connect_with_unix(path, timeout, version)` is the explicit form.
- **Pitfall: the API version must be negotiated.** bollard's `API_DEFAULT_VERSION` is **1.57**, but
  podman 6.1.4's Docker-compatible API reports **`ApiVersion` 1.44** (`MinAPIVersion` 1.24). The
  client must call `Docker::negotiate_version()` right after connecting, which downgrades to the
  server's version. Pinning 1.44 is the alternative. A `/v1.53/_ping` happened to succeed, but
  hoster must not rely on podman accepting versions it does not advertise.

### 1.4 ghcr tag → digest

Checked live against a public image:

1. `GET https://ghcr.io/token?scope=repository:<owner>/<name>:pull&service=ghcr.io` returns
   `{"token": …}`. This works anonymously for public images. Private images need basic auth with
   a GitHub username and a token that has `read:packages` (ADR-0025).
2. `HEAD https://ghcr.io/v2/<owner>/<name>/manifests/<tag>` with `Authorization: Bearer <token>`
   and an `Accept` header listing the OCI index, Docker manifest list, OCI manifest and Docker v2
   manifest media types returns `200` and `Docker-Content-Digest: sha256:…`.
3. Without a token the registry answers `401` with
   `WWW-Authenticate: Bearer realm="https://ghcr.io/token",service="ghcr.io",scope="repository:…:pull"`,
   so the token step can also be discovered generically.
4. `GET /v2/<owner>/<name>/tags/list?n=1000` with the same pull token returns
   `{"name": …, "tags": […]}` and, when more remain, `Link: </v2/…/tags/list?…&last=…>;
   rel="next"` with a relative target. Checked live on 2026-11-11 for the update checker
   (ADR-0061) on ghcr (`immich-app/immich-server`: 33,317 tags, most of them per-commit and
   per-PR CI tags) and Docker Hub (`library/postgres`: 1,433 tags). A full list of the larger
   one took a few seconds; the client gives up past 100,000 tags or 1,000 pages.

For multi-arch images the digest is the **index** digest. hoster records and compares the
requested reference digest, stored in a container label, rather than podman's image ID, which is
platform-specific.

### 1.5 Rootless podman publishing on 127.0.0.1

Probed through the Docker-compat API on `/run/user/1000/podman/podman.sock`, the same path bollard
uses:

1. Created a user-defined network (netavark bridge).
2. Created a container on it with `HostConfig.PortBindings = {"8000/tcp": [{"HostIp": "127.0.0.1", "HostPort": "18777"}]}`.
3. Started it and observed:
   - The listener is `127.0.0.1:18777`, owned by podman's **`rootlessport`** process.
   - `curl 127.0.0.1:18777` → 200.
   - `curl <host public IP>:18777` → connection refused.
   - Inspect reported `Ports: {'8000/tcp': [{'HostIp': '127.0.0.1', 'HostPort': '18777'}]}`.
4. Cleaned up the container and network.

Container IPs live inside the rootless network namespace and cannot be reached from the host. This
is why published loopback ports are the only path from the proxy to a container, which matches
ADR-0007.

**Tearing down the namespace on Ubuntu 26.04 (podman 5.7.0, passt 0.0~git20260120, apparmor
5.0.2).** Checked on a fresh, stock Ubuntu 26.04.1 host on 2026-11-11 (Bears ghd); GitHub's
`ubuntu-26.04` runner does the same. When the last running container on the rootless network
namespace stops or is force-removed, podman kills its `pasta` process, and AppArmor refuses it:
the kernel logs `apparmor="DENIED" operation="signal" profile="pasta" signal=term peer="podman"`.
26.04's apparmor package ships `/etc/apparmor.d/podman`, an unconfined profile that only gives
podman the label `podman` in place of `unconfined`, and passt's `usr.bin.pasta` profile has no
`signal` rule for that peer. Through the compat API (and the CLI):

- The stop or forced remove answers **500** `removing container <id> network: … rootless netns:
  kill network process: permission denied` (a remove prefixes `cleaning up container <id>: `).
- It did its job all the same: inspect says `exited` after the stop and 404 after the remove;
  `pasta`, `aardvark-dns` and the netns directory are gone; a later start works. A second stop
  is a 304.
- A stop that leaves another container running is a 204. `podman unshare --rootless-netns true`
  reproduces it on its own.
- Adding `signal (receive) peer=podman,` to `/etc/apparmor.d/usr.bin.pasta` and reloading it
  ends the 500. passt has the same fix upstream ("apparmor: Fix signaling issues from podman",
  Ubuntu LP #2154379); 26.04's archive does not ship it yet. The profile has no `local/` include.

hoster does not touch the host for this: `PodmanRuntime::stop` and `remove` treat a 500 that
mentions `rootless netns` as done when inspect confirms it (not running, or gone), and log a
warning; anything else stays an error.

### 1.6 Exec and podman's healthchecks (podman 6.1.4)

Checked live on a rootless podman 6.1.4 with runc, through the compat API (curl and the
`TEST_HOSTER_PODMAN=1` tests `exec_*`, `a_timed_out_exec_*` and
`podman_never_runs_an_images_healthcheck`):

- **Exec.** bollard's `create_exec` / `start_exec` (attached, `Connection: Upgrade`) /
  `inspect_exec` work against podman. The attached output closes when the exec's main process
  exits, even while a backgrounded child still holds stdout (`sh -c "sleep 4 & echo hi"` returns
  at once). Exec inspect reports `Running`, the host `Pid` while it runs (0 after) and
  `ExitCode`. Exit 0, a non-zero exit and a shell's 127 (`sh: pg_isready: not found`) are plain
  exit codes.
- **Cannot run.** When the OCI runtime cannot execute argv[0], the output is podman's one line
  `Error: runc: exec failed: unable to start container process: exec: "<argv0>": <reason>: OCI
  …` followed by `Error: read unixpacket @->/proc/self/fd/13/attach: read: connection reset by
  peer`, with exit 127 (`executable file not found in $PATH`), 126 (`permission denied`) or
  **125** (a directory, `is a directory: OCI runtime error`). hoster drops the trailer and treats
  a 125/126/127 whose only output is that `Error: … OCI …` line as "cannot run".
- **Not running.** An exec create on a stopped container is HTTP 500 `can only create exec
  sessions on running containers: container state improper`. A container stopped while an exec
  runs ends the exec (non-zero exit); hoster reports both as "the container is stopping or
  stopped".
- **Timeout.** The exec is its own process-group leader with a host PID; `kill(-pgid, SIGTERM)`
  ends it and its children, and exec inspect then shows exit 143. Outside a user namespace
  (a shell, not the shipped unit) hoster's uid, as the owner of podman's user namespace, can also
  signal an exec running as a non-root container user (a subuid); under the unit's
  `PrivateUsers=yes` it cannot, so such an exec is abandoned (§5.5). When the client drops the
  attached start request before it is answered, podman still runs the command, but exec
  inspect reports the session exited with 125 and `Pid` 0 while it runs, so it can be neither
  watched nor signalled.
- **Session removal.** `POST /v4.0.0/libpod/exec/{id}/remove` with body `{}` answers 200, and a
  second removal a JSON 404 with cause `no such exec session`. libpod routes are served only under
  a version prefix: the unversioned `/libpod/exec/{id}/remove` is the router's plain-text
  `404 Not Found`, the same answer as a podman without the route, so hoster always sends a
  version (any supported one; it uses 4.0.0). Compat container inspect lists the remaining
  sessions in `ExecIDs`.
- **`Healthcheck {Test: ["NONE"]}`.** A docker-format image with a `HEALTHCHECK` (written by
  compat commit) gets podman's check on a systemd user timer in a container created without
  `Healthcheck`. With `NONE` the check never runs and `State.Health` is null. Through the compat
  API podman fills in its defaults (`Interval` 30 s) and still registers a transient
  `<id>-<hash>.timer`/`.service` pair, but the timer never elapses (`NextElapseUSecMonotonic=
  infinity`, no trigger); `podman create --no-healthcheck` registers none.

### 1.7 Container archive upload (podman 6.1.4, 5.7.0, 5.4.2)

Checked live on a rootless podman 6.1.4 with runc and overlay, through the compat API (curl;
bollard's `upload_to_container` sends the same `PUT /containers/{id}/archive?path=`). A nested,
rootful podman 4.9.3 (`quay.io/podman/stable:v4.9.3`) behaved the same for `copyUIDGID`,
`noOverwriteDirNonDir` and the 404 stat, and so did nested, rootful podman 5.7.0 (Ubuntu 26.04)
and 5.4.2 (Debian 13) with crun 1.21 (2026-11-10: `copyUIDGID` gives `999:1000 0400` for
`User: 999`, the `HEAD` stat follows `/var/run` to `/run`, a read-only root refuses writes).
ADR-0057 requires podman 5.4. Rootless 5.x was first run on 2026-11-10: podman 5.7.0 on GitHub's
`ubuntu-26.04` runner, by the live tests in `src/runtime/podman.rs` that CI's `podman` job now
runs on every PR (owner and mode as root and as `1000:1000`, a read-only root, restarts, refused
files leaving no container). The findings below held there. Stopping the last running container
on that runner answers `rootless netns: kill network process: permission denied`, which is not
about uploads (§1.5). No rootless 5.4 and no SELinux host were tested.

- **Upload.** Into a created, unstarted container it answers 200, also with `ReadonlyRootfs`;
  into a running read-only container it fails. Files keep the tar header's uid, gid and mode,
  survive stop/start and go away with the container.
- **`copyUIDGID=true`.** Files, and every missing parent directory the upload creates, are owned
  by the container's user (`redis:7-alpine` with `User=999`: `999:1000 0755`). Existing
  directories are left alone. Without it, missing parents are created `0:0 0755`. Explicit
  directory entries create them with the header's owner and mode, and a later `copyUIDGID`
  upload leaves them alone.
- **Stat.** `HEAD /containers/{id}/archive?path=` answers 200 with `X-Docker-Container-Path-Stat`
  (base64 JSON with `isDir`, `mode` and `linkTarget`, the resolved path) for an existing path,
  following symlinks (`/var/run` in `alpine:3.20`: `isDir`, `linkTarget` `/run`). It answers 404
  for a missing path, and also for a dangling symlink, but then with the stat header (`nginx`'s
  `/var/log/nginx/access.log` → `/dev/stdout` before start); creating a directory there fails
  with `mkdir …: file exists`.
- **Symlinked ancestors.** A file uploaded under a symlink to a volume path (`/var/run/app/x.conf`,
  empty volume at `/run`) answers 200 and is copied up into the empty volume at first start; later
  generations read the volume's copy, not their own.
- **Container user files.** With a `User` not in the image's `/etc/passwd` (`12345`), podman
  appends a line for it to `/etc/passwd` at start, also to an uploaded one. On RHEL-family hosts
  podman's `mounts.conf` can mount host directories under `/run/secrets/`.
- **Directories.** A file over an image directory (`/etc/apk`) replaces it by default; with
  `noOverwriteDirNonDir=true` it fails with `file exists`.
- **Volumes.** An upload under an image `VOLUME` that holds content is silently lost. A file at an
  ancestor of a volume mount (`/data`, volume at `/data/db`) uploads, but the start fails with 500
  `identifying source directory for copy up into volume …: not a directory`.
- **Read-only root.** With `ReadonlyRootfs`, `/run`, `/tmp` and `/var/tmp` are tmpfs; uploaded
  files there are copied in at each start with their mode and stay writable by root, while
  `/etc/app/a.conf` gives `Read-only file system`. `/dev/shm` files are lost.
- **Errors.** An owner outside the user namespace (uid 70000) fails with 500 `error setting
  ownership …` inside a multi-KB `copier.request` dump that contains host storage paths, and can
  leave a partial file behind.
- **User gid.** A numeric `User` listed in the image's `/etc/passwd` runs with its passwd gid
  (`999` in `redis:7-alpine` is `999:1000`); an unlisted uid gets gid 0.

### 1.8 Limits, runtime options and OOM (podman 6.1.4)

Checked live on rootless podman 6.1.4 with runc 1.5.2, cgroup v2 and systemd 262 (user manager
delegating `cpu memory pids`, the upstream default since systemd 252), through the compat and libpod
APIs and the CLI:

- **Fields.** `Memory`, `MemorySwap`, `NanoCpus`, `PidsLimit`, `ShmSize`, `Tmpfs` and `Init`
  are accepted without warnings, echoed by inspect and in force inside: `memory.max`,
  `memory.swap.max`, `pids.max`, `cpu.max` (`NanoCpus` 1.5e9 becomes `CpuQuota` 150000 /
  `CpuPeriod` 100000) and the `/dev/shm` size. `Init: true` makes PID 1 `/run/podman-init`
  (catatonit, bind-mounted from the host); a missing init binary fails at create ("container-init
  binary not found on the host", seen with the CLI).
- **Defaults when unset.** No memory or CPU cap (`cpu.max` `max 100000`), `PidsLimit` 2048 from
  containers.conf, `ShmSize` 65536000.
- **Swap.** `Memory` with `MemorySwap` unset, 0 or -1 gives `MemorySwap` = 2 × `Memory`
  (`memory.swap.max` equal to the limit). Only `MemorySwap` = `Memory` gives `memory.swap.max` 0.
- **Odd values.** `PidsLimit` 0 gives `pids.max` 1 (the container cannot fork), -1 gives `max`.
  `ShmSize` 0 falls back to the default. 4 MiB of memory is accepted (no podman floor, CLI
  included); 0.001 CPU is accepted and raised to `cpu.max` `1000 100000`, the kernel's minimum
  quota.
- **Tmpfs.** Podman appends `rprivate,tmpcopyup`. Without `mode=`, a path missing from the image
  (or 1777 there, like `/tmp`) comes out 1777, but an existing directory keeps its image mode and
  becomes `root:root`: `/var/cache/nginx` in `nginx-unprivileged` (`775 nginx:root`) turns
  `775 root:root` and uid 101 cannot write; with `mode=1777` it can. `noexec` really blocks exec
  (126). With `ReadonlyRootfs`, podman mounts unsized,
  exec-allowed tmpfs on `/tmp`, `/run` and `/var/tmp` (`read_only_tmpfs`, which only libpod can
  turn off); a `Tmpfs` entry replaces podman's mount at its path only. Tmpfs and shm pages are
  charged to the memory cgroup: writing past `memory` OOM-kills the writer.
- **OOM.** `State.OOMKilled` is false during a container's first run, even after a child was killed,
  and true at any later exit once an OOM kill happened in its cgroup, also with exit 0 or after a
  normal stop (143). It is sticky across `start`: after an OOM exit (137, true), starting the same
  container again shows `running` with true, and a later run that exits 1 without any OOM still
  reports true. Only a new container resets it. A killed PID 1 exits 137, with or without `Init`.
  The kernel picks the victim (`memory.oom.group` 0), so a child's allocation can kill PID 1. Podman
  emits no `oom` event, only `die`. While a container runs, the only signal is `oom_kill` in
  `/sys/fs/cgroup<State.CgroupPath>/memory.events`.
- **Controllers.** Compat `/info` reports `CpuCfsQuota` and `SwapLimit` false although both work.
  libpod `/info` `host.cgroupControllers` lists the controllers of podman's own cgroup, not what
  containers get: run from a cgroup with none it returns `[]`, yet a `--cpus 0.5 --memory 64m
  --pids-limit 50` container started from there gets all three, since containers land in libpod
  scopes under `user@<uid>.service`. What containers can use is that unit's `cgroup.controllers`,
  which `ProtectControlGroups=yes` leaves readable. A limit on an undelegated controller (`io`,
  `cpuset` here) is accepted at create and fails at start (HTTP 500 from runc; crun 1.21 likewise:
  "controller `cpuset` is not available"), leaving the container `created`.
- **Delegation.** Upstream `user@.service` has `Delegate=pids memory cpu` since systemd 252; Ubuntu
  22.04 (systemd 249) ships `pids memory`. `Delegate=` lists in drop-ins add to the unit's (an
  empty assignment resets). After changing the drop-in, `daemon-reload` updates the unit's
  `DelegateControllers` but not the running manager's `cgroup.controllers`; only a restart of
  `user@<uid>.service` (or a reboot) applies it (systemd 257).
- **Init.** libpod `/info` reports no init path; that is containers.conf `init_path`, default
  `/usr/libexec/podman/catatonit`. The `catatonit` package puts it there on Debian 13, Ubuntu
  22.04 and 24.04 and Fedora 43; Arch uses `/usr/lib/podman/catatonit`.

### 1.9 Container stats and the storage root (podman 6.1.4)

Checked live on rootless podman 6.1.4 (cgroup v2) through the compat API at `/v1.44`, and through
bollard 0.21.1 in the podman-gated test. Where podman's compat stats differ from Docker's:

- **No second sample.** `GET /containers/{id}/stats?stream=false&one-shot=true` answers in
  3–5 ms, and as fast without `one-shot`: podman never waits for a second sample, unlike
  Docker's `stream=false` without `one-shot`. `precpu_stats` is all zeros and `preread` is
  `0001-01-01T00:00:00Z`, so a CPU rate needs two calls. bollard's `StatsOptions` defaults to
  `stream: true`; hoster sets `stream(false)` and `one_shot(true)` (query `one-shot`).
- **CPU.** `cpu_stats.cpu_usage.total_usage` is cumulative CPU time in nanoseconds (the cgroup's
  `cpu.stat` `usage_usec` × 1000). There is no `percpu_usage`.
- **Memory.** `memory_stats` has only `usage` and `limit`: no `stats` map (Docker's copy of
  `memory.stat`), no `max_usage` or `failcnt`. `usage` is already `memory.current` minus
  `inactive_file`, as `podman stats` shows it; Docker reports `memory.current` and leaves the
  subtraction to the client. `limit` is `memory.max`, or the host's `MemTotal` when the
  container has no limit.
- **Not running.** A container that exists but is not running (created or stopped) answers
  **HTTP 200** with the body `{"cause":"container is stopped","message":"container is
  stopped","response":500}`. bollard's `ContainerStatsResponse` has only optional fields and
  decodes it as a reading with every field missing, without an error (confirmed in the
  podman-gated test). Podman **6.2.1** answers **HTTP 409** with the same body (`"response":409`)
  instead, checked 2026-12-19; hoster reads both as "not running". A missing container is a 404.
  A paused one answers with a full reading.
- **Storage root.** Compat `/info` `DockerRootDir` (bollard `SystemInfo::docker_root_dir`) is
  podman's storage `graphRoot` (`~/.local/share/containers/storage` rootless), the same path as
  libpod `/info` `store.graphRoot`. Named volumes live under it by default
  (`store.volumePath`).

### 1.10 TTY exec and archive transfer (podman 6.2.1)

Checked live on rootless podman 6.2.1 with crun 1.31, through bollard 0.22.0 and the compat API,
with the client running under the shipped unit's hardening properties (`PrivateUsers=yes`
included) through `systemd-run --user`. The spike, with commands and the cases not verified
(runc, podman 6.1.x and 5.x, Firefox, the installed unit), is `docs/spikes/terminal-exec.md`.

- **Attach and output.** `create_exec` with `Tty`, `AttachStdin/Stdout/Stderr` and `Env`
  `TERM=xterm-256color`, then `start_exec` attached with `tty: true`, answers `101` with
  `Content-Type: application/vnd.docker.raw-stream`: raw terminal bytes, no multiplex header.
  bollard yields them as `LogOutput::Console` chunks as read, not split at newlines. Input written
  to the upgraded connection reaches the process; `\x03` interrupts a foreground job (exit 130 in
  the shell), and psql's pager (alternate screen) works.
- **Size.** `resize_exec` before start fails with 500 `exec session state improper`.
  `ConsoleSize: [rows, cols]` at create sets the first size, and resizes after start work.
  Without either the TTY is 0×0. A session idle for 130 s still works: bollard's 120 s client
  timeout ends at the `101`.
- **Nothing hangs up.** Closing stdin (a write half-close) and then dropping the attach connection
  leaves the exec `Running` with the same PID, for container root and for a non-root user, with an
  idle shell or a foreground job: conmon keeps the pty open and no `SIGHUP` is sent. A running
  session cannot be started (attached) again: 500 `can only start created exec sessions`.
- **Signals.** The exec is its own session and process-group leader. From hoster's uid under
  `PrivateUsers=yes`, `kill(-pgid, SIGHUP)` ends a root exec (exit 129) and fails with `EPERM`
  for a non-root one. `/proc/<host pid>/status` (`NSpid`, `NSpgid`, `NSsid`; the last value is the
  container's) and `/proc/<host pid>/stat` stay readable there. A second exec as the same user,
  `["sh", "-c", "kill -HUP -<pgid>"]`, ends a non-root exec (129) within 0.5 s. procps-ng's
  `kill` binary exits 1 even when it signalled, busybox's rejects `--`, and Debian slim images
  have no `kill` binary, so only the shell builtin is portable.
- **Orphans reach PID 1.** When the exec's shell dies, its foreground job is re-parented to the
  container's PID 1 and gets `SIGHUP`. A postmaster as PID 1 (`postgres` image without `Init`)
  then logs "untracked child process … terminated by signal 1", ends every server process and runs
  crash recovery. With `Init: true`, with an idle shell, or when the foreground group (`tpgid` in
  `/proc/<pid>/stat`) is signalled before the shell, it does not.
- **Inspect.** Exec inspect reports `ProcessConfig.tty` (`true` for these execs, `false` for
  `health.exec`-style ones). Container inspect lists a session in `ExecIDs` from create, while it
  runs and after it exits, until it is removed.
- **Container stop or removal.** The attached stream ends cleanly (no error) when the container's
  processes are gone: after the stop timeout for a PID 1 that ignores `SIGTERM`. Exec inspect then
  shows exit 137, or 404 `no such exec session` after a removal.
- **Proxy.** A WebSocket handshake through `:443` to a reserved host whose upstream is a Unix
  socket gets `101` and echoes frames. Pingora's h2 SETTINGS carry no
  `SETTINGS_ENABLE_CONNECT_PROTOCOL`, and Chromium, on a page loaded over h2, opens the WebSocket
  on a new TLS connection with ALPN `http/1.1`.
- **Archive.** `GET /containers/{id}/archive?path=` on a running container streams a one-entry tar
  for a file (in a volume or the layer); a symlink comes as a regular file with the target's
  content under the link's name, a directory as its whole tree. `PUT … ?path=<dir>&copyUIDGID=true`
  writes into a volume mount or the layer with the container's user as owner (1000:1000 for
  `User 1000:1000`) and creates missing directories the same way. **An existing file is replaced
  without any flag**; a file over a directory with `noOverwriteDirNonDir=true` is 500 `file exists`.
  3 GiB went each way with equal SHA-256; the upload was a chunked request body, and the podman
  service stayed at about 20–40 MB besides page cache. bollard's client timeout covers a request
  until its response head, which for `PUT` is the whole upload: a body that pauses for 3 s under
  a 1 s client timeout fails with bollard's `RequestTimeoutError` (the gated test
  `the_client_timeout_covers_the_whole_upload_on_real_podman`).
- **Archive stat (podman 6.2.1).** `HEAD …/archive?path=` answers as §1.7 says: 200 with the
  stat header for a file, a directory (`isDir`) and a symlink (its own `mode` with the symlink
  bit, `linkTarget` resolved, `isDir` of the target), 404 for a missing path and, with the
  header, for a dangling link. `/dev/null` reports `mode` 69206454 (`ModeDevice |
  ModeCharDevice | 0666`); its `GET` is not a tar. On a stopped container `HEAD` answers 500.

### 1.11 Disk usage through `system df` (podman 6.2.1, 5.4.2)

- **Two layouts, and bollard reads only the new one.** Compat `GET /system/df` answers either
  the old layout `{LayersSize, Images, Containers, Volumes, BuildCache}` or Docker's API 1.52
  one, `{ImageUsage: {Items, …}, VolumeUsage: {Items, …}, …}`, with the same entries. Podman
  6.2.1 serves the new layout unversioned and the old one under the `/v1.44` hoster negotiates;
  podman 5.4.2's handler has no version branch and always serves the old one. bollard 0.22's
  `Docker::df` decodes only the new layout, so against the negotiated version every field
  comes back `None`. hoster therefore reads `/v<negotiated>/system/df` with a raw HTTP/1.0
  `GET` over the socket (podman then sends the body plainly, up to the end of the connection)
  and decodes either layout itself (`SystemDf` in `src/runtime/podman.rs`).
- **Images.** One entry per tag: the same `Id` (bare hex, no `sha256:`) repeats. `RepoTags` is
  the bare tag (`["18"]`, `["<none>"]`) without the repository, and `RepoDigests` is always
  `null` (5.4.2's handler sets it to `nil` too). `Size`, `SharedSize` (computed, unlike the image
  list's `shared-size=true`, which answers 0), `Created` (Unix seconds) and `Containers` (every
  container using it, running or not, managed or not) are reliable. The names therefore come
  from the image list (`GET /images/json?all=true`, full `RepoTags`/`RepoDigests`, `Id` with
  `sha256:`), matched by ID; on a live store both listed the same 355 images.
- **Volumes.** `UsageData.Size` is computed by walking the volume's directory (libpod
  `directory.Size`), so for local volumes it is a real byte count, `0` for an empty one; 6.2.1
  and 5.4.2 agree. Podman never reports `-1`: on an error sizing one volume the whole `df` fails
  (500), and a volume without a mount point (another driver, not mounted) is left out of the
  report. hoster still reads a negative size, or a missing one, as unknown. `RefCount` is the
  number of containers using it. `Labels`, `Driver` and `Mountpoint` come back empty, so the
  labels come from the volume list (`GET /volumes`).
- **Cost.** On a rootless store of 355 images (about 30 GB of layers) and 103 volumes, `df` took
  about 0.3 s; it walks every volume, so a large volume makes it slower. Not cached by the
  runtime (ADR-0078 §7 caches it for 60 s).

## 2. Component overview

```mermaid
flowchart LR
    subgraph Internet
        C[Clients]
        GH[GitHub Actions]
        GHCR[(ghcr.io)]
        CA[(ACME CA)]
    end

    subgraph hoster["hoster process (systemd)"]
        direction LR
        subgraph PT["Pingora thread + Pingora-owned runtimes"]
            L80[":80 service<br/>ACME challenge + redirect"]
            L443[":443 service<br/>TLS (rustls) + ProxyHttp"]
            RES[CertResolver<br/>ResolvesServerCert]
        end
        subgraph OR["Orchestrator tokio runtime"]
            API[Axum: admin web UI<br/>+ webhook]
            ORC[Orchestrator<br/>Arc, async methods]
            DEP[Deploy tasks<br/>one per stack]
            POLL[Digest poller]
            UPD[Update checker]
            ACME[ACME task]
            HC[Health checker]
            REC[Reconciler]
            STORE[(State store)]
            PC[Podman client<br/>bollard]
        end
        RT{{"ArcSwap&lt;RouteTable&gt;"}}
        CM{{"ArcSwap&lt;CertMap&gt;"}}
        CH{{"ArcSwap&lt;ChallengeMap&gt;"}}
    end

    subgraph Podman["rootless podman (same user)"]
        SOCK[podman.sock]
        subgraph N1["network hoster-notes"]
            A1[notes-api-g7<br/>127.0.0.1:20001]
            W1[notes-web-g7<br/>127.0.0.1:20002]
            S1[notes-storage-g7<br/>127.0.0.1:20003]
        end
    end

    C -->|HTTP| L80
    C -->|HTTPS| L443
    CA -->|HTTP-01 probe| L80
    GH -->|webhook + OIDC token| L443
    ADM[Admin browser] -->|HTTPS, GitHub OAuth| L443
    L443 -->|reserved admin host| API
    L443 -->|proxied requests| A1 & W1 & S1
    L443 -. load .-> RT
    RES -. load .-> CM
    L80 -. load .-> CH

    API -->|method call| ORC
    POLL -->|method call| ORC
    POLL --> GHCR
    UPD -->|method call| ORC
    UPD --> REG[(Docker Hub, ghcr,<br/>other registries)]
    ORC --> DEP
    DEP --> HC
    DEP --> PC
    REC --> PC
    PC --> SOCK
    SOCK --> N1
    DEP -->|store| RT
    ORC -->|AcmeCommand| ACME
    ACME -->|store| CM
    ACME -->|store| CH
    ACME --> CA
    ORC & DEP & ACME --- STORE
```

The admin web UI and the webhook are one Axum app. It is reached through a reserved admin-host
route in Pingora. Pingora reaches it through a Unix-socket upstream (ADR-0031).

### 2.1 Components

| Component | Runs on | Responsibility |
|---|---|---|
| **Supervisor** (`main`) | main thread → orchestrator runtime | Loads config, builds the orchestrator runtime, starts everything in order (§4), owns OS signals, coordinates shutdown. |
| **Orchestrator** | orchestrator runtime, `Arc<Orchestrator>` shared by all callers (ADR-0050) | The single writer of desired state. Exposes async methods (`apply`, `deploy`, `remove`, `rollback`, `status`, `transition`) to the web UI, webhook, poller and reconciler; applies idempotency by digest and config hash; enforces at most one deploy per stack; spawns deploy tasks; owns `ArcSwap<RouteTable>` writes. One internal `Mutex<State>` held only for in-memory work. |
| **Deploy task** | orchestrator runtime, one per active stack deploy | Runs the deploy state machine (§5) for one stack by executing effects and calling `orchestrator.transition(id, event)` after each step. |
| **Reconciler** | orchestrator runtime | Startup: compares persisted state with `podman ps` by label, then adopts, restarts or removes containers. Periodic (about every 15 s): restarts exited containers with backoff and flags CrashLooping (ADR-0028). Both passes visit containers in `depends_on` order, read from the last committed deployment's revision, and start one only once its dependencies are running and have passed their check since hoster (re)started them or first saw them running: without a bound while a dependency is down, for at most min(`start_period`, 5 min) while it runs without passing (§5.5). The startup pass defers unready containers to the periodic loop, which starts them as startup starts, not restarts (ADR-0056). Each restart records the exit reason, naming an OOM on an exit 137 with `OOMKilled` true or on an exit where that sticky flag turned true since hoster last saw it (ADR-0059). |
| **Podman client** | orchestrator runtime | A thin `ContainerRuntime` trait over bollard (network, pull, create, start, stop, remove, inspect, list, logs, exec). Finished exec sessions are removed, best effort, with a raw libpod call over the same socket (ADR-0056, §5.5). Production uses `PodmanRuntime`; tests use a fake. |
| **State store** | orchestrator runtime | SQLite via sqlx (ADR-0022): `SqlitePool`, WAL mode, embedded migrations, compile-time checked queries. Persists stacks, deployments, digests, generations, port allocations, deploy history, sessions. |
| **Health checker** | orchestrator runtime | Probes new containers before the swap with the service's check: HTTP or TCP on their `127.0.0.1` port, or an exec inside the container (ADR-0038, ADR-0056, §5.5). Afterwards, periodic probes feed status only. |
| **ACME task** | orchestrator runtime, single task | Account lifecycle, issuance, renewal. Writes `CertMap` and `ChallengeMap`. Persists account and certs to disk. |
| **Registry client** | orchestrator runtime | Generic OCI distribution client (ADR-0025): token discovery from `WWW-Authenticate`, `HEAD` manifest → digest, and paginated tag lists. Per-registry-host credentials. Used by the poller, the update checker and for resolving third-party tags at stack apply. |
| **Digest poller** | orchestrator runtime | Periodically resolves tracked ghcr tags to digests. Calls `orchestrator.deploy` only when a tag's observed digest changes (ADR-0043). |
| **Update checker** | orchestrator runtime | Checks third-party images for updates (ADR-0061), every 6 h by default with jitter (Settings → Updates, "Check now"). Sees moved tags by `HEAD` and newer versions in the same line from the tag list, backing off per registry on 429. Stores the last check of each service in `image_checks` and the highest candidate of each kind in `image_updates`, recording newly found ones in the event log (`UpdateAvailable`, never mailed) and announcing `UiEvent::Updates`. For services with `auto_update`, applies a stack's allowed candidates as one new revision and one `AutoUpdate` deployment through the orchestrator, skipping stacks with an active or queued deployment; each candidate is acted on once. |
| **Notifier** | orchestrator runtime | Mails the operator about problems and recoveries (ADR-0058). Reads the event log (§11) past a persisted cursor, woken by `ui_events` and a one-minute timer; selects, de-duplicates and rate-limits; delivers through a mail `Provider` (Resend) with a short retry, and records `NotificationFailed` when it gives up. Idle until notifications are configured in Settings. Beyond ADR-0058 §7–§8 it keeps the open problems true to what the producers still know: a cancelled deploy (`DeployFailed`, warning) is not mailed; a successful deploy, or a rollback that went live, forgets the stack's crash-loop and health problems, since their generations are gone; `HosterStarted` forgets all of those, which the reconciler and health monitor write again if they persist; `StackRemoved` forgets every problem of the stack, its hosts' included; `ServiceStopped` forgets the crash-loop and health problems of every service it lists, and such a problem of a service whose stopped mark is older than the event (a probe or crash seen just before the stop, written after it) is not opened (ADR-0077 §6). Open problems with no repeat event are reminded of from the timer, a day after their last mail (deploy problems never). The hourly cap and its held-back count live in memory. |
| **Traffic recorder** | orchestrator runtime, single task | Drains the proxy's per-route `Traffic` counters just after every minute and writes them as minute rows, rolled up into hour rows, in one transaction (ADR-0062, §12). Sweeps both tables to their retention and flushes once more on graceful shutdown. |
| **Log recorder** | orchestrator runtime, single task | The one writer of `logs.db` (ADR-0067 §6). The container log followers map each printed line with `ParsedLine` (`logs/line.rs`, ADR-0067 §3): a JSON object's level, message and, when they are well-formed W3C ids, its `trace_id`/`traceId` and `span_id`/`spanId` (top level, then `fields`; a span id only beside a trace id) go to the record's columns and leave its fields (ADR-0072); text is kept whole. Producers hold a `LogSink` and `try_send` records, request rows and follower cursors into its bounded channel, never waiting; a full channel, or no log store, drops the item and counts it by kind. Commits about once a second, or at 4096 items, in one transaction, then publishes the newest ids on a `watch` for pages and follow streams. A failed commit loses its batch, counted. Stopped last on shutdown. |
| **Admin web UI + webhook (Axum)** | orchestrator runtime | One Axum app (ADR-0021).<br/>• **UI:** Askama-rendered pages with vendored HTMX 4 (embedded in the binary). GitHub OAuth login, restricted to `HOSTER_ADMIN_GITHUB`. SQLite sessions and CSRF tokens (ADR-0031).<br/>• **Webhook:** `/hooks/deploy`, authenticated with a GitHub Actions OIDC token (signature via a cached JWKS, `iss`, `aud`, expiry, single-use `jti`) and authorized by the stack's `[deploy]` rule (ADR-0047). `GET /hooks/deploy/{stack}/deployments/{id}` lets the job read the deployment its run started (ADR-0070).<br/>• **Wiring:** calls `Orchestrator` methods directly and renders their typed results. Live views (deploy progress, a container's live log) stream through SSE or HTMX polling.<br/>• **Logs:** one stored logs view (`web/logs.rs`) reads `logs.db` through the `LogStore` query API (ADR-0067 §8), mounted with a `LogScope`: the stack logs tab with its stack fixed, and Telemetry → Logs across stacks. Pages hold a fixed number of records, oldest first, and page by `(time, id)` record key; every option is a GET parameter. Rows of the records and of the access source end in a TRACE cell (`TraceLink`, from the ids already on the row: a record's trace and span, a request row's request id and server span once it has one), linking `/telemetry/traces?trace=…&span=…` through `TraceParams::link`; an opened record lists `trace_id`, `span_id` and `service.name` after its fields. `?trace=` narrows the records to one trace (`LogQuery::trace`, read with the partial `log_records_by_trace` index forced by `INDEXED BY`, for the page and the counts beside it), a removable chip; without a `since` the range widens to the store's retention (`LogParams::TRACE_SINCE`), and `LogParams::trace_href` builds the links the Traces tab sends there. The container log page (`/containers/{name}/logs`) stays as podman's live stream (ADR-0067 §10) and is linked from the tab.<br/>• **Traces:** Telemetry → Traces (`web/telemetry/traces.rs`, the page's first tab) reads one page of `LogStore::traces` per load, over a 5m–24h preset range, with sort, status, minimum duration and grep on span names as GET parameters (`TraceParams`, which builds every link). Above the list, the duration scatter (`DurationScatter`, `web/charts/scatter.rs`) draws the range's root spans from a second per-load read with the same query, `LogStore::trace_points` (at most `TracePoints::CAP` points, sampled evenly by start, with the slowest matching root's duration for the log-scale axis), the list's page marked on it as links; when that read fails the scatter is left out and the list stays. The trace `?trace=` selects is read with `LogStore::load_trace` and shown below the list, whatever the range, as a waterfall (`web/telemetry/traces/waterfall.rs`): the trace's tree is the store's `Trace`, and the view type adds only layout (bar positions in thousandths of the trace's axis, label sides, depth classes, tags), drawn as one attribute-only SVG per row and a minimap SVG; `?span=` selects a row (the trace's `Trace::default_span` without it, none for `span=none`), whose details (`waterfall/details.rs`: timing, self time, ids, status, attributes, resource, events) open under it, with the span's log records read by `LogStore::span_records` once the span is known, each linking to the Logs tab narrowed to the trace (`?trace=`) at that record by its `(time, id)` key. Beside the waterfall's controls, "logs in trace (N)" links the Logs tab narrowed to the trace, N from `LogStore::trace_record_count`. The waterfall's controls are links without script: `?collapsed=` (comma-separated span ids, kept to the trace's spans with rows under them) is the set passed to `Trace::visible`, "collapse to services" sets it to `Trace::service_entries`, and the critical path (`TraceSpan::on_critical_path`) is a class on its rows; the switch is a link that toggles `?crit=on`, under which the server marks the waterfall so the other rows are dimmed, and every link of the waterfall keeps it. The waterfall's own links end in `#trace` (its id), so a plain page load lands on it again; with HTMX they are boosted (`hx-boost` on the section, targeting and selecting `main` with an `outerMorph show:none` swap, since a boosted swap otherwise scrolls its target to the top, and `hx-config="anchor:false"`), so the page is morphed in place and the scroll position stays. Beside the list, while it has rows, **Download** and **Open as text** link `/telemetry/traces/export` (`web/telemetry/traces/export.rs`, `TraceExport`) with the list's options (`TraceParams::export`, which drops the selection): the same `TraceQuery` (`TraceParams::query`), one `LogStore::traces` page, then each trace with `LogStore::load_trace` in turn and its spans' records with `LogStore::span_records`, written as model-readable plain text (header, summary line per trace, resources once per service, an indented span tree with events and records), capped by a span budget over the export, a per-value length and records per span, each cut said by a line; `download=1` makes it an attachment named from the stack and the resolved range. The inline link is the hook (`data-export`) of hoster's second own script, `assets/copy.js` (ADR-0060's amendment, loaded only on this tab): it puts a **Copy** button in front of the link (again after every `htmx:after:swap`, since the waterfall's boosted morph of `main` drops it; one delegated click listener serves the buttons), which fetches the link's URL into a `ClipboardItem` (or, failing that, `writeText`) and says the outcome in the `data-export-status` live region; the link itself still opens the text. |
| **Terminal manager** | orchestrator runtime, inside the Axum app | The open terminal sessions (ADR-0076, §14): tickets from the open POST, the WebSocket bridge to a TTY exec, the cap of 4, the idle and login checks, every way a session ends, the startup sweep of leftover TTY execs, and the `terminal_*` events. Nothing is persisted. |
| **GitHub OAuth client** | orchestrator runtime | Authorization-code + PKCE flow against github.com. Compares the login handle case-insensitively with `HOSTER_ADMIN_GITHUB` (ADR-0031). |
| **:80 service** | Pingora | Answers `/.well-known/acme-challenge/<token>` from `ChallengeMap`. Redirects every other request to `https://` with 308. |
| **:443 service** | Pingora | TLS via rustls with `CertResolver`. `ProxyHttp` routes against `RouteTable`. |
| **CertResolver** | Pingora handshake path | `impl rustls::server::ResolvesServerCert`. Looks up SNI in `CertMap`. |

## 3. Threads, runtimes and channels

### 3.1 Threads

```
process hoster
├── main thread ── #[tokio::main] orchestrator runtime (multi-thread, N workers)
│                  supervisor, orchestrator, deploy tasks, ACME, poller, update checker, API, reconciler, notifier,
│                  traffic recorder, resource sampler
└── "pingora" std::thread ── pingora_core::server::Server::run(RunArgs{ custom watcher })
                 ├── Pingora "Server" runtime (1 thread): main loop, awaits our ShutdownSignalWatch
                 ├── ":80" service runtime  (ServerConf.threads or per-service override)
                 └── ":443" service runtime (ServerConf.threads)
```

- The proxy's hot path never shares a runtime with orchestrator work. A slow image pull or a
  blocking podman call cannot add latency to requests, and the reverse is also true.
- The proxy's threads count requests in lock-free atomics (`Traffic`); the traffic recorder on
  the orchestrator runtime drains them once a minute into SQLite (§12, ADR-0062), so the hot path
  never touches the store.
- The resource sampler (§13, ADR-0066) calls podman and reads `/proc` every 10 s on the
  orchestrator runtime. Pages, the sidebar included, read only its in-memory cache.
- The Pingora thread is spawned **after** the initial state is loaded (§4). That way the first
  request already sees a populated `RouteTable` and `CertMap`.
- `ServerConf` is built in code: `daemon = false`, no upgrade socket, explicit
  `grace_period_seconds` and `graceful_shutdown_timeout_seconds`, `threads` from hoster config.
  Pingora's own CLI/YAML parsing is not used.

### 3.2 Shared state: ArcSwap snapshots

The Pingora side reads all mutable state through lock-free `ArcSwap::load()` on immutable
snapshots. Every snapshot has exactly one writer.

| Snapshot | Type (sketch) | Writer | Readers | Update pattern |
|---|---|---|---|---|
| `RouteTable` | `ArcSwap<RouteTable>` | Orchestrator (inside `transition`, ADR-0050) | :443 `ProxyHttp` | Rebuild the whole table from desired state, then `store`. |
| `CertMap` | `ArcSwap<HashMap<String, Arc<CertifiedKey>>>` | ACME task (and startup loader) | `CertResolver` | Clone, insert/replace one host, `store`. |
| `ChallengeMap` | `ArcSwap<HashMap<String, String>>` (token → key authorization) | ACME task | :80 service | Insert before `set_ready()`; remove when the order finishes. |

`RouteTable` entries hold `Arc<Upstream>`:

```rust
struct Upstream {
    addr: SocketAddr,           // 127.0.0.1:<allocated>
    stack: StackId, service: ServiceName, generation: u64,
    inflight: AtomicU64,        // requests currently proxied to this upstream
}
```

The proxy increments `inflight` when it picks an upstream. It keeps an RAII guard in the request
`CTX` that decrements on drop, so cancelled and errored requests are counted correctly. The deploy
task keeps its own `Arc<Upstream>` for the old container. After the swap it watches `inflight`
reach zero to know the drain is done (§5.3). No message from the proxy is needed.

### 3.3 Channels

Requests into the orchestrator are **method calls** on `Arc<Orchestrator>` (ADR-0050): the web
UI, webhook, poller, update checker and reconciler call `apply`, `deploy`, `remove`, `rollback` and `status` and
receive typed results; deploy tasks call `transition(deployment_id, event)`. Channels are used only
where a boundary needs them:

| # | Channel | Type | From → To | Purpose |
|---|---|---|---|---|
| 1 | `acme_tx` | `mpsc::UnboundedSender<AcmeCommand>` | Orchestrator → ACME task | `Ensure { hosts }` with the hosts of a stack's active revision at every apply and rollback, and for every stack's active revision at startup (deployed or not); `Forget { host }` when no active revision routes a host any more; `Retry { host }` from the certificates page's "Retry now" (refused by the web UI while the host's persisted backoff runs, and skipped by the task while backing off or when the certificate is not due). Sent under the orchestrator lock, so the order is kept and an apply never waits for an issuance. |
| 2 | `acme_events` | `mpsc::Sender<AcmeEvent>` | ACME task → Orchestrator | `Issued { host, not_after }`, `Failed { host, error, retry_at }`, `DnsMismatch { host, observed, expected }` (advisory, ADR-0051). The orchestrator records them and fans them out on `ui_events` (#5), so each channel has one producer. Used for status ("TLS pending") in the UI; deploys never wait on certificates (ADR-0036). |
| 3 | `pingora_shutdown` | `watch::Sender<Option<ShutdownSignal>>` | Supervisor → Pingora "Server" runtime | Read by our `ShutdownSignalWatch` impl. SIGTERM becomes `GracefulTerminate`, a second SIGTERM or SIGINT becomes `FastShutdown`. |
| 4 | `pingora_phase` | `broadcast::Receiver<ExecutionPhase>` | Pingora → Supervisor | `Running`, followed by a successful connect to the listener (§1.1), means the listeners are bound and the ACME task may start. An early `Terminated` means Pingora died, and the supervisor exits non-zero. |
| 5 | `ui_events` | `broadcast::Sender<UiEvent>` | Orchestrator → Axum SSE handlers, notifier | Deploy progress, health changes, cert events (relayed from #2) and newly recorded events of the event log (§11), pushed to open UI pages (HTMX SSE). Lagging receivers just re-render from current state. The notifier (ADR-0058) uses it only as a wake-up and reads the events themselves from the store. |
| 6 | `shutdown` | `CancellationToken` (tokio-util) | Supervisor → all orchestrator tasks | Cooperative cancellation. Deploy tasks stop at the next safe point (§5.4). |

```mermaid
sequenceDiagram
    autonumber
    participant GH as GitHub Actions
    participant P as Pingora :443
    participant API as Webhook/API
    participant O as Orchestrator
    participant D as Deploy task (stack)
    participant PM as podman
    participant RT as RouteTable (ArcSwap)
    participant A as ACME task

    GH->>P: POST /hooks/deploy (Authorization: Bearer OIDC token)
    P->>API: proxied (reserved admin host, ADR-0031)
    API->>API: verify OIDC JWT + stack [deploy] rule
    API->>O: orchestrator.deploy(stack, images, source).await
    O->>O: digest + config already running? → Noop
    O-->>API: Accepted { deployment_id } → 202
    O->>A: AcmeCommand::Ensure{hosts} (if new hosts)
    O->>D: spawn deploy task
    D->>PM: pull @digest, create+start gen n+1 on 127.0.0.1:port'
    D->>D: health-check 127.0.0.1:port'
    D->>O: transition(id, Healthy)
    O->>RT: store(new RouteTable)  ← atomic swap, under the orchestrator lock
    O-->>D: next effects: Drain
    D->>D: wait old Upstream.inflight == 0 (≤ drain timeout)
    D->>PM: stop + remove gen n
    D->>O: transition(id, CleanedUp) → Live
```

The orchestrator performs the swap inside `transition`, not the deploy task. A single writer
builds `RouteTable` from the full desired state of every stack, so concurrent deploys of different
stacks can never overwrite each other's routes (ADR-0035 #1, ADR-0050).

## 4. Startup and shutdown order

**Startup**

1. Parse config (`~/.config/hoster/hoster.toml` + `HOSTER_*` env, ADR-0024) and initialize tracing.
   Raise the soft `RLIMIT_NOFILE` to 16384 and log it with the connection cap it gives (§9.1,
   ADR-0065).
2. Open the SQLite state store (sqlx pool, WAL mode) and run the embedded `sqlx::migrate!()` migrations.
   Every migration is a reversible `.up.sql` / `.down.sql` pair (`sqlx migrate add -r`), so a newer
   binary can undo the schema for an older one (ADR-0052). Then open the log store, `logs.db`
   with its own migrations (`migrations_logs/`), and start its recorder (ADR-0067); if either
   fails, hoster logs it and runs without persisted logs.
3. Load the certificates on disk into `CertMap`. Expired ones are skipped and queued for
   issuance.
4. Connect to podman, run `negotiate_version()` and `ping()`. The socket comes from the same
   user's `podman.socket` unit (ADR-0023). Fail fast with a clear message if it is missing.
5. Reconcile: list containers by the `hoster.managed=true` label and compare with persisted
   state. Adopt running containers of the current generation, start or recreate missing ones,
   remove orphans from interrupted deploys (§5.4). A container whose `depends_on` services are not
   yet running and passing is deferred to the periodic reconcile loop, so this step never waits on
   a probe. The loop starts it as a startup start, with no restart record or backoff, even once its
   hold runs out; in that case it writes the past-hold event (§5.5, ADR-0056). A service the
   operator stopped is left stopped, from its mark in the store (§5.6, ADR-0077).
6. Build and store the initial `RouteTable`, with the stopped services' overlay (§6.4).
7. Spawn the Pingora thread and wait for `ExecutionPhase::Running`. If it fails to bind :80/:443,
   exit non-zero so systemd shows the failure.
8. Start the ACME task (renewals plus any missing certs, the admin host included), the poller, the
   notifier (ADR-0058), the traffic recorder (its retention sweep first, §12), the resource
   sampler (§13; it reads the engine info for podman's storage root first), the terminal sweep
   and the Axum app (web UI + webhook), in that order: the sweep first lists the leftover TTY
   execs (§14), then ends them in the background, so the app starts only once the listing is done.
   Requests the proxy served before the recorder's first tick are in the in-memory counters and
   land in that tick's minute.
9. Notify systemd that the service is ready (`READY=1` with `Type=notify`).

**Shutdown** (SIGTERM, or the graceful shutdown the System page requests after a self-update
switched `current`; `Restart=always` then starts the new binary, ADR-0052)

1. Cancel the poller, the resource sampler and the Axum app, and stop accepting new commands.
   The sampler's history is in memory only and is dropped. Cancelling the app ends every open
   terminal (§14).
2. Let in-flight deploy tasks reach a safe point (§5.4), then persist.
3. Send `GracefulTerminate` to Pingora. Pingora stops accepting, waits `grace_period_seconds`,
   then shuts its runtimes down with `graceful_shutdown_timeout_seconds`.
4. Join the Pingora thread.
5. Flush the traffic recorder once more, so the requests of the partial minute are written
   (§12). The recorder has its own stop token rather than a child of the root token (§3.3
   #6), so it keeps counting until the proxy is joined; a fast shutdown waits at most 5 s for
   this flush.
6. Stop the log recorder (ADR-0067 §6), which commits what is still in its channel: the proxy's
   last request rows and what the container log followers and hoster's own events (ADR-0068)
   offered before the root token stopped them. Like the traffic recorder it has its own stop
   token, and a fast shutdown waits at most 5 s for it. Then exit 0.

App containers keep running when hoster stops. They are owned by podman/conmon, not by the
hoster process. While hoster is down there is no proxy, so the apps are unreachable for about 1–2 s (ADR-0034).

## 5. Deploy state machine

### 5.1 States

A **deployment** is one attempt to move a stack from its current digest set to a target digest set.
It is persisted with every transition, so a crash can be recovered from (§5.4).

```mermaid
stateDiagram-v2
    [*] --> Received
    Received --> Noop: every target digest already running
    Received --> Queued: another deploy of this stack is active
    Queued --> Received: active deploy finished (newest target kept, ADR-0040)
    Received --> Validating
    Validating --> Rejected: schema error / route collision / port exhaustion
    Validating --> Pulling
    Pulling --> Starting
    Starting --> HealthChecking
    HealthChecking --> Replacing: start-phase containers healthy (except held-back)
    Replacing --> Switching: replace-phase and held-back services healthy
    Pulling --> Aborting: pull failed
    Starting --> Aborting: create/start failed
    HealthChecking --> Aborting: health timeout / container exited / create or start failed
    Replacing --> Aborting: stop-first or held-back start/health failed
    Aborting --> Failed: new containers removed, stopped ones restarted, old generation serving
    Switching --> Draining: RouteTable stored
    Draining --> CleaningUp: old inflight == 0 or drain timeout
    CleaningUp --> Live: old containers removed, ports released
    CleaningUp --> LiveWithWarnings: cleanup error (reconciler retries GC)
    Noop --> [*]
    Rejected --> [*]
    Failed --> [*]
    Live --> [*]
    LiveWithWarnings --> [*]
```

| State | Work | Side effects | On failure |
|---|---|---|---|
| **Received** | Compare target digests with running ones per service, with the stack's stopped marks (§5.6): `Plan::keeping_stopped` puts a changed stopped service in `Phase::Stopped`. Record the target, and the changed stopped services as the deployment's `skipped` (`deployment_skipped`, `Deployment::skipped`, ADR-0077 §3), again when a queued deployment is re-planned. | The target and `skipped` on the record. | — |
| **Validating** | Parse the stack, check route collisions against other stacks' routes, allocate new ports for routed services that change, assign generation *n+1*. Reject a limit whose cgroup controller `user@<uid>.service`'s `cgroup.controllers` does not list (or that file cannot be read); apply runs the same check before resolving images (ADR-0059). Reject a target revision in which a service that is not stopped (running, or new to the stack) depends on a stopped one (§5.6, ADR-0077 §2), naming both (`StoppedDependency`: `api depends on db, which is stopped; start db or apply without the edge`; the plan of `Received` carries it here). Apply and its preview run the same check before any tag is resolved, the editor's check reports it at the edge's `depends_on`, and a rollback runs it before it stores the old revision again; this one also covers what those do not see, such as a redeploy of an active revision whose edge a `depends_on`-only apply stored without deploying. | Port allocations reserved (persisted). | → `Rejected`, reservations released. |
| **Pulling** | Pull every changed image `repo@digest`, with credentials if configured. Fail if a config file is equal to, under or an ancestor of an image `VOLUME` (ADR-0057). | Images in local storage. | → `Aborting`. |
| **Starting** | Ensure network `hoster-<stack>`. For each changed **start-phase** service (see below) that is not held back and has no `depends_on` service left to start in this phase, create and start `hoster-<stack>-<svc>-g<n+1>` with labels, the network alias `<svc>`, and `127.0.0.1:<port>` publishing for routed services. A **stopped** changed service (§5.6) is created here first, before the first wave (ports allocated, config files uploaded, volumes ensured, noted as `creating db without starting it: it is stopped`), but **not started**, whatever its strategy and dependencies. | New containers running next to the old ones; a stopped service's new container `Created`, never started. | → `Aborting`. |
| **HealthChecking** | Probe the started start-phase containers concurrently, each by its check (§5.5), until it passes, it times out, or the container exits (the abort names an OOM kill, ADR-0059). As soon as every in-phase dependency of a waiting service has passed, create and start it and probe it too (a start wave). Services held back for the replace phase (below) are not started here. Done when every other start-phase container has passed. A stopped service is never probed, and no service waits on it: its dependents are stopped too (§5.6). | Dependents' containers created and started. | → `Aborting`; dependents not yet started are never created. |
| **Replacing** | For each changed **replace-phase** service, one at a time in dependency order, name as tie-break (ADR-0048, ADR-0056): publish a `RouteTable` with its routes `Unavailable`, stop the old container (keep it), start the new one, probe it (an exit aborts, naming an OOM kill, ADR-0059). Start each held-back start-phase service, and probe it, once its dependencies have passed, after re-checking that its unchanged dependencies run; a replacement that depends on one waits for it. After a replacement passes, start again, in dependency order, every unchanged service depending on it that was running when the deployment began and has exited since (no restart record), and probe each within its `start_period` before any changed service depending on it starts. Empty when no replace-phase service and no held-back service exists. A stopped stop-first service with a previous generation is not in the replace phase: its old container is already exited and its new one was created in `Starting`, so it opens no gap. An unchanged stopped service was not running when the deployment began, so it is never started here. | Old stop-first containers stopped; new ones running. 503 for their routes meanwhile. | → `Aborting`. |
| **Switching** | The deploy task calls `transition(id, Healthy)`. The orchestrator rebuilds `RouteTable` with every changed service's new upstream and `store`s it, then writes all per-service pointers in one transaction, a stopped service's never-started container included; its stopped mark and `stopped_at` are untouched, and a service the target removes from the stack loses its mark in the same transaction. A stopped service's routes stay on the stopped overlay (§6.1). | Traffic moves atomically for the whole stack. | Cannot fail once in memory. A persist failure is fatal and logged; the reconciler fixes it at next start. |
| **Draining** | Wait for `old_upstream.inflight == 0`, polled every 100 ms, or for the per-stack drain timeout. Keep-alive connections that are idle at Pingora's upstream pool are fine. New requests already go to the new upstream, and the old container is only stopped after this state. A stopped service has no old upstream in service, so nothing is waited for it. | none | Timeout → proceed; long-lived requests (SSE, WebSockets) get cut. |
| **CleaningUp** | Stop old containers (SIGTERM, then the stop timeout), remove them, release their ports. A stopped service's old container is already exited and is removed the same way. The deployment's events name each stopped service as skipped (`db: deployed, kept stopped`), and it ends `Live` (ADR-0077 §3). | Old generation gone. | → `LiveWithWarnings`. The reconciler garbage-collects later. |
| **Aborting** | Stop and remove the new generation's containers in reverse creation order, start any stop-first containers that `Replacing` stopped, in the dependency order of the last committed deployment's revision (order only: edges to services without a current pointer are ignored, and nothing waits for running or health; whatever does not come up is left to the reconciler), restore their routes, release reserved ports. A stopped service's new container is removed like any other, and its old one is never started: `Replacing` never stopped it, and it stays stopped at its old pointer. | Back to the previous state. | Leftovers labelled with the aborted generation are GC'd by the reconciler. |

Non-routed services (no ports, e.g. a worker) follow the same sequence. They have no upstream to
swap, so "Switching" only records the new generation and draining is skipped. Services that must
not run twice at once, e.g. anything holding an exclusive lock on a volume, need a stop-first
variant, `update = "stop-first"` (ADR-0039). Stop-first services that have a previous generation
are replaced in the `Replacing` step, after every start-phase service except held-back ones is
healthy and before the single swap, so a deployment is always one atomic change to the stack
(ADR-0048).

**Phases and start waves (ADR-0056).** The changed services split into two phases:

- The **start phase** is every changed start-first service plus every changed stop-first service
  **without a previous generation**. Such a service has nothing to stop and opens no gap, so a
  first deploy of a stop-first `db` and an `app` that depends on it starts `db` first.
- The **replace phase** is every changed stop-first service with a previous generation.

Within the start phase a service starts once each `depends_on` service *in the start phase* has
passed its probe. Services whose dependencies have all passed start together, so independent
services still start and probe in parallel. Creates run one at a time, each after an interruption
check; only the probe waits are dropped on cancel or removal. A stack without `depends_on` behaves
exactly as before: everything starts in `Starting` and `HealthChecking` only probes.

- A dependency that is unchanged in the deployment must have a running current container, or
  the deploy fails (`db (unchanged) is not running`). This is checked at the start and again
  before each held-back start, since an unchanged service may exit on the lost connection while a
  replaced dependency is down (`app -> cache (unchanged) -> db (replaced)`). Its monitor status is
  written to the deployment log but not waited on. When the deployment begins it records which
  unchanged services are running. After a replace-phase service passes, `Replacing` starts again,
  in dependency order, each unchanged service depending on it (directly or transitively) that was
  running then and has exited since: no restart record, backoff or event. Each is probed with its
  own check within its `start_period` before any held-back or replace-phase service depending on
  it starts, so `app` never starts against a `cache` still starting up; a failed probe aborts the
  deploy (ADR-0056 2.4). An unchanged service that had already exited (in reconciler
  backoff or crash looping) is left to the reconciler and its crash-loop accounting.
- A dependency that has never run (awaiting its first digest, `ServiceState::AwaitingFirstDigest`)
  and is not part of the deployment is ignored, as the reconciler ignores a dependency without a
  current pointer. The dependent deploys with its requested digest and the deployment log says
  `api has never run; starting web without it`. Holding it instead would drop the digest: `Plan`
  keeps no pending digest and leaves `awaiting` services out of its target.
- A start-phase service that depends, directly or transitively, on a changed replace-phase
  service is **held back**: `Replacing` creates it once that dependency has been replaced and has
  passed, so it is never probed against the old dependency. Its own old generation keeps serving
  until `Switching`, so it opens no gap of its own. But gaps close only at `Switching` (or the
  abort), so its start and probe add to the 503 gap of every replace-phase service already stopped
  in this deployment, not only its dependency's. A replace-phase service's start-phase dependencies
  have all passed already, except held-back ones, which `Replacing` starts before it.
- There is no deploy-wide timeout: a dependency chain takes the sum of its probe times.
- A service the operator **stopped** (§5.6, ADR-0077 §3) stays in the plan as a changed service
  when its target differs, but takes part in no start wave, hold or replacement: it is created in
  `Starting` and committed without a start or a probe. Its unchanged dependencies are not checked
  for running, since it does not start. No non-stopped service can depend on it (`Validating`
  rejects such a revision), so nothing waits on it, and nothing is held back for it. A target equal
  to what a stopped service's pointer already has is no change, as for any service (§5.2).
- Inside a deployment, dependencies and checks come from its target revision. Everywhere else (the
  reconciler and its gate, the monitor, and `Aborting`'s restart order) they come from the
  revision of the last committed deployment, the source `committed_definition` already uses for
  routes, never from the latest revision, which after a failed or rejected deploy is not the one
  running. The monitor moves from `latest_revision` to that source.

The per-deployment log gets one line per wave (`starting db, cache`, `db healthy after 3s 241ms;
starting app`, `replacing db (stop-first)`, `starting app (held back for db)`), each pass in the
start phase is recorded (the settle check's too, as `worker healthy after 5s 3ms`), and every
deployment shows the check in force for each service (`checking db with exec: pg_isready -U app,
declared in health.exec`) before its probe lines. The ADR-0055 `failed` event names the failing
service and the dependents that were never started.

The admin UI shows the same model (ADR-0054). The apply preview lists the start order from
`Plan::start_order`: the start phase as levels of its start waves (each service with the
start-phase dependencies it waits for), then `Replacing`'s replace-phase and held-back services
one at a time. A changed stopped service is in none of them; the preview lists it apart
(`ApplyPreview::kept_stopped`). The levels are only a summary: a service still starts as soon as
its own dependencies pass. The stack overview shows each service's `depends_on` and the check in effect
(`health::CheckSpec`, the precedence of §5.5 in the same words as the deploy's, without ports),
both from the same source as the reconciler and the monitor (`StackStatus::committed`, the last
committed deployment's revision, else the active one), and the reconciler's "waiting for db" while
the container is known not to run. A deployment's page tags these notes `wave`, `check`,
`probe` and `skipped` (a stopped service created without starting it, and kept stopped) by
`orchestrator::NoteKind`, which reads the words the engine writes them with
(`orchestrator::notes::Note`) and the health check's (`ProbeOutput::is_probe`), and shows an exec
probe's output tail collapsed, read back from the event text by `health::ProbeOutput`.

**Skipped stopped services in the UI and for CI** (ADR-0077 §2, §3). What a deployment kept
stopped is read from `Deployment::skipped`, never from the event text. The deployment page (and
its live status partial) lists each as "Skipped as stopped", worded by how far it got: `db:
deployed, kept stopped. Start it to run sha256:…` once live, `stopped: deployed, not started` while
it runs, and "was to be deployed without being started; this deployment did not go live" when it
failed, was rejected, cancelled, superseded or is aborting. The apply, update and re-resolve
previews note a changed stopped service (`ApplyPreview::kept_stopped`) as `stopped: deployed, not
started`, and the start order leaves it out. A `StoppedDependency` makes the preview a failed
Pre-flight with no Apply button, the edge located at its `services.<svc>.depends_on` line, as the
editor's check reports it. The manual deploy form, and the redeploy and rollback confirmations,
name the stack's stopped services as staying stopped. The overview row of a stopped service whose
current container is `Created` says `g9 deployed while stopped, never started`. The status JSON
CI reads (ADR-0070) carries `skipped`, the stored list in every state (always present, `[]` when
none); a deployment that skipped services still ends `Live`. The deploy action, with `wait`, prints
a notice naming them and exits 0 when the deployment went live (`Live` or `LiveWithWarnings`), and
says nothing of them otherwise; an answer without the field, from an older hoster, reads as none
skipped.

**Generations and the commit point.** The generation counter is per stack and is assigned to each
deployment attempt, but it is **recorded per service**: a deployment recreates only the services
whose digest or config hash changed, so after a webhook that updates `api` alone, `api` is at
g*n+1* while `web` and `storage` stay at g*n* (stack-format §3.1). The durable truth is therefore
the set of per-service current pointers (generation, digest, config hash, ports) for the stack.
The commit point of a deployment is the single transaction that writes all of them.

The state machine is implemented once, as a pure transition function with the full state set
above, and is already in place in M3 before the proxy exists. There, `HealthChecking` uses only
the built-in "running for 5 s" check, `Switching` writes the pointers without publishing a
`RouteTable`, and `Draining` completes at once. M6 replaces those effects with real probes, the
swap and the inflight drain without changing the states or transitions.

### 5.2 Idempotency and coalescing

- **Running-set check.** The orchestrator keeps, per stack, the (digest, config hash) each service
  is running (in memory, backed by the store). `Deploy` with an identical set → `Noop` (ADR-0005 as
  refined by ADR-0029). The check applies to the
  webhook, the poller and manual deploys alike.
- **One deploy per stack.** While a stack has an active deployment, new commands for it are
  queued (ADR-0040). The queue keeps only the newest target, and when the active deploy
  ends the orchestrator re-runs the idempotency check against it. Different stacks deploy in parallel.
- **Auto-updates don't queue.** The update checker skips a stack that has an active or queued
  deployment and tries again on its next pass, so it never takes the pending slot (ADR-0061).

### 5.3 Draining

- **Mechanism.** Draining relies on per-upstream `inflight` counters (§3.2). Each new container
  gets a fresh port, and Pingora keys its upstream connection pool by peer address. So no pooled
  connection to the old container can be reused for a request routed to the new one. Idle pooled
  connections to the old port die when the container stops, and that is harmless because no new
  request is ever routed there.
- **Edge case.** A request may have loaded the old `RouteTable` snapshot just before the swap but
  not yet incremented `inflight`. The deploy task waits a short **settle delay** (e.g. 1 s) after
  the swap before it starts checking `inflight == 0`.

### 5.4 Crash recovery

Each persisted state tells the reconciler what to do at startup:

| Persisted state at crash | Recovery |
|---|---|
| `Validating`, `Pulling` | Mark `Failed (interrupted)`, release reservations. |
| `Starting`, `HealthChecking`, `Replacing` | Remove containers of generation *n+1* (every start wave's containers are generation *n+1*, so no wave index is persisted), start any stopped stop-first containers of the previous generation, mark `Failed (interrupted)`. The old generation keeps serving; a start-phase stop-first service without a previous generation is simply absent. |
| `Switching` with the per-service pointers not yet written | The swap never happened in a running proxy (the table is in memory), so treat it like `HealthChecking`. |
| `Draining`, `CleaningUp` (pointers written) | The new pointers are authoritative: remove the containers of every service's previous generation, mark `Live`. |

The per-service current pointers are the one durable fact that decides which containers are
routed. Writing them in one transaction is the commit point of a deploy (§5.1).

**Stopped services (ADR-0077).** The stopped mark is in the store, written before a Stop touches
a container (§5.6), so recovery needs no deployment state for it: `recover()` and every later
pass skip a marked service's current container (no start, no restart record, no "waiting for"),
and the routes are rebuilt with its stopped overlay (§6.4). In the rows above, "start any stopped
stop-first containers of the previous generation" never starts a marked service's container, which
the deployment did not stop. A current container in state `Created`, never started, is normal for
a stopped service whose pointer a deployment moved, and is not a leftover. A crash in the middle
of a Stop leaves the services marked and some containers still running; the first pass stops
them (a marked service's running current container is stopped, dependents first), so a Stop is
finished, never undone. A crash in the middle of a Start or Restart leaves the mark cleared (or
never set) and the container to the reconciler as usual.

### 5.5 Health checks and exec probes

The deploy probes and the live monitor use the same check, resolved from the revision (ADR-0038,
ADR-0051, ADR-0056):

1. A declared probe: `health.http` or `health.tcp` (routed services only), or `health.exec` (any
   service). At most one may be set, and a `health` table on a non-routed service must set `exec`.
2. Otherwise `GET /healthz` on the first route's container port for a routed service, and
   "running and not restarted for 5 s" for the rest. A routed service's timings-only `health`
   table keeps that default probe with its own timings, and events and the overview call it the
   default.

On a routed service an exec check is paired with a TCP connect to the first route's loopback port
and passes only when both do: an in-container check cannot see the published port.

**Config hash.** `exec` adds a key only when set, so no existing hash changes. Changing the argv or
its timings changes the hash, like any other `health` change.

**What the spike found** (podman 6.1.4, rootless, the shipped unit). A compat exec costs about
90 ms. Exec has no timeout. Podman removes a finished compat exec session itself after
`exit_command_delay` (300 s by default, `containers.conf`). hoster never set `Healthcheck` at
create, so docker-format images got podman's own systemd-timer
check; `Healthcheck {Test: ["NONE"]}` turns it off (§1.6). (Podman drops the check from OCI-format images
when it stores them, one reason ADR-0056 does not use it as a default.) While a container is
stopping, compat inspect still reports `running` (libpod says `stopping`), but an exec create
already fails.

**Running an exec check.** The exec is created with the argv and no `Env`, `User` or
`Privileged`, so it runs, without a shell, as the container's user with its environment. Exit 0
passes. The check **cannot run** only when podman itself could not execute argv[0]: its OCI
runtime error text (`executable file not found`, `permission denied`, `is a directory`) is then
the only output, with exit 125, 126 or 127 (§1.6). A
deploy then aborts at once with a reason built from that text, e.g. "`health.exec` cannot run:
`pg_isready`: executable file not found". In the monitor it is plain `Unhealthy` with the reason.
Any other exit, including a 126/127 that a shell or script returns for an inner command
(`["sh", "-c", "curl …"]` without curl, or a binary a volume provides a moment after start), is an
ordinary failure retried until the deadline. Exec defaults are `interval = "1s"`,
`timeout = "5s"`, `healthy_after = 1` and `start_period = "30s"`; http and tcp keep
`timeout = "2s"`.

- **Output.** It goes into a 4 KiB ring. The last 256 characters go to the deployment log as one
  escaped line, with podman's `read unixpacket` trailer stripped and secret values of 4 or more
  characters redacted, as is each trimmed line (4+ characters) of a secret used as a file
  (ADR-0057). The monitor, SSE and the ADR-0055 event log record the exit code only.
- **Timeout.** The probe fails at `timeout` whether or not the exec ends, and the deploy deadline
  never waits for it. hoster reads the exec's host PID while the session is `Running`, opens a
  pidfd for it, re-inspects that the session is still `Running` with that PID, and reads the
  process group (`getpgid(2)`). The exec is its own process-group leader, and
  `pidfd_send_signal` reaches only that one process, so hoster checks through the pidfd that the
  leader is alive and still leads that group, then signals the group with `kill(-pgid)`: SIGTERM,
  then SIGKILL 1 s later, also when the leader has exited, so a member that ignores SIGTERM goes
  too (`ESRCH` means every member is gone). The group stays reserved while any member lives, so
  the only race is the leader and every member exiting before the kill and a new process taking
  that id as its group, which with Linux's cyclic PID allocation needs the PID space to wrap
  within the second. The exec's create and start requests are never cut off by the timeout: one
  still in flight then finishes in the background and the exec is ended as above, because
  podman runs the command even when the start's connection drops (§1.6). Children that left the group (`setsid`)
  are not reached and end when the container stops. Rootless podman maps container uids other
  than root to subuids, where hoster has no `CAP_KILL`, so this succeeds only for an exec running
  as container root (hoster's own uid); any other exec is abandoned and ends with the container.
- **Abandoned execs.** `ExecOutcome::TimedOut` carries a `RunningExec` that tells when the exec has
  ended (killed, finished or gone with its container), which the check counts against the cap.
  Up to three abandoned execs may run per container, so a probe starts a new
  exec while earlier ones hang. At that cap a deploy probe waits for one to end (the deadline still
  applies), and the monitor reports `Unhealthy` ("check stuck: 3 checks still running") without
  starting another.
- **Sessions.** After reading a finished session's exit code, hoster removes it, best effort,
  with `POST /v4.0.0/libpod/exec/{id}/remove` (a raw HTTP call over the podman socket, next to
  bollard; libpod routes need the version prefix, §1.6), in the background so the probe result
  never waits for it. A timed-out exec's session is removed once exec inspect no longer reports
  it running. A 404 is never an error: a JSON body with cause `no such exec session` means the session is
  already gone (podman's own cleanup, a container restart or removal won the race), and a
  plain-text `Not Found` means the route is missing (podman before 4.9, e.g. Debian bookworm's
  4.3.1; hoster then stops trying). Other failures are retried with the next removal (at most 64
  are kept). Either way podman's `exit_command_delay`
  bounds the finished sessions per container to about 300 s divided by the probe interval, so
  there is no podman minimum and no fallback cadence.
- **Container state.** An exec create that fails with HTTP 500 "container state improper" is
  reported as "the container is stopping or stopped" (compat inspect would still say `running`),
  never as a failed probe or as "cannot run". The monitor re-checks that the stack is not busy or
  being removed before it records a status change from an exec result.

**Monitor start period.** A (re)start the monitor sees (a new container ID or `StartedAt`) resets
the service's status to `Unknown`. The grace is min(`start_period`, 5 min) from when hoster
started the container or first saw it running. Within it the monitor probes at the deploy interval
until the first pass, and failures keep the status `Unknown` and write no ADR-0055 health event.
After the first pass, or once the grace ends without one, it probes at its cadence (ADR-0038's
10–30 s) and records changes as before. Because `Unknown` → `Healthy` is no change in
`health_changed`, the first pass after a restart that followed an "is unhealthy" event records
"is healthy again" explicitly. A container's first pass after a (re)start wakes the reconciler,
which may start dependents waiting on it (§4 step 5, ADR-0056). A crash-looping generation is
still probed at the deploy interval while it runs, until it passes since its (re)start, so that
pass can end its dependents' hold; while it is down it is looked at at its usual interval. Its
status stays crash looping until the reconciler ends that.

**Reconciler gate.** Dependencies and checks come from the last committed deployment's revision
(§5.1). A stopped current container starts once each dependency's current container is running
and has passed its check since hoster (re)started it or first saw it running; that time lives in
memory, so after a hoster restart (a self-update, say) a dependency that has run for days starts a
fresh hold rather than counting from podman's older `StartedAt`. For the settle check a pass means
running for 5 s, as in deploys, not the monitor's "running" (`Check::live`); the gate counts it as
passed once that time is up, without waiting for a monitor probe. The gate does not use
the monitor's current status, so a later flap or a stuck check does not hold dependents.

- A dependency that is **not running** holds its dependents without a bound and at no crash-loop
  cost; its own restarts and crash loop are the visible events.
- A dependency that is **running** but has not passed within min(`start_period`, 5 min) stops
  holding. The dependent starts as it would have without the hold: a restart of an exited
  container with its restart record and backoff, a deferred startup start (§4 step 5) still as a
  startup start. Either way one ADR-0055 event, of the existing reconciler-restart kind, records
  it ("started app although db has not passed its check"), once per hold: further backoff
  restarts of a crash-looping dependent during the same hold write only their usual events. The
  hold ends when the dependency passes or is (re)started. The reconcile loop runs a pass when
  the earliest such hold ends, not only at its next tick.

Containers are created with `Healthcheck {Test: ["NONE"]}`, so podman never runs a check of its
own.

### 5.6 Stopped services, Start and Restart (ADR-0077)

The operator can stop one service of a stack until Start, start it again, and restart it in
place. All three are CSRF-checked actions of the admin UI (no CLI, API or webhook), methods on
`Orchestrator` and on `Acting` (`orchestrator.by(&operator)`) so the event names the operator.

- **The stopped mark.** One row per stopped (stack, service) in its own `STRICT` table of
  `hoster.db`, `stopped_services`: `stopped_at` (ms since the epoch), the operator's login
  (`NULL` for an action without one), and a nullable `reminded_at` for the 24 h reminder (§11).
  It is not a column of `services`, because the commit point rewrites the pointer rows (§5.1) and
  must leave the mark and its `stopped_at` alone. Its foreign key is the service's pointer row
  (`ON DELETE CASCADE`, and the pointer cascades from `stacks`): only a deployed service can be
  marked (`StoreError::NotDeployed`), the commit's upsert of the pointer keeps the mark, and a
  commit that removes the service from the stack drops it in the same transaction, as does
  removing the stack. Start deletes the row. The store's API (`src/store/stopped.rs`):
  `mark_stopped_recorded` (a set of services with one `stopped_at` and the `service_stopped`
  event, in one transaction; an already marked service keeps its mark), `clear_stopped` (one
  mark, without an event: Start records its `service_started` event after the probe, with the
  outcome), `stopped_services(stack)`, and for the reminder
  `stopped_reminders_due(before)`, `remind_stopped_recorded(mark, event)` and
  `skip_stopped_reminders(before)`. The down migration drops the table, so after a downgrade the
  older release starts the stopped services again, and deletes the events of the new kinds,
  which it cannot read.
- **The slot.** Each action holds the stack's slot as a reconcile pass does (`Slot::reconciling`,
  taken by `Orchestrator::action_claim`), so a deployment and the reconciler never touch the same
  containers at once (ADR-0077 §5). It is refused with the stack-busy error while a deployment of
  the stack is active or queued, and with the removal error while the stack is being removed; a
  removal that starts during a Start's probe ends the probe, so it never waits for a check. It waits for a reconcile pass, or another
  service action of the same stack, that holds the slot. A deployment submitted meanwhile waits as
  the pending one (§5.2) and runs when the action ends. The volume delete of §8 holds the slot the
  same way.
- **To completion.** Once begun, each action runs in a task of its own
  (`Orchestrator::to_completion`) and its caller awaits it: a caller that goes away (the browser
  closed, so axum drops the handler) does not cancel it half-way, which would leave marks without
  stopped containers, a stopped overlay or a gap's 503 with `Retry-After` with nothing to end
  them, or a container stopped for the reconciler to count as a crash.
- **Which services.** Only a service with a current pointer (it has been deployed) can be
  stopped, started or restarted; an unknown stack or service and a never-deployed one get their
  own errors (`UnknownStack`, `UnknownService`, `NotDeployed`). The code is
  `src/orchestrator/controls.rs`: `stop_service`, `start_service` and `restart_service` (also
  on `Acting`), with
  `stop_dependents` (what a Stop would take along, for the confirmation) and
  `stopped_dependencies` (what holds a Start back) for the UI to ask first. Dependencies, `stop_timeout` and checks come from the last committed deployment's
  revision, as for the reconciler (§5.1).

**Stop**, for a service `db`:

1. Work out `db` and every service that depends on it, transitively. Services already marked are
   left out; when none is left, the call succeeds with nothing to do.
2. In one transaction, mark them all with the same `stopped_at` and login, and write one
   `service_stopped` event that lists them (§11). This comes **before** any container is touched,
   so a crash from here on is finished by the reconciler, never undone (§5.4).
3. Publish a `RouteTable` with the stopped overlay for each of them: their routes answer a plain
   503 without `Retry-After` (§6.1).
4. Stop their current containers, dependents first in reverse dependency order (name as
   tie-break), each with its service's `stop_timeout`. The containers are kept, exited. An
   already exited one is left as it is.
5. Reset each one's reconciler restart state and monitor status without an event of its own: an
   open crash loop or unhealthy state just ends, and the notifier closes its problem silently from
   the `service_stopped` event (§11). Open terminals in the containers end with
   `container stopped` (§14).
6. Return the services stopped, for the UI.

**Start**, for one stopped service:

1. Refused while one of its own dependencies is stopped, naming it ("db is stopped; start it
   first"); nothing changes. Start of a service that is not stopped does nothing. A current
   pointer without a container is refused, naming it.
2. Delete its mark. Its dependents keep theirs: Start never starts them.
3. Start its **current** container. After a deployment that ran while it was stopped, that is the
   newest target's container, created and never started (§5.1). A container podman will not
   start is reported like a check that did not pass.
4. Probe it with its check within `start_period`, as a deployment's probe does (`probe_one`,
   §5.5's exec slots). The routes keep the stopped 503 while the probe runs.
5. Replace the stopped overlay with the container's upstream, whether the probe passed or not,
   and reset the monitor status to `Unknown` as any (re)start does (§5.5).
6. Write one `service_started` event with the outcome, and return it: passed, or did not pass
   with the probe's reason. A failed check is reported and nothing rolls back: the mark stays
   deleted and the service is left to the monitor and the reconciler (ADR-0077 §3).

**Restart**, for one service that is not stopped:

1. Refused for a stopped service (Start is the action for it), and like Start for a pointer
   without a container.
2. Publish a `RouteTable` with the service in its gap: 503 with `Retry-After`, the stop-first
   gap's overlay (§6.1).
3. Stop the container with its `stop_timeout` (an exited one, in reconciler backoff, is left as
   it is), then start **the same container**: same id, same generation.
4. Probe it within `start_period`, as Start does.
5. End the gap whether the probe passed or not: the routes point at the container again, which
   may then answer 502 (ADR-0077 §4, a default).
6. Write no restart record and count nothing toward the crash-loop budget. Reset the service's
   backoff and its monitor status to `Unknown`, as a (re)start resets them (ADR-0056). A crash
   loop that was open ends by the reconciler's ordinary rule. The health monitor leaves the
   service alone while the Restart holds the slot (`Slot::restarting`): it plans no probe of it,
   drops the result of one in flight, and drops any result whose container was (re)started
   while the probe ran, so a probe that failed in the gap is never a health change. The
   reconciler is kept out by the slot.
7. Write one `service_restarted` event with the outcome, and return it
   (`CheckOutcome`). Dependents are not touched. A container that will not stop is an error
   after the gap ended; one that will not start again is a check that did not pass.

**What skips a stopped service.**

- The **reconciler** (`recover()` and every pass): no start, no restart record, no backoff, no
  "waiting for", and no warning about a never-started `Created` current container. It still
  retires the service's old generations. A marked service whose current container runs (a crash
  during a Stop, §5.4, or a `podman start` by hand) is stopped by the pass, dependents first,
  without a restart record (ADR-0077 §1, a default). The gate never meets a running
  service with a stopped dependency (ADR-0077 §2); if it does all the same (a mark edited by
  hand), it holds the dependent as for a dependency that is not running, and logs why.
- The **health monitor** does not probe it and writes no health change for it. The **resource
  sampler** has no sample for it, shown as `—` (§13).
- **Deployments** create and commit its new container without starting or probing it (§5.1).
- **Terminals** cannot be opened in it: its container does not run (§14).

**Status.** `Orchestrator::status` reports a stopped service as
`orchestrator::ServiceState::Stopped` with its generation, digest, since when and by whom, and the
stack as "N stopped". It is a neutral state: not a problem, not counted among the dashboard's
problems, and never hiding a real problem of another service of the stack. Each action sends `UiEvent` nudges so open pages update.

**In the admin UI** (`src/web/stacks/controls.rs`, the services card of the stack overview):

- Each service row has its buttons by state: Restart and Stop while it runs, Start while it is
  stopped, none before it was deployed. Start is disabled, with the refusal's words beside it
  (`db is stopped; start it first`), while a dependency is stopped
  (`Orchestrator::stopped_dependencies`); all are disabled, with a note in the card's head,
  while a deployment of the stack is active or queued. The refusals of §5.6 stay the rule: the
  buttons only show them early.
- `POST /stacks/{stack}/services/{service}/{stop|start|restart}`. Stop and Restart answer the
  first post with a confirmation (Stop names the dependents it takes along,
  `Orchestrator::stop_dependents`, and the routes that answer 503; both name the terminals
  they end, §14), whose form posts again with `confirm`; Start needs none. With htmx the answer
  is the outcome for `#service-result` and the services card out of band (`hx-swap-oob`), so
  the row shows its new state at once; the request has no timeout (`hx-config="timeout:0"`),
  since a Start or Restart waits for its probe. Without JavaScript the confirmation is a page
  of its own, the done action redirects (303) to `/stacks/{stack}#services`, and a refusal is
  a page. A check that did not pass after Start or Restart is a warning flash; nothing is
  rolled back.
- Like the file upload (§14), these forms carry their CSRF token as the `csrf` field, so they
  work without JavaScript: the guard (`Access::Control`) still makes the origin check and
  leaves the token to the handler, which compares it before anything else and refuses with
  the guard's 403 otherwise.
- The stopped state shows wherever a service does: the row ("stopped by @login · when"), the
  stack header, the stack cards and the dashboard as a neutral "N stopped" pill beside the
  stack's condition, which the other services decide (a stack whose services are all stopped
  is "stopped"). The stacks list's "stopped" filter lists every stack with a stopped service.

## 6. Routing

### 6.1 RouteTable structure

```rust
struct RouteTable {
    hosts: HashMap<String /* lowercased, no port, no trailing dot */, HostRoutes>,
    version: u64,
}
struct HostRoutes {
    // sorted by number of path segments, descending: longest prefix first
    routes: Vec<RouteEntry>,
}
struct RouteEntry {
    prefix: Vec<String>,          // "/api/v1" → ["api","v1"]; "/" → []
    prefix_str: String,           // "/api/v1", for X-Forwarded-Prefix and strip
    strip_prefix: bool,
    target: Target,
    timeouts: RouteTimeouts,      // connect, read, write, idle (ADR-0011)
    hsts: Option<Hsts>,           // Strict-Transport-Security max-age (ADR-0075); None on reserved routes
}
enum Target {
    Loopback(Arc<Upstream>),                   // a routed service: 127.0.0.1:<port>, inflight counter (§3.2)
    Unix(Arc<UnixUpstream>),                   // the admin app on its Unix socket (ADR-0031); HttpPeer::new_uds
    Unavailable { retry_after: Option<Duration> }, // 503: Some = a gap, with Retry-After; None = a stopped service (ADR-0077)
}
```

`Target::Unavailable` covers two states with one error path. A stop-first service in its gap
(ADR-0039, ADR-0032), and a service in a Restart's gap (§5.6), answer 503 with `Retry-After`: the
gap ends within seconds. A service the operator **stopped** answers a plain 503 without
`Retry-After`, since a stop has no known end (ADR-0077 §1). Both use the same 503 page, carry the
route's HSTS as hoster's other error pages for a route do (ADR-0075), are counted and logged as
any 503 hoster answers itself, and answer WebSocket upgrades the same way. A stopped service keeps
its (host, prefix) in the collision check. In the orchestrator's desired state these are
`routing::ServiceState::Gap` and `routing::ServiceState::Stopped`, next to `Live`.

The three target kinds exist from the first version of the table. The admin host entry is
injected by `RouteTable::build` from config, not declared by any stack, and takes part in the
collision check as reserved (ADR-0031).

### 6.2 Matching (ADR-0009)

1. **Host.** Take the request host from `:authority` (HTTP/2) or the `Host` header (HTTP/1.1).
   Lowercase it, then strip the port and any trailing dot. Look it up exactly; there are no
   wildcards (DNS-01 is deferred).
2. **Path.** Split the path (without the query) on `/`. Pick the first `RouteEntry` whose
   `prefix` segments equal the leading segments of the path. Segment comparison ensures that
   `/api` matches `/api`, `/api/` and `/api/users`, but not `/apiary`.
3. **No match.** Unknown host or no matching prefix → built-in responses per ADR-0032 (404; 421 on Host/SNI mismatch).

The path is matched **as the client wrote it**: nothing is percent-decoded, no slashes are merged
and no dot segments are resolved, before matching or when forwarding. `/api%2fx`, `/API/x` and
`//api/x` are not `/api`; `/api/../x` is, and goes upstream with its `..`. So a spelling can
never reach another service than its literal segments name, but a prefix is not a boundary
inside one service either (OQ-40). `src/proxy/tests/smuggling.rs` pins this, case by case.

Collision detection (ADR-0012) uses the same normalization. Two routes collide when they have the
same host and the same normalized prefix segments. Different prefixes on the same host owned by
different stacks are allowed, e.g. stack A at `/` and stack B at `/blog`. Longest-prefix matching
makes that well-defined.

### 6.3 Request rewriting (ADR-0010)

In `upstream_request_filter`:

- **`Host`** is left exactly as the client sent it.
- **Prefix stripping.**
  - If `strip_prefix` is set, the matched prefix segments are removed from the path, and the
    query is kept.
  - If nothing is left, the path becomes `/`.
  - Example: with prefix `/api`, `/api/users?x=1` → `/users?x=1` and `/api` → `/`.
- **`X-Forwarded-Prefix: <prefix_str>`** is set either way. It is omitted for the root prefix
  `/`. Any client-supplied value is overwritten.
- **Other forwarding headers.**
  - `X-Forwarded-For` is appended to, with the client's address in canonical form: the
    listeners are dual-stack, so an IPv4 client's peer address is IPv4-mapped
    (`::ffff:203.0.113.9`), and hoster writes it as `203.0.113.9`. The request rows of the
    log store and the per-address connection cap (ADR-0065) use the same form.
  - `X-Forwarded-Proto: https` and `X-Forwarded-Host: <host>` are set.
  - Client-supplied `X-Forwarded-Proto`, `X-Forwarded-Host` and `X-Forwarded-Prefix` are
    overwritten. hoster is the edge, so incoming values are untrusted.
- **`Content-Length`** goes upstream as one decimal number. Pingora accepts a repeated field and
  a list (`5, 5`) when every value is the same number and would forward them as sent; an upstream
  that reads such a field differently is what request smuggling needs.
- **Bodies are streamed.** Pingora streams by default, and hoster installs no body filters that
  buffer (ADR-0011).

What the proxy does with malformed and ambiguous framing (conflicting lengths, obfuscated
`Transfer-Encoding`, bad chunks, line breaks in HTTP/2 headers, more than one host) is pinned in
`src/proxy/tests/smuggling.rs` against an upstream that records raw bytes. The rule every case
is held to: the request is refused, or exactly one request reaches the upstream in a form that
can be framed one way only, and the upstream connection is clean afterwards. Pingora does not
pipeline: bytes behind a request are dropped and the connection is closed after its response.

**The response header (ADR-0075).** `response_filter` changes one thing in the app's response: for
a route with `hsts` it adds `Strict-Transport-Security: max-age=<seconds>`, unless the app sent
that header itself. Interim responses (100, 103) are passed on without it, because the app's own
header may still follow. Every `ErrorPage` for a matched route with `hsts` carries it too (503 in
a stop-first gap; 502, 504, 400 and 500 from `fail_to_proxy`). The 404 and 421 sent without a
route do not, and nothing on `:80` does. The admin host's route has no `hsts`: the admin app sends
its own header (§9).

### 6.4 How the RouteTable is updated

1. **When.** The orchestrator rebuilds the table after any of these:
   - a deploy reaches `Switching`
   - a stop-first service enters its gap in `Replacing` (its routes become `Unavailable`), and
     when an abort restores it
   - a Stop puts services on the stopped overlay, a Start replaces it with the upstream after
     the probe, and a Restart opens and ends its gap (§5.6)
   - a stack is removed
   - reconciliation at startup
   - a rollback
2. **Input.** The build reads the orchestrator's in-memory desired state: for each stack, the
   current generation's upstreams and its routes, with two overlays: the gaps, and the stopped
   services. The stopped overlay is restored at startup from the marks in the store
   (`restore_routes`) and kept across a commit of the stack; the gaps are in memory only.
3. **Build.** `RouteTable::build(&desired) -> Result<RouteTable, CollisionError>` is a pure
   function, unit-testable without Pingora.
   - It runs the same collision check as validation as a last line of defense.
   - It bumps `version`.
4. **Publish.** `routes.store(Arc::new(table))`. Requests in flight keep the snapshot they loaded,
   and the next `load()` sees the new one.
5. **Log.** The version and a diff summary are logged. The previous table's `Arc<Upstream>`s stay
   alive while any request or deploy task still holds them, which is what makes draining work.

## 7. TLS and ACME

### 7.1 TLS (ADR-0014)

- **Listener.** `TlsSettings::with_callbacks(..)` or the equivalent is used with
  `set_cert_resolver(Arc::new(CertResolver { map }))` and then `enable_h2()` (ADR-0033). It is
  attached with `service.add_tls_with_settings("[::]:443", None, settings)`.
- **Resolver.** `CertResolver::resolve(ClientHello)`:
  1. Takes `server_name()`, lowercases it, and loads `CertMap`.
  2. On a hit returns that host's `Arc<CertifiedKey>`. On a miss returns `None`, which fails the
     handshake (ADR-0032).
- **Host vs SNI.** A `TlsAccept::handshake_complete_callback` stores the handshake's SNI name in
  the connection's `SslDigest` extension. The routing proxy compares every request's host
  (`:authority` or `Host`, without port or trailing dot, any case) with it and answers `421` on a
  mismatch (ADR-0032).
- **Building certified keys.** `CertifiedKey`s are built with the same rustls crypto provider
  the listener uses (aws-lc-rs), with `rustls::crypto::aws_lc_rs::sign::any_supported_type`.
- **Key exchange.** X25519MLKEM768 where the client offers it, else a classical group. The
  listener takes the process default provider, which hoster installs before building the Pingora
  server, as Pingora would otherwise install ring (ADR-0074).

### 7.2 Port 80 (ADR-0015)

The `:80` service implements `request_filter`:

1. If the path is `/.well-known/acme-challenge/<token>`, it answers with
   `ChallengeMap[token]` (`200 text/plain`) or `404`.
2. Otherwise, for a host in the `RouteTable`, it answers `308 Permanent Redirect` to
   `https://<host><path+query>` (host lowercased, without port). Any other host gets `404`
   (ADR-0032).

It never proxies.

### 7.3 ACME task (ADR-0015, ADR-0016)

```
loop select! {
  cmd = acme_rx.recv()       => Ensure{hosts}: for each host without a valid cert → issue()
  cmd = Renew{host}          => not backing off, certificate ≥ 48 h old → issue(), retried until it succeeds (ADR-0073)
  _   = renewal_tick (1h)    => for each cert with < 1/3 lifetime left (or ARI window) → issue()
  _   = shutdown.cancelled() => break
}

issue(host):
  account = load_or_create()                 // credentials JSON persisted, mode 0600
  order   = account.new_order([Dns(host)])
  for authz: ch = authz.challenge(Http01)
             ChallengeMap.insert(ch.token, ch.key_authorization())
             ch.set_ready()
  order.poll_ready(); key_pem = order.finalize() /* P-384 */; chain = order.poll_certificate()
  write certs/<host>/{fullchain.pem, privkey.pem} atomically (tmp + rename)
  CertMap.insert(host, CertifiedKey::from(chain, key))
  ChallengeMap.remove(tokens)
  acme_events.send(Issued{host, not_after})
```

- **One certificate per hostname.** Each cert has a single SAN. That keeps issuance failures
  isolated and avoids HTTP/2 connection coalescing across hosts.
- **Failure handling.** Failures back off exponentially per host, starting at 5 minutes and capped
  at 24 hours, which stays well inside Let's Encrypt's failed-validation limits. The backoff is
  persisted in the state store (`kv` item `acme.backoff`), so a restart does not reset it. The directory URL
  is configurable, and staging is recommended for first runs.
- **ARI.** A certificate's renewal information is fetched again only after the CA's
  `Retry-After` (clamped to 1 min–24 h, RFC 9773 §4.3); a CA without ARI is asked once a day.

### 7.4 On-disk layout

Under hoster's state directory, `~hoster/.local/share/hoster` (ADR-0023):

```
hoster.db         # SQLite state store (ADR-0022), plus -wal/-shm files; holds the sealed secrets:
                  # app secrets `<stack>/<name>` and registry credentials `_registry/<host>` (ADR-0025, ADR-0029)
logs.db           # SQLite log store (ADR-0067 §2), 0600, WAL, auto_vacuum = INCREMENTAL, its own
                  # migrations: container records, hoster's own events, request rows, follower cursors.
                  # Kept to 7 days and 1 GiB; not in `hoster backup db`. If it cannot be opened, hoster
                  # runs without persisted logs. The System page shows its size and losses;
                  # `hoster doctor` checks it (`log_store`)
acme/account.json # instant-acme AccountCredentials (0600)
certs/<host>/fullchain.pem
certs/<host>/privkey.pem   (0600)
certs/<host>/meta.json     # not_after, issued_at, CA directory, ARI cert id
```

## 8. Podman conventions

| Object | Name | Labels |
|---|---|---|
| Network | `hoster-<stack>` | `hoster.managed=true`, `hoster.stack=<stack>` |
| Container | `hoster-<stack>-<service>-g<generation>` | `hoster.managed=true`, `hoster.stack`, `hoster.service`, `hoster.generation`, `hoster.image=<repo>`, `hoster.digest=<requested digest>`, `hoster.deployment=<id>` |
| Volume | `hoster-<stack>-<volume>` (ADR-0030) | `hoster.managed=true`, `hoster.stack` |

- **Name ownership (ADR-0063).** Names may contain `-`, so `<stack>-<service>` and
  `<stack>-<volume>` can be equal across stacks (`a-b`/`c` and `a`/`b-c`). Apply rejects a stack
  whose container or volume part equals another stack's, counting the labelled volumes kept from
  removed stacks. A deploy also refuses to mount a volume labelled for another stack. Containers
  are only ever found by labels, never by name.
- **Deleting volumes.** Volumes are created on first use and kept when a stack is removed
  (ADR-0030). There are two ways to delete them, both from the stack's danger zone:
  - **With the stack.** Removing a stack can also delete every volume its revisions declared,
    behind typing the stack name; once removed, its kept volumes can be deleted the same way
    (`remove_leftover_volumes`).
  - **One kept volume of a live stack** (ADR-0077 §7), behind typing its podman name
    (`hoster-shop-pgdata`). Deletable is a volume that some revision of the stack declared
    (`Orchestrator::volumes`) and that neither the active revision nor the last committed
    deployment's revision declares; the danger zone lists the others without a button and says
    why. The name must be this stack's by both that list and the volume's `hoster.stack` label,
    so a crafted name cannot reach another stack's or an unmanaged volume. The delete holds the
    stack's slot (§5.6), so it is refused while a deployment is active and no deployment can start
    mounting the volume meanwhile. It is never forced: podman's "in use" (an old generation's
    leftover, or a stopped service's kept container, §5.6) is refused, naming the volume and the
    container (podman's 409 names container ids, `RuntimeError::InUse::users`, which hoster
    names by its own containers' names). A volume already gone is reported as such, not as an
    error. It writes one `volume_deleted` event (§11). `Orchestrator::delete_volume` does it, run
    to its end once begun as Stop and Start are; `Orchestrator::stack_volumes` tells the danger
    zone each volume's standing (in force, kept, not labelled for the stack, or unknown while a
    stored revision in force no longer parses, when none is deleted), reading a kept
    one's labels with `ContainerRuntime::inspect_volume` and leaving out one that no longer
    exists. The form posts to `POST /stacks/{name}/volumes/delete`.
- **Service discovery.** Each container joins its stack network with the alias `<service>`, so
  `http://storage:9000` works inside the stack through netavark/aardvark-dns. During a deploy's
  overlap window, the alias resolves to both generations.
- **Port publishing.** Only routed services publish ports:
  `PortBindings = {"<container_port>/tcp": [{"HostIp":"127.0.0.1","HostPort":"<allocated>"}]}`.
  A service with several routes to different container ports gets one allocated host port per
  distinct container port.
- **No host access for apps.** No container is ever given the podman socket, a bind mount of
  host paths outside its volumes (apart from podman's own init binary with `init`, a path podman
  picks, ADR-0059), `--privileged`, or host networking (ADR-0019).
- **Config files (ADR-0057).** A service's `files` are uploaded with `PUT /containers/{id}/archive`
  after create and before the first start, both with `noOverwriteDirNonDir=true`, to paths
  resolved through `HEAD …/archive?path=` (`linkTarget`). The first tar holds `0:0 0755` entries
  for every missing parent of any file, and the files with an explicit or `0:0` owner; the second
  holds the container-user files and is sent with `copyUIDGID=true`, which would otherwise give
  new parents to that user (§1.7). They live in the
  container's own layer, so restarts keep them and removing the container removes them. They
  need no host path, podman object or label.
- **Create-time container config.** Always: `Healthcheck {Test: ["NONE"]}` in `Config` (ADR-0056),
  and in `HostConfig` `RestartPolicy` `no` (ADR-0028), `ReadonlyRootfs` from `read_only` and the
  k8s-file `LogConfig` (ADR-0044). Only when the service sets them (ADR-0059, §1.8): `Memory` and
  `MemorySwap` both from `limits.memory` (no swap), `NanoCpus` = round(`limits.cpus` × 10⁹),
  `PidsLimit` from `limits.pids`, `ShmSize` from `shm_size`, `Tmpfs` `{path:
  "rw,nosuid,nodev,mode=1777,size=<bytes>"}` from `tmpfs`, and `Init: true` from `init`. Unset ones
  keep podman's defaults (no memory or CPU cap, 2048 pids, 65536000-byte shm). `Privileged` and
  `PublishAllPorts` stay pinned to `false`; never set: `Binds`, `CapAdd`, `CapDrop`, `SecurityOpt`,
  `Sysctls`, `Ulimits`, `Devices`, `IpcMode`, `PidMode`, `UTSMode`, `UsernsMode`, `OomKillDisable`,
  `OomScoreAdj`, `CpusetCpus` and the blkio/io fields. Like `exec` (§5.5), these keys enter the
  config hash only when set: sizes as bytes, `cpus` as nano-CPUs, `tmpfs` as a sorted map, with
  `init = false`, an empty `tmpfs` and an empty `limits` table counting as unset.

## 9. Security boundaries

| Boundary | Control |
|---|---|
| Internet → hoster | Only :80 (challenge + redirect) and :443 (TLS-terminated, routed) are exposed. |
| Admin → hoster | The web UI sits on a reserved admin host. Requests need a session from GitHub OAuth, and only the account whose handle matches `HOSTER_ADMIN_GITHUB` is accepted (ADR-0031). Axum listens on a 0600 Unix socket, so containers can't reach it. State-changing requests are POSTs with CSRF protection. Two kinds of form may carry the token as a `csrf` field instead of the `X-CSRF-Token` header, so they work without JavaScript: the service actions Stop, Start and Restart (§5.6) and the file upload (§14). The guard still makes its origin check on them (a foreign `Origin`, a `Sec-Fetch-Site` other than `same-origin`, or neither header is a 403), and the handler compares the token before it acts. A strict CSP is possible because all assets are embedded (ADR-0021). Every response of the admin app carries `Strict-Transport-Security: max-age=31536000` for the admin host alone, so a browser that has been there once never makes the plain-HTTP request `:80` would redirect. |
| Internet → apps | Only through declared routes. Container ports are bound to loopback only (§1.5). |
| CI → hoster | A GitHub Actions OIDC ID token in `Authorization: Bearer`. hoster checks the RS256 signature against GitHub's JWKS, the issuer, the audience (the admin host by default), the expiry, and that the `jti` hasn't been used before. The claims must satisfy the stack's `[deploy]` rule (`repository_id` required, optional refs/environment/workflow). Each digest must belong to its service's configured repo. No shared secret exists (ADR-0042, ADR-0047). A job follows its deployment with `GET /hooks/deploy/{stack}/deployments/{id}`: the same token checks except the `jti`, which a read neither checks nor uses up, the same `[deploy]` rule, and only deployments the token's own workflow run started (`repository` and `run_id` of the provenance); every other id is one `404` (ADR-0070). |
| Admin → containers | A terminal (ADR-0076, §14) runs an exec in a running, hoster-managed container only, never on the host and never `Privileged`, as the container's user or the one the operator names, and only where the image has `sh`. It opens through a CSRF-checked POST that returns a single-use, 30 s ticket bound to the login session, and the WebSocket handshake needs that ticket, the same live session and an `Origin` equal to the admin origin. The login is re-checked every 60 s. Nothing typed or shown is recorded anywhere. File transfer reaches the same containers through podman's archive API; a download is a GET that needs a same-origin `Sec-Fetch-Site` when the browser sends one, and an upload's form carries its CSRF token as its first field, checked before the file is read. The terminal page alone allows `style-src 'unsafe-inline'`; scripts stay `'self'` there too. |
| hoster → podman | The rootless socket of hoster's own user. A podman compromise is bounded by that user's privileges. |
| Apps → host | Rootless user namespaces. No socket, no privileged mode, own network per stack. The admin app listens on a 0600 Unix socket, so containers cannot reach it even if they can reach host loopback (ADR-0031). Optional per-service `memory`, `pids` and `cpus` limits on delegated cgroup controllers keep one container from starving the host, hoster and the proxy; without them a container has only podman's 2048-pid cap (ADR-0059, §8). |
| Secrets at rest | Account key and cert keys are `0600`. App secrets are encrypted with XChaCha20-Poly1305 in SQLite, with the key in a separate 0600 file or a user systemd credential (ADR-0029). Once revealed, they are plaintext in the hoster user's podman storage: env secrets in the container config, and secret files in the container's layer (ADR-0057). |

### 9.1 Client limits at the edge

Nothing sits in front of the embedded proxy (ADR-0008), so what a hostile client can hold open or
make hoster buffer is decided here. Every row was observed against the real proxy on 2026-11-11
(pingora 0.9.1, h2 0.4.20) and is pinned by a test in `src/proxy/tests/limits.rs`, and the last row in
`tests/supervisor.rs` too, so an upgrade that changes a bound fails CI. "Both" means
`:443` and `:80`.

| Client behaviour | Listener | What happens | Bounded by |
|---|---|---|---|
| Connects and sends nothing | `:443` | Closed after 60 s | Pingora: TLS handshake timeout, fixed |
| Stops in the middle of the TLS handshake | `:443` | Closed after 60 s | Pingora, as above |
| Finishes TLS (HTTP/1.1) or connects to `:80`, sends no request | both | Closed after 60 s | Pingora: 60 s to start a connection's first request, fixed |
| Sends part of a request header, then nothing | both | Closed after 60 s, no response | Pingora: 60 s per read of the header |
| Sends a request header a few bytes at a time (slowloris) | both | Stays open; each read restarts the 60 s | **Nothing in total** but the connection cap below, under which it holds one slot. The header is at most 1 MiB |
| Kept-alive HTTP/1.1 connection, idle or with half a next request | both | Closed after 60 s | hoster: `DownstreamLimits::keepalive`. Pingora's default is to wait forever, and a `Keep-Alive: timeout=` from the client is ignored |
| HTTP/2 connection with no stream | `:443` | Closed after 60 s, without GOAWAY | hoster: `DownstreamLimits::h2_idle`. Pingora's default is never |
| Negotiates `h2` and never sends the connection preface | `:443` | Stays open | Only the connection cap below, under which it holds one slot: Pingora has no timeout for the HTTP/2 handshake (ADR-0065) |
| Request body stops arriving | `:443` | HTTP/1.1: 400 or 504 after the route's `read` timeout, connection closed. HTTP/2: 504 | hoster: the client read timeout is the route's `read` (HTTP/1.1); the upstream's `read` timeout ends it on HTTP/2, where Pingora has no body timeout |
| Request body arrives a byte at a time | `:443` | Stays open and in flight on its upstream | **Nothing in total** but the connection cap below. A deploy's drain is still bounded by `drain_timeout` |
| Stops reading a response | `:443` | Dropped after the route's `write` timeout (HTTP/2: `RST_STREAM CANCEL`); the request leaves the upstream's in-flight count | hoster: the client write timeout is the route's `write`. Pingora's default is never, which held the in-flight count until the drain timeout |
| Request target over 65 535 bytes | both | 400 | `http` crate URI limit |
| Request head over 1 MiB, or more than 256 header fields | both | 400 | Pingora (`MAX_HEADER_SIZE`, `MAX_HEADERS`). Below that the upstream's own limits apply |
| More than 100 concurrent HTTP/2 streams | `:443` | The extra streams get `RST_STREAM REFUSED_STREAM` | Pingora's h2 settings |
| HTTP/2 rapid reset (CVE-2023-44487) | `:443` | `GOAWAY ENHANCE_YOUR_CALM` (`too_many_resets`), connection closed, nothing left in flight | h2 |
| HTTP/2 CONTINUATION flood | `:443` | `GOAWAY ENHANCE_YOUR_CALM` (`too_many_continuations`) before 1 MiB is read | h2 |
| HTTP/2 header list over 64 KiB | `:443` | 431 on that stream; the connection stays | Pingora's h2 settings |
| HTTP/2 SETTINGS, PING or PRIORITY flood | `:443` | SETTINGS and PING are each answered; when the client does not read, the proxy stops reading. No memory growth | h2 and TCP backpressure |
| Many connections, from many addresses | both | Accepted while hoster has fewer than 4096 descriptors open; beyond that a new connection is closed at accept, before TLS, and counted (a warning every 10 s while it lasts, the total on the System page). Open connections, the admin socket, SQLite and podman keep working, and new clients are taken on again within 100 ms of connections closing | hoster: the total cap of ADR-0065 (`Admission` in `src/proxy/admission.rs`, a Pingora `ConnectionFilter` counting `/proc/self/fd`), a quarter of `RLIMIT_NOFILE` if the hard limit keeps that below 16384 |
| Many connections from one address | both | At most 256 open per IPv4 address or IPv6 /64 (an IPv4-mapped address counts as IPv4); the next is closed at accept like one beyond the total, and counted the same. A TLS handshake in progress holds a slot. Other addresses, the admin UI among them, still connect. A burst can get a few past the check before they are counted (at most 3 measured) | hoster: the per-address cap of ADR-0065. Each connection's slot rides on its L4 stream as Pingora's `tracer`, given back when Pingora drops the stream (`docs/spikes/per-address-connections.md`) |

Notes:

- **The client timeouts follow the route** (`DownstreamLimits::admit`). A route's `read` and
  `write` timeouts (ADR-0011) bound a stall on the client's side as well as on the upstream's, so
  a stream the route allows (the admin UI's event streams, a WebSocket on a route with long
  timeouts) is not cut from the client's side first. Before this, Pingora's fixed 60 s client
  read timeout closed a quiet WebSocket whatever the route said. Requests hoster answers itself
  use the proxy-wide defaults. A container terminal (§14) rides on the admin route's
  `RouteEntry::RESERVED_TIMEOUTS` with no setting of its own:
  `admin_websockets_outlive_the_default_read_timeout` pins a WebSocket over the Unix socket
  staying open across a silence longer than the default read timeout, and the admin app's close
  reaching the client.
- **A timeout is per read or write, not per request.** Pingora offers no total time for a header
  or a body, which is why the slow-but-moving rows are unbounded.
- **File descriptors.** hoster raises its soft `RLIMIT_NOFILE` to 16384 at startup (or to
  the hard limit, if that is lower), and the unit sets `LimitNOFILE=16384` too; the startup log
  names the limit and the cap. A proxied request needs two descriptors and an idle client
  connection one. An idle TLS connection costs the process a few tens of KiB (under 80 KiB
  measured with the test client in the same process), so the cap of 4096 bounds a connection
  flood at about 320 MiB and leaves about 12k descriptors for SQLite, podman, ACME files and
  upstream connections. The cap counts descriptors rather than connections because Pingora's
  `ConnectionFilter` has no callback when a connection closes; the count is taken at most every
  100 ms, and every connection accepted since is added to it (ADR-0065).
- Pingora's own 400 for a request it cannot parse carries `Server: Pingora`; hoster's error pages
  (ADR-0032) carry no `Server` header.

## 10. Crate and module layout (proposal)

A single binary crate to start, with modules that can later become workspace crates:

```
src/
  main.rs            supervisor, startup/shutdown order
  config.rs          hoster.toml
  stack/             stack file model, parsing, validation (pure)
  routing/           RouteTable, matching, collision check (pure)
  orchestrator/      Orchestrator handle (ADR-0050), deploy state machine, deploy tasks, reconciler
  runtime/           ContainerRuntime trait, bollard PodmanRuntime, fake for tests
  store/             SQLite via sqlx (ADR-0022); migrations/ and .sqlx/ at the crate root
  proxy/             Pingora thread, :80 and :443 services, CertResolver
  acme/              ACME task, cert storage
  registry/          generic OCI registry client (token discovery, HEAD manifest), poller
  web/               Axum app: admin UI routes, GitHub OAuth, sessions, webhook handler
  installation/      versioned binary layout under ~/.local/lib/hoster, `hoster version` (ADR-0052)
  update/            Updater: GitHub release lookup, checksum-verified download, DB snapshot,
                     switch and prune; rollback with schema undo; systemctl --user (ADR-0052)
templates/           Askama templates (compiled in)
assets/              vendored htmx 4.0.x + CSS (embedded via include_bytes!/rust-embed)
```

The pure modules (`stack`, `routing`, the deploy state transition function) carry most of the unit
tests. `runtime` gets integration tests against a real rootless podman, gated by an env var.

## 11. Event log

The event log (ADR-0055) is the queryable history behind the dashboard's Recent events card, the
same card on each stack's overview, and the Events page at `/activity`.

- **Table.** `events` in `hoster.db` (migration `0008_events`): `id`, `at` (ms since the epoch),
  `kind` (the store's `EventKind` as text, e.g. `deploy_succeeded`), `severity` (`info`,
  `success`, `warning`, `error`: the UI's tone dot), `stack` (nullable, **no foreign key**, so a
  removed stack's events stay and can still be filtered by its name), `subject` (the page the event
  links to), `message` and `meta` (the short mono line). Indexed by `at` and `(stack, at)`.
  `Store::event_page` reads it newest first with an `(at, id)` cursor (`before`, written
  `<at>.<id>`), filtered by stack, a set of kinds and a minimum severity; there is no offset
  paging.
- **Producers.** Every producer writes explicitly through the orchestrator's `EventLog` handle:
  the orchestrator for deploy outcomes (started, succeeded, failed, rolled back), stack applies
  and removals and secret changes; the reconciler for restarts (the message names the exit and
  any OOM kill, ADR-0059) and crash loops; the health
  monitor for health changes (none while a (re)started service's status stays `Unknown` in its
  grace, ADR-0056, §5.5); the reconciler again, under its restart kind, once for a dependent it
  started past its hold, a deferred startup start included (other deferred starts write
  nothing); the orchestrator again for the ACME task's outcomes as it relays
  them (issued, renewed, failed, DNS mismatch, §3.3 #2); the supervisor for `hoster started`; the update flow for self-update and rollback. When the event
  describes a state change, the store writes it in the same transaction
  (`Store::insert_event`), so a rolled-back change leaves no event. Secret events carry the
  name only. The terminal manager and the file transfer handlers write the operator kinds
  `terminal_opened`, `terminal_closed`, `file_downloaded` and `file_uploaded` (ADR-0076 §7)
  through `TerminalEvents` and `FileEvents`, with a typed `TerminalCloseReason`; the command and
  an `error: …` reason go through `secrets::Redactor`, the redactor §5.5 uses for exec output.
- **Service controls (ADR-0077).** The orchestrator writes the operator kinds of §5.6 and §8
  through `OperatorEvents`, each with the operator's login and the stack's page as subject:
  `service_stopped` (info; written with the marks in one transaction, and listing every service
  the stop marked, the dependents included, in a form the notifier reads without parsing the
  message), `service_started` and `service_restarted` (info, `warning` when the check did not
  pass; each with the outcome), and `volume_deleted` (warning; the volume's podman name). They are
  in the Events page's `operator` group. The `service_stopped` meta line starts
  `stopped db, api, worker`, the service the operator stopped first, and `EventTopic::stopped`
  reads it back. The **notifier** writes `service_still_stopped` (warning, built by
  `StoppedEvents::still_stopped` from the mark), the 24 h reminder below, in the same group as
  the stop it reminds of.
- **The stopped reminder (ADR-0077 §6).** On its usual wake-ups (the `ui_events` nudge and the
  one-minute timer, ADR-0058 §6) the notifier asks the store for marks stopped more than 24 hours
  ago with no `reminded_at`. For each, one transaction writes a `service_still_stopped` event
  ("shop: api has been stopped for 24 hours (stopped by @lhelge)") and sets `reminded_at`; the
  notifier then mails that event as any other, so the 20-mails-an-hour cap and §9's retry and
  `NotificationFailed` apply, and a delivery that fails for good, or falls beyond the cap, is
  not tried again. A reminded mark is never due again; Start deletes the mark, which cancels a
  pending reminder, and a later stop is a new row and a new 24 hours. A stop that took
  dependents along reminds for each of them. With notifications off nothing is written or marked;
  when they are switched on, marks already older than 24 hours get `reminded_at` without an
  event. ADR-0058's one-hour staleness rule does not swallow a reminder that became due while
  hoster was down: the event is written when the notifier next runs, so it is fresh. Triage puts
  `service_still_stopped` in a mailed set of its own, not a problem key: it has no recovery and
  no 24 h repeat. `service_stopped`, `service_started`, `service_restarted` and `volume_deleted`
  are never mailed; a `service_stopped` past the cursor closes the open crash-loop and unhealthy
  problem keys of each service it lists, in the cursor's transaction, without a mail. A crash-loop
  or unhealthy event of a service that is marked stopped since before the event was written opens
  no key: the monitor or the reconciler may write one that it saw just before the stop.
- **Retention.** `EventLog::run_retention` deletes rows older than 30 days once at startup and
  then daily, except the newest row, so event ids (no AUTOINCREMENT) are never reused below the
  notifier's cursor. It is not configurable. Down-migrating drops the table and the history.
- **The `UiEvent` hand-off.** After the write, `EventLog` sends `UiEvent::Event(event)` on
  `ui_events` (§3.3 #5). The broadcast is only a nudge: the log never depends on a receiver
  keeping up, and a lagged page reads the card from the store again. The dashboard stream
  (`/events`) adds the new events to the card it last sent and sends only that card as an
  `<hx-partial>`, unless the kind also changes another part of the overview (restarts, crash
  loops, a removed stack). A stack overview's card has its own stream
  (`/stacks/{name}/events`), which ignores other stacks' events and sends the card again with
  the new ones on top.
- **Events page.** `/activity` lists every event, 50 per page, with filters as query
  parameters: `kind` (a group: `deploys`, `containers`, `certificates`, `operator`), `severity`
  (the least severe shown), `stack` and the `before` cursor of the "older" link. It works without
  JavaScript. Unknown filter values are ignored, as on `/stacks`; a malformed cursor is a 400.

## 12. Traffic history

Traffic history (ADR-0062) is what the dashboard's range picker, charts and deltas and the stack
pages' last-hour figures read. It replaces the since-start counters and the rolling latency
window of ADR-0045, both removed; only the in-flight gauge stays live. `src/stats/` keeps two
parts: the live per-route counters in `Traffic` (atomics the proxy updates, read only by the
recorder's drain and by `Traffic::in_flight`), and the history the pages read through
`Stats::history`. The stack overview's slowest-routes card, which counted since hoster started,
went with them (a slowest-routes panel over history is a proposal, ADR-0062 §10).

- **Tables.** `traffic_minutes` (kept 24 h) and `traffic_hours` (kept 60 d) in `hoster.db`, one
  shape: `start` (ms since the epoch, aligned to a UTC minute or hour), `host`, `prefix`,
  `stack`, `service`, one count per `StatusClass`, `upstream_errors` and `latency` (the
  versioned sparse histogram blob). Primary key `(start, host, prefix, stack, service)`, index
  `(stack, start)`, **no foreign key** to stacks. Key columns are `NOT NULL` with `''` for none:
  hoster's own routes have `stack = ''` and the reserved purpose as `service`; unrouted
  requests are the series with every key column `''`. Only buckets with requests have rows.
- **Recorder.** A task in `src/stats/`, spawned by the supervisor with the other background tasks
  (§4 startup 8). One second after every wall-clock minute it drains `Traffic` (per-route deltas since
  the previous drain) and, in one transaction, inserts the minute rows of the minute that ended
  and adds them to their hour rows (histograms merged in Rust). A failed write is logged at
  `warn` and retried with the next tick for up to 5 minutes, then dropped. It sweeps both tables
  to their retention at startup and hourly, and flushes once more after the proxy has stopped
  (§4 shutdown 5; a fast shutdown waits at most 5 s for it). Down-migrating drops both tables
  and the history.
- **Reading.** Pages read flushed rows only, so they lag by up to a minute: a minute counts as
  flushed 5 s after it ends (the tick's 1 s plus the write), before that the minute before is
  the newest. A range picks its
  table and bar plan: 1h = 60 x 1 min and 6h = 72 x 5 min from minutes; 24h = 24 x 1 h, 7d =
  56 x 3 h and 30d = 30 x 1 d from hours, counted back from the newest flushed minute (or the
  current hour), so no time zone is involved. req/min is the last 5 flushed minutes; the
  previous period's totals are absent when it has no rows, and the page then shows no delta.
  "All hosted traffic" is every stack's routes plus unrouted, without hoster's own routes. The
  dashboard's `?range=` (default 24h) is carried by its overview stream, whose once-a-minute
  refresh picks up each flush; the stack cards and the stack overview show a fixed last hour.
- **Measured size and flush time** (2026-11-11, a throwaway store test, release build on a
  developer laptop's SSD): 40 routes busy every minute (200 requests a minute each, latencies
  of 1–400 ms), 24 h of minute rows (57,600) and 59 days of hour rows (56,640) take 27.4 MB,
  about 240 bytes a row with both indexes, or 0.68 MB per always-busy route, as ADR-0062
  estimates. Histogram blobs average 90 bytes, more than the estimate's 20–60 because hour
  buckets have more non-empty buckets and larger counts; smaller key strings make up for it.
  A flush of all 40 routes (40 minute rows, 40 hour rows read, merged and written) takes 3.1 ms
  at the median, 3.4 ms at p95 and 7.3 ms at most.

## 13. Resource usage

The resource sampler (ADR-0066) is what the sidebar's HOST card and the CPU and Memory columns
of a stack's services table read. It lives in `src/stats/` next to the traffic recorder. Its
whole state is in memory.

- **Tick.** Every 10 s (`MissedTickBehavior::Skip`), spawned with a child of the root token in
  startup phase 8. One `list_containers` by the managed label, then one compat
  `stats?stream=false&one-shot=true` per running container (`ContainerRuntime::stats`), at most
  8 at a time, all within a 5 s deadline. Then `Machine`'s CPU times, memory and `statvfs` of
  podman's storage root (`EngineInfo`, compat `DockerRootDir`; read again while unknown).
- **Figures.** Container CPU is the `total_usage` delta (ns) over the wall time between two
  readings, as a percent of one core. Memory is podman's `usage` (`memory.current` minus
  `inactive_file`, measured on 6.1.4, see ADR-0066). Host CPU is the busy share of all cores
  from `/proc/stat` deltas (busy = everything but idle and iowait). Host memory is
  `MemTotal − MemAvailable`. Disk used is size minus what an unprivileged user may write.
  Limits shown next to container figures come from the service's revision (ADR-0059), not from
  stats' `limit`, which is the host's `MemTotal` when no limit is set.
- **State.** The latest sample and a ring of 360 (1 h) per listed container, keyed by container
  id with its stack, service and generation (from the labels), and one for the host. A ring is dropped once its container is
  no longer listed. A figure is unknown (`—`) before the first tick, on a container's first
  reading (CPU), after a counter went backwards, and when podman or `/proc` did not answer.
  A running container whose stats call failed or ran out of time keeps its earlier reading
  as the base of its next CPU figure; one that stopped starts over. Runtime failures are
  logged once per change of state.
- **Readers.** `ResourceSampler` (`src/stats/resources.rs`) records into a cheap clonable
  `ResourceUsage`, which reaches the web app inside `Stats` (`Stats::resources`): the host's
  history and, per stack, each container's by id, the newest sample last. After each tick it
  bumps a `watch` counter (`ResourceUsage::changes`). The stack overview's `StackFeed` stream
  wakes on it and sends `<hx-partial>`s (`UsageFeed`, `src/web/stacks/overview/usage.rs`) that
  replace the content of each container's `cpu-<id>` and `mem-<id>` cells, rendered from the
  cache alone. Limits apply only to the container of the generation its service runs, taken
  from the stack status read once when the stream connects; other generations show no meter. The sidebar card polls its own
  fragment endpoint every 10 s with HTMX. Nothing is persisted and there is no migration.

## 14. Terminal sessions

A terminal (ADR-0076) is an exec with a TTY in a running managed container, bridged to a
WebSocket of the admin app. It has two halves: the runtime's TTY exec in `src/runtime/`, next to
the check exec of §5.5, and the web app's terminal manager (§2.1), which owns the sessions. The
podman facts behind it are in §1.10. Nothing is persisted and there is no migration: the only
record is the event log (§11).

- **The runtime's part.** `ContainerRuntime` gains a narrow TTY exec: open it with argv, an
  optional user and the first size, then a session with an output stream (raw chunks, no
  multiplex header), an input sink, a resize, an end, and its exit. Create sets `Tty`,
  `AttachStdin/Stdout/Stderr`, `Env: TERM=xterm-256color`, `User` when given and `ConsoleSize:
  [rows, cols]`, never `Privileged`; start is attached with `tty: true`. bollard and libpod
  details stay inside `src/runtime/`. Finished sessions go through §5.5's libpod remover. The
  runtime also offers the `sh` probe and the startup sweep below. The fake runtime scripts
  sessions (echo, exit, container stop) for the web tests.
  In code: `ContainerRuntime::open_terminal(id, &TerminalSpec { argv, user, size })` returns a
  `TerminalSession { output, input, handle }` (`src/runtime/terminal.rs`): `output` is a
  stream of raw chunks read only as fast as it is polled, `input` writes keys, and the
  cloneable `TerminalHandle` has `resize`, `end` (a `TerminalEnding`: ended, container gone,
  or abandoned) and `exit` (a `TerminalExit`: exited with a code, cannot run, or container
  stopped; read once the output has ended, it also removes the session). A handle whose last
  clone goes without its exit read ends the session in the background. `probe_sh(id, user)`
  answers a `ShProbe` (ready, no `sh`, unknown user, other failure), `leftover_terminals` and
  `end_leftover_terminal` are the sweep's two steps. An exit 137 counts as `container stopped`
  only once inspect shows the container not running, which it may take up to 2 s to say
  while compat inspect still reports a stopping container as running (§5.5).
- **Opening.** `POST /stacks/{stack}/services/{service}/terminal` (CSRF and the guard's origin
  check) resolves the container by its labels, from the page's generation picker (the current
  generation preselected); the argv, either the default shell probe of ADR-0076 §1 or the
  operator's command line split into POSIX words; and the user. It refuses when the service is
  unknown or not running, or when 4 sessions are open. It then runs the **`sh` probe**:
  `["sh", "-c", "exit 0"]` as the session's user, without TTY or stdin, an ordinary short exec
  that leaves nothing running. Anything but exit 0 refuses the open. "This image has no `sh`" is
  told apart by §5.5's cannot-run detection, and every other failure keeps podman's message.
  Only then does the POST return a **ticket**: 256 random bits, kept in an in-memory map with the
  login session's token hash, the container, argv and user, usable once and for 30 s. The map
  forgets expired tickets. Nothing in podman runs yet.
  In code (`src/web/terminals.rs`, the `Terminals` manager): the form fields are `generation`
  (`7` or `g7`; empty picks the current generation, or the newest running one), `command`
  (empty runs `Terminals::DEFAULT_COMMAND`) and `user` (empty: the container's). The answer is
  JSON, `{"ticket": …, "socket": "/terminal/sessions/<ticket>/socket", "container": …,
  "generation": …}` (the last two for the page's status line), or `{"error": …}` with
  404 (unknown stack or service), 409 (not running, or the cap, which adds `"sessions":
  "/system#terminals"`), 422 (no `sh`, unknown user, a command line that does not split) or 502
  (podman failed).
- **Handshake.** `GET /terminal/sessions/{ticket}/socket` needs a live login session, a ticket
  that belongs to it (taken out of the map whether or not the rest passes), and an `Origin` header
  that equals the admin origin exactly; otherwise it is a 403. The check is a WebSocket access
  kind of the auth guard, not a special case in the handler: the guard decides (a `SocketGrant`)
  and the handler answers, so it uses the ticket up even on a refusal. Nothing logs the path,
  which holds the ticket.
- **Frames** (ADR-0076 §2):

  | Direction | Frame | Meaning |
  |---|---|---|
  | both | binary | raw terminal bytes |
  | browser → hoster | text `{"resize":{"cols":c,"rows":r}}` | the first frame must be one: hoster creates and starts the exec only then, with it as `ConsoleSize`; later ones call `resize_exec`. Any other first frame ends the session with `error: …`, and so does no `resize` within 10 s of the handshake |
  | hoster → browser | text `{"exit":n}` | the command ended with `n` |
  | hoster → browser | text `{"closed":"<reason>"}` | hoster ended the session; the reason is the event's |
  | hoster → browser | text `{"warning":"<text>"}` | the idle warning; any input clears it |
  | hoster → browser | close 1000, or 1001 when hoster stops | after `exit` or `closed` |

  An input frame over 64 KiB ends the session (`error: …`). hoster pings every 30 s and treats a
  peer that has not answered for 90 s as gone (`disconnected`).
- **The bridge.** Output goes from the exec to the socket through a bounded channel, read only as
  fast as the socket accepts it, so nothing large is buffered in hoster. Input goes to the exec's
  input sink. Input goes to it through a bounded channel too; while input waits for the exec
  the socket is not read, and the peer's ping deadline does not run. A frame over 64 KiB, also
  one too big for the socket to read at all (1 MiB), ends the session with the same `error: …`.
  `terminal_opened` is written once the exec has started.
- **How it ends.** The reasons and messages are ADR-0076 §5's table. When the attached stream
  ends, exec inspect decides: an exit code with the container still running is `exited n`; exit
  137 with the container no longer running, or a 404 for the exec, is `container stopped`, or
  `replaced by g<n>` when a newer generation of the service runs. Every other ending runs the
  runtime's **end**:
  1. While exec inspect shows the session `Running`, read its host PID, open a pidfd, re-inspect
     that it still runs with that PID (§5.5's guard), and read the shell's group from
     `/proc/<pid>/status` (`NSpgid`, last value) and the foreground group from `tpgid` in
     `/proc/<pid>/stat`, mapped through `/proc/<tpgid>/status` (`NSpid`, last value). The pidfd
     must still be live after the reads. `/proc/<tpgid>` exists only while the foreground
     group's leader lives (`cmd1 | cmd2` with `cmd1` exited); when it cannot be read, the
     foreground step is skipped and step 2 goes on with the shell's group, and step 3's `SIGKILL`
     round covers what is left.
  2. If the foreground group differs from the shell's, run `["sh", "-c", "kill -HUP -<pgid>"]`
     for it as a short exec as the session's user (no TTY, no stdin), wait 0.5 s, then the same
     for the shell's group. hoster waits between them itself, so only the shell's `kill` builtin
     is needed in the image.
  3. Ignore the kill's exit code. 2 s after the last signal, exec inspect must show the session
     ended; if it still runs, send `SIGKILL` to the same groups the same way; if it runs after
     that too, log a warning and leave it to end with the container.

  The host's `kill(-pgid)` of §5.5 is never used for terminals. When the kill exec cannot be
  created because the container is stopping or gone (§5.5's `container state improper`, or a
  404), nothing is signalled: the attached stream ends once the container's processes are gone,
  and the session is classified as above. Children that left the group (`setsid`) are not
  reached and end with the container.
- **Startup sweep.** hoster keeps no session table. After the startup reconcile (§4 step 5) and
  **before the Axum app starts** (step 8), hoster inspects each exec in the `ExecIDs` of each
  running managed container. That list includes exited sessions, so only one with `Running` and
  `ProcessConfig.tty` true is a leftover. The sweep fixes the set of leftover ids there; this is a
  listing only, so readiness is not noticeably delayed. It then ends **only those ids**, in the
  background, because an exec is listed in `ExecIDs` from create and a session opened after the
  restart would otherwise match. Each is ended as above, as the user exec inspect reports,
  and removed, and one `terminal_closed` (`warning`, reason `hoster restarted`, no login) is
  written for it, with the stack, service and generation from the container's labels and the
  command from `ProcessConfig`. A container that is stopping or gone by then gets the event
  without a signal. Health-check execs have no TTY and are never matched; a `podman exec -t` run
  by hand on the host is.
- **Limits.** At most 4 sessions open across hoster, counted from the handshake (before the exec
  exists); a fifth open is refused with a link to the
  open sessions on the System page, where each can be ended (`ended from the System page`,
  `POST /system/terminals/{id}/end`). The handshake checks the cap again, so two tickets issued
  while three sessions are open start only one; the other's socket gets `{"closed":"error: 4
  terminals are already open"}`. The
  idle timer runs while there is neither input nor output: a `warning` frame at 28 min, the end
  (`idle`) at 30. A 60 s timer checks that the login session is still live (`signed out`), and
  refreshes its idle timer as a followed log does, so a terminal that only prints outlives the
  login's idle timeout while logout, revocation and the 12 h expiry still end it. There
  is no absolute cap beyond the login's 12 h.
- **Shutdown.** The app's cancellation token ends every session with the end above
  (`hoster stopping`) and closes the sockets with 1001. A graceful stop of the app waits up to
  15 s for the sessions to end their execs and write their events; a session whose exec has not
  ended by then is left to the next start's sweep.
- **Deploys.** A deploy never waits for a terminal. The apply, Re-resolve tags and update
  previews, the overview's Deploy card and the Environment tab's save and delete confirmations
  count the open terminals in the services the deploy will replace ("1 terminal open in db will
  end."). The confirms of Redeploy in the header, and of redeploy and roll back in the
  history and on a deployment's page, cannot know which services that replaces, so they count
  every open terminal of the stack ("… ends if the redeploy replaces its service.").
- **Events.** `terminal_opened` and `terminal_closed` (ADR-0076 §7) go through `EventLog` with the
  stack, the stack's page as subject, the GitHub login, the service, the generation, the user and
  the command, redacted for the stack's secret values with `secrets::Redactor` as §5.5 redacts
  exec output. The session's short id is in both events' meta and ties them together. Nothing typed or shown
  reaches the event log, the log store or tracing, which logs session ids and lifecycle only.
  The notifier mails none of these kinds. The short id is the exec id's first 12 characters
  (the whole id when it is not a podman one), so the sweep names a leftover the same way and
  takes the closing message's duration from its `terminal_opened` (0 s when that is gone). A
  session that ends before its exec starts (no size, a wrong first frame, the cap) writes
  neither event: `terminal_closed` always follows a `terminal_opened`.
- **File transfer** (ADR-0076 §8, `src/runtime/transfer.rs` and `podman/transfer.rs`). Both
  check first that the container is running (inspect), and use the archive stat (§1.7, `HEAD`,
  confirmed on 6.2.1 in §1.10). Download refuses a missing path or dangling link, a directory and
  a device, pipe or socket from the stat (a symlink's target is stat'ed once more, through its
  resolved `linkTarget`), then streams `GET /containers/{id}/archive?path=` through a tar reader
  that yields the one regular file's name, size and bytes as polled and fails if a second entry
  follows. Upload spools the multipart body (4 GiB cap on that route only) to a temporary file in
  the state directory, deleted afterwards and at startup. The runtime stats the directory (a file
  there is refused; a missing one is created by podman for the container's user) and the target,
  because podman's `PUT` replaces an existing file whatever the flags: an existing directory is
  refused, an existing file unless overwrite is ticked. It then streams a one-entry tar from the
  file (`copyUIDGID=true`, `noOverwriteDirNonDir=true`, mode `0644`, header owner `0:0`) through
  a clone of the bollard client with a 1 h timeout instead of 120 s; content of another length
  than the file had at open aborts the request. The container's inspect `Mounts` (type
  `volume`, deepest destination at or above the path, compared as written) tell whether the path
  is in a volume or in the layer. One transfer at a time per direction. Each writes a
  `file_downloaded` or `file_uploaded` event. Neither needs `sh` or JavaScript.
  In code (`src/web/terminals/transfer.rs`, `templates/transfer_card.html`, `files.html`), as
  methods of the terminal manager, which picks the container from the service's running
  generations as the terminal page does (`?generation=` / the `generation` field, `7` or `g7`,
  empty for the current or else the newest):
  `GET /stacks/{stack}/services/{service}/files` is a page of its own with the transfer card,
  under the strict CSP, linked as **files** next to **terminal** on the stack overview's running
  service rows and running container rows of other generations; the terminal page shows the
  same card below the terminal, its forms with `target="_blank"` so the answer opens in a new
  tab and the terminal stays. `GET …/files/download?generation=&path=` streams the file with
  `Content-Length`, `Content-Disposition: attachment` (an ASCII `filename` and the full name in
  `filename*`) and `Cache-Control: no-store`. It is a GET, but audited, so the auth guard
  refuses it when `Sec-Fetch-Site` is sent and is not `same-origin` (also `none`, a URL typed
  or pasted), or when `Origin` is sent and is not the admin origin. `file_downloaded` is
  written when the server drops the body after every byte of the file went out without an
  error from podman (hyper stops reading at `Content-Length`, so the stream's own end is not
  waited for); a download that fails or is dropped midway writes none. `POST …/files/upload` is a multipart
  form whose fields are `csrf`, `generation`, `dir`, `overwrite` and, last, `file` (its name is
  the browser's file name). So that it works without JavaScript, its CSRF token may be the
  `csrf` field instead of the `X-CSRF-Token` header: the guard still makes the origin check and
  leaves the token to the handler, which compares it before it reads the file, and refuses
  with the guard's 403 otherwise. Every field before the file is checked (directory, file name,
  generation, the one-upload slot) before a byte is spooled, and so is the target, with
  `ContainerRuntime::check_upload` (the upload's own archive stats, alone): a directory that is
  a file, or an existing file without overwrite, is refused at once; the upload checks again. The spool is
  `<state_dir>/upload-spool/` (0700; files 0600, named by a random hash), each file deleted when
  its request ends, however it ends, and the directory emptied by `WebApp::start` before the
  app serves. The cap is counted while spooling (413 past 4 GiB) on top of the route's
  `DefaultBodyLimit` of 4 GiB and 64 KiB. Refusals and outcomes are the files page with a flash
  and the fields filled in again: 404 (no stack, service or file), 409 (not running, another
  transfer in that direction, an existing file without overwrite), 413, 422 (a bad path, name
  or generation, a directory, a device, not a directory) and 502 (podman failed). An upload's
  answer names the path, size and generation, whether it replaced a file, and the volume it is
  in or that it is in the container's layer, which a redeploy discards.
- **The page.** `/stacks/{stack}/services/{service}/terminal` loads the vendored xterm.js 6, its
  fit and WebGL addons and `assets/terminal.js` (ADR-0060's rules), and no other page loads them.
  The WebGL renderer is loaded before the terminal opens where WebGL2 exists; the DOM renderer is
  the fallback without it and after a context loss. This page alone is served with
  `style-src 'self' 'unsafe-inline'`, every other directive as on the other pages, which keep
  ADR-0054's policy.
  In code (`src/web/terminals/page.rs`, `templates/terminal.html`): `GET` on the open's path,
  `Terminals::page`. It lists the service's running generations, newest first, with the current
  one preselected (or the one `?generation=` names: the container rows of other generations
  link there), a user and a command field, the terminal area and a status line (container,
  generation, user, command, elapsed); an unknown stack or service is a 404 page, a service with
  nothing running gets the page with the reason and nothing to pick. The form is disabled in the
  markup and `assets/terminal.js` enables it: it POSTs with `fetch` and the `X-CSRF-Token` of the
  body's `hx-headers`, shows a refusal's `error` (with the cap's `sessions` link), opens the
  socket, sends the first `resize` from xterm's fitted size, and after the end says why
  (`exit`, `closed`, End session, or a lost connection) and offers Reopen, which asks for a
  fresh ticket. The handler marks its response with `InlineStyles`, which `SecurityHeaders`
  turns into the relaxed policy. The theme comes from `hoster.css`: `--inset`, `--text`,
  `--accent`, `--term-selection` and the 16 `--ansi-*` colours (Catppuccin's terminal palettes for
  Latte and Mocha), set again on a `prefers-color-scheme` change; JetBrains Mono is loaded before
  `open()`, since the WebGL renderer measures its glyph atlas there. The Terminal action is on
  each running service row of the stack overview and on its running container rows of other
  generations. File transfer (ADR-0076 §8) has its own card below the terminal, the one the
  files page shows (above).

## 15. Image inventory

The System page's images and storage (ADR-0078) read one `ImageInventory`
(`src/orchestrator/inventory.rs`) through `Orchestrator::image_inventory`.

- **Read.** `ContainerRuntime::disk_usage` (§1.11), `list_managed`, the `images` table and
  `Store::image_uses`, in that order; the read time is kept as `read_at`.
- **States.** Each image gets one, in this order: in use (podman counts a container, or a
  managed container's `hoster.image@hoster.digest` is one of its repo digests; managed users are
  named by stack and service, the rest of podman's count is "other containers"), kept (one of its
  repo digests is in the `images` table and GC's `Retention` keeps the digest), not kept
  (recorded, not kept), not hoster's (not recorded). `Retention` (`gc.rs`) is the only notion of
  "kept": it also names the services keeping a digest (`Keeper`, current, in flight or
  rollback), which the inventory lists for any image, in use or not.
- **Totals.** Each image's own bytes (`size − shared_size`) count toward its state; shared layers
  count once, as the largest shared size any image reports (exact for one common base, a lower
  bound otherwise). Reclaimable, what "Prune unused" would free, is the own bytes of the
  removable images (below), a lower bound. A total says whether every size in it was known.
- **Cache.** 60 s from when the read started, by `tokio::time::Instant`. A read runs on its own
  task, so it finishes even when every caller went away; callers arriving during it share it (a
  `Shared` future in the slot), its failure included, unless it started more than 60 s ago,
  when a new read replaces it. A failure is not cached. `forget_image_inventory` drops the
  cache and detaches a read in progress, so a read that may predate a removal is never cached;
  every container removal (through `container_removed`), GC's image removals and volume
  deletions call it. `cached_image_inventory` answers from an unexpired cache only and never
  waits on `df`.

### 15.1 Removing images (ADR-0078 §2–§6)

`src/orchestrator/images.rs`; the System page's `POST /system/storage/remove` (form field
`image`, podman's ID) and `GET`/`POST /system/storage/prune` (`src/web/system/storage.rs`).

- **Removable.** `InventoryImage::removable`: not kept, not in use, and no service's retention
  set names one of its digests. The last is checked apart from the state: an image whose
  `images` row is lost shows as not hoster's but may still be a rollback image, and removing it
  would make that rollback depend on the registry. The page offers Remove only on removable
  rows (a not hoster's image a service keeps says "kept by …" instead), and "prune unused"
  names the removable images' count and reclaimable bytes.
- **Decided anew.** Both actions drop the inventory cache and read the store again before
  deciding; the form's ID only names the image (with or without `sha256:`). Remove refuses an
  unknown ID (`UnknownImage`, 404), one in use (`ImageInUse`, 409) or kept (`ImageKept`, 409).
- **Deployments.** Like a GC pass: nothing is removed while a deployment, reconcile pass or
  stack removal runs (`ImagesBusy`, 409, for Remove; a deferred `PruneReport` for prune), and
  each removal holds the image lock exclusively and checks again.
- **Remove.** `ContainerRuntime::remove_image_by_id`, never forced. podman refuses, unforced, to
  remove by ID an image more than one name tags, and forcing would remove its containers, so
  the podman runtime first asks for containers of the image (`ancestor` filter; any is
  `InUse`), then removes its names (tags, then digest references) one at a time until the last
  removes the image, then the ID. A recorded image is forgotten in `images` under each repo
  digest, as GC does. podman's own `InUse` (a container created since) is shown, naming the
  managed containers.
- **Prune.** `collect_garbage` once (recorded, not kept; deferred like any pass), then a fresh
  inventory and every removable image that is not recorded, by ID, unforced, one at a time.
  The report lists what was removed (with the bytes each freed: its own size if the image is
  gone, 0 when another name kept it), what failed and whether it was deferred. The daily pass
  is unchanged and never touches unrecorded images.
- **Events.** `ImageEvents` writes `image_removed` (info, or warning when podman refused; the
  image, bytes freed, short ID) and `images_pruned` (info, warning with failures; the images
  removed and failed, ten named and the rest counted), with no stack, the subject
  `/system#storage` and the operator at the end of the meta line. A prune deferred before it
  did anything writes none. Both are in the Events page's `operator` group and never mailed;
  migration 0016 deletes them on the way down, since an older release cannot read them.
