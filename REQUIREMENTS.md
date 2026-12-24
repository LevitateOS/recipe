# Recipe interface and scope requirements

This is the current implemented interface contract. The [author guide](WRITING_RECIPES.md)
provides executable examples, the [README](README.md) provides operation/recovery,
and the [helper reference](HELPERS_AUDIT.md) owns registered signatures. The
superproject's `docs/ginux-recipe-interfaces.md` records the coordinator/launcher
boundary; its implementation checkpoint records exact tested revisions and gaps.

## Execution ownership

- Every recipe declares `const RECIPE_API = 1;` and a literal `NEEDS`.
  Coordinator discovery, metadata and input staging never evaluate arbitrary
  recipe code or helper code.
- Before anything runs, Recipe reads each recipe's source (and the base it
  extends and the modules it imports) and picks where it runs. If nothing in it
  can call a helper that starts a program or reads the root image, it runs on
  the host as a confined process: files only beneath the run's own directories,
  network only to the `NEEDS.network` endpoints at the addresses Recipe pinned,
  no program helpers, and a seccomp filter that refuses `execve` and new
  processes. Everything else, and anything the analysis cannot read, runs in
  the configured Ginux domain. `--execution auto|ginux|host` selects the rule;
  `recipe info` and the run say which way each recipe went and why. See
  "Execution modes" in the [README](README.md).
- The coordinator selects/verifies the environment image and worker (needed
  only for runs in Ginux), imports explicit inputs, owns destination locking
  and durable records, and publishes named products. Unavailable runtime
  capabilities fail explicitly.
- Recipes own package versions, source URLs/digests, build facts, typed
  input/output declarations, and endpoint authority and limits in `NEEDS`.
  Rust/TOML owns orchestration, path bindings and consumer validation.
- External commands/helpers remain subject to the same assignments and resource
  bounds in either mode. There is no unconfined host execution and no network
  access outside the declared endpoints.
- Recipe never asks an AI and never changes a recipe. A failure is reported;
  what to do about it is the user's.

## Recipe contract

