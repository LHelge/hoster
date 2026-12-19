---
title: How hoster works
category: Getting Started
---

hoster runs container images that GitHub CI has already built and pushed to ghcr. It runs them as
**stacks** of one or more containers under rootless podman and puts them on the internet behind a
TLS-terminating reverse proxy that it embeds and configures itself. Everything is one binary under
systemd on one VPS.

# Concepts

| Term | Meaning |
|---|---|
| **Stack** | A named unit of deployment: one or more services, one podman network, a set of routes. Defined in a [[stack-format|stack file]]. |
| **Service** | One container within a stack: image, env, volumes, routes, health check. |
| **Route** | `(host, prefix) → service:port`, with `strip_prefix` and timeouts. A (host, prefix) pair is owned by exactly one stack. |
| **Digest** | The immutable `sha256:` content address of an image. hoster deploys digests, never bare tags. |
| **Deployment** | One attempt to bring a stack to a new set of digests or a new configuration, with its history of steps. |

# From a release to running containers

1. **Once per VPS:** [[install]] hoster, give it a GitHub OAuth App and an admin hostname, and
   point DNS for that hostname and every app hostname at the VPS.
2. **Once per app:** in the admin UI, choose **Stacks → New stack** and paste the stack file.
   hoster validates it, shows what will change and applies it. It starts issuing certificates for
   the new hostnames right away. Allow the app's repository to deploy with a `[deploy]` rule.
3. **Every release:** the app's workflow pushes the image and posts its digest to
   `/hooks/deploy` with the job's OIDC token ([[deploying-from-ci]]). hoster then:
   1. pulls `image@digest` and starts the new container next to the old one,
   2. health-checks it on its own loopback port,
   3. swaps the routing table atomically, so new requests go to the new container,
   4. drains in-flight requests to the old container, then removes it.

If a step before the swap fails, the new container is removed and the old one keeps serving. If
the webhook never arrives, the ghcr poller notices the tracked tag's new digest and starts the
same deploy. Both triggers are idempotent: a digest that is already running deploys nothing.

