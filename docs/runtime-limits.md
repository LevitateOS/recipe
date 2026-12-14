# Supported execution boundaries

Status: written 2026-11-23 for the public-lifecycle cutover
([migration plan](ginux-public-lifecycle-migration.md), section 6; design
[ginux-cutover-design.md](ginux-cutover-design.md)). Nothing here has been run
yet: the statements about what Ginux enforces are read from its documentation
and code, and the verification pass will confirm or correct them.

Recipe runs a recipe that starts programs as an instance of upstream-shaped
Ginux, through its public lifecycle (`create`, `inject`, `start --wait`,
`status`, `extract`, `delete`), with the native configured runtime and contract
catalog 2. The target is Linux x86-64; macOS and other targets are outside this
release. A catalog permission is a ceiling: it does not implement every Linux
syscall variant, flag or backend. The selected Ginux source's
`docs/configurable-contract.md` owns the precise supported flags, errors and
edge behaviour; this page lists what Recipe depends on and what it gave up.

## What was given up (accepted regressions)

The retired downstream `ginux launch` had owned storage and a mediated network.
The public lifecycle has neither. These are the owner's accepted trade for
running on Ginux's public workflow, and they are real:

- **Storage inside a run is capped by the fork's helper, not by upstream
  Ginux.** Fixed in the fork's working tree (design 09, REC-20 and REC-14),
  not yet run on a host. The helper gives each instance an overlay root: the
  image's prepared base, shared and read-only, under a writable layer on the
  instance's own sparse ext4 image (`work.img`), loop-mounted `nosuid`. Its
  size is `NEEDS.work_max_bytes`, or `--work-max-bytes`, default 16 GiB
  (256 MiB to 1 TiB). A run that writes more gets "no space left on device"
  inside its own work space, never on the state root's file system, and
  Recipe reports it in the `storage` category: "the run's work space (16 GiB)
  is full. Raise NEEDS.work_max_bytes in the recipe, or run again with
  --work-max-bytes 32G." A layer that runs out of inodes counts as full too
  (the message then says it has no free inodes left). When the free space
  clamped the work image below its cap (see below), the message says so and
  asks to free space on the disk that holds Ginux's state instead, since a
  larger cap would not help. Before it creates a work image the helper checks it
  fits beside the work images of the runs already going (free space less
  1 GiB); when it does not, the run is refused with the free space and the way
  forward (wait, free space, or `--work-overcommit`), and when only part of
  the cap fits (at least 256 MiB) the work image is made smaller with a
  one-line notice. **Fallback:** on a host without overlay or loop-device
  support the helper prints `storage is not capped on this host: overlay
  mounts are not available (REASON)`, Recipe passes that line on once, and
  the run's root is a full expanded copy with no storage limit, as before:
  the bounds below are then all there is. The cap's default of 16 GiB waits
  for the D2 measurement (the largest work tree of the catalog's builds).
  What else holds: the archive taken out of the instance
  (`ginux extract --max-bytes/--max-members`) is bounded by the recipe's
  `NEEDS.storage_max_bytes` and `storage_max_objects`, and an output over them
  fails the run with the storage message **after the fact**; and Recipe's own
  free-space watchdog (not Ginux's) cancels a run (category `storage`, "the
  host disk is nearly full") when the free space of the state root's file
  system drops below `max(2 GiB, 5 %)`. The watchdog bounds the damage, not
  the write, and it runs in the Recipe client: a caller of the guard that does
  not go through Recipe is not held to it.
- **Network grants are per port.** The instance shares the host network
  (`[network] backend = "shared"`) and the contract lists `tcp:PORT` for each
  distinct port of the pinned endpoints. A program a recipe starts (`git`,
  `curl`, a build system) can connect to **any address on a granted port**, with
  **no cap on connections or bytes**, and can see the host's network. What
  still holds: with no grant the instance has no network at all
  (`backend = "none"`); Recipe's own HTTP client in the worker (`download`,
  `download_exact` and the other fetches) reaches only the declared `HOST:PORT`
  at the pinned addresses, follows redirects only to declared endpoints, and
  counts every body against `NEEDS.network_max_bytes`; and `network_usage` in a
  result is what the worker counted, so a program's connections are
  `unobserved`, never labeled unused. The refused-connection report
  (`refused` in `--machine-events`) is gone: the native audit lines do not
  name the address. There is no UDP, listener or proxy.
- **Live system roots are copied, not bound.** `--system` and a root's effects
  recipe get their roots as copies of the folders they need (no read-only
  bind). That costs the size of those folders in time per run, and several
  times that size in disk while it runs, and loses no safety. A root's effects
  recipe gets its root without the large folders no cache is made from, and does
  not run for a change of Recipe's profile alone (README, "Root effects").
- **The offline cache reaches a run only by declared pin.** Recipe injects the
  cache payloads of the `download` pins the recipe declares; a download whose
  digest the recipe computes at run time does not find the cache (relevant to
  offline OS builds).
- **Inputs and outputs have no hard links.** They travel as tars of directories,
  regular files and symlinks, so a file linked twice arrives as two files, and a
  FIFO, socket or device left in `/work` or `/out` fails the run at extraction.
- **No privileges without an administrator.** Every privileged step is the
  Ginux helper run as root behind Recipe's guard through `sudo`; see
  "Privileges" below.
- **Per-run cost.** With overlay roots the image is expanded and re-owned once
  per image (the prepared base); each run creates and formats a sparse work
  image and mounts it, then copies inputs in and outputs out
  (`RECIPE_TIMING=1` prints how long `ginux import` and `ginux delete` took).
  In the fallback, on a file system without reflinks every run expands the
  whole image (about 1.3 GB) and re-owns it. Whether this is acceptable for OS
  builds is to be measured in verification.
- **Seven operations of the old catalog are not in catalog 2:** `lstat`,
  `readv`, `pipe`, `nanosleep`, `sendfile`, `link` and `rt_sigpending` were added
  by the downstream catalog 1002. Whether the native path refuses them for
  programs that need them is unverified (risk R2 of the design).

## Boundaries that Recipe states

| Surface | Boundary |
| --- | --- |
| Memory | `NEEDS.memory_mib` becomes the instance's per-process address-space bound (`[resources] memory_mib`); it is not a combined process-tree RSS or host budget. |
| CPU | Requested jobs (`[resources] vcpus`) select real CPUs by affinity. This is not virtual topology, CPU-time or usage accounting. The per-instance deadline (`NEEDS.timeout_secs`) is separate and enforced by Recipe, which signals the run's process group. |
| Identity | The workload runs as virtual uid/gid 1000 (`[access]`); on the host the root-launched workload drops to uid 65534. Programs that look at uid 0 or at the host's accounts see Ginux's view, not Linux's. |
| Files | Explicit inputs are copies injected into `/inputs` with `inject --seal`: after the injection, which runs as the workload's host identity (uid 65534), the image tool, as root, gives `/inputs` and everything in it to `0:0` with no write bits (files keep their owner's read and execute bits for everyone, so `0644` becomes `0444` and `0755` becomes `0555`). What the seal guarantees is about the things inside `/inputs`: the workload cannot write, `chmod`, rename or remove any file or folder in it, through any path that reaches them, `/proc/self/fd` included; the kernel refuses it (EACCES or EPERM). `[contract.filesystem] deny = ["/inputs"]` stays as a second layer: the native runtime refuses, with EPERM, the calls whose path lies under `/inputs` (write opens, creation, rename, link, unlink and mode changes), by a check of the path strings it reads at each call, not a kernel barrier. What the seal does not cover: the instance root `/` is owned by uid 65534, the workload's own identity, so the seal alone does not stop it from moving `/inputs` as a whole aside and putting another folder at that path (the path deny refuses that rename; the sealed files keep their content wherever they are). `/etc/hosts` is always present (`localhost` and the pinned names) and the image must not contain it. Archive modification times use whole seconds. Target UID/GID, modes, links and capabilities/xattrs use the separate validated [target metadata contract](target-metadata.md). |
| Network | See above. The coordinator resolves declared hostnames once into a bounded hostname map and numeric TCP endpoints; the granted ports are derived from them. Authority covers a port, not DNS names, TLS/HTTP identities or URL paths. Redirect destinations also need declarations. |
| Publication | Consumers require a clean `exited` outcome from `ginux status`, a successful worker result inside the extracted `/work`, and a validated archive. A final path's existence alone is insufficient. Published generations retain coordinator ownership and private directory permissions. |