- The format is one: constants and optional functions, specified in
  [the recipe format](docs/recipe-format.md#1-a-recipe-at-a-glance) and taught in
  the [author guide](WRITING_RECIPES.md). No other form is accepted.
- Recipe decides what is done from its own records, never from recipe code; see
  [states](docs/recipe-format.md#62-the-states-of-a-program). An interrupted
  step starts again from its beginning and finished steps keep their results; see
  [interruption and restarting](docs/recipe-format.md#7-interruption-and-restarting).
- Errors and malformed values fail execution. A required step that did not
  produce its result fails clearly.
- Optional `cleanup(reason)` runs at the end of a run and on `recipe cleanup`;
  see [`cleanup(reason)`](docs/recipe-format.md#37-cleanupreason-answer-12).
  Cleanup failures are reported without hiding an existing primary failure.
- Literal modules, dependency declarations and base inheritance are resolved by
  the loader. Dynamic declarations and cycles fail before anything runs.

## Filesystem and products

- Inputs declared as file/directory (optionally `?`) are explicitly bound
  read-only at `/inputs/NAME`. Missing required, undeclared and wrong-kind
  bindings fail preflight. Dependencies receive only their explicit DEP::NAME
  bindings and run under separate declared grants. A host path in a
  define is not an import or filesystem grant.
- The run owns its work folder, `/out` (the selected-target/product tree) and
  scratch space. Recipe code sees them through the engine's constants; see
  [the engine's constants](docs/recipe-format.md#4-the-engines-constants).
- A named `target` input seeds `/out` on fresh state; retained state restores the
  owned target. Compiler-image files cannot satisfy selected-target readiness.
- Input identity includes bytes, modes and links. Confined source links and
  rootfs/target symlink bytes are preserved without following host paths.
  Hardlinks preserve shared owned identity through copy/archive/publication.
- Consumers validate required output names/kinds and use returned publication
  paths, never sibling-path guesses, stale JSON or unrequested host-built
  outputs.
- Publication requires successful managed execution and independent bounded
  archive/path/link validation. Failed/interrupted work cannot replace valid
  earlier publications. Imported inputs and previous generations stay immutable.
- Removal changes owned selected-target files (the producer lifecycle,
  `--no-activate`). Putting a package output into a profile is the CLI's job,
  below.
- After a successful install Recipe deletes the downloads, unpacked sources,
  build material and kept results, unless the user chose `--keep`; see
  [disk rules](docs/recipe-format.md#65-disk-rules).

## Installed software

- A directory output named `package` is activated by `install` and `update`
  after publication, through one atomic profile switch into the selected package
  root: root's `/var/lib/recipe`, a user's `~/.local/share/recipe`, or
  `--package-root`. `remove` works from the receipt, without the recipe or a
  runtime. The store keeps only the active generation: the one a change
  replaces is deleted once the new one is active. `storage` and `history` are
  Recipe's own concept.
- `recipe list --json` carries, for a front end, each recipe's `ABOUT`, `NEEDS`,
  `sha256`, `runs_here`, `not_runnable_reason`, `runs_in` and `account_reason`, and at the top
  `host_libc`. A recipe whose declared C library this system cannot run is
  refused at install, unless `--any-libc` says otherwise. `runs_here` is
  about the computer; that an account cannot use Ginux is `account_reason`.
- With `--approve` only the recipes named there run, dependencies included, each
  with the digest given over every file it is compiled from; otherwise nothing
  starts.
- **System scope** (`--system`, or root without `--package-root`) on an A/B
  system (`recab.immutable` on the kernel command line): the booted root is
  locked and Recipe never writes into, remounts or unlocks it. Changes go into
  the unlocked other root, at the `other_mount` that `recab status --json`
  reports, and are active when that root is booted. If the other root is not
  mounted, Recipe stops and says so.
- Recipe keeps `other-root.json` in its package root (`/var/lib/recipe`) to know
  what it wrote there. `recab copy` overwrites the other root; before any
  system-scope command Recipe finds the changes neither root holds and writes
  exactly that system part again, never the whole install and never "for me"
  software. Until it has, that part is reported as not done. `updates` and
  `history` never write: they take a waiting part as there. A wiped change
  whose `written_at` is not later than `discarded_before` in recab's
  `/var/lib/recab/base.json` was dropped on purpose: it is forgotten, with one
  line. Without that file or field every wiped change is written again.
- Before `install`, `update` or `remove` reads the other root, Recipe runs `recab
  other-prepare --json`, which makes that root a copy of the running system when
  it is only behind it, and shows its note. Everything is read after it. A stop is
  passed on to recab; after a stop or a failure there the change is not begun.
  Reports never run it, nor does a change whose every name the running system
  cannot resolve. `apply-release` does not: `recab update`, which runs it, has made
  the copy, and an interrupted release is finished in the root as it is.
- When `unfinished` in `recab status --json` is `recipe`, a change first
  finishes or undoes the cut-off one, between `recab other-check` and `recab
  other-written` (also when no journal is left), and only then comes to
  `recab other-prepare` and the pause. The root's effects that this owes stay
  marked in that root also when the command ends at the pause.
- When nothing was copied and the other root lacks changes of the running one,
  `--system install`, `update` and `remove` (also the implicit system route)
  pause: `relation` in `recab status --json` is `behind` with `copy_when.mode`
  `days`, or `both`, or `unknown` with an entry of the booted root in `changes`.
  There is no pause when `recab other-prepare` copied, while the booted root is
  not the boot default, or while `unfinished` is set (recab's own rules answer).
  Recipe looks before it takes any lock, and again under the locks right after
  `recab other-prepare`, before anything is settled or written for this change.
  A pause that `recab status` would call for with `by_hand_checked` not true is
  decided by the `status` of `recab changes --json` instead: at the first look
  under recab's lock, held for that check only, and under the locks before
  `recab other-prepare` when nothing was consented to. One line on stderr says
  so. When the check fails, the status read before decides; a stop ends the
  command. `--without-copy` runs no check. It
  says what differs (from recab's `changes`; at most ten entries a list) and the
  ways on: `recab copy` (behind), `recab combine` (both), `recab changes` and
  `recab copy --discard-changes` (unknown), or `--without-copy`. At the first
  look on a terminal (no `--json`, `--machine-events`, `--json-output` or
  `--stop-on-stdin-close`) it asks `Go on without the copy? [y/N]`; else, on any
  other answer, and at the second look without consent, nothing changes and the
  exit is 21. recab's note is not shown beside the pause. The failure, with
  `--json` in the answer's `failure` and with `--machine-events` in the last
  `failed` event, has `kind` and `class` `other_root_behind`, `code` 21,
  `message` and `other_root_behind`: `other_root`, `running_root`, `relation`,
  `by_hand_checked`, `missing` and `only_other` (recab's change entries of the
  running and the other root), `copy` (`recab copy` or null), `combine`
  (`recab combine` or null), `go_on`. `--without-copy` goes on, with what
  differs as a warning; it never stops the copy of a root that is only behind in
  mode `before-change`; with one root or `--root` it does nothing; for software
  of one user it is an error. `apply-release`, `replay`, `recover`,
  `repair-modes`, `record-base` and every report are exempt.
- Before a change is written into the other root, the recipes it was made from
  are kept by digest in `system-kept/` in the package root, each with every file it
  and what it needs are compiled from, and the options it ran with. A kept recipe
  stays while the receipt of either root or a waiting change names its digest, and
  all stay while recab has a plan in `/var/lib/recab/combine`.
- `recipe replay --receipt FILE --plan FILE` (run by `recab combine`, not in the
  help) puts the other root's own changes back after a copy: it installs exactly
  the recipe digests the receipt records, removes, forgets what waits for the
  dropped names, and brings `other-root.json` up to date. A recorded recipe that is no
  longer here is a failure that names the program; no other version takes its
  place. It exits 0 only when all is in, and running it again after a cut-off
  finishes it.
- The receipt is true on every road out of a change, failed or stopped; every
  system change a root holds is in the history (`system-history.jsonl`), once,
  and its effects, where it has any, ran or are owed
  (`usr/lib/recipe/effects-due`), also when the command was killed; and
  `installed`, `updates` and `history` read the system's records for anyone who
  asks, never a person's store.
- A set-user-ID or set-group-ID bit an administrator takes away is not given back:
  those Recipe up to 0.2.0 lost are repaired once for each root, which then holds
  `usr/lib/recipe/modes-checked`. No image or base archive holds that mark.
- A stop (a signal, `--stop-on-stdin-close`) ends a system change before
  anything of the running recipe is in the root, or after all of it is.
- On that route, with `shared` in `/run/recab/settings`, owners resolve to the
  ids of the running `/etc`, and every account a change adds is written to the
  running `/etc` (at apply time, under `/etc/.pwd.lock` and then all four
  `FILE+` files created exclusively in the order group, gshadow, passwd,
  shadow, which BusyBox honours instead of `.pwd.lock`; a `FILE+` that stays
  for 3 seconds is refused with the ones made removed; the ids are checked
  again after both locks) and
  to the other root's own account files, with the same name and an id free in
  both. Otherwise only the other root's own files get it, and Recipe says so.
  Known risk: BusyBox reads the old file before it takes `FILE+`, so a BusyBox
  `passwd` that read it just before Recipe's rename writes back its copy
  without Recipe's new line; the next system change adds the account again.
- Lock order on that route: `/run/lock/recab.lock` (inherited through
  `RECAB_LOCK_FD`, or taken, waiting for recab), then Recipe's change lock,
  then `recab changes` when a check is due and `recab other-prepare`, which both
  get recab's lock.
  Reports take neither by waiting and skip settling when one is busy. Writes
  into the other root are bracketed by `recab other-check` and `recab
  other-written` (also after a failed write), both given the lock. recab's
  refusal by the write rule (exit 21, the running root is not the boot default
  yet) stops a change with recab's text and exit 21; a report skips settling,
  prints that the running root is not the boot default yet, and still reports.
- Without `recab.immutable` the system has one root and no recab: `--system`
  means root's own package root and Recipe does not look for an other root.
- `recipe --system check-libraries [--json]` reads, for every installed package
  but `base`, `system-effects` and `previous-kernel`, each 64-bit ELF file it
  installed and lists the `DT_NEEDED` names that resolve nowhere in the root
  (the file's `RUNPATH`/`RPATH` with `$ORIGIN`, the file's own folder, the
  package's folders that hold a file of that name, `etc/ld.so.conf` and its
  includes, `etc/ld-musl-<arch>.path`, then `lib64`, `usr/lib64`, `lib`,
  `usr/lib`, `usr/local/lib`; every path followed inside the root). Of each
  file it reads only the ELF header, program headers, dynamic section and
  string table, runs nothing, takes no lock and exits 0 whatever it finds.
  `--json` prints `{"schema_version": 1, "broken": [{"package", "file",
  "missing", "way_forward"}]}`; the way forward is `recipe --system remove NAME
  && recipe --system install NAME`, or for a release group (its recipe is in
  the base's release recipes) "the next release fixes this; reinstalling the
  same pins changes nothing", or while that group waits for its release to be
  finished, "this system's release is only partly installed; updating the
  system again finishes it". `recupdate after-update` runs it once per release
  at boot and writes `/var/lib/recupdate/after-update.json`. `installed` (plain
  and A/B) never runs the check: it shows that file's findings when they are
  for the installed serial (`broken_libraries` in JSON, `null` otherwise).

- `apply-release` takes a serial higher than the root's, and the root's own only
  while that release is not complete in the root or with `--reinstall`. Complete
  means: no package installed from a release's recipe (`release-recipes`,
  `system-recipes`, the installer's `default-set/recipes`) whose recipe the
  root's release carries with another content, no caches due, and on a running
  root no `apply-release.json` of that serial. `recipe --system release-state
  [--json]` prints it (`{"schema_version": 1, "root", "os", "version", "serial",
  "unfinished": [NAME...], "complete": BOOL, "apps": {NAME: VERSION}}`), reads only
  and exits 0.
- A signed app update that recupdate keeps for the root's serial
  (`/var/lib/recupdate/app-updates/SERIAL/`) replaces the release's recipe of a name
  in Recipe's own list (`firefox`), and of no other name but the system's tools (below). It is used only when the
  folder, its parents and its files are root's alone, are no links and match the
  recorded SHA-256. What it needs comes from the release. Kept or installed, it never
  makes a release incomplete; the same release applied again leaves it, a newer one
  replaces it.
- The system's tools (`TOOLS` in `src/sources.rs`) are files of the base, and the release has
  no recipe of them. A signed update of one for the serial of the root moves exactly the tool's
  programs from the base's record to a package of its own; it is refused when it lacks one of
  them, brings another path (but `usr/share/licenses/NAME/`), or is for another serial. A recipe
  with a tool's name from anywhere else is refused as any that meets a file of the base. The
  package is not removed. A base of another release takes the programs back into its record and
  the package ends; the base of the same release leaves them. `release-state` gives a tool
  still in the base the version `0`.
- A release carries its group recipes in `usr/lib/recipe/system-recipes/` and an
  empty `usr/lib/recipe/release-recipes/`: the Recipe of release 1.0 looks there
  and leaves every group as it is. While a base record has that empty folder and
  packages wait, the base is written again before them, and any other change of
  such a package is refused with the way forward. A file of the new base that a
  package updated by the same apply owns with other contents becomes the base's.

## Record schemas

- Every record Recipe keeps with a schema number is read through
  `src/schema.rs`: the system receipt (`usr/lib/recipe/system.json`, schema 2
  since 1.0), the user store receipt (schema 1; this release also reads 2),
  the A/B record (`other-root.json`, schema 1), the apply-release record
  (`apply-release.json`, schema 1) and the change journal
  (`usr/lib/recipe/change.json`, schema 1; readable by everyone, so it holds
  no account file's text).
- An older record, down to the schema of the oldest supported release, is
  migrated on read by pure JSON steps from N to N+1, then read strictly
  (unknown fields are refused). A record older than that gives the reinstall
  message. A record newer than this Recipe reads is refused with the facts and
  the way forward (on A/B: boot the root that wrote it, or `recab copy`;
  elsewhere: `recupdate apply`), never with the reinstall message.
- A read never rewrites a record. A record is written back only when a change
  writes it anyway, in the schema it was found in, or in the current schema
  when it was migrated from an older one.
- **Schema-bump rule.** A commit that bumps a record's schema adds, in the same
  commit, the migration, a fixture of the old schema (real records, such as
  `tests/fixtures/receipts/levitate-1.0.json` and `acorn-1.0.json` from the
  published 1.0 images) and an e2e case that reads it
  (`tests/e2e/receipt_migration.rs`, `packages_links.rs`).
- **Two-release rule.** A bump from N to N+1 ships in two releases. Release K
  carries the full N+1 model: it reads N and N+1 and writes every record back
  in the schema it found (N stays N, N+1 stays N+1), so it needs no
  down-conversion and refuses nothing. Release K+1 writes N+1 for every record
  it changes. The rule holds for the system receipt and for every record under
  `/var` or `$HOME`: recab shares `/var` and `/home` between the two roots, so
  after a fallback boot the older root's Recipe reads what the newer one wrote.
  A person who skips release K and falls back from K+1 to 1.0 meets 1.0's own
  message; the release notes of K+1 say so and give `recab copy` as the way
  forward.

## Acquisition

- Payload downloads require recipe-owned full SHA256 pins and checked staging
  before replacement. Resume validates range/response identity. Failed/truncated
  or wrong-digest responses preserve valid previous destinations.
- A pinned download is taken from the offline cache, then the pinned URL, then
  the mirrors (`RECIPE_MIRRORS`, at most 2; by default the LevitateOS mirror,
  `<base>/sha256-<hh>/<hex>`), in that order. A mirror is tried only after a
  failure that means the file moved; its bytes are checked against the pin, so
  a mirror adds no trust. Mirror endpoints are Recipe's own, outside
  `NEEDS.network` and its 8 endpoints, used only by a recipe with a network
  need, and part of no saved-state identity. In a host run the worker's
  network rule lets only the mirror download path reach them. A Ginux run's
  shared network admits any address on a granted port, so a Ginux run uses a
  mirror only when every port it needs is one `NEEDS.network` already
  declares; the mirror never opens a port for recipe code.
- Git acquisition uses an exact destination and full 40/64-hex commit, validating
  the origin and resulting tree. Imported local repositories remain explicit.
- Network access is off unless NEEDS declares bounded outbound TCP endpoints;
  callers can only narrow that set and the declared limits. Explicit ceilings
  apply to all dependencies via numeric minima and endpoint intersections.
  Hostnames are resolved/pinned before launch; redirects require grants too.
  Domain clients share accounting/readiness/revocation. Endpoint grants do not
  isolate virtual hosts on the same allowed IP and port.
- Extraction/conversion failures propagate. A registered helper is not evidence
  that every external archive/binary is supported by the selected environment.

## Recovery and diagnostics

- Destination locking covers competing recipe/input versions. A kept download or
  result counts only while its record and archive match and are durable; an
  interrupted step keeps nothing and starts again.
- Changed recipe/input/image/worker identity starts fresh state. A corrupt current
  record/snapshot fails before startup rather than silently pretending a fresh
  installation. An explicit new state directory starts fresh recovery state.
- State retention protects current/recoverable generations under existing locks.
  Diagnostic/scratch leases protect active invocations. Pruning recognizes only
  owned layouts and never treats published products as expendable snapshots.
- Diagnostics and machine outcomes survive invocation scratch cleanup and are
  bounded. Human logs are never parsed as success results; the worker's result is
  a file the coordinator reads as untrusted input and that must name the run. Retained declaration/
  contract receipts and bounded audit observations support explanation; missing
  observations stay unknown. Complete endpoint summaries support unused-grant
  warnings without affecting authorization.
- Cancellation and execution/transport deadlines terminate descendants, preserve
  nothing of the interrupted step and never publish failed work. Silent
  execution is distinct from a worker output line that stalls half written.

## Metadata

- Metadata comes from the loader's declared/merged AST without running recipe
  code. Literal inherited facts are reported, dynamic facts are unavailable, and
  malformed declarations fail clearly.

## Evidence boundary

Focused real CLI, managed producer/consumer and runtime checks establish the
observed behavior for their actual revisions, image and inputs. Compilation,
fixture downloads and prepared-kernel checks do not establish kernel production,
full distro/VM readiness or arbitrary Linux compatibility. The authoritative
implementation checkpoint keeps outstanding production/runtime work explicit.
