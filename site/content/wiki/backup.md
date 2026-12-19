---
title: Backing up and restoring
category: Operations
---

hoster v1 does not run backups itself ([ADR-0030](https://github.com/LHelge/hoster/blob/main/docs/adr/0030-named-volumes-and-documented-backups.md)). This page lists what to back up, how to take
each piece consistently, and how to restore a host from it. Built-in scheduled backups are a
later milestone.

Paths below assume the defaults: the state directory `~/.local/share/hoster` and the config
directory `~/.config/hoster` of the `hoster` user ([ADR-0023](https://github.com/LHelge/hoster/blob/main/docs/adr/0023-systemd-user-service-with-linger.md), [ADR-0024](https://github.com/LHelge/hoster/blob/main/docs/adr/0024-config-toml-with-env-overrides.md)). If you set `state_dir`,
use that instead. Run every command as the `hoster` user.

# What to back up

| What | Where | Needed? | How |
| --- | --- | --- | --- |
| State database | `<state_dir>/hoster.db` (plus `-wal`/`-shm`) | Yes | `hoster backup db <file>` |
| Secret-store key | key file in `~/.config/hoster/`, or the user systemd credential | Yes, **stored separately** | Copy the file / credential |
| Configuration | `~/.config/hoster/hoster.toml`, the OAuth client secret file, the systemd unit and drop-ins | Yes | Copy the files |
| ACME account | `<state_dir>/acme/` | Optional | Copy the directory |
| Certificates | `<state_dir>/certs/` | Optional | Copy the directory |
| App volumes | podman volumes `hoster-<stack>-<volume>` | Per app | `podman volume export` |
| Log store | `<state_dir>/logs.db` (plus `-wal`/`-shm`) | No | Not backed up |

## State database

The database holds stacks and their revisions, deployment history, port allocations, sessions,
the settings edited in the admin UI (the instance name and the [[notifications|notification]]
settings), the event log, the [[overview#traffic-history|traffic history]] behind the dashboard's
charts (up to 60 days) and the encrypted secrets, the notification provider's API key among them ([ADR-0022](https://github.com/LHelge/hoster/blob/main/docs/adr/0022-sqlite-via-sqlx-state-store.md), [ADR-0029](https://github.com/LHelge/hoster/blob/main/docs/adr/0029-secret-store-and-config-aware-idempotency.md)). Never copy `hoster.db` with `cp` while hoster runs:
the newest writes may still be in `hoster.db-wal`, and a plain copy can be torn. Use:

```sh
hoster backup db ~/backups/hoster-$(date +%Y%m%d-%H%M%S).db
```

This writes a consistent snapshot with SQLite's `VACUUM INTO`. It is safe while hoster runs: the
snapshot is one read transaction and does not block hoster's writes for long. The command:

- opens the database read-only and never creates or migrates it;
- writes the snapshot `0600` to a hidden temporary file next to the target, checks it with
  `PRAGMA integrity_check` and moves it into place, so the target only ever appears complete;
- refuses to overwrite an existing file, so pick a new name each time;
- uses the same `--config` and `HOSTER_*` overrides as `hoster run` to find `state_dir`.

The snapshot is a single self-contained SQLite file (no `-wal`/`-shm`). It contains the secrets
encrypted, so it is useless without the key, and the key is useless without it.

Self-update and rollback ([ADR-0052](https://github.com/LHelge/hoster/blob/main/docs/adr/0052-release-install-and-self-update.md)) take the same kind of snapshot automatically, into the state
directory: `hoster-pre-update-<from>-to-<to>-<unix time>.db` before switching to a new version
and `hoster-pre-rollback-<from>-to-<to>-<unix time>.db` before undoing the schema. hoster does
not delete them; remove old ones by hand once the new version runs well.

## Log store

`logs.db` holds what the containers and hoster printed in the last 7 days ([[logging]]).
`hoster backup db` does not include it, and you do not need to copy it. A restored server starts
with empty logs and fills them from then on.

## Secret-store key

The key that encrypts secrets lives outside the state directory on purpose ([ADR-0029](https://github.com/LHelge/hoster/blob/main/docs/adr/0029-secret-store-and-config-aware-idempotency.md)): either a
`0600` key file in `~/.config/hoster/` or a user-scoped systemd credential. **Back it up
separately from the database**, for example in a password manager or on different storage. If
you lose it, every secret (app secrets, registry credentials and the notification API key) has to be set
again; there is
no recovery. If someone gets both the key and a database backup, they have every secret.

## ACME account and certificates

`acme/account.json` is the ACME account key and `certs/<host>/` holds each certificate and its
private key ([architecture §7.4](https://github.com/LHelge/hoster/blob/main/docs/architecture.md)). Both are optional: without them hoster registers a new
account and re-issues certificates when the stacks are applied ([ADR-0036](https://github.com/LHelge/hoster/blob/main/docs/adr/0036-certificates-issued-at-apply-non-blocking.md)). Keeping them avoids
hitting Let's Encrypt rate limits after a restore, which matters if you host many hostnames.
They are plain files that are written atomically, so copying them while hoster runs is fine:

```sh
tar -C ~/.local/share/hoster -czf ~/backups/hoster-tls.tar.gz acme certs
```

They contain private keys; keep the archive `0600`.

## Volumes

App data lives in named podman volumes `hoster-<stack>-<volume>` ([ADR-0030](https://github.com/LHelge/hoster/blob/main/docs/adr/0030-named-volumes-and-documented-backups.md)). They are kept when
a stack is removed. List them and export each one:

```sh
podman volume ls --filter label=hoster.managed=true
podman volume export hoster-<stack>-<volume> --output ~/backups/hoster-<stack>-<volume>.tar
```

`podman volume export` copies files as they are. For a database or anything else that writes
continuously, consistency is the app's concern: stop the service first, or take a dump with the
app's own tool and back up the dump instead. To stop it, press **stop** on its row of the stack
overview's services card, export the volume, then press **start**
([[overview#stopping-starting-and-restarting-a-service|Stopping a service]]). Stopping a service
also stops the services that depend on it; start them again afterwards, one by one. You can run
the dump tool in a [[terminal]] in the admin UI and download the result, as the
[[backup#upgrading-postgres-to-a-new-major-version|Postgres upgrade below]] does with `pg_dump`.

**Deleting a kept volume.** A volume that the stack file no longer mounts is kept, with its data.
The stack overview's danger zone lists it under **Delete a kept volume**: type its podman name
(`hoster-shop-pgdata`) and press **Delete volume**. Only a volume that neither the current stack
file nor the revision last deployed declares can be deleted there; for any other, the row says
why instead. hoster never forces the delete: it refuses while a deployment of the stack runs or
is queued, and while a container still uses the volume, naming it (a stopped service's kept
container counts). Removing the whole stack can still delete all of its volumes at once, behind
the stack's name. The Volumes card and the danger zone show each volume's size, so you see what deleting it
frees; podman's whole store, images included, is on the System page
([[overview#images-and-storage|Images and storage]]).

# Restoring

To restore onto a fresh host (or the same host after a loss):

1. **Set up the host** as in [[install]]: the `hoster` user, linger, the sysctl,
   `podman.socket`, the binary and the systemd unit. Run `hoster doctor`.
2. **Restore the configuration**: `hoster.toml`, the OAuth client secret, and the
   **secret-store key** file (mode `0600`) or the systemd credential, exactly as before.
3. **Make sure hoster is stopped**: `systemctl --user stop hoster`.
4. **Restore the database**. Put the snapshot in place as `hoster.db` and remove any stale
   `-wal`/`-shm` files, which belong to a different database:

   ```sh
   mkdir -p -m 0700 ~/.local/share/hoster
   rm -f ~/.local/share/hoster/hoster.db-wal ~/.local/share/hoster/hoster.db-shm
   install -m 0600 ~/backups/hoster-20261107-120000.db ~/.local/share/hoster/hoster.db
   ```

5. **Optionally restore ACME state and certificates**:

   ```sh
   tar -C ~/.local/share/hoster -xzf ~/backups/hoster-tls.tar.gz
   ```

6. **Restore volumes** before the stacks start, so the apps find their data. Create each volume
   with hoster's labels and import the archive:

   ```sh
   podman volume create --label hoster.managed=true --label hoster.stack=<stack> \
     hoster-<stack>-<volume>
   podman volume import hoster-<stack>-<volume> ~/backups/hoster-<stack>-<volume>.tar
   ```

7. **Start hoster** with `systemctl --user start hoster`. Startup adopts or restarts existing
   containers. On a fresh host, the database lists the committed generations but Podman has
   no containers for them yet.
8. **Recreate missing containers.** For each affected stack, open **Deployments** in the admin
   UI and redeploy the most recent deployment that went live. Check its revision and digests
   before confirming. Redeploy uses that deployment's recorded digests, creates the missing
   generations, and mounts the named volumes you restored. The registry must still serve those
   digests and accept the restored credentials. Wait for the deployment to go live.
9. **Verify application data.** Request each app on its hostname and check a record or file
   known to exist in the backup. If the address changed, update DNS so clients and certificate
   validation reach the restored host.

A snapshot from a newer hoster may not open with an older binary; restore with the same or a
newer version.

# Upgrading Postgres to a new major version

A new PostgreSQL major version cannot use the data directory of an older one, so changing
`postgres:18` to `postgres:19` in a stack file is not enough. On the old volume, the 19 image
would set up a new, empty cluster next to the old data (images up to 17 refuse to start
instead). The way through is a dump and a restore. Everything below happens in the admin
UI: the services card's **stop** and **start**, a [[terminal]] and its file transfer, and the
danger zone to delete the old volume at the end.

The example is the `db` service of the `shop` stack from the
[[stack-format#3-2-worked-example-an-app-with-postgres-and-redis|stack format's worked example]],
as it looks once it runs Postgres 18, moved on to 19. The worked example itself is on 17, with
the volume at `/var/lib/postgresql/data`; where a move from 17 differs, the steps say so.
Before the upgrade, `db` reads:

```toml
[services.db]
image = "docker.io/library/postgres:18"
update = "stop-first"
stop_timeout = "30s"
env = { POSTGRES_USER = "shop", POSTGRES_DB = "shop" }
secrets = { POSTGRES_PASSWORD = "shop/db-password" }
volumes = { pgdata = "/var/lib/postgresql" }
```

Its `[services.db.health]` table stays as it is and is left out here. The official `postgres` images from 18 on keep their data in `/var/lib/postgresql/<major>/docker`
and expect the volume at `/var/lib/postgresql`; 17 and older use `/var/lib/postgresql/data`, the
data directory itself (see the image's documentation on Docker Hub). The commands assume the
image's defaults: the `postgres` system user, and no password asked on the local socket.

**Plan the downtime.** The services that use the database, `app` and `worker`, are stopped from
step 1 until step 7, so nothing writes to the database after the dump and nothing sees the new,
empty one before the restore. Meanwhile `app`'s routes answer `503`. Pick a quiet time. If the
upgrade takes longer than a day, hoster mails one reminder for each service still stopped
([[notifications#which-events-send-mail|notifications]]).

1. **Stop the app.** On the stack overview's services card, press **stop** on `app`'s row and
   confirm, then the same on `worker`'s row
   ([[overview#stopping-starting-and-restarting-a-service|Stopping a service]]). Nothing depends
   on either of them, so each stops alone; the confirmation says so, and that `app`'s routes
   answer 503 until you start it. Leave `db` and `cache` running: stopping `db` would stop `app`
   and `worker` along with it, but the dump needs `db` running. Both rows now read "stopped" with
   your login. Should CI deploy a new `app` image meanwhile, it is deployed and kept stopped, and
   step 7 starts it.

2. **Dump the old database.** Open a **terminal** on `db`'s row with **User** `postgres` and
   this **Command**:

   ```sh
   pg_dump -v -Fc -U shop -d shop -f /var/lib/postgresql/shop-18.dump
   ```

   `-Fc` writes pg_restore's compressed custom format, and `-v` keeps printing, so the session
   is not ended as idle during a long dump. `-v` prints one line per table, though: if a single
   table is so large that copying it takes over 30 minutes, run the dump detached instead, as
   [[terminal#long-running-jobs|Long-running jobs]] describes, and wait until it has finished
   before step 4: the deploy stops the container and a detached job with it. When it finishes, the page says "The command exited
   with code 0." The dump goes into the old volume, outside the data directory: there it
   survives the deploy in step 4 and stays with the old data until you delete the volume, so a
   failed download can be tried again. `/tmp` would be in the container's own layer, which the
   deploy discards. (From 17 or older, the volume is the data directory itself: write the dump
   to `/tmp/shop-17.dump` instead, and download it before step 4.)

   `pg_dump` copies one database and not the roles. If the app uses roles other than
   `POSTGRES_USER`, also run `pg_dumpall -U shop --roles-only -f /var/lib/postgresql/roles.sql`,
   move that file along with the dump, and replay it with `psql -U shop -d postgres -f
   /tmp/roles.sql` before step 6.

3. **Download it.** On the same page's **Files** card (or `db`'s **files** page), download
   `/var/lib/postgresql/shop-18.dump`. Keep this copy until the upgrade is done; it is also your
   backup.

4. **Deploy the new major on a new volume.** Apply a new revision of the stack file with the new
   image, a **new volume name** and `init = true`:

   ```toml
   [services.db]
   image = "docker.io/library/postgres:19"
   update = "stop-first"
   stop_timeout = "30s"
   init = true
   env = { POSTGRES_USER = "shop", POSTGRES_DB = "shop" }
   secrets = { POSTGRES_PASSWORD = "shop/db-password" }
   volumes = { pgdata19 = "/var/lib/postgresql" }
   ```

   From 17 or older, this also moves the mount from `/var/lib/postgresql/data` to
   `/var/lib/postgresql`, as 18 and later expect. `stop-first` stops the old server before the
   new one starts. The new volume,
   `hoster-shop-pgdata19`, starts empty, and the image initialises a fresh cluster with the
   `shop` user and database in it. The old volume, `hoster-shop-pgdata`, is not mounted any more
   but is kept, untouched, as hoster keeps every volume
   ([ADR-0030](https://github.com/LHelge/hoster/blob/main/docs/adr/0030-named-volumes-and-documented-backups.md)):
   the stack's Volumes card counts it as "+ 1 from an earlier revision", and the danger zone at
   the bottom of the overview lists it by name. `init = true` is
   recommended for database services ([[terminal#a-database-service-should-use-init|why]]); the
   host needs podman's `catatonit` for it, which [[install|install.sh]] installs.
   `app` and `worker` stay stopped through the deploy: they depend on `db`, but only a running
   service that depends on a stopped one is refused, not the other way round.
   The step 2 session ended when `pg_dump` exited. If you have a shell open in `db`, the
   preview says the deploy will end it; close it first. Wait for the deployment to go live. It
   removes the old `db` container, so nothing uses the old volume from then on.

5. **Upload the dump.** On `db`'s **files** page (the new generation is now the current one),
   upload `shop-18.dump` to the directory `/tmp`. The file is needed only until the restore has
   run, so the container's layer is the right place: the answer says it is in the container's
   own layer, and the next deploy of `db` removes it.

6. **Restore.** Open a terminal on `db` with **User** `postgres` and the **Command**:

   ```sh
   pg_restore -v -U shop -d shop --clean --if-exists /tmp/shop-18.dump
   ```

   Nothing has written to the new database, since `app` and `worker` are stopped;
   `--clean --if-exists` drops whatever is there before restoring it, so the restore can be run
   again after a failed attempt. `-v` keeps the session alive, with
   step 2's caveat for a very large table. The page
   ends with the exit code: 0 means no errors. With errors, `pg_restore` goes on and exits 1;
   scroll back through the output for them.

7. **Check, then start the app.** Open a terminal on `db` with the user `postgres`, run
   `psql -U shop -d shop`, look at the tables (`\dt`) and count the rows of a few that matter.
   Run `ANALYZE;`, since `pg_restore` does not collect the planner's statistics. Then press
   **start** on `app`'s row and on `worker`'s. Their dependencies, `db` and `cache`, run, so
   Start is allowed; it starts each one's container and checks it, and the page says whether the
   check passed. Then use the app. Remove the uploaded dump with `rm /tmp/shop-18.dump` in the
   terminal if you need the space before the next deploy.

**Going back.** Until you delete the old volume, applying the previous stack file again (image
`postgres:18`, volume `pgdata`) returns to the data as it was at the dump, without anything
written since step 7.

**Deleting the old volume.** Once the app has run well on the new major for long enough that you
will not go back, and you have kept the downloaded dump or taken a new backup, delete the old
volume, and the dump of step 2 in it. In the danger zone at the bottom of the stack overview,
**Delete a kept volume** lists `hoster-shop-pgdata`: type that name and press **Delete volume**.
If its row shows a reason instead of the field, it cannot be deleted yet:

- "the current stack file mounts it": you applied the old stack file again;
- "revision N, the one last deployed, still mounts it": the deployment of step 4 did not go
  live. Deploy the active revision first.

hoster also refuses while a deployment of the stack runs or is queued, and while a container
still uses the volume, which it names. After step 4 none does.

After that, applying or rolling back to a revision that still names `pgdata` creates it again,
empty, and starts an empty Postgres 18 on it.