Explicit contract denial precedes effects. The selected image must contain each
actual tool and its libraries. A helper's registration or a tool's
`--help`/`--version` does not establish that the full consumer works. Recipe
activates user-package publications in an owned profile; recab owns OS image
and A/B activation. Package helpers do not add a general package solver or
global ownership database. The installer UI's PTYs run on the libvirt guest's
Linux kernel; their acceptance does not establish general PTY support inside
Ginux recipe workloads.

## Privileges

Every privileged verb of the public lifecycle is the Ginux helper run as root,
and the only program `sudo` runs is Recipe's guard:
`sudo /usr/libexec/recipe/recipe-ginux-guard --protocol 1 --state-root S --run-root R VERB`.
The guard runs `/usr/libexec/ginux/ginux-helper`; `import-image` is not among
the verbs it allows (see below). There is no ordinary-user path: the user-namespace launch, the
`kernel.apparmor_restrict_unprivileged_userns` workaround and the AppArmor
profile `recipe runtime stage --apparmor` wrote are gone.

| Who | What they need |
| --- | --- |
| Root (OS builder, CI, `sudo recipe …`) | Nothing but a `sudo` binary on the host. |
| An administrator | The sudoers rule `recipe runtime stage --sudoers GROUP` writes (`/etc/sudoers.d/recipe-ginux`, 0440): members of `%GROUP` (`%wheel` on Fedora, Rocky, LevitateOS and AcornOS; `%sudo` on Ubuntu) run the guard without a password, pinned to `--state-root /var/lib/recipe/ginux --run-root /run/recipe/ginux`. The rule names the guard, never the helper. |
| Anyone else | Cannot run a recipe in Ginux. Recipe stops and says to run as root or ask an administrator to install the rule. Recipes that start no program still run on the host. |

