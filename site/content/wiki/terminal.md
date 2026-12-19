---
title: Terminals and file transfer
category: Operations
---

hoster can open a terminal inside a running container of one of your stacks, in the browser,
for `psql`, for looking at the files in a volume or for debugging. It can also move one file at a
time into or out of such a container. Both are in the admin UI, behind the same GitHub login as
everything else, and both reach only that one container: there is no shell on the host
([ADR-0076](https://github.com/LHelge/hoster/blob/main/docs/adr/0076-container-terminal-and-file-transfer.md)).

The case they were built for is moving a database to a new major version, which
[[backup#upgrading-postgres-to-a-new-major-version|Backing up and restoring]] walks through.

# Opening a terminal

On a stack's **Overview**, each running service in the services table has a **terminal** and a
**files** action next to **logs**. During a deploy, when a service briefly runs two generations,
the container rows of the other generation have them too, and open the page with that
generation picked. A service that is not running has neither.

The terminal page has a few fields above the terminal:

- **Generation**: the service's running generations, the current one preselected.
- **User**: empty runs as the container's user, as `podman exec` does. Give a name or an id
  (`postgres`, `0`, `1000:1000`) to run as someone else.
- **Command**: empty opens `bash` where the image has it, and `sh` otherwise. A command line you
  enter is split into words like a shell would (quotes and backslashes work), but runs **without**
  a shell: there are no variables, globs, pipes or redirections. Write `sh -c '…'` when you need
  them, or use the program's own option for an output file.

**Open** starts the session. The status line under the terminal shows the container, the
generation, the user, the command and how long it has been open. **End session** ends it, and
after it ends the page says why and **Open** becomes **Reopen**. Resizing the window resizes the
terminal, and Ctrl-C, `less`, `vi` and `psql` work as they do in a local terminal. The colours
follow your system's light or dark mode.

The page needs JavaScript; without it, it only says so. It draws the terminal with WebGL where
the browser offers it, and with a slower fallback renderer where it does not. It has been tried
in Chromium-based browsers; Firefox and Safari have not been checked yet.

## Images without `sh`

A terminal needs `sh` in the image, also when you give your own command and also as root: hoster
ends every session with a short `sh` command inside the container. Before it opens a session it
checks that `sh` runs as the session's user. An image without it (distroless images, images
built `FROM scratch`) gets "This image has no `sh`, which a terminal needs; file transfer still
works." An unknown user gets its own message.

# What ends a session

A session ends, and the page says why, when:

- **the command exits**, for example when you type `exit` in the shell. The page shows its exit
  code.
- **you close the tab**, navigate away, or the connection drops.
- **you press End session**, or someone presses **End** on the System page.
- **the container stops**: it crashes, you press **stop** or **restart** on its service's row
  (or stop a service it depends on, which stops it along), or a deploy replaces it. The page then
  says "container stopped", or "replaced by g8" when a newer generation of the service runs. The
  confirmations of Stop and Restart name the terminals that will end
  ([[overview#stopping-starting-and-restarting-a-service|Stopping a service]]), and a terminal cannot be opened in a stopped service: its
  container does not run. A deploy never waits for a terminal, but it warns you first. Where hoster knows which services the
  deploy replaces, it names the terminals that will end ("1 terminal open in db will end."):
  in the apply preview, the **Re-resolve tags** preview, an image update's preview, the
  overview's **Deploy** card, and the Environment tab's confirmations when you save or delete a
  secret. The confirmations of **Redeploy** in the stack's header, and of redeploy and roll back
  on the **Deployments** tab, cannot know that before the deploy runs, so they count every open
  terminal of the stack ("1 terminal open in db ends if the redeploy replaces its service.").
- **it is idle for 30 minutes**: no input **and** no output for that long. Two minutes before,
  the page shows a warning, and any key keeps the session open.
- **your login ends**: you sign out, or it reaches its 12-hour expiry. An open terminal counts
  as activity, so it keeps your login from timing out while it is open, but not past the 12
  hours. hoster checks this once a minute.
- **hoster stops or restarts**, also for a self-update.

When hoster ends a session, it sends the job in the foreground (the `psql` or `pg_restore` you
are running) `SIGHUP` first, and the shell half a second later. Whatever is still running two
seconds after that gets `SIGKILL`. Nothing you started in the session keeps running, with one
exception: a process you **detach** on purpose (`setsid`, `nohup … &`) leaves the session and is
not ended. It runs until it exits or the container stops.

If hoster stops without ending its sessions (a crash, a killed process), it ends the leftovers
when it starts again, and records them as closed with the reason "hoster restarted". It cannot
tell them apart from a `podman exec -t` that someone runs by hand on the host in a container
hoster manages, so a hoster restart ends those too.

## Long-running jobs

Because output counts as activity, a job that keeps printing keeps its session open: run
`pg_restore -v` rather than `pg_restore`, or use a job's progress option. Even a verbose job
can be silent for long: `-v` prints one line per table, so copying one very large table prints
nothing until it is done. A session with neither input nor output for 30 minutes is ended as
idle, and its job with it. For a job that may be silent that long, press a key now and then, or
start it detached, with its output in a file, and follow the file. Type these in a shell (open
the terminal with **Command** left empty): in the Command field, which runs without a shell,
`>`, `2>&1` and `&` would reach `nohup` as plain words.

```sh
nohup pg_restore -v -U shop -d shop /tmp/shop.dump > /tmp/restore.log 2>&1 &
tail -f /tmp/restore.log
```

A detached job is not ended with the session (see above), so closing the tab or an idle end
stops only `tail`; open a terminal again to look at the file. It still stops with the
container.

A deploy of the service, its Stop or Restart, or a hoster restart ends the session and the job
with it. Don't start a
long job just before a release or an update.

## A database service should use `init`

Set `init = true` on database services
([[stack-format#2-2-2-shared-memory-tmpfs-and-init-adr-0059|stack format]]). Without it the
database's main process is the container's PID 1. When a session ends while a job runs, the
job's own child processes can lose their parent and be handed to PID 1, and PostgreSQL in
particular treats one of those dying as a crash of its own: it ends every connection and runs
crash recovery. With `init = true`, PID 1 is podman's small init, which simply reaps such
processes. hoster's foreground-first ending avoids this for a plain `psql`, but not in every
case.

# Limits

- At most **4 terminals** are open at once across hoster. A fifth gets "4 terminals are already
  open" with a link to the System page, whose **Terminals** card lists the open sessions (where,
  as which user, the command, who opened it and for how long), each with an **End** button.
- One file download and one upload at a time across hoster; a second is refused, not queued.
- Uploads are at most 4 GiB. Downloads have no cap.

# What is recorded

Each session and transfer is in the event log (the **Events** page, operator kinds, and the
stack's Recent events):

| Event | What it says |
|---|---|
| `terminal_opened` | who opened it, the stack, service and generation, the user and the command |
| `terminal_closed` | how long it was open and why it ended: the exit code, or the reason (`disconnected`, `idle`, `signed out`, `container stopped`, `replaced by g8`, `hoster stopping`, `hoster restarted`, `ended from the System page`, or an error) |
| `file_downloaded` | who, the path, the size, and the stack, service and generation |
| `file_uploaded` | the same, for an upload |

The command is shown with the stack's secret values replaced by `<redacted>`, as in a
deployment's health-check output. **Nothing typed into or shown by a terminal is recorded**, in the event log, the log store
or hoster's own logs. None of these events sends a [[notifications|mail]].

# Why there is no shell on the host

Every stack runs as the same `hoster` user under rootless podman. A shell as that user would
reach hoster's database, the key that decrypts every secret, every stack's volumes and the
podman socket, so a stolen admin login would become the whole server. A terminal inside one
container reaches only that container: its processes, its files, its volumes and its network.
A volume kept from an earlier revision is deleted in the stack's danger zone
([[backup#volumes|Volumes]]), but the rest of the host's own work (exporting or importing a
volume, removing one the stack file still mounts) needs a login on the host as the `hoster` user
(`sudo -iu hoster`, see [[install]]).

# Moving files

The **files** action opens a page with two forms, and the same forms are under the terminal on
the terminal page, where their answers open in a new tab so the terminal stays open. Neither
needs JavaScript or `sh` in the image, so they work in distroless images too. Both pick the
generation the same way as the terminal.

**Download** takes a path in the container and sends the file to your browser under its own
name. The path must be a regular file or a symlink to one; a directory is refused, so make an
archive of it in a terminal first (`tar -czf /tmp/site.tar.gz /srv/site`). Start a download from
the form or a link in the admin UI: hoster refuses a download URL pasted or typed into the
address bar, because it cannot tell that request from one another site made. A download is
recorded once the last byte has gone out; one that fails or is cancelled midway is not.

**Upload** takes a target directory and a file, which keeps its name. The directory is created
if it does not exist. The file is owned by the container's user with mode `0644`. An existing
file of the same name is replaced only when **Replace an existing file** is ticked; without it
the upload is refused before anything is sent. hoster first stores the upload in its state
directory and then copies it into the container, so both need room for it.

The answer tells you where the file landed:

- **in a volume** ("It is in the volume hoster-shop-pgdata (mounted at /var/lib/postgresql),
  which a redeploy keeps."), or
- **in the container's own layer**, which the next deploy of the service discards together with
  the container. Move a file there into a volume if it has to stay.

Downloads and uploads of 2 GiB have been tested against podman directly, and of 256 MiB through
hoster's proxy; larger transfers through a deployed hoster have not been tested yet.