A coding agent can do the per-app setup in the app's repository: hoster's
[agent skill](https://github.com/LHelge/hoster#agent-skill) writes the stack file and the
workflows and lists the steps that remain yours. In Claude Code, run
`/plugin marketplace add LHelge/hoster`, then `/plugin install hoster@hoster`.

Images you didn't build, such as postgres, redis or an app from Docker Hub, run in the same stacks.
Their tags are resolved to digests when you apply the stack file. [[third-party-images]] covers
registries, translating a compose file and the usual pitfalls.

# The admin UI

Every page shares one layout: a sidebar with the version, the hostname, the navigation
(Dashboard, Stacks, Certificates, Settings, System) and the host's resource meters, which moves
above the page on a phone. The colours follow your system's light or dark mode.

| Page | What you see and do |
|---|---|
| **Dashboard** | Traffic over the range you pick (1h, 6h, 24h, 7d or 30d; 24h by default): requests, 5xx rate and p50/p95 latency, each with its change against the period before, and charts of the responses by status and of p50/p95 over time. Stack and certificate figures; warnings; every stack with its status, healthy services, requests per minute, latency, error shares and a sparkline over the range, restarts and last deploy; the certificates closest to expiry; the recent events. The page updates live. |
| **Events** | Everything hoster has recorded in the last 30 days, newest first: deploys and their outcome, container restarts, crash loops and health changes, certificates issued, renewed or failing, and operator and system actions (stacks applied or removed, secrets set or deleted by name, terminals opened and closed with their command but never what was typed or shown, files downloaded or uploaded, services stopped, started or restarted, a service still stopped a day after its stop, kept volumes deleted, images removed or pruned from the System page, hoster started, updated or rolled back). Filter by kind, severity and stack, including stacks you have removed. Reached from the dashboard's and each stack's Recent events card. |
| **Stacks** | Every stack as a card with its services, routes and last hour of traffic (requests per minute, p95, 5xx share and a sparkline), filterable by status, including the stacks with a stopped service. **New stack** applies a stack file, with a plan and pre-flight checks before you confirm. |
| **Stack** | One stack under four tabs that share a header with **Redeploy** and **Re-resolve tags**. **Overview**: the last hour of traffic (requests per minute and the busiest minute, p50, p95, 5xx rate, the requests in flight now, and the responses by status), the services with their containers, generations, uptime and ports, buttons to **stop**, **start** and **restart** each ([[overview#stopping-starting-and-restarting-a-service|below]]), a **terminal** into each running container and its **files** to download or upload ([[terminal]]), routes, volumes, deploying explicit digests, applying a new revision of the stack file (with a diff), refused webhook attempts, the stack's recent events, and at the bottom the danger zone: removing the stack, and deleting a volume kept from an earlier revision ([[backup#volumes|Volumes]]). **Logs**: the stored records of every service, merged in time order with a service column and hoster's own records about the stack, over 5 minutes to 7 days with older and newer pages, and a link to each container's live log; its source switch also shows the **access log** (one row per request to the stack's routes, filtered by service, status, path and duration; client addresses and paths are kept for 7 days) and the deployment events. **Environment**: the environment variables and the secrets, whose values are write-only. **Deployments**: the history, with each step and failure reasons; "Redeploy this one" or "Roll back to this one" is the rollback. |
| **Certificates** | Hosts, issuer, expiry, the last ACME error and the DNS check, per host or for all at once; retry the failing ones. A host's row expands to its certificate: names, key type, validity, serial, fingerprint and chain, with **Renew now** to replace it before it is due (not within 48 hours of its issue). |
| **Settings** | General, notifications, registries (credentials for private images), deploy webhook, reverse proxy and certificates. The instance name, [[notifications|mail notifications]] and registries are edited here; the rest shows the effective `hoster.toml`. |
| **System** | The running and previous versions, the host (and the data directory's disk usage when it is on a different filesystem from podman's storage); check for updates, read the release notes and update; the open terminals, each with an **End** button; **Images & storage**: what podman's store holds, every image with what uses or keeps it, and removing the unused ones ([[overview#images-and-storage|below]]). |

There is no separate containers page: a container, its logs, its terminal and its files are on
its stack's pages. The admin UI offers no shell on the host ([[terminal#why-there-is-no-shell-on-the-host|why]]).

## Stopping, starting and restarting a service

Each row of a stack overview's services card has buttons for its service: **restart** and
**stop** while it runs, **start** while it is stopped, none before it was first deployed
([ADR-0077](https://github.com/LHelge/hoster/blob/main/docs/adr/0077-stopped-services-in-place-restart-and-single-volume-delete.md)). While a deployment of the stack runs or is queued, all three are disabled and the card
says they wait until it has finished; hoster refuses them meanwhile rather than queueing them.
Once begun, an action runs to its end, even if you close the tab. There is no pause, and no
button that stops or starts a whole stack at once: stop its services one by one.

**Stop** stops the service's container and keeps it, exited. The service stays stopped until you
press **start**: across hoster restarts, self-updates and reboots. The reconciler leaves it
alone, and if the container is started some other way (`podman start` by hand), the reconciler's
next pass stops it again. While it is stopped its routes answer a plain `503`, without
`Retry-After`, since a stop has no known end.

- **Its dependents stop too.** Stopping a service also stops every service that
  [[stack-format#2-2-service|depends on]] it, directly or through another, dependents
  first. Each of them stays stopped until you start it. The confirmation names them, the routes
  that will answer 503, and any open [[terminal]] in them, which ends; a terminal cannot be
  opened in a stopped service.
- **Where it shows.** The row says who stopped the service and when. The stack shows "N stopped"
  beside its condition, which the other services decide; only a stack whose services are all
  stopped has the condition "stopped". The Stacks page's **stopped** filter lists every stack with a stopped service.
- **It is not a problem.** A stopped service does not count among the dashboard's problems, and
  the stop sends no mail. An open crash-loop or health problem of the service ends with the stop,
  without a recovery mail. If it is still stopped 24 hours after the stop, hoster mails one
  reminder, once ([[notifications#which-events-send-mail|notifications]]).

**A deploy while a service is stopped** deploys it and keeps it stopped, whatever started the
deploy: CI's webhook, the poller, an image update, an apply, a redeploy or a rollback. hoster
pulls the new image and creates the new container, but does not start or check it; the other
services deploy as always. The deployment's page lists the service as "Skipped as stopped", its
row reads "g9 deployed while stopped, never started", and the deployment goes live, so CI stays
green and prints a notice ([[deploying-from-ci#2-3-deploy-with-hoster-s-action|the action]]). If
the stopped service's container cannot be created (an unset secret, a volume error), the whole
deployment fails. A revision in which a running or new service depends on a stopped one is
rejected, at apply and for a redeploy or rollback alike: "api depends on db, which is stopped;
start db or apply without the edge".

**Start** starts the service's current container and checks it within its `start_period`, as a
deployment does. After a deploy while it was stopped, that is the new image, started for the
first time, so a bad image shows only here. Start is refused while one of the service's own
dependencies is stopped ("db is stopped; start it first"), and it never starts the dependents:
start the services one by one, dependencies first. If the check does not pass, the page says so
as a warning and nothing rolls back: the service runs, and the health monitor and the reconciler
look after it. To go back to the earlier image, roll back to the earlier deployment on the
**Deployments** tab; the service is no longer stopped, so the rollback starts and checks it like
any other.

**Restart** stops the running container and starts the same container again, then checks it.
Its routes answer `503` with `Retry-After` in the short gap. A restart is not counted as a crash
and resets the service's restart backoff; the services that depend on it keep running. A check
that does not pass is a warning, as for Start, and nothing rolls back. A stopped service cannot
be restarted ("start it instead"). Restart keeps the container, its image and its
configuration; a new container comes only with a deploy that changes the service (a new image,
an applied change, a secret), which for a start-first service has no gap at all.

Stop, start and restart are recorded on the **Events** page (`service_stopped`,
`service_started`, `service_restarted`, and the reminder's `service_still_stopped`), with who did
it and, for Start and Restart, how the check went.

## Resource usage

The **HOST** card at the bottom of the sidebar shows the host's CPU (busy share of all cores),
memory (in use, not counting what the kernel can reclaim) and disk (the filesystem podman keeps
its images and volumes on), each with a meter, and CPU and memory with a line of the last hour.
A meter turns orange from 80 % and red from 95 %. hoster samples them every 10 seconds and keeps
an hour in memory only, so the lines start empty after a restart or an update, and a figure it
could not read shows as `—`. The card refreshes itself, but that does not count as activity:
a tab left open still signs you out after the idle timeout.

A stack's overview adds **CPU** and **Memory** columns to its services table, one figure per
container. CPU is a percent of one core (`150%` is one and a half cores), with a line of the
last hour. Memory is what `podman stats` shows: what the container uses, not counting page
cache the kernel would reclaim first. Where the service sets `limits.cpus` or `limits.memory`
([[stack-format#2-2-3-resource-limits-adr-0059|limits]]), the figure is shown against the limit
with a meter in the same colours. A container of another generation (draining or starting
during a deploy) shows its own figures without a meter, and a service with no container shows
`—`. The figures update every 10 seconds while the page is open.

## Images and storage

The System page's **Images & storage** section shows what podman's store takes up and what each
image is there for
([ADR-0078](https://github.com/LHelge/hoster/blob/main/docs/adr/0078-images-and-storage-on-the-system-page.md)).
It loads after the rest of the page, since podman can take a few seconds to count a large store.

- **The storage bar** shows volumes, images and logs as parts of the filesystem podman keeps its
  storage on. If hoster's state directory (where the log store lives) is on another filesystem,
  the logs' size is shown beside the bar instead.
- **The image table** lists every image in podman's store, hoster's or not: its reference
  (`<none>` for an image without one), its state, its size (and how much of it is in layers other
  images share), when it was created, and its short digest. "Created" is when the image was
  built, as podman reports it, not when it was pulled.
- **Sizes** come from podman's `system df`. hoster reads them at most once a minute, and again
  right after a removal; the section says when they were read. `—` means a size is unknown,
  and `≥` in front of a size means it is a lower bound.

**What each state means.** Every image is in exactly one of four states, checked in this order:

| State | Meaning |
|---|---|
| **in use** | A container uses it, running or not, managed by hoster or not. The row names the stack and service, or counts the other containers. |
| **kept** | hoster pulled it and a service keeps it: as its current image, the one being deployed, or one of its last 3 successful ones. The row names the services. |
| **not kept** | hoster pulled it and no service keeps it any more. The daily cleanup removes it. |
| **not hoster's** | hoster has no record of pulling it: pulled by hand on the host, pulled before hoster recorded its pulls, or a dangling `<none>` image left by a build or a re-tag. |

**Why images are kept.** For each service, hoster keeps its current image and the images of its
last 3 successful deployments, so that rolling back to one of them
([[overview#the-admin-ui|Deployments tab]]) works without the registry
([ADR-0041](https://github.com/LHelge/hoster/blob/main/docs/adr/0041-rollback-and-garbage-collection.md)). An image hoster
did not record pulling, but which a service still keeps for such a rollback, shows "kept by …"
and is protected like any other kept image.

**The daily cleanup** removes, once a day, only images hoster pulled that no service keeps (the
"not kept" ones). It never removes an image hoster did not pull: those go only when you remove or
prune them here.

**Removing images.** Images in use and kept images are never removed from here.

- **remove**, on each image that is neither in use nor kept, removes that one image after a
  confirmation that names it and its size.
- **prune unused · N images · size**, at the top of the section, first lists every image it will
  remove and the total it frees, and asks you to confirm. It then runs the daily cleanup's pass
  now, and after that removes every image hoster did not pull that no container uses.

Using a removed image again pulls it from its registry. **An image you pulled by hand for later
use is lost when you prune**, since nothing uses it yet; check the list before you confirm.

Neither is forced: if podman refuses because a container uses the image, the refusal is shown.
While a deployment runs, **remove** is refused and **prune** is deferred; try again once it has
finished. The result lists what was removed (with the bytes freed), what was not (with podman's
reason) and what was deferred. Each removal and each prune is an event on the **Events** page,
under the "operator & system" filter, naming who did it; they send no mail.

**Volume sizes.** A stack's overview shows each volume's size on its **Volumes** card and in the
danger zone, next to a kept volume's delete prompt too, so you see what deleting it frees
([[backup#volumes|Deleting a kept volume]]). The sizes load after the page; `—` shows while they
load, when podman reports no size for a volume (one without a mount point, say), and with
JavaScript off.

## Traffic history

hoster keeps a history of the traffic to each route: one record per minute for the last 24 hours
and one per hour for the last 60 days, so every range on the dashboard can be compared with the
period before it. It is written to hoster's database once a minute, so the figures survive
restarts and updates, and are up to a minute behind; a crash loses at most the last minute.
Requests per minute is the rate over the last 5 minutes, and only the requests in flight are
live. Routes without requests take no space. The history is part of the database, so
`hoster backup db` copies it with everything else ([[backup]]), and rolling hoster back past the
release that added it removes it.

Login is GitHub OAuth, and only the GitHub account named in the configuration gets in. Apps never
get access to podman, and a container is only reachable from outside through a declared route.