The guard, helper, runtime, image tool and allocator must be root-owned files
that nobody else can write (`/usr/libexec/recipe/`, `/usr/libexec/ginux/`,
`/usr/lib64/ginux/`): a user-writable copy reached through the passwordless rule
would be a root escalation. The state root is shared by all users and created as
root by the helper on first use; the compiler image is imported once per host.

What the guard does. It is root-owned and takes the same arguments as the helper
(`--protocol 1`, the two fixed roots, a verb). It allows only Recipe's verbs
(`import`, `inject`, `start`, `status`, `stop`, `delete`, `extract`), only on
instances named `recipe-<uid>-*` where `<uid>` is the uid sudo records for the
caller (`SUDO_UID`/`SUDO_GID` are the only source of the caller; uid 0 may use
any uid's names), and clears the environment before it runs the helper. It
reads the instance config Recipe imports with the caller's identity and
re-renders it from validated fields (the worker as `init`, no port forwards, no
hooks, no keys it does not know, an image reference with `@sha256:`, `[access]`
the unprivileged identity, never uid 0). For a caller other than root the
image's exact reference must be listed in the root-owned allowlist
`/usr/libexec/recipe/runtime-images`, which `recipe runtime stage`,
`sudo recipe runtime fetch` and the installer write; the helper applies an image
as root, so only images root installed may be named. `import-image` is not
available through the guard: images are imported as root by
`sudo recipe runtime fetch`, which the installer runs, and a run by anyone
else without an imported image stops and says to run `sudo recipe runtime
fetch`. `prepare-root`, `run-runtime` and every verb the guard does not list,
and every other instance name, are refused before anything is touched (exit
64; a refused config exits 65). `recipe-ginux-guard --check-config FILE` runs the
config check alone, without root. Instance directories are root-private (0700),
the helper streams the console to the caller with `start --wait
--stream-console --full-audit`, and after every run, whatever its outcome, it
appends the audit log (its last 16 MiB) to standard error, which Recipe keeps
as the invocation's supervisor log within the same 16 MiB bound. A user cannot read another user's instance files
through the host file system (instance directories are root-private); the
workloads are another matter, see the third item below.

### What a shared host still exposes

This is the remaining exposure; it is stated here, not hidden. The guard is not
a guarantee that the passwordless path is harmless to the host.

- **Image unpacking as root (R13, R14): fixed in the fork's working tree, not
  yet run.** R13 (the whiteout symlink traversal in `ginux-oci`
  `apply_whiteout` and `remove_path`, where a symlink `h -> /` plus a whiteout
  for `h/...` deleted `/`) and R14 (the helper's shell `prepare_root`, which
  followed symlinks inside the image) are fixed in the fork: a whiteout refuses
  a symbolic link in any parent component (`safe_whiteout_dir`) and removes a
  link without following it, and the root preparation is
  now `ginux-image prepare-root`, a descriptor walk that refuses a link where a
  directory is needed (exit 65) and never follows one. The scripts
  `tools/ginux/scripts/test-prepare-root-symlinks.sh` and
  `test-overlay-root.sh` check it as root; neither has been run yet. Upstream
  still has both bugs; the prepare-root change is to be offered upstream. The
  guard's allowlist still keeps untrusted images away from the passwordless
  path.
- **Every user's workload is the same host uid (R15). Deferred.** Workloads
  run as host uid 65534 whoever started them; a uid per instance needs Ginux
  to allocate host uids, which is an upstream question, not a Recipe change. Workloads of different users can signal each
  other's `inject-tree`/`export-tree` processes (which stalls the instance
  lock), and a workload that defeats Ginux's mediation could reach other users'
  running workloads.
