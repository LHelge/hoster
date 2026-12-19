# ADR-0078: Images and storage on the System page; removing unused images from the UI

- Status: Accepted (resolves OQ-50; amends ADR-0041, ADR-0055)
- Date: 2026-12-19

## Context

The System page is to show what podman's store holds: a storage bar, a table of images with what
uses or keeps each one and its size, and volume sizes on the stack overview (epic `mt8`, from
the "Images & storage" section of `docs/design/System.dc.html`). Disk use is already visible as
one figure (ADR-0066), but not what makes it up.

Image garbage collection (ADR-0041 and its correction) removes, once a day, only images hoster
recorded pulling in its `images` table, and only when no service's retention set names the
digest. Images hoster did not pull (pulled by hand, pulled before the `images` table existed,
dangling `<none>` images) are never removed, so on a long-lived server nothing reclaims them.

The owner decided the five questions of OQ-50 on 2026-12-19.

## Decision

**1. Four image states.** Every image in podman's store is shown in exactly one state, decided in
this order:

- **In use:** a container, managed or not, running or not, uses it. Managed containers are named
  by stack and service.
- **Kept:** recorded and in some service's retention set (current digest, in-flight digest, the
  last 3 successful ones). The services that keep it are named.
- **Not kept:** recorded and in no retention set. The next daily GC pass removes it.
- **Not hoster's:** not recorded. If a service's retention set still names one of its digests
  (an image pulled before the `images` table existed), the services that keep it are named, and
  it is protected as a kept image is (§2).

"Kept" has one definition, GC's `Retention`. The page never computes its own.

**2. Kept images are never removed from the UI.** Removing one would make a rollback to it
depend on the registry, which ADR-0041 promises it does not. This holds for any image a retention set
names, recorded or not. Images in use are not removable either.

**3. Remove one image.** A **Remove** button on each image that is not kept and not in use, in
either remaining state (not kept or not hoster's), unless a retention set names it (§2). A confirmation names the image. The removal
is not forced: podman's refusal for an image a container uses is shown, as is a deployment in
progress (below).

**4. "Prune unused".** One button, with a confirmation that lists every image it will remove and
the total size:

1. One GC pass now (`collect_garbage`): every recorded image that is not kept.
2. Then every image hoster did not pull, that no container uses and no retention set names,
   unforced.

Both steps follow GC's rules for a deployment in progress: the pass is deferred, and the
page says so. A recorded image it removes is forgotten in the `images` table, as GC does.

**5. The daily GC pass is unchanged.** It still removes only recorded images. Images hoster did
not pull are removed only when the operator asks, through §3 or §4.

**6. Events.** Each removal from the UI (§3) and each "Prune unused" (§4) is an operator event in
the event log (ADR-0055), with no stack, the operator who did it, the images removed, the bytes
freed and any failures. The daily GC pass stays a log line.

**7. Sizes.** From podman's compat `system df`, which can take seconds on a large store. It is read
with a raw call (ADR-0002), because bollard's `df` decodes only Docker's newer answer and podman
answers in the older one (architecture §1.11). The section and the stack overview's volume sizes are loaded lazily with htmx after the
page has rendered, from a cache that lives 60 s and is dropped after any removal. The time it
was read is shown. Unknown sizes are shown as `—` (ADR-0066).

## Alternatives considered

- **Never removing images hoster did not pull** (ADR-0041's original rule): keeps hoster from
  touching what it did not create, but leaves that part of the disk to `podman image prune` on
  the host, which is what the page is meant to replace.
- **Removing them one at a time only, outside "Prune unused"**: safer against a surprise, but
  the owner preferred one button that frees everything unused; the confirmation lists every
  image first.
- **Also removing them in the daily pass**: images pulled by hand for later use would vanish
  without anyone asking.
- **Removing a kept image with a warning**: breaks the offline rollback.
- **Treating an unrecorded image a retention set names as not hoster's**: follows from "kept"
  needing a record, but Prune would then remove a rollback image pulled before the `images`
  table existed.
- **"Prune unused" as its own removal of the listed images**: a second code path for recorded
  images beside GC.
- **No events**, or **events for the daily pass too**: the daily pass is routine; an operator's
  removal is the kind of action the event log records.
- **Sizes read by the resource sampler**, or **on every render**: a background `df` costs disk I/O
  when nobody looks; a `df` on every render makes the page slow.

## Consequences

- hoster now removes images it did not pull, but only when the operator asks, never forced, and
  never one a container uses. An image pulled by hand for later use is lost if the operator
  prunes before using it. The confirmation lists it.
- New `ContainerRuntime` call for disk usage; new event kinds for image removal and prune.
- The System page section and the overview never wait on `df`.
