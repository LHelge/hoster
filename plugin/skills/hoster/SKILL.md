---
name: hoster
description: >-
  Set a project up to run on hoster, the single-VPS deployment orchestrator (rootless podman
  behind its own HTTPS proxy): write the `<stack>.stack.toml` stack file, translate a compose
  file to one, and add the GitHub Actions workflow that builds the image, pushes it to ghcr and
  deploys it by digest through hoster's OIDC deploy webhook. Use when the user wants to deploy
  or host an app or a static site on hoster, asks for or edits a hoster stack file, uses the
  `LHelge/hoster` deploy or stack-check actions, or has a hoster deploy that is refused or fails
  (401, 403 or 422 from `/hooks/deploy`, a failed health check).
license: MIT OR Apache-2.0
---

# Deploying a project to hoster

hoster runs container images that CI has already built and pushed to a registry. It never builds
anything. A **stack** is one or more services (containers) on a private network, described in one
TOML file. hoster terminates HTTPS, gets the certificates itself, and replaces containers without
downtime when CI posts a new image **digest** to its deploy webhook. The webhook is authenticated
with the job's GitHub Actions OIDC token, so **no deploy secret is stored in CI**.

Your job in the user's project is to produce three things and hand over a short list of steps
only the user can do:

1. an image the project's CI can build (a `Dockerfile`, if there is none),
2. the stack file, `deploy/<stack>.stack.toml`,
3. the workflows: one that releases (build, push, deploy) and one that checks the stack file.

Two rules shape everything else:

- **The stack file in the repository is not applied by CI.** The user pastes it into hoster's
  admin UI, the first time and after every change. The webhook only carries digests.
- **Nothing here is secret.** Secret values are set in the admin UI and only named in the stack
  file. Never write a password, token or key into the stack file or the workflow.

## 1. Ask what you cannot find out

Read the repository first, then ask the user only for what it does not answer. Do not invent
any of these:

| What | Why |
|---|---|
| hoster's admin URL, `https://<admin_host>` | The deploy action's `url`. |
| The hoster version the server runs (in the admin UI's sidebar and on **System**) | The tag both actions are used from: `LHelge/hoster/actions/deploy@vX.Y.Z`. |
| The public hostname(s) of the app | The routes' `host`. Their DNS must point at the VPS. |
| The VPS's CPU architecture (`amd64` or `arm64`) | The image's `platforms`. |
| What triggers a deploy: `v*` tags (the default here) or pushes to `main` | The workflow's trigger, the `[deploy]` rule's `refs` and the GitHub environment. |
| A stack name, if the repository's name does not fit `^[a-z][a-z0-9-]{0,30}$` | `name`, and the prefix of secret names. |

## 2. Read the project

Find out, from the code and any `Dockerfile`, `compose.yaml` or existing workflow:

- **How it is built into an image.** Without a `Dockerfile`, write one (ask first if the build is
  not obvious). A static site needs only a static-file server image with the built files copied
  in: see [references/static-sites.md](references/static-sites.md).
- **The port it listens on, and the address.** It must bind `0.0.0.0` (or `::`), never
  `127.0.0.1`: rootless podman cannot forward to a loopback listener. A routed service with one
  port receives it as `PORT`.
- **A health endpoint.** hoster probes `GET /healthz` on the route's port and expects 2xx or
  3xx. If the app has another endpoint, declare it; if it has none, add one or declare a `tcp`
  check. The image's own `HEALTHCHECK` is never used.
- **Its configuration.** Plain variables go in `env`, anything secret in `secrets`.
- **What must survive a restart.** Each such directory is a named volume. A service with a
  volume, or one that must not run twice, needs `update = "stop-first"`.
- **What it depends on** (postgres, redis, a worker from the same image). These become more
  services in the same stack, reached by service name (`postgres://…@db:5432/…`).

If there is a compose file, translate it with the table in
[references/third-party-images.md](references/third-party-images.md) (§2), which also has a full
worked example and the usual pitfalls (§4).

## 3. Write the stack file

Start from this and remove what the project does not need. Every field, with its rules and
defaults, is in [references/stack-format.md](references/stack-format.md) (§2); read the sections
for the fields you use rather than guessing a field name, because unknown fields are errors.

```toml
#:schema https://docs.hoster.lhelge.se/stack.schema.json
version = 1
name = "notes"

# Which GitHub Actions jobs may deploy this stack through the webhook.
[deploy]
repository_id = 123456789          # gh api repos/OWNER/REPO --jq .id
refs = ["refs/tags/v*"]            # or ["refs/heads/main"]
environment = "production"         # the job's GitHub environment

[services.api]
image = "ghcr.io/acme/notes-api"   # CI-built: the repository CI pushes to, lowercase, NO tag
depends_on = ["db"]
env = { LOG_FORMAT = "json" }
secrets = { DATABASE_URL = "notes/database-url" }   # env var = "<stack>/<secret name>"

[[services.api.routes]]
host = "notes.example.com"
port = 8080                        # the port the app listens on inside the container

[services.api.health]              # only when the default GET /healthz does not fit
http = { path = "/ready" }
start_period = "60s"

[services.db]
image = "docker.io/library/postgres:17"   # third-party: registry and tag, resolved to a digest on apply
update = "stop-first"
stop_timeout = "30s"
env = { POSTGRES_USER = "notes", POSTGRES_DB = "notes" }
secrets = { POSTGRES_PASSWORD = "notes/db-password" }
volumes = { pgdata = "/var/lib/postgresql/data" }

[services.db.health]
exec = ["pg_isready", "-h", "127.0.0.1", "-U", "notes", "-d", "notes"]
start_period = "2m"
```

What trips people up:

- **CI-built images have no tag; third-party images name their registry and a tag** (or a
  digest). `postgres:17` alone is not accepted: write `docker.io/library/postgres:17`.
- **There are no `ports`, bind mounts, `privileged`, `network_mode`, `cap_add` or `devices`.** A
  service is reached from outside only through a route, over HTTPS, and from its own stack by
  service name. Files a container needs from the host become `files` (config written by hoster)
  or a named volume.
- **Only HTTP(S) is routed.** A database or any other TCP protocol cannot be exposed to the
  internet through hoster.
- **A service without routes** may only declare an `exec` health check; without one it counts as
  healthy after running for 5 seconds.
- **A (host, prefix) pair belongs to one stack**, and hosts have no wildcards. `www` and the apex
  are two routes; hoster does not redirect between hosts.
- **A route under a prefix keeps the prefix** (`/api/notes` reaches the app as `/api/notes`)
  unless `strip_prefix = true`. Its health path then needs the prefix too.
- **Long-lived connections** (WebSockets, server-sent events) need the route's `timeouts.read`
  and `timeouts.write` raised.

Validate before you finish. If a `hoster` binary is on the machine, run
`hoster stack check --deny-warnings deploy/*.stack.toml`. Otherwise the check workflow in step 4
does it on the first push; say that you have not run it.

## 4. Write the workflows

**Release.** Copy [examples/release.yml](examples/release.yml) to
`.github/workflows/release.yml` and adjust `IMAGE`, the trigger, `platforms`, and the deploy
step's `url`, `stack` and `images`. For a static site use
[examples/static-site/release.yml](examples/static-site/release.yml) and its
[Dockerfile](examples/static-site/Dockerfile). The parts that must be right:

```yaml
jobs:
  release:
    runs-on: ubuntu-latest
    environment: production        # must equal the stack's [deploy] environment
    permissions:
      contents: read
      packages: write              # push to ghcr with GITHUB_TOKEN
      id-token: write              # the OIDC token for hoster; without it the deploy step fails
    steps:
      # … checkout, buildx, login to ghcr, metadata …
      - id: push
        uses: docker/build-push-action@v7
        with:
          context: .
          push: true
          platforms: linux/amd64   # the VPS's architecture
          tags: ${{ steps.meta.outputs.tags }}

      - uses: LHelge/hoster/actions/deploy@vX.Y.Z   # the version the server runs
        with:
          url: https://hoster.example.com           # the admin URL
          stack: notes
          images: |
            api=${{ steps.push.outputs.digest }}
          wait: true               # fail the job unless the deployment goes live
```

- `images` takes one `service=digest` line per CI-built service; services listed together deploy
  as one deployment. A worker built from the same image gets its own line with the same digest.
- The image name in the workflow and the service's `image` must be the same repository,
  lowercase.
- Replace the examples' `@v0.8.0` with the version the server runs, on both actions.
- With `wait: true` a failed health check fails the job. Without it, a green step only means
  hoster accepted the deploy.
- If the project already has a release workflow, add the `environment`, the `id-token`
  permission and the deploy step to it instead of adding a second workflow.

**Stack check.** Add a workflow that runs on pull requests and pushes to `main`:

```yaml
      - uses: actions/checkout@v7
      - uses: LHelge/hoster/actions/stack-check@vX.Y.Z
        with:
          files: deploy/*.stack.toml
          version: vX.Y.Z          # the version the server runs
          deny-warnings: true
```

Inputs, outputs, the webhook's answers and deploying from a CI system other than GitHub Actions
are in [references/deploying-from-ci.md](references/deploying-from-ci.md) (§2).

## 5. Hand over what only the user can do

End with this list, filled in with the project's real names, in this order. You can offer to
do the `gh` parts if the user wants; the admin UI parts are theirs.

1. **DNS:** point each route's hostname at the VPS. Certificates are issued once it resolves.
2. **GitHub environment:** in the app repository, create the environment `production` under
   Settings → Environments and limit its deployment branches and tags to the trigger (`v*`
   tags, or `main`). This is what stops another branch or an edited workflow from deploying.
3. **Private image:** if the ghcr package is private, add a classic PAT with `read:packages`
   under hoster's **Settings → Registries**. The OIDC token does not authorize pulls.
4. **Create the stack:** in hoster, **Stacks → New stack**, paste the stack file. The preview
   lists what will change and every secret that is not set yet.
5. **Set the secrets** the file names (list each `<stack>/<name>` and what it holds, for example
   `notes/database-url` = `postgres://notes:<password>@db:5432/notes`) on the stack's
   **Environment** tab. A deployment that references an unset secret is rejected.
6. **Release:** push the first tag (or merge to `main`). Third-party services start on the first
   apply; a CI-built service starts on its first deploy.

And tell them that a later change to the stack file is applied the same way: the stack's
**Overview** tab, "apply a new revision", which shows a diff first.

## 6. When a deploy does not work

| Symptom | Cause |
|---|---|
| The token request fails | The job lacks `id-token: write`, or it runs for a pull request from a fork. |
| `401 invalid token` | The audience differs from hoster's (`https://<admin_host>` unless the server sets `[webhook] audience`), or the server's clock is off. |
| `403 not allowed to deploy this stack` | No `[deploy]` rule, the stack does not exist yet, or the rule does not match: the job has no `environment:`, the ref is a branch where the rule wants a tag, or `repository_id` is wrong. The stack's Overview tab lists the refused attempt with its claims. |
| `422 … not in its repository` | The image was pushed to another repository than the service's `image`, or the names differ in case. |
| `422`, unknown service or not CI-built | `images` names a service the applied stack does not have (the stack file changed in the repository but was not applied), or a third-party one. |
| Accepted, then `Failed` | Usually the health check: the app binds `127.0.0.1`, listens on another port than the route's, has no `/healthz`, or needs a longer `start_period`. A pull failure on a private package means the registry PAT is missing. The deployment's page shows the step and the container's log. |

The full table of answers and the token's claims are in
[references/deploying-from-ci.md](references/deploying-from-ci.md) (§2.5, §3, §4).

## The bundled files

The references are copies of hoster's documentation at https://docs.hoster.lhelge.se for the
release this skill came with. If the server runs a newer hoster, prefer the site.

| File | Read it when |
|---|---|
| [references/stack-format.md](references/stack-format.md) | You need a field's exact rules: config `files`, `limits`, `tmpfs`, `auto_update`, route `timeouts` and `hsts`, health checks, the OpenTelemetry variables. Worked examples in §3. |
| [references/deploying-from-ci.md](references/deploying-from-ci.md) | Writing or debugging the workflow, the `[deploy]` rule or the GitHub environment. |
| [references/third-party-images.md](references/third-party-images.md) | The stack has images you do not build (databases, caches, off-the-shelf apps), or you are translating a compose file. |
| [references/static-sites.md](references/static-sites.md) | The project is a static site. |
| [examples/](examples/) | Complete workflows and a Dockerfile to copy. |