- **No per-user caps. Deferred.** There are no per-uid instance or cache
  caps. Each run's disk use is capped by its work image (above), and the guard
  re-renders `work_max_bytes` within 256 MiB to 1 TiB, so a member who calls
  the guard directly is held to that per run; but a member can start many
  runs, each with `--work-overcommit`, and so still fill the shared disk.
  The extract bounds are Recipe's, on the client side.
- **A passwordless sandbox for every group member.** Any member of the rule's
  group can create, start and delete Recipe-shaped instances from trusted
  images as root-launched, uid-65534 workloads without a password, including
  the network grants Recipe's contract allows (any address on a granted port;
  see "Network" above; per-host grants are deferred to Ginux, and
  `recipe info` and the install confirmation say which ports a recipe's
  programs can reach). A recipe the member writes can run any program in the
  image.
- **Kernel and runtime attack surface.** The workload runs under Ginux's native
  runtime, not in a virtual machine. A flaw in the runtime, the helper or the
  kernel it uses is reachable by every member of the group.
- **Shared state root.** The image cache, prepared bases and pristine roots
  under `/var/lib/recipe/ginux` are shared by all users and no public verb
  deletes an imported image. The guard runs the helper's `prune --keep` before
  each import, which removes the prepared trees of images no longer in the
  allowlist when no instance uses them.
- **Leftover instances are swept.** The guard records each instance's owner
  (the Recipe process, by pid and start time); the helper deletes an instance
  whose owner is gone before its next verb, so a killed Recipe does not leave
  a mounted work image behind. After a reboot nothing is mounted; such an
  instance is refused by `start` and removed by `delete`.
- **Names and timing are visible.** Instance names carry the uid and the pid of
  the recipe process and the state root lists them; an instance's existence,
  not its files or console output, is visible to other users.
- **The guard and the helper are trusted code.** Their correctness is what the
  boundary rests on; the guard is small and has no unit tests, only the e2e
  cases in `tests/e2e/guard.rs`. It had independent review rounds on
  2026-11-23 (see the migration plan, section 6), none by anyone outside this
  project. Not yet run on a shared host.
- **The administrators' group is trusted anyway.** On a computer where the
  group (`wheel`, `sudo`) may become root, the rule adds a smaller capability to
  people who already have a larger one; the exposure matters where the group is
  wider than the people trusted with root.

Supported hosts: Rocky/RHEL 10 (Ginux's own RPM), Fedora 44 and Ubuntu 24.04
(Recipe's standalone release, which installs the five Ginux files and the rule
as root), LevitateOS (the rule is part of the image) and AcornOS (the helper
needs GNU coreutils, util-linux `script`/`flock`, gawk, procps and `sudo` in the
image, which sits badly with "small and strict": open, risk R4). SELinux
enforcement on Fedora (the helper runs as `unconfined_t` through sudo) and
`sudo`'s `use_pty` with binary stdin/stdout for `inject` and `extract` (and
root's `import-image`) are untested. Not yet run on Fedora 44 or Ubuntu 24.04 at all.

## Hostname budget

Hostname resolution has an eight-endpoint total budget. Explicit numeric grants
are retained first. Sorted hostname grants each receive at least one address;
remaining slots are distributed round-robin in numeric address order (IPv4
before IPv6). The selected subset is identical in the contract's granted ports,
the injected `/etc/hosts` and the invocation's `authority.json` receipt
(`pinned_endpoints` and `host_endpoints`). Selection warns when addresses are
omitted; DNS answer order does not affect it. If explicit grants or one address
per hostname cannot fit, launch fails. Availability of omitted addresses and
runtime DNS refresh are not promised. Ordinary publisher TLS verification is
unchanged.

## Dependencies and disk

A recipe's dependencies run in separate instances with their own authority and
the caller's restrictions. `recipe remove` and `recipe cleanup` act on the named
program only: they never install a dependency and never run a dependency's
`cleanup` function. `recipe state` is Recipe's own record and starts no
recipe code, so it needs no dependency products. Use an explicit `install` to
prepare unavailable dependency products.

Everything a run keeps on disk after it (downloads, unpacked sources, the work
folder, a result not installed) is deleted after a successful install unless the
keep option is on; see [recipe-format.md](recipe-format.md), section 6.5. While
it runs, the work folder is the instance's own and bounded by its work image
(`NEEDS.work_max_bytes`, above), except on a host where the helper falls back
to an uncapped root. The
imported compiler image and base roots live in the root-owned state root and are
not freed by `recipe runtime remove` or `recipe remove`: no public Ginux verb
deletes an image (risk R10 of the design), so `recipe runtime status` reports
them, with the prepared bases (`cache/prepared`) and pristine roots
(`cache/roots`) as far as the caller can read them, as `system_bytes`. The
prepared trees of images no longer allowed are pruned before each run; an
administrator removes `/var/lib/recipe/ginux` to reclaim the rest.
