# Recipe manual

Commands, system software, sources, storage, recovery and settings. For what
Recipe is and how to install it, start at the [front page](../README.md).

## One engine, two consumers

In the LevitateOS workspace, `distro/builder/os-recipes/` holds OS artifact
producers, and the top-level `recipes/` directory holds the shipped user
recipes, a starting set. The builder selects its own collection
with `--recipes-path DIR` and `--no-activate`; normal CLI lookup uses an explicitly selected
collection, or the user's XDG recipe directory and then the sources, of which the
image ships the official one in `/usr/share/recipe/sources`. A recipe file can
also be installed directly by path, and a folder of your own recipes is a source
too. Both use this engine, the same recipe format (API 1, see
`WRITING_RECIPES.md`) and the same Ginux execution rules. Directory placement expresses ownership, not a new recipe type
or permission boundary. This repository's `examples/` and `tests/` are engine
examples and fixtures, not shipped application recipes.

The OS builder assembles published products into images; `recab` owns the two
roots of an A/B system (see "System software on A/B installations"). Apps bundled in a desktop image belong to that
OS lifecycle. For user software, the CLI activates a directory output named
`package` after managed execution and publication succeed. `--no-activate` keeps
product-only behavior (the builder's route, with the same disk rules; the builder
passes `--keep` where it wants material kept). `list` lists recipe declarations; `installed` lists active packages.

## System software on A/B installations

On an A/B system the booted root is locked and the other root is unlocked,
mounted read-write where `recab status --json` reports `other_mount`. System
software goes into the other root, never the booted one; Recipe does not write
into, remount or unlock the booted root. Root's install/update/remove commands
(and `--system`, for any user who may write the other root) do this. It is for
what belongs to the whole computer, such as the firewall, printing or the desktop:

```sh
sudo recipe --system install firewall  # written into the other root
sudo recipe --system installed         # the booted root's software, and the other root's
sudo recipe --system state firewall
sudo recab boot-other                  # start the other root at the next boot, once
sudo reboot
sudo recfirewall state
```

An app for yourself does not take this route. `recipe install ripgrep`, without
root, puts it into your own store (`~/.local/share/recipe`); it works at once, no
root is changed and no restart is needed.

The change is active when the other root is booted. If the other root is not
mounted, the command says so and stops; `recab copy` recreates it. Normal package
outputs install under the other root's `/usr/lib/recipe/profile`, with the
selection recorded in its `/usr/lib/recipe/system.json`. Explicit `system`
directory outputs carry root-relative intended metadata from `target_finalize`.
Dependencies are produced through the existing Recipe graph. Updates and removals
refuse conflicting ownership and administrator edits.

`recipe installed` and `state` say which software is in the running (booted)
root and which is in the other root and becomes active when that root is booted.
`update` resolves the newest recipe it finds in the recipe folder or the sources
first, then falls back to the recipe the package was installed from.

`recipe --system updates` says what `recipe --system update` would change in the
other root, and `recipe --system history` lists the system changes that are in a
root, newest first, each with the root it went into. Both only read: they fetch
and write nothing and wait for no lock (`updates` asks `recab status` where the
other root is). Whoever asks, `installed`, `state`, `updates` and `history`
read the system's own records and sources, under `/var/lib/recipe` (the `/var`
both roots share) or the `--package-root` given, never a person's store: a bare
name is looked for in `recipes` there (or `--recipes-path`), then in the system's
sources, and `local` means that folder, not the recipe folder of whoever asks. The
records are `system-history.jsonl`, one JSON object per package a change wrote
or removed, written as soon as the root holds it, and `system-recipes.json`,
what each installed recipe asked for, by recipe digest. The receipt cannot hold
the latter, because an older Recipe refuses a receipt field it does not know;
software installed before Recipe kept it reports that what a newer recipe asks
for is not known, which is not the same as nothing. Digests no root's receipt
names any more are dropped. These files, the receipt and
the lists of the system's sources (`/var/lib/recipe/indexes`) are readable by
everyone, whatever the umask. A record that cannot be written is a warning and
never fails or undoes the change; a `system-recipes.json` that cannot be
understood is kept as `system-recipes.json.damaged-TIME` and a new one begins.

**The other root is open.** A change goes into it as it is, also when it lacks
changes of the running root: Recipe neither asks nor copies anything first.
Bringing the two together is `recab merge`, at any time. What a root holds is what
its receipt says, and Recipe never writes a change into it again that it has lost.

**A merge keeps the changes.** Recipe keeps the recipes of the changes in the
other root in `/var/lib/recipe/system-kept`, a folder for each by recipe digest,
with all the files the recipe needs. One goes when neither root's receipt names
it, and none while a `recab merge` is unfinished. When the other root has changes
of its own, `recab merge` copies the running system over it and then runs
`recipe replay --receipt FILE --plan FILE --machine-events`. The plan is
`{"schema_version": 1, "put_back": [NAME...], "remove": [NAME...]}` (recab may
also name the programs it gave up, under `drop`; Recipe does nothing about them).
Recipe installs the `put_back` programs from exactly the recipes that receipt (the
other root's from before the copy) names and removes the `remove` ones. A
configuration file that is there already is kept as the person changed it. A
program whose recorded recipe is no longer here fails by name, and no newer
version takes its place. A run that was cut off is run again. `recab copy`
keeps nothing of the other root and runs none of this.

**Accounts.** On A/B, `/etc` is this computer's settings, shared by both roots
(an overlay over the booted root). When `/run/recab/settings` says `shared`,
a change into the other root gives file owners the ids their names have in the
running `/etc`, and an account it adds goes into both places with the same
name and id: the running `/etc` and
the other root's own `etc/` files, so that root also starts without the shared
settings. A new id is free in both. Recipe writes the running `/etc` under the
account lock: first `/etc/.pwd.lock` (which glibc and shadow-utils tools such as
`passwd` and `useradd` honour), then all four `group+`, `gshadow+`, `passwd+`
and `shadow+` files, created exclusively in that order (BusyBox's `passwd` and
`adduser` on AcornOS take only these). If one of them exists for 3 seconds,
Recipe removes the ones it made and stops: another program is changing
accounts, or a crashed one left it. Only then does it read the files, check
again that the ids are still free, and rename each new file over the old one.
One risk remains: BusyBox reads the old file before it takes `FILE+`, so a
BusyBox `passwd` that read it just before Recipe's rename writes back its copy
without Recipe's new line; the next system change adds the account again. At a boot whose settings are `temporary` or
`locked`, accounts go into the other root's own files only, and Recipe says so.

**recab's lock and the marks.** recab and Recipe share `/run/lock/recab.lock`.
A change into the other root (`install`, `update`, `remove`, `apply-release`)
takes it first, then Recipe's change lock, and waits for a `recab copy` or
`update` that holds it (it prints that command's line). `recab update` passes
its lock to the Recipe it runs (`RECAB_LOCK_FD`), and Recipe passes it to the
`recab` commands it runs. `installed` and `state` only read and take neither
lock. Before the first write into the other root Recipe runs `recab other-check`
(what it prints is shown), and after the last, also after a failed write,
`recab other-written`, so recab knows the root changed. Both only record. When
recab refuses (exit 21: it cannot tell which root is which, or will not have the
write), a change stops with recab's text and exits 21 too (of several names, when
every failure is that refusal; the names after the first refused one are not
produced for nothing). A lock another program holds is not a refusal: Recipe
waits for it.

A system without `recab.immutable` on its kernel command line has one root, the
running one, and no recab. `--system` there writes the change into that root with
its receipt (`/usr/lib/recipe/system.json`), with no call to
recab; `system` outputs (a desktop, say) install there like anywhere else. Without
`--system`, root's install there still uses its own package root, `/var/lib/recipe`.

## System software in a root that is not running

`--system --root DIR` writes a system change into DIR and reads `installed`,
`state`, `updates` and `history` from it: an installer's target before the first
boot, or an image tree. It does what a change to the other root does, without
recab; `--root` given the booted root of
an A/B system is refused. Its own records (`system-recipes.json`,
`system-history.jsonl`) go into DIR/var/lib/recipe.

```sh
recipe --system --root /mnt install plasma printing firefox   # one run; each group written once
recipe --system --root /mnt installed
recipe --system --root /mnt updates
recipe --system --root /mnt history
```

**Several recipes, each once.** A system-scope `install` takes any number of
recipes and installs them in order in one run; `update` takes several too, each
on its own. Before producing anything, Recipe
tells the producer what the root already holds; a recipe, or a dependency, that the
root's receipt holds at the same recipe digest and version is not produced or written
again, in the same run and across runs (with or without `--no-persist-state`). The
recipe digest names the recipe's content (the recipe, its pins, the base it extends,
the modules it imports, by their names beside the recipe), not the folder it lies
in: the install medium's copy and a release's copy of the same recipe match. The
JSON lists every package written (`packages`) and every one already there
(`present`). A runtime dependency's `system` output is written into the root, not
staged into its consumer's inputs. (`remove` takes one recipe; an update to what
the root already holds writes nothing.)

**Several updates, each on its own.** `recipe update A B`, `recipe install A B`
and `recipe remove A B` (for one's own store) and
`recipe --system update A B` change each recipe in order; one failure neither
undoes nor stops the others; a name given twice is one recipe. With
`--machine-events` the first `plan` event lists all of them with their steps,
each failure is a `step` event whose status is failed and whose step is the one
that failed, each recipe has its own `done` or `failed`, and the run ends with
one whose recipe is null. The result names every
recipe with its outcome, in one form for all of them and for one name or
several, also when one or all failed; only `remove` of one name answers with its
finished run alone (recipe-format.md, section 8.6):

```json
{"schema_version": 1, "operation": "update",
 "outcomes": [{"recipe": "A", "name": "A", "ok": true, "changed": true, "version": "1.1"},
              {"recipe": "B", "name": "B", "ok": false, "error": "B is not installed in the other root"}]}
```

The command exits nonzero when one failed. `--system` adds what it did to the
root, and one's own update or install of one program its finished run. `update` does not
install: a program the root or the store does not hold is a failure.

**Stopping a system change.** A signal, or the closed standard input with
`--stop-on-stdin-close`, stops `--system install`, `update` and `remove` at the
next safe point: before anything is written into the root the running recipe ends
and nothing of it is written; once its write has begun it is finished, and the
stop takes effect before the next recipe. Recipes that were not finished are in
`outcomes` with `"stopped": true`, and the exit is 143 (130 for Ctrl-C). With
`--machine-events` the part that cannot be stopped is announced:
`{"event":"stoppable","value":false,"part":"Writing A into the other root","seconds":10}`,
and `{"event":"stoppable","value":true}` when it is over.

**A recipe that failed.** The root's receipt says what the root holds after every
failure: state folders under `/var` are made before anything is written, a write
that was cut off is undone or finished before the next recipe, and the next
recipe writes on the receipt as it is then.

**Root effects.** After a successful system change that wrote or removed anything
outside Recipe's profile (`usr/lib/recipe/profile`, where `package` outputs go), if the
root ships `/usr/lib/recipe/effects.rhai`, Recipe runs it once against that root and
writes its
`system` output into the root as the reserved package `system-effects`, replacing that
package's previous files (they are caches other programs regenerate in place, so the
administrator-edit check does not apply to them). That recipe rebuilds whole-root caches (GSettings schemas,
GIO modules, pixbuf loaders, MIME and icon caches, fonts, desktop database, ...),
which package scripts would have rebuilt; the OS provides it. A change of the
profile alone does not run it: no such cache is made from the profile. Its contract:

- it receives the root, read-only, as its input `root`
  (`NEEDS.inputs: #{ root: "directory" }`, as `INPUTS.root`): the real root, where it
  is. Nothing of it is copied, hashed or archived;
- it runs on the host, and it is the one recipe that may start programs there, with
  `exec`, `exec_checked` and `exec_output` and only programs of that root, named by
  their path in it. They are the system's own programs, so Ginux, which is for
  foreign ones, takes no part. The worker and what it starts run under the uid of a
  host run (see "Execution modes"), so files the root keeps from other users
  (`etc/shadow`, host keys) cannot be read; they can open no socket; and they run in
  a mount namespace of their own, in which the root and the running system are
  read-only and only the run's work and output folders are writable;
- where the kernel refuses that namespace (a container without the privilege to
  mount), Recipe says so and runs the programs on the root itself: the uid still
  keeps everything root owns from them, but not a folder everyone may write;
- nothing else gets this right. `--system` asks for it (`--effects-root ROOT`, which
  it passes itself), and Recipe refuses it unless it runs as root and the recipe is
  that root's own `/usr/lib/recipe/effects.rhai`, one file that root owns and nobody
  else may write;
- it returns one `system` output (Recipe finishes the tree), holding only the
  cache files; it has no `deps`; it declares `const RERUN = true;`;
- `system-effects` is in the receipt but not listed by `installed`, cannot be
  removed by itself, and no recipe may take the name;
- its `system` output may be empty (a root with nothing to rebuild): that is a success;
- a failed effects run is reported (JSON `effects: {"status": "failed", "error"}`,
  exit status nonzero, "the system change is written, but rebuilding the root's
  caches ... failed") and does not undo the change. From the moment a change that
  went beyond the profile is written until its effects and library cache have run,
  the root holds `usr/lib/recipe/effects-due`, and its icon caches are dated 1970, so
  that GTK reads the icon folders themselves; the next system change, also one of the
  profile alone and one that has nothing to write itself (the same command again),
  and `recover` run them then. When recab
  refuses the write into the other root then, nothing runs, it all stays due, and the
  exit status is 21 as for a refused change. A stop or a Ctrl-C does not cut them off;
- `--no-effects` puts it off, for a caller that runs it once at the end (an image
  builder installing many groups: install them with `--no-effects`, then run one
  last change without it): the effects stay due. JSON `effects.status` is `done`,
  `none` (no effects recipe), `skipped` (`--no-effects`), `unchanged` (nothing the
  caches are made from was written) or `failed`.

**Library cache.** After every system change (and its effects, if they ran), Recipe
rebuilds the root's glibc library cache
`/etc/ld.so.cache` itself, with or without `--no-effects`, because the cache must be
written inside the root: it runs the root's own `ldconfig` (`usr/sbin` or `usr/bin`,
found inside the root) as `ldconfig -X -i -r ROOT`, which writes the cache and
changes no library links. It runs only for a glibc root (one with
`/usr/lib64/ld-linux-x86-64.so.2`) that has `/etc/ld.so.conf`; a musl root (AcornOS)
is left alone. The cache is the machine's file: no package or base owns it. A failure
is reported like a failed effects run (JSON `effects.library_cache.status` `failed`,
exit status nonzero) and does not undo the change; the next change rebuilds it, as
it runs failed effects again. The
other values are `done`, `none` (not such a root, or no `ldconfig`) and `unchanged`.

**Interrupted changes.** Every system change (`install`, `update`, `remove`,
`apply-release`, and the effects written after them) is written in two phases, with
a journal, `usr/lib/recipe/change.json`, inside the root it writes (beside the
receipt, so it goes with `--root DIR` too). First every new file, link and account
file is staged beside its final path as `.recipe-write-NAME` (a payload file on the
root's filesystem is moved there, any other copied), with its digest checked and
its owner, mode (with the set-user-ID and set-group-ID bits) and attributes set, and the new receipt as `system.json.new`; a path
that becomes a folder is staged as one folder, and so is each state seed under
`/var`; then one flush. Nothing in place has
changed yet. Then the journal says `committing` and the staged files are renamed into
place (a folder that becomes a file is moved aside as `.recipe-old-NAME` first);
only then are the old files, the old folders and the empty folders removed, the
receipt renamed. The journal carries what the command records of the change (the
history, what the recipes asked for) and
is deleted once that is recorded, so a change that was cut off is recorded as any
other, and once. Everyone may read it; of account files it holds digests only. A
power cut or crash leaves the journal:

- cut off while staging, the change is **undone**: "An interrupted system change
  (install firefox) was undone. Nothing of it had been put in place.";
- cut off while committing, it is **finished**: "An interrupted system change
  (install firefox) was finished.";
- when a path holds neither the old nor the new version, nothing more is changed and
  the message names the path and the way forward: `recipe --system recover
  --abandon` deletes the journal and the staged files and keeps the root as it is
  with the old receipt, then the same change again;
- when the receipt is neither the one from before the change nor the one it
  wrote, something else wrote the root since: recovery stops, says so and points
  to `recipe --system recover --abandon`.

A change that recovery leaves written in full (finished, or found already done)
then gets what every change gets: the root's effects recipe (if it went beyond
the profile) and its library cache, also in the install-medium rescue (`recipe --system --root /mnt recover`).

Recovery runs only under the change lock: at the start of every change, and with
`recipe --system [--root DIR] recover [--abandon]`. Only root can open the lock
(`system-producer/change.lock` in the package root); its holder is named in
`change.holder` beside it, for everyone to read (not being able to write that note
is a warning). When a write fails and the repair
that follows at once finishes it, the program counts as installed, with a warning.
`installed` and `state` never
recover: they add one line, "A system change (install firefox) is running." while
that holder lives, else "... was interrupted. Run 'recipe --system
recover' to undo or finish it; the next system change does this too.", or "... may
be running" when the note does not tell: the holder is in another process-number
namespace (a container), or the note could not be written. With `--json` that is a
field `system_change` (`operation`, `state` `running`, `interrupted` or `unknown`,
`root`, `message`).

A change that Recipe up to 0.2.0 began and that is finished now has a journal without
its records: Recipe says that the history has no entry for it, that on an A/B system
`recab copy` undoes it, that missing state under `/var` was not made, and names the
commands that make up for it (`remove NAME`, then `install NAME`).

An install or update also takes files a cut-off change already
put in place without a journal (an older Recipe, or after `--abandon`) as done: a
file that is exactly the incoming version counts as written, for a package the
receipt does not hold yet too, as long as no other package owns the path and it is
not a folder. A folder that becomes a file is refused, with nothing changed, while
it holds a file the change does not remove ("/usr/lib/foo is a folder in this root
and the new version needs a file there, but the folder holds
/usr/lib/foo/local.conf, which no package owns. Move that file away and run the
change again.").

Staging holds the new version of every changed file while the old one is still in
place. Before it starts, Recipe adds up the files it will copy (not those it moves
on the same filesystem), the account files and the receipt, and refuses when that
and a 5% reserve of the filesystem do not fit in its free space: "This change needs
1.6 GiB free on /, and 0.9 GiB is free. Free some space, or run again with
--no-space-check."

Recipe up to 0.2.0 wrote files into a root without their set-user-ID and set-group-ID
bits (it set the owner last, which clears them). The first `install`, `update`, `remove`
or `apply-release` in a root looks through the files of all programs in it, gives
those that are otherwise as the receipt says their bits back, with a line that names
them, and leaves the mark `usr/lib/recipe/modes-checked` in the root (a `recab copy`
copies it). In a root with the mark a missing bit is an administrator's edit like any
other: the file is not touched, and a change that would replace or remove it is
refused. State under `/var` is not repaired. An image's tree gets no mark, and
`record-base` takes one away: the base archive is made from the same tree, and an old
Recipe would write the mark into the root it damages.

`recipe --system --root DIR repair-modes` does only this repair, and marks the root
also when nothing was missing. The initramfs of an installed system runs it (as root,
through `chroot`, with `--root /`) in a root without the mark before it locks that
root: after an update that an old Recipe wrote, `sudo` and `su` do not work and nobody
could start a change. It needs no `/proc`, `/dev`, `/run`, `/var`, network or recab. A
root that has the mark, has no receipt or holds an interrupted change stays as it is;
`recover` repairs the last one when it finishes the change.

A mutable root that no longer boots after a cut-off change is recovered from the
install medium, which carries the same Recipe: boot it, mount the root (at `/mnt`)
and run `recipe --system --root /mnt recover`.

**System releases.** `recipe --system [--root DIR] apply-release FOLDER` applies a
fetched release (`docs/release-engineering.md` in LevitateOS; FOLDER holds
`release.json`, `base.tar.zst`, `recipes.tar.zst`, as `recupdate fetch` leaves them)
to the root a system change would write: the other root on A/B, the running root
without A/B, or DIR. It refuses a release of another `os` than the root's os-release
`ID` or with a lower `serial` than the root's `/usr/lib/levitate/release.json`, and
checks both archives' size and SHA-256 against the manifest before anything changes
(the signature is the caller's). Then:

1. The base tree becomes the reserved receipt entry `base`, through the same engine:
   files only the old base had are removed, changed ones replaced, configuration
   edited under `etc/` kept with the release's version beside it as `NAME.recipe-new`
   (and not even that when the release did not change the file). The machine's own
   files (`etc/fstab`, `crypttab`, `hostname`, `machine-id`, `localtime`, `adjtime`,
   `mtab`, `resolv.conf`, `subuid`, `subgid`, `ld.so.cache` and the account files) are never the
   base's, nor is a staged tree's target metadata (`.recipe-target-metadata.json`,
   bookkeeping like the receipt); an older base entry that recorded one of them
   forgets it and leaves the file as it is. The release's accounts the root lacks are created with the release's ids
   where free (the users made at installation stay); file owners are resolved by
   name. A file no package owns where the release now has one (made by the
   installation) is kept beside under `etc/` and replaced elsewhere. The manifest
   becomes the root's `/usr/lib/levitate/release.json`. On the running root the old
   base's modules of the running kernel stay, as the hidden package
   `previous-kernel` (at most one kernel's; the next apply removes them).
2. Every package the receipt holds that the release has a recipe for
   (`NAME.rhai`) is installed from it; one held from the same recipe is skipped,
   one the release lacks stays and is reported. The new base is in place by then
   (step 1 wrote it, or the root had it), so the recipes are the root's own
   `usr/lib/recipe/system-recipes/` (the same recipes as `recipes.tar.zst`): what
   the receipt records, and the release source of every later command. Only a base
   without release recipes has `recipes.tar.zst` unpacked under
   `/var/lib/recipe/release/SERIAL/` for the apply, removed at its end.
3. The effects run once, and the library cache is rebuilt.

`base` is shown by `installed --json` with `version` and `serial`, not in the human
list; it cannot be installed, updated or removed. A root without `base` was installed
before releases and is refused (install the release from its ISO). Image builders
write `base` as the last step: `recipe --system --root TREE record-base --release
release.json`. Without A/B the step in progress is recorded in
`/var/lib/recipe/apply-release.json`, and running the same command again finishes an
interrupted apply; a step cut off inside its writes is first undone or finished at
file level by the journal (see "Interrupted changes"). With `--json`, step lines
(`{"event":"step","n":2,"of":4,"text":...}`) and `{"event":"failed","error":...}`
precede the result object.

The installed release itself is refused (`--reinstall` applies it again), except
while it is not complete in the root: a package installed from a release's recipe is
still of an earlier release although this one has a changed recipe for it, the root's
caches are due, or an apply was cut off. Then the same command finishes it.
`recipe --system release-state [--json]` says so without changing anything
(`{"schema_version": 1, "root", "os", "version", "serial", "unfinished": [NAME...],
"complete": BOOL}`). A program from a signed update does not count as unfinished, and applying the
installed release again leaves it as it is.

An update from system release 1.0 goes in two such steps. 1.0's own Recipe lost the
set-user-ID bits of what it wrote and takes that for an administrator's edit, so it
would stop at a group with such a file. It looks for the release's group recipes in
`usr/lib/recipe/release-recipes/`, which every release therefore ships empty: it
writes the base and leaves every group as it is, and the next update, run by the
release's own Recipe, installs the groups. The base then holds that empty folder,
which says that 1.0's Recipe wrote it: files a group still owned with other contents
are missing from it, so the base is written once more before the groups, the files go
over to it, and the folder goes. Until then no other change touches a group that
waits: an install, update or removal of one is refused and names the way forward.

After a release, a program installed on top of the base may need a library the
new base no longer has (most of all after a base move, such as AcornOS from one
Alpine branch to the next). `recipe --system check-libraries` lists them: for
every installed package but `base`, each 64-bit ELF file whose `DT_NEEDED`
libraries resolve nowhere in the root (its own `RUNPATH`/`RPATH`, its own folder
and the package's folders that hold a file of that name, the loader paths of
`etc/ld.so.conf` or `etc/ld-musl-<arch>.path`, the default folders). The way
forward of a program's recipe is `recipe --system remove NAME && recipe --system
install NAME`, which builds it again against the root's libraries; of a release
group (its recipe is in the base's release recipes) it is the next release,
because reinstalling the same pins changes nothing, or finishing the installed
release while the group still waits for that. It reads only each file's
ELF headers, dynamic section and string table, and runs nothing; `--json` prints
`{"schema_version": 1, "broken": [...]}`. `recupdate after-update` runs it once
per release at boot and writes `/var/lib/recupdate/after-update.json`;
`installed` shows that file's findings when they are for the installed release
(`broken_libraries` in JSON, `null` without them) and does not run the check.

`RECIPE_TIMING=1` prints how long each stage of a system change and of each host
run takes. A system change's producer outputs are moved, not copied: out of the run
directory into publication, and from publication into the root, when the scratch
pool, the state directory and the root share a filesystem (the installer line
above puts all three on the target); each file's digest is still checked against
the recipe's record before it is moved, and the root is flushed once before its
receipt is written.

The producer runs under `--state-dir`/`--build-dir` (default
`/var/lib/recipe/system-producer` for root) and unpacks in the scratch pool
(`~/.cache/recipe/scratch`). On a live medium whose `/var` and home are in
memory, the installer runs exactly:

```sh
RECIPE_SCRATCH_DIR=/mnt/var/tmp/recipe-install recipe --system --root /mnt \
  --state-dir /mnt/var/tmp/recipe-install/state --build-dir /mnt/var/tmp/recipe-install/build \
  --no-persist-state install <the default set>
rm -rf /mnt/var/tmp/recipe-install
```

so scratch, producer state, logs and published outputs land on the target disk and
nothing is kept (the published outputs are deleted once written anyway).
The offline cache is found at `/usr/share/recipe/cache` on the medium without a
flag (`RECIPE_CACHE_DIR` names another). Nothing else in the environment is needed:
the target root decides what the recipes see of "this system" (below).

**The target decides.** For every system change, the root written into (the
`--root` directory, the other root of an A/B system, or the running root) is
"this system" for the recipe: Recipe hands it to the producer
(`RECIPE_HOST_LIBC_ROOT`), so `HOST_LIBC`, the `ABOUT.libc` check and the
`ABOUT.systems` check use that root's loaders and `etc/os-release`, not those of
the machine Recipe runs on.

Writing into any root (the other root, the running root, or `--root`):

- **Accounts.** File owners in a `system` output are names, resolved against the
  root's `etc/passwd` and `etc/group`. Accounts the change needs are created first,
  from its own `usr/lib/sysusers.d/*.conf` files and the `accounts` its recipe
  declares (`ACCOUNTS`), the way
  the OS builder creates them (a `u!` line's account fully locked, as
  systemd-sysusers makes it); a new account takes neither id 0, which is
  `root`'s, nor an id another account of its kind has; the receipt records them with the package
  (`accounts`), and removing the package keeps them. Ownership is applied when
  Recipe runs as root. Into the running root the new accounts are added as lines
  to the account files as they are when the change is written, under the same
  locks as on A/B (see **Accounts** above), so what `passwd` or `useradd` changed
  meanwhile stays.
- **Edited configuration.** A file under `etc/` changed since it was installed is
  kept and reported: removal leaves it, an update writes the new version beside it
  as `NAME.recipe-new` (JSON: `kept_config`, `new_config_beside`). A file under
  `etc/` that no package owns where one brings its own, such as the edited file of
  a removed program, is kept the same way. Any other
  changed file still refuses the change. A `NAME.recipe-new` still as Recipe wrote
  it goes when its package is removed, or when an update no longer needs it; one
  for a file that is still the edited one stays while the new version is the same.
- **Group membership.** Account lines may be `m USER GROUP` (sysusers.d): USER is
  added to GROUP's member list in `group` and `gshadow` (creating a missing user or
  group as `u USER -` / `g GROUP -`); already a member, nothing changes. The receipt
  records it as `{"kind": "member", "name": USER, "group": GROUP, "id": GID}`.
  When an account joins `wheel`, the administrators' group, Recipe says so.
- **State seeds under `/var`.** Recipe finishes every `system` tree with `var/`
  kept as seeds: each directory, file or link
  there is created in the system's `/var` with its mode and owner only where
  nothing exists; it is never overwritten, never owned by the package and never
  removed (JSON: `var_seeded`). The seeds are part of the change: they appear with
  it, with their owners, and a change that fails or is undone leaves none. A seed below a link (`var/run -> ../run`) is left
  out. On an A/B system the seeds go to the running root's `/var`, the shared
  partition, not into the other root; at install time `/mnt/var` is that partition.
- **Tidiness.** Directories a removal leaves empty are removed; directories the root
  had before the install are never recorded or removed. Each change is flushed with
  one `syncfs` before the receipt is written.

## Offline cache

A read-only directory of pinned payloads, `CACHE/sha256/<hex>`, each named by the
SHA-256 of its bytes: `RECIPE_CACHE_DIR` (absolute; empty turns it off), else
`/usr/share/recipe/cache` when it exists (an install medium carries it).
`download` and `download_exact` take a payload whose pin they find there from it,
with no network; a cached file whose bytes do not match is ignored. Host runs read
it in place; a Ginux run gets copies of the payloads its recipe declares by pin
(a `download` whose digest the recipe names; one it computes at run time does not
find the cache). Both run as an unprivileged identity, so only files everyone may
read are used. The cache is
not an input and changes no saved-state identity. With a cache present, a `NEEDS.network` host that
cannot be resolved is left out with a warning rather than failing the run.

## Mirror

A pinned download (`download`, `download_exact`, every `SOURCES` file and every
pin) is tried in this order: the offline cache, the pinned URL (with the retries
for transient failures), then each mirror. A mirror holds files by content, at
`<base>/sha256-<first two hex digits>/<hex>`. The built-in mirror is the
LevitateOS mirror, `https://github.com/LevitateOS/mirror/releases/download`
(GitHub release assets; its downloads redirect to `release-assets.githubusercontent.com`
or `objects.githubusercontent.com`, which the mirror grant carries).
`RECIPE_MIRRORS` replaces the list: space-separated `https://` base URLs (or
`http://` on a loopback address), at most 2; empty turns the mirror off.

The mirror is tried only when the pinned URL failed in a way that means the file
moved: an HTTP error answer, a connection, TLS or name failure after the retries,
a declared host whose name did not resolve, a redirect to a host the recipe did
not declare, or bytes that do not match the pin. An interruption, a local write
error, the run's byte limit or a URL whose own host the recipe did not declare
ends the run as before. Bytes a mirror serves are checked against the pin like
any download; a mirror that serves wrong bytes is skipped for the next one. A
mirror hit prints one line, `FILE from the LevitateOS mirror github.com (REASON)`.
When every source fails, the error lists each URL tried with its answer, and the
way forward.

A recipe without a `NEEDS.network` need gets no mirror. With one, the mirror's
hosts are resolved into endpoints of their own, outside the 8 the recipe may
declare; they are not part of `NEEDS.network`, a caller's narrowing never sees
them, and they enter no saved-state identity. In a host run only the mirror
download path may reach them. In a Ginux run the shared network admits any
address on a granted port, so the mirror is used only when every port it needs
is one `NEEDS.network` already declares (443 for the LevitateOS mirror);
otherwise it is left out of that run with a line saying so, and the mirror never
opens a port for recipe code. A mirror host that cannot be
resolved is left out with a warning; with a mirror present, a declared host that
cannot be resolved is left out too, and its downloads fall over to the mirror.

A download that fails the way a network does (a name lookup, a refused, reset or
timed-out connection, a body cut off, HTTP 408, 425, 429, 500, 502, 503, 504) is
tried again up to 4 attempts in all, after 1, 3 and 9 s, each retry printed with
its host, path and reason; a 404, a wrong checksum, a refused host or a size limit
fails at once. This holds for `download`, `download_exact`, the metadata fetches
and the download step of `SOURCES` and `PACKAGES`. A file whose connection is cut
is continued from the bytes that arrived, within the same run: the next attempt
asks for the rest, and a mirror tried after the pinned URL does too. Each time a
continued file got another twentieth of its size further, the attempts are counted
anew. A server that does not give exactly the rest, or whose file changed, sends
the whole file. When the byte limit leaves room to start again, but not to
continue and then start again (a cut early in the file), the file starts again
once: a continued file could still fail its SHA-256.
The SHA-256 of the complete file decides; when a continued file fails it, the
file is downloaded whole once. The part is deleted when the step ends.
`--package-root DIR` retains an independent profile and `--no-activate` retains
output-only builder execution. Other commands, including recipe listing and
validation, keep their normal routes.

## Install on another Linux

Releases of `recipe-pm` start with 0.2.0 (the older 0.1.4 GitHub release from March 2026
is the old program). On any x86_64 Linux:

```sh
curl -fsSL https://levitateos.org/recipe/install.sh | sh
```

`scripts/web-install.sh` reads `/etc/os-release`, picks an RPM, `.deb`, APK or tarball,
downloads it from the newest release, checks its SHA-256 against `SHA256SUMS`, and installs it
with the system's own tool (root only for that step). Arch, Void, Gentoo, NixOS and
image-based systems (Silverblue, Bazzite, SteamOS, MicroOS) get the tarball, which installs
into `/usr/local`. `--dry-run` shows what it would do without a network request;
`RECIPE_INSTALL_TYPE` and `RECIPE_VERSION` override its choices. The newest release is at
present 0.2.0, older than the source this manual describes. It does not contain the files
the sandbox needs, so the script warns that they are missing: use 0.2.0 for recipes that
start no program, and see [Linux setup](setup-linux.md) for the others. The six formats are described
in [LevitateOS](https://github.com/LevitateOS/LevitateOS/blob/master/docs/recipe-standalone-release.md).

## Independent user software

On a mutable system, or with an explicit independent package root:

```sh
sudo recipe install ripgrep
rg --version
sudo recipe installed
sudo recipe update ripgrep
sudo recipe remove ripgrep
```

`update` installs the version the recipe as fetched names, replacing the installed
one. It never edits a recipe and never installs a version the recipe does not
name. Several recipes update in one run (`recipe update ripgrep fd`), each on its
own: one failure neither undoes nor stops the others, the result names every one
with its outcome, and the exit is not zero when one failed. `recipe install
ripgrep fd` installs several the same way. A reviewed newer
recipe can be placed in the user's own recipe folder
independently of an OS image update. Explicit `--recipes-path` or `$RECIPE_PATH`
selects only that collection; otherwise the XDG recipe directory overrides matching
shipped recipe filenames. `recipe updates --upstream [NAME...]` asks upstream
(each recipe's `UPSTREAM` or `latest()`) whether a newer version exists and only
tells; nothing is changed.

Each step also runs alone:

```sh
recipe download ripgrep     # sources into the download store
recipe build ripgrep        # download what is missing, then build; no install
recipe state ripgrep        # none, downloaded, built or installed
recipe install ripgrep --keep   # keep downloads and build material afterwards
recipe cleanup ripgrep      # delete its downloads and build material
recipe cleanup              # the same for every program
recipe cleanup --logs       # the diagnostic logs
recipe remove ripgrep       # the program and all its material (--keep: only the program)
recipe runtime remove       # the downloaded image layouts (not the imported image)
```

States are `none`, `downloaded` (all sources and pins for this system are in the
download store), `built` (a result with the current identity is kept) and
`installed` (the receipt lists it); Recipe decides them from its own records and
no recipe code runs. `--keep` is remembered per program; `--no-keep` turns it off
and deletes the material at once; `remove` forgets it; `cleanup` deletes kept
material but leaves the setting on. To redo a step, clean it up and run it again.
Downloads two programs name are deleted only when neither needs them, and a placed
file is moved from the unpacked source rather than copied where both are on one
disk. Nothing is hidden: `recipe storage` lists seven kinds (installed,
downloaded, built, kept, unfinished, build_image, logs), each with the command
that removes it (`unfinished` is published outputs no command took; `cleanup NAME`
deletes a program's, and `cleanup --build` also those that name no program).

Packages publish regular `bin/COMMAND` and `share/PATH` files, with a name and
version. The coordinator copies them into an owned profile generation and commits
the files and installed receipt through one atomic symlink switch. File conflicts,
symlinks, special files and setuid/setgid payloads fail before switching. No
activation script executes on the host. Menu entries (`share/applications`) and D-Bus
services (`share/dbus-1/services`) are the one exception to links: the profile holds a
copy with the command's full path (recipe-format.md, "What the desktop finds").
Failed acquisition or activation preserves
the previous profile. The store keeps exactly one generation: an install, update or
remove deletes the generation it replaced once the new one is active (after the
switch and its directory sync), and the next change deletes any generation an
interrupted one left behind. A replaced generation that a running program is
still using (its program, a mapped or open file, or its folder) stays until a
later change finds it unused. There are no earlier versions and no go-back.
A file of an installed program that was deleted or replaced does not stop a change
of another program: the record stays, the file is left out of the new generation
with a warning, and `recipe install NAME` repairs it.
Without systemd (AcornOS) an install or update for one account then starts
`recmcp connect --quiet` in the background where recmcp is installed, so that a
new AI program is connected in the same terminal; Recipe does not wait for it,
and what it answers does not change the result.

Outside the A/B system route, root's package root is `/var/lib/recipe`; an ordinary user's is
`$XDG_DATA_HOME/recipe` (normally `~/.local/share/recipe`). `--package-root PATH`
selects another store. Its `profile/bin` contains active commands; the login profile
puts on every user's PATH, before the system's folders and in this order: the user's
own store, the software installed for this computer (`/var/lib/recipe/profile/bin`,
not on an A/B system), and the booted root's system software
(`/usr/lib/recipe/profile/bin`). The `share` folder beside each is on `XDG_DATA_DIRS` in
the same order. `remove` uses the installed receipt
without the recipe or runtime. `installed` only reads, so an ordinary user may
also read a store root owns (`recipe installed --package-root /var/lib/recipe`);
changing a store still requires owning it. Removed packages disappear from the
profile and their files are deleted, with their downloads and build material
unless `remove --keep`.

For a front end, all read-only and without Ginux: `recipe installed --json`
adds to each package what its recipe was allowed to use when it was installed
(`needs`), when (`installed_on`) and the length of its files (`size_bytes`).
`recipe installed --json` also gives each package its `keep` option, what it
holds on disk beside its files (`on_disk`: downloads, build) and an
`update` mark (`null`, or the version and why, known offline). `recipe updates` says which installed
packages `recipe update` would change, from the receipts, the collection and
the sources as last fetched, and lists under `changes` every NEEDS field in
which the newer recipe differs from what was recorded (`added` and `raised`
mean it may use more; `null` when the receipt predates the record, with
`changes_known` false). A remote source whose list was never fetched is a
`problem` that says to run `recipe refresh`. `recipe --system updates` says the same for the root a
system change goes to (the other root on A/B, the running root without A/B, or
`--root DIR`), reading what each installed recipe asked for from
`/var/lib/recipe/system-recipes.json` by recipe digest; for a package installed
before that was kept, `changes` is `null`, `changes_known` is false and
`unknown_changes` names it with the reason, as it does a package whose source
may have changed the recipe without changing the version. `recipe storage` reports everything Recipe holds, by
kind.
`recipe history [--json]` lists what was done to the store,
newest first (install, update, remove),
from `history.jsonl` in the package root: one JSON object per line with `at`
(seconds since 1970), `what`, `package`, `from`, `to` and `source`, null where
one does not apply; `source` is named as `updates` names it (a remote or folder
source, `local` for the recipe folder). It is written under the store's lock after each change; a
failure to write it is reported on stderr and does not undo the change. It keeps
the newest entries (about 256 KiB when it passes 512 KiB). `--json` (and piped
output) prints `{"schema_version": 1, "history": [...]}`. `recipe --system
history [--json]` lists the system changes that are in a root, from
`/var/lib/recipe/system-history.jsonl` (or `DIR/var/lib/recipe/` with
`--root`), each entry with the root it went into (`root`: the slot's name on
A/B, the root's path otherwise) and its `source`; the base and the groups of an
applied release are in it, and so is a change that was finished by `recover`.

The OS builder packages the shipped recipes, the `ginux` CLI
(`/usr/libexec/recipe/ginux`), the Ginux helper, image tool, runtime and
allocator (`/usr/libexec/ginux/{ginux-helper,ginux-image,ginux-runtime}`,
`/usr/lib64/ginux/libginux_allocator.so`), Recipe's guard
(`/usr/libexec/recipe/recipe-ginux-guard`), the sudoers rule
(`/etc/sudoers.d/recipe-ginux`, which names the guard), and
`/usr/share/recipe/runtime/{compiler.oci.tar,root-reference,minimal.oci.tar,minimal-reference}`
(the compiler image and the minimal image, as OCI image layouts). These are
runtime defaults; explicit `RECIPE_*` selections still take precedence. The
import into Ginux verifies every blob and the manifest digest must match the
reference before anything runs. Existing images must be rebuilt to carry these
files; a source change alone does not update a running installation. Running
anything in Ginux needs root or the sudoers rule, as described under
[Privileges](#privileges).

## Shared execution contract

The executable interface is API 1 (`const RECIPE_API = 1;`) with a literal `const NEEDS = #{...};`.
Recipes own their typed inputs/outputs, endpoint grants and resource limits.
Callers bind declared inputs and may explicitly narrow authority. A caller cannot
add an input, endpoint or larger limit that the named recipe did not declare.
Restrictions must first be valid lowerings/subsets for the named recipe. They
also cover every dependency: limits take the stricter bound, and endpoint sets
intersect each dependency's own declaration. Limits remain per instance.

Ginux runs each recipe as an instance on its public lifecycle (`create`,
`inject`, `start --wait`, `status`, `extract`, `delete`) with upstream's native
configured runtime and contract catalog 2. Recipe uses the upstream
`[contract]` and `[contract.*]` sections and validates the complete derived
contract (`ginux validate`, its digest checked against the pin) before the
instance is created. What the sandbox does not limit is in
[Supported execution boundaries](runtime-limits.md). Storage inside a run is
capped by Ginux's helper (each run writes into its own work space,
`NEEDS.work_max_bytes`, default 16 GiB; on a host without overlay mounts the run
is not capped and Recipe says so). Network grants are per port on the shared host
network: a program can reach any address on a granted port, and nothing caps its
connections or bytes; only Recipe's own downloads are held to the declared
`HOST:PORT` and the byte cap.

## Execution modes

Each recipe of a run goes one of two ways, chosen from its source before
anything runs:

- **On the host.** When no code in the recipe, the base it `extends` or a
  module it imports can call a helper that starts a program or reads the root
  image, the recipe runs as an ordinary process of the invoking user (when
  Recipe runs as root, under a uid/gid of its own from 0x70000000 up, with no
  groups and no capabilities; its directories are then under
  `/var/lib/recipe/host-runs`; in a user namespace whose id map has none of those
  ids, such as a container of a rootless engine, root is refused with the way
  forward, and an ordinary account installs for itself as anywhere). It needs
  no Ginux, no image, no sudo rule and no particular kernel.
  Recipe confines it: every file helper resolves its path beneath the run's
  own directories (inputs read-only, work and out read-write; no `..`) and
  refuses anything else; the HTTP client reaches only the `NEEDS.network`
  host:port pairs, at the addresses Recipe pinned (never a loopback or
  private address a host name resolved to), within the run's network byte cap
  (`NEEDS.network_max_bytes` with Recipe's allowance, recipe-format.md 2.1); the
  program helpers are not registered at all; and a seccomp filter refuses
  `execve` and new processes. The run's inputs, work folder and output are host
  directories there. A root's effects recipe is the one exception: it runs here and
  starts that root's own programs ("Root effects" above).
- **In Ginux.** Everything else runs in a Ginux domain exactly as before.

The helpers that put a recipe in Ginux are `exec`, `exec_checked`,
`exec_output`, `shell*`, `git_checkout`, `target_extract_tar`,
`command_exists`, `rpm_installed`, `rpm_version`, `dnf_*`, `apk_*`,
`carry_link_flags` and `carry_libraries` (one list: `PROGRAM_HELPERS` in
`src/helpers/mod.rs`). So does anything the analysis cannot read: `eval`, a
function pointer built from a computed name (`Fn(name)`) or a dynamic
`import`. The run says which way each recipe went and why, and `recipe info`
shows it:

```text
recipe: ripgrep: runs on the host (starts no program)
recipe: cmake: runs in Ginux (calls exec_checked at cmake.rhai:8873)
```

`--execution auto` (the default) applies this rule. `--execution ginux` keeps
every recipe in Ginux. `--execution host` requires the host and refuses a
recipe that is not eligible, naming the call that keeps it in Ginux. A host
run restores kept downloads, publishes and enforces its deadline like a Ginux
run; its storage bounds are checked at the end of the run. Its kept records
have an identity of their own.

## Build and prepare the environment

[Linux setup](setup-linux.md) says how to set up a host that runs recipes in
Ginux. The commands below that name `tools/recipe/` or `.artifacts/` are run from
a LevitateOS checkout:

```sh
git clone --recurse-submodules https://github.com/LevitateOS/LevitateOS
cd LevitateOS
cargo build -p levitate-recipe --bin recipe --bin recipe-image
```

Prepare a compiler image explicitly from pinned, already acquired inputs. The
[bootstrap guide](../bootstrap/README.md) describes the manifest and provenance:

```sh
target/debug/recipe-image \
  --manifest tools/recipe/bootstrap/ginux-build-image.json \
  --input-root .artifacts/ginux-env \
  --output .artifacts/ginux-env/prepared-image
```

The output directory must be new. It holds an OCI image layout
(`oci-layout`, `index.json`, `blobs/sha256/…`), an uncompressed `image.oci.tar`
of it and `provenance.json`, whose `manifest_digest` is the image's identity.
Configure the built `ginux` CLI and the image before executing recipes:

```sh
export RECIPE_GINUX=/absolute/path/to/ginux
export RECIPE_IMAGE_LAYOUT=/absolute/path/to/prepared-image/image.oci.tar
export RECIPE_IMAGE=local/recipe-compiler@sha256:MANIFEST_DIGEST_FROM_PROVENANCE
export RECIPE_WORKER_BIN=/absolute/path/to/recipe
```

`RECIPE_IMAGE_LAYOUT` (the uncompressed layout tar, `image.oci.tar`) is
needed only while the image is not yet imported into Ginux's state root; the
import verifies every blob and its printed manifest digest must equal the one
`RECIPE_IMAGE` names. Without `RECIPE_IMAGE` and without an installed
`root-reference` there is no default image: Recipe stops with the way forward.
The variables `GINUX_BIN`, `GINUX_ROOT`, `GINUX_ROOTFS`, `GINUX_MINIMAL_ROOT`
and `GINUX_MINIMAL_ROOTFS` of the retired runtime are not translated: Recipe
stops when one is set and names its replacement.

| Variable | Meaning |
| --- | --- |
| `RECIPE_GINUX` | The `ginux` CLI. Default `<prefix>/libexec/recipe/ginux`, else `/usr/libexec/recipe/ginux`. |
| `RECIPE_GINUX_STATE_ROOT` | Ginux's state root (images, base roots, instances). Default `/var/lib/recipe/ginux`; must be a root-owned folder chain. |
| `RECIPE_GINUX_RUN_ROOT` | Ginux's run root. Default `/run/recipe/ginux`; same rule. |
| `GINUX_INSTANCE_HELPER` | The CLI's own variable, passed through unchanged: a root-owned wrapper around the helper (the OS builder and the test fixtures use it; the default is `/usr/libexec/ginux/ginux-helper`). |
| `RECIPE_IMAGE`, `RECIPE_IMAGE_LAYOUT` | The compiler image (`local/recipe-compiler@sha256:<manifest>`) and its layout. |
| `RECIPE_MINIMAL_IMAGE`, `RECIPE_MINIMAL_IMAGE_LAYOUT` | The same for the minimal runtime image. |
| `RECIPE_WORKER_BIN` | The worker, a `recipe` binary of the same build. |
| `RECIPE_RUNTIME_URL` | Where `recipe runtime fetch` downloads `image.oci.tar.zst` (`{digest}`, `{short}`). |
| `RECIPE_OUTPUT_TIMEOUT_SECS` | How long a worker may go without finishing an output line. |

A recipe that declares `NEEDS.runtime: "minimal"` (one whose programs are the tools of
a root it is given) runs in the minimal runtime image
instead: a few megabytes of the same Rocky base with a shell, GNU coreutils, findutils,
sed and grep (`bootstrap/ginux-minimal-image.json`). `RECIPE_MINIMAL_IMAGE` and
`RECIPE_MINIMAL_IMAGE_LAYOUT` select it as the two variables above select the full
image; without them Recipe reads the `minimal-reference` its install ships and uses
`minimal.oci.tar` beside it. Where no minimal image is named at all, such a recipe
runs in the full image, which has every program the minimal one has, and Recipe says
so in one line. If `RECIPE_IMAGE_LAYOUT` is omitted, Recipe uses the layout its install
ships (`<prefix>/share/recipe/runtime/compiler.oci.tar`, where the prefix is the
parent of the directory holding the `recipe` binary, for example `/usr`), else
`$XDG_CACHE_HOME/recipe/images/<manifest digest>.oci.tar`. When neither exists, Recipe
downloads `image.oci.tar.zst` on first use and stores the decompressed layout there;
the import checks it. `recipe runtime fetch` does this now; `recipe runtime status`
shows what is selected. `RECIPE_RUNTIME_URL` names another address (`{digest}` and
`{short}`, the first 16 digits, are replaced); the default is a
`recipe-runtime-{short}` release of `LevitateOS/prebuilt`. The CLI and the shipped
sources are found the same way under the prefix, then under `/usr`. The worker is
staged separately; changing Recipe does not require rebuilding an unchanged image.

### Privileges

The native runtime requires Linux x86_64. Every privileged step of the public
lifecycle is the Ginux helper run as root, and the only thing `sudo` runs is
Recipe's guard
(`sudo /usr/libexec/recipe/recipe-ginux-guard --protocol 1 --state-root … --run-root … VERB`),
which runs the helper at `/usr/libexec/ginux/ginux-helper`.
What runs the guard:

- **root** (the OS builder, CI, `sudo recipe …`): needs no rule, only a `sudo`
  binary on the host;
- **an administrator**, after `recipe runtime stage --sudoers GROUP`
  (`%wheel` on Fedora, Rocky, LevitateOS and AcornOS, `%sudo` on Ubuntu) has
  written `/etc/sudoers.d/recipe-ginux`: members of GROUP may run the guard
  without a password, pinned to Recipe's state and run roots. The rule names the
  guard, never the helper. The guard allows only Recipe's verbs (`import`,
  `inject`, `start`, `status`, `stop`, `delete`, `extract`) on instances named
  `recipe-<uid>-*` (the caller's own uid; uid 0 may use any uid's), takes the
  caller only from `SUDO_UID`/`SUDO_GID` (`DOAS_USER` under doas), clears the environment, and re-renders
  the instance config Recipe imports from validated fields (the worker as init,
  no forwards, no hooks, no unknown keys, an image named by `@sha256:`, the
  unprivileged `[access]` identity). For a caller other than root the image's
  exact reference must be listed in the root-owned allowlist
  `/usr/libexec/recipe/runtime-images`, which `recipe runtime stage`,
  `sudo recipe runtime fetch` and the installer write. `import-image`,
  `prepare-root`, `run-runtime` and every other verb are refused: images are
  imported as root by `sudo recipe runtime fetch` (the installer runs it), and a
  run by anyone else without an imported image stops and says to run it. Members
  of the group run sandboxes without a password, the workloads of all users run
  under one host account, and there are no limits per user: give the rule only to
  people you would also trust with root
  ([execution boundaries](runtime-limits.md#privileges)). Any other
  user cannot run a recipe in Ginux. The installed LevitateOS and AcornOS images
  ship the rule and the standalone installer writes it for the group it picks;
- **anyone else**: Recipe stops with the way forward (run as root, or ask an
  administrator to install the rule). Recipes that start no program still run on
  the host without any of this (`--execution auto`).

The guard, helper, runtime, image tool and allocator must be root-owned files
that no other user can write (`/usr/libexec/recipe`, `/usr/libexec/ginux`,
`/usr/lib64/ginux`), since the rule runs them as root. The state root
`/var/lib/recipe/ginux` is created by the helper on first use and is shared by all
users (one image import per host); instance names carry the uid and the pid.
Instance directories are root-private (0700) and the helper streams an instance's
console output to the caller, so one user cannot read another's builds through the
host file system.

```sh
sudo env RECIPE_GINUX="$RECIPE_GINUX" RECIPE_IMAGE="$RECIPE_IMAGE" \
  RECIPE_IMAGE_LAYOUT="$RECIPE_IMAGE_LAYOUT" RECIPE_WORKER_BIN="$RECIPE_WORKER_BIN" \
  "$RECIPE_WORKER_BIN" install tools/recipe/examples/hello.rhai --build-dir ./hello-work
```

Only install commands required by a recipe in its compiler image. For example,
a Git recipe needs Git there. An explicit Rust musl target needs its matching
standard library/linker support. GNU and musl outputs are distinct products.
The verified GNU and musl Cargo fixtures use one job per client and the local
Ginux integration's 32-task bound. GNU uses its default linker configuration;
musl selects the compiler image's `rust-lld` as described in
[the bootstrap instructions](../bootstrap/README.md). Both fixtures compile once
across two cache clients and execute the resulting threaded program.

## Run a recipe

Execution and inspection commands print readable summaries when stdout is a
terminal. Add `--json` for the full result, or `--json-output result.json` to save
it. Redirected or piped execution/inspection output keeps the existing JSON
format. Progress and diagnostics go to stderr; `list`, `info` and `hash` print
text. Each command's `--help` includes examples.

```sh
recipe install tools/recipe/examples/hello.rhai \
  --build-dir .artifacts/work/example \
  --state-dir .artifacts/state/example \
  --json-output .artifacts/example-result.json
recipe state tools/recipe/examples/hello.rhai --build-dir .artifacts/work/example \
  --state-dir .artifacts/state/example
```

Pass the same recipe, inputs and destination for retained operations.
Use the result's `outputs` paths; they identify published host files or
directories (output name to absolute path).
Logs and tool output go to stderr; stdout or `--json-output` contains final JSON.
Published paths and retained state keep the coordinator's ownership and private
export-directory permissions. A privileged producer needs an appropriately
privileged consumer, or explicit installation of selected product files with
the desired ownership. Selecting a publication with a symlink does not grant
another user access. No automatic privilege bridge is provided.


For the repository's actual offline live-tool producer:

```sh
cargo run --locked -p distro-builder --bin distro-builder -- \
  --repo-root "$PWD" artifact prepare-tool-source recstrap .artifacts/recstrap-source
recipe install distro/builder/os-recipes/install-tools.rhai --define BIN=recfstab \
  --input source=.artifacts/recstrap-source \
  --build-dir .artifacts/work/recfstab --json-output .artifacts/recfstab.json
```

Source preparation vendors only the selected production closure, offline, with
versions from the workspace lock. The managed recipe performs compilation.
`recfstab` is a binary of the `recstrap` package, so source preparation selects
`recstrap` while `BIN` selects `recfstab`.
Canonical product preparation calls this same producer. `cargo xtask setup`
explicitly prepares the separate QEMU/OVMF product; scenario commands consume
existing prepared artifacts.

## Recipe interface

[WRITING_RECIPES.md](../WRITING_RECIPES.md) is the practical guide and
[recipe-format.md](recipe-format.md) the full contract. [helpers.md](helpers.md) lists registered helpers.

- A recipe is declarations (`NEEDS`, `ABOUT`, `PACKAGE`, `SOURCES`, `FILES`,
  `PACKAGES`, `ACCOUNTS`, `UPSTREAM`, `RERUN`, `deps`, `build_deps`) plus the
  optional functions `build(src, out)`, `configure(tree[, src])`, `verify(out)`,
  `latest()` and `cleanup(reason)`. Functions read the engine's constants
  (`PREFIX`, `JOBS`, `HOST_LIBC`, `PACKAGE_FORMAT`, `INPUTS`, `DEFINES`, `DEPS`,
  `WORK`). There are no hooks, readiness checks or `ctx`.
- Recipe decides what is done from its own records (downloads by checksum, results
  by identity, installed programs by receipt). An interrupted step (download,
  build, install, cleanup) starts again from its beginning; the steps that
  finished keep their results. Setup (top-level code) runs again and current
  facts remain current.
- The output is the folder or file Recipe hands to `build`. Successful
  execution, a validated result file and validated archive data are
  required for publication. Failed work cannot replace earlier publications.
- Dependencies run in separate instances with their own NEEDS. Declared products
  are snapshotted into the consumer (`DEPS`); a directory output named `tools`
  is put on its `PATH`. No parent grant is lent. A dependency is never
  installed implicitly by `remove` or `cleanup`.
- `list` and `info` inspect loader-owned declared metadata without running setup
  or helper code. Dynamic metadata is reported unavailable.
- `list --json` prints one entry per recipe for a front end (`schema_version` 1):
  name, version, description, path, the recipe's `ABOUT` block, NEEDS, dependency
  names, the `steps` it has, the `functions` it defines, its `upstream`, its
  `state` on this system and its `keep` option, plus `runs_here` and `not_runnable_reason`
  (whether this system's C library can run it, from the same comparison
  `install` makes, and the message `install` would give, else null; the index
  does not carry them). `runs_in` says where the recipe itself runs, `host` or
  `ginux`, and is null for a recipe of a remote source whose index was written
  before Recipe recorded it. When the recipe or one it needs runs in Ginux and this
  account cannot use Ginux (no `ginux` CLI, or neither root nor the sudoers rule),
  `account_reason` says so, its first line in one sentence; it is also set for
  root where root has no id to run a recipe as, and null when nothing keeps this
  account from running it for itself. `runs_here` does not change with it: it
  says what this computer can run, for whoever installs it. `sha256` is the
  digest of the recipe file. The top level has `host_libc`, this system's C library
  (`glibc`, `musl` or `unknown`). It needs no Ginux, and a recipe that
  cannot be read is reported under `problems` instead of failing the list.
- `info NAME --json` prints that entry for one recipe without its state here,
  with `schema_version` (1), `network_note`, `approval` (the digest `--approve`
  takes) and `also_reads`: the other files the recipe is compiled from, each with
  `path` and `sha256`. `approval` covers them and the recipe file.
- `index [FOLDER]` writes `index.json`, the file a source of recipes publishes
  so its recipes can be listed without downloading them: the folder's
  `repo.toml` (`name`, `title`, `about`, `address`, `keeper`, optional `uses`),
  every `list --json` entry without its path, its own `sha256`, `runs_here`, `not_runnable_reason` and `account_reason`, the SHA-256 and size of each
  recipe file and of the files beside it that share its name, and the commit
  they are at. The folder must be in a Git repository with full history and
  the listed files committed. `--check` fails when the file is out of date.
- Sources add recipes beyond the recipe folders. `source add ADDRESS` adds a
  remote source: a repository on github.com or gitlab.com, or the address its
  files are fetched from with `{rev}` and `{path}` in it. Only its published
  index is kept (a person's in the cache folder, any other package root's in its
  `indexes`, readable by everyone; a person who may not write that package root
  keeps what they fetch in their cache and uses the newer of the two, except
  with `--system`, which reads only the package root's); `refresh [NAME]` fetches it again over HTTPS. `source add
  --path FOLDER` adds a checkout that is read as it is. `source list` shows
  them and `source remove NAME` removes one. A source is one file,
  `sources/NAME.toml` under the package root (`/var/lib/recipe/sources` for
  root), or `/usr/share/recipe/sources` when the image ships it. An image
  ships a copy of its source beside that file, `NAME/` with the published
  index and its files: it stands in for the index until one is fetched and
  spares downloading a file it holds, so shipped recipes install offline.
- `SOURCE:NAME` names one source's recipe; `local` names the recipe
  folder. A bare name means a recipe folder first, then the one source that
  has it; when several do, Recipe asks for `SOURCE:NAME`, and an update takes the
  source the program was installed from, and no other while that one is there, also
  when its index is missing (a problem that says what to do). `list` never touches
  the network: it shows a remote source from its kept index, and `list --json`
  adds `sources` and each recipe's `source`. An explicit `--recipes-path` or
  `$RECIPE_PATH` uses no sources.
- The release source, named `system`, is built in: the group recipes of the
  system release run by the root a system change targets (the other root on A/B,
  `/` without A/B, `DIR` with `--system --root DIR`), which that root carries as
  base files in `usr/lib/recipe/system-recipes/NAME.rhai` (in release 1.0
  `usr/lib/recipe/release-recipes/`; the builder puts them
  there; `apply-release` replaces them with the base). It is read from disk: no
  index, and `source remove system` refuses. `source list` and
  `list --json` show it first, with `kind` `release`, `title` "OS-NAME VERSION"
  (os-release `NAME`, the version from `usr/lib/levitate/release.json`), `path`,
  `os` and `version`; its recipes carry `"source": "system"` like any other, and
  `system:NAME` names one. Where the root has no such folder (Recipe on another
  distribution) or the collection is explicit (`--recipes-path`, as the image
  builder and the installer use), there is no release source and nothing below
  applies; a recipe given as a file path is always used as it is.
- System groups change only with a system release (a system group is a recipe of
  `ABOUT.kind` `system`, or `library` with a `system` output; base and groups are
  made from one package snapshot). On a root with a release source:
  - A system change (`--system install|update|remove`) resolves a name the
    release source carries to its recipe, whatever other source carries the name;
    `SOURCE:NAME` of a remote source then takes the release's recipe too, with a
    note on stderr. A release recipe's dependencies resolve beside it, within the
    release, and a remote recipe's dependencies that the release carries are
    taken from the release, so a remote source's copy of a group never replaces the
    release's.
  - A system group of a remote source (a public source, say) is not
    installed, whether or not the release carries the name. `list --json` marks
    it, and any remote recipe the release carries by name, `runs_here: false`,
    `not_runnable_override: null`, with a one-sentence `not_runnable_reason`;
    `--any-system` does not lift it. A system change checks the fetched recipe
    file the same way, whatever the index entry says. A newer system release brings newer groups;
    a folder of one's own (`source add --path`, or the recipe folder) is not
    restricted.
  - `recipe updates` never lists a package whose name the release carries: only a
    system update changes its version. `--system update NAME` takes the
    release's recipe; a package installed from a release's recipes that the
    current release no longer carries is reported (`"not_in_release": true`,
    `"changed": false`, exit 0) and not updated from anywhere else.
    `--system installed --json` gives each package `from_release`,
    `not_in_release` and `part_of_system` (one of the system's own programs). A package is from the release when it was installed from
    a release's recipes, or from any other copy (the install medium's) of the
    recipe the root's release carries with the same content. The recipe path a
    receipt records is a note of where that copy lay; an update by name finds
    the release's or a source's recipe by its name, and falls back to that path
    only while the file is still there.
- The system's own programs, `firefox` and the groups with a program of the system in them also
  change between releases, by themselves, with an update signed like a release. `recipe refresh
  system`, as root, fetches the signed list of them and keeps it in `/var/lib/recipe/signed/NUMBER/`
  with the recipes that are newer than what is installed; both A/B roots share that `/var`, and with
  `--root DIR` it is DIR's own. `recipe refresh` as root does it too, and so does the daily job of
  `recupdate`. `recipe --system update NAME` looks by itself before it updates such a program, and goes
  on with what is kept when nothing answers.
  - The recipe of the list comes before the release's: `updates` lists it, and `--system update NAME`
    and `install NAME` take it. What it needs comes from the release, or from the same list when that
    has a newer one.
  - A list counts while it is signed with a key that the root to be written has and that was not
    withdrawn, is for this system, is not from before the installed release and has no lower number than
    one seen before. Each recipe must have the checksum the list names. Otherwise a warning says why and
    the release's recipe is used. A list past its date still counts, with a warning.
  - `--skip-revocation-check` (or `RECUPDATE_SKIP_REVOCATION_CHECK=1`) goes on when the online list of
    withdrawn keys cannot be read. `--trust-revoked-key NAME` (or `RECUPDATE_TRUST_REVOKED_KEY=NAME`)
    accepts one withdrawn key.
  - `refresh system` exits 75 when nothing answered; the list from before stays. A system without a
    channel, or a channel without a list, has no updates, which is no error. Its answer in JSON is
    `{"schema_version": 1, "channel", "number", "new", "issued", "expires", "stale", "updates":
    [{"name", "from", "to", "date", "notes", "needs_release"}]}`; `needs_release` is true for a version
    that works only on a newer system release.
  - A new version of one of the system's own programs is started once before anything is written. When it does not
    start, the update ends with `NAME VERSION does not start on this computer. Nothing was changed.`
  - On A/B, an update that needs the release of the running root while the other root is older names
    `recab copy`.
  - At a newer system release an own program that is newer than the release's stays, and one that is
    older or the same becomes the release's. When the release no longer trusts the key of such an update,
    all of them go to the release's version. Programs outside the list of own programs, such as `firefox`,
    take the version of the release.
  - `recipe notify-user` shows one desktop notice of the updates that wait, each version once per
    person. It reads what is kept and uses no network. `recupdate notify-user` starts it at login.
- `remove` refuses a program that is part of the system: `recab is part of this system and cannot be
  removed. Updates replace it.`
- An update of Recipe brings the Ginux that fits it. Installing one of the system's own programs starts
  nothing in Ginux, so Recipe can also be repaired while Ginux is broken.
- When a new Recipe starts but cannot install: on an A/B system, start the other root, which has the
  Recipe from before. On a system with one root, put the one file in place by hand; it needs nothing
  beside it. `recipe.rhai` beside the signed list
  (`https://raw.githubusercontent.com/LevitateOS/releases/main/channels/OS/programs/`, with the `ID` of
  `/etc/os-release` for `OS`) names the archive (`url`) and its `sha256`, and `index.json` there names
  the SHA-256 of `recipe.rhai`:

  ```sh
  curl -fLO URL
  echo "SHA256  recipe.tar.gz" | sha256sum -c      # with the archive's own name
  tar -xf recipe.tar.gz usr/bin/recipe
  sudo install -m 0755 usr/bin/recipe /usr/bin/recipe
  ```
- No update restarts a service. On a mutable system the answer says so for a package that has
  one, with `"restart_needed": true`: what runs keeps the version it was started with.
- Naming a recipe of a remote source downloads it with every recipe it needs
  (`deps`, `build_deps`), each file at the index's commit and checked against
  the index's SHA-256 and size; a file that differs stops before anything
  runs. `install` and `update` fetch the index first and keep the copy in
  `fetched/SOURCE/NAME-KEY/` under the package root; other commands use the
  kept index and the cache. The receipt records `source`, `commit` and the
  recipe file's `sha256`. `update NAME` follows the receipt's source and runs
  nothing when the source has not changed; `remove` deletes the kept copies.
- `--approve NAME=DIGEST` (`install`, `update`, `build`, `download` and `cleanup`
  with a name; repeatable) runs only recipes that were looked at: what a person saw in a front
  end is what runs. Given once, it is needed for every recipe that would run, the
  dependencies (`deps`, `build_deps`) included; `download` and `cleanup` run the named
  recipe alone. One with another digest, or not named, stops the whole command before
  anything starts, also the other programs of an install of several and also when
  the program is installed already. The error, and with `--json` the `failure` of
  kind `not_approved`, names each with its digest, so that a front end can ask
  again. DIGEST is `approval` of `recipe info NAME --json`. It covers every file
  the recipe is compiled from: the recipe, its pins file, the base it `extends`
  and the modules they import, each by its name beside the recipe, so the same
  recipe has the same digest in another folder. It is made from the bytes Recipe
  read the declaration from, and only files with those bytes are staged and run.
  Not for `--system`, which also runs the root's effects recipe.

## Inputs and selected targets

`NEEDS.inputs` maps names to `file`, `directory`, `file?` or `directory?`.
`--input NAME=PATH` stages one declared input as a read-only copy at `/inputs/NAME`; missing
required, undeclared, duplicate or wrong-kind inputs fail before setup. Use
`--input DEP::NAME=PATH` for a dependency: inputs are never implicitly inherited.
A host path in a define grants no filesystem access. Root `.git` and `target`
directories are omitted from ordinary source imports. Input bytes, modes, link
identity and link targets participate in state identity. Confined relative links
are preserved; hard links are not (the public lifecycle carries only directories,
regular files and symlinks, so a file linked twice arrives as two files). Named `rootfs`/`target`/`root` trees may contain absolute
rootfs symlink bytes, resolved within the tree; they never authorize following host
paths. One invocation stages at most 100,000 entries, or, with such a tree,
`NEEDS.storage_max_objects` when that is larger.

`--input target=PATH` seeds the output before `build` runs (with one output,
`out` starts as a copy of the input). Compiler-image files under `/usr` cannot
establish that a selected product is installed. The imported input and earlier
published generations stay unchanged. The CLI handles package activation
separately; `--no-activate` selects only the producer route.

## State, diagnostics and recovery

`--build-dir` selects a stable logical destination and its shared lock. Domain
work remains `/work/build`. The default destination is under the selected state
root, which defaults to `$XDG_STATE_HOME/recipe` (normally `~/.local/state/recipe`).
Use `--state-dir PATH` to choose a different state root.

Identity includes the recipe/module/dependency closure, declared input content,
custom defines, execution options and the root image, by content. Changed inputs
start fresh state. Recipe itself (the coordinator and the worker) and the Ginux
tools enter it by declared behaviour versions, not by their bytes, so a
rebuilt `recipe` or `ginux` that behaves the same reuses saved state. The
versions live in `src/identity.rs`: `ENGINE_BEHAVIOUR` (bumped with any Recipe
change that can alter what a recipe produces: helper semantics, target metadata,
staging, how inputs and outputs are materialized, the rendered Ginux config, a
Rhai or archive-crate upgrade that changes results; not for a pure speed-up),
`GINUX_BEHAVIOUR` (bumped when a Ginux change can alter what a workload observes:
syscall results, root layout, credentials, clocks, signals, the injected and
extracted archive formats; 2 is the public lifecycle), `TARGET_BEHAVIOUR` (bumped when
what Recipe does to the target metadata of a tree that crosses from one build into the
next changes, such as which names stay hardlinks; it enters saved states and the OS
builder's part keys, not its prebuilt programs'), the coordinator/worker records version, and the Ginux catalog
and build-base contract digests Recipe pins and checks. `--exact-identity` (or
`RECIPE_EXACT_IDENTITY=1`) also names the worker's bytes and the four Ginux files'
(CLI, helper, image tool, runtime) bytes, so
only byte-identical tools reuse saved state; release builds use it. Exact and
default identities never share saved state. A kept download or result becomes
recoverable only after its archive and its record are durable together; an
interrupted step keeps nothing and starts again from its beginning. A
`cleanup(reason)` function runs once at the end of a run, after Recipe's own
clean-up; its diagnostics preserve the original failure.
A corrupt current record/snapshot fails before workload startup; retain it for
diagnosis and choose a new state directory to start explicitly fresh.

`--no-persist-state` turns the kept downloads and results off; it does not disable managed
execution or publication. Published products are not saved state.

Diagnostics live in `<state-root>/logs/<invocation-id>/`, outside invocation
scratch: `worker.log`, `supervisor-stderr.log` (the instance's audit log: the
worker's stderr and the runtime's audit lines), `authority.json` (with the
instance's name) and `result.json`.
The authority receipt saves the actual declaration, effective constraints, pinned
endpoints, rendered config and catalog/digest used for this instance. Logs are bounded;
active leases protect running invocations, and up to 32 recent completed
invocations are retained. The coordinator prints the diagnostic directory.
Diagnostics are not fsynced: after a crash the last records may be missing or
empty. Private leased scratch is reclaimed after abandoned invocations; arbitrary
workspace directories are never cleanup candidates.

The scratch pool is a private directory on disk, `~/.cache/recipe/scratch`
(`$XDG_CACHE_HOME/recipe/scratch`), because `/tmp` is RAM on many systems. Set
`RECIPE_SCRATCH_DIR` to an absolute path to put it elsewhere. A set `TMPDIR`
still selects `$TMPDIR/recipe-scratch-<uid>`, as recab uses it. Published outputs are kept in
`<state-root>/exports` (normally `~/.local/state/recipe/exports`), not in the
current directory. The compiler image is imported once per host into Ginux's
state root (`/var/lib/recipe/ginux/cache/oci`, root-owned, about 1.3 GB). Each
run is a new instance, `recipe-<uid>-<pid>-<random>`, with a private root:
copy-on-write clones of a base root where the state root's file system has
reflinks (XFS, Btrfs), a full expansion of the image elsewhere (slower: the
whole image is expanded and re-owned per run). The instance is always deleted
when the run ends, however it ends; if Recipe or the helper dies first, the next
Recipe command that uses Ginux stops and deletes the leftover instances of dead
runs of the same user (root: of every user). `recipe runtime remove` frees only
the downloaded layouts: the imported image and base roots sit under the
root-owned state root, which no public Ginux verb can shrink (`recipe runtime
status` reports them as `system_bytes`).

SIGINT/SIGTERM cancel execution and await descendant teardown. Cancellation and
deadline failure keep nothing of the interrupted step and do not publish failed
work. `NEEDS.timeout_secs` bounds each recipe instance, including legitimate silent
commands (default 3600, range 1–86400); `--timeout-secs` can only lower it. A
worker that prints nothing is bounded separately by `RECIPE_OUTPUT_TIMEOUT_SECS`
(default 300, range 1–86400): before its first output line, and for a line it
has started but not finished, it has that long; a silent phase after the first
line runs until the execution deadline.

## Options

Run `recipe --help` and `recipe install --help` for the complete current syntax.

| Option | Meaning |
| --- | --- |
| `-r, --recipes-path DIR` | Explicit name/module/dependency search directory. Otherwise the user's recipe folder precedes the sources; `$RECIPE_PATH` selects one directory exclusively. |
| `--package-root DIR` | Store for installed receipts, generations and the active `profile` symlink. |
| `--no-activate` | Produce outputs only, without installing/removing an active package. |
| `-b, --build-dir DIR` | Logical destination identity and lock. |
| `--input NAME=PATH` | Explicit immutable file/tree input. |
| `--define KEY=VALUE` | Recipe-specific constant; not a runtime path substitute. |
| `--target-os linux --target-arch x86_64` | Currently supported native execution platform. |
| `--execution auto\|ginux\|host` | Where recipes run (see Execution modes); default `auto`. |
| `--ginux-backend ptrace-native\|kernel` | What enforces the limits of a run in Ginux; default `ptrace-native`. `kernel` is experimental: the Linux kernel enforces them by itself, which is several times faster for work on many files. It needs a Ginux that has it and Linux 6.12, and is refused otherwise. A program may then write only under `/work`, `/out`, `/tmp` and `/dev/shm`; with `ptrace-native` it can also write elsewhere in the run's own throwaway root. Results of the two are kept apart. |
| `-j, --jobs N` | Requested jobs, 1–16, default 1; Ginux task limits still apply. |
| `--keep`, `--no-keep` | Keep the downloads and build material after a successful install (remembered per program), or turn that off and delete them. |
| `--memory-mib N` | Lower `NEEDS.memory_mib` (default declaration 2048 MiB). |
| `--storage-max-objects N` | Lower `NEEDS.storage_max_objects` (default declaration 16384). |
| `--storage-max-bytes N` | Lower the declared writable-data cap within effective memory. |
| `--work-max-bytes SIZE` | The size of a Ginux run's work space (`512M`, `32G`, `1T` or bytes; 256 MiB to 1 TiB), replacing `NEEDS.work_max_bytes` (default 16 GiB). |
| `--work-overcommit` | Start the run even when its work space does not fit beside the runs already going. |
| `--network-host HOST:PORT` | Select a subset of `NEEDS.network`, repeatable; `--no-network` selects none. |
| `--network-max-bytes N` | Lower `NEEDS.network_max_bytes` (default declaration 8 GiB). |
| `--json-output FILE` | Final context result, separate from stderr diagnostics. |
| `--progress-file PATH` | Keep PATH current with the recipe's `progress(done, total, what)` reports: one JSON object (`version`, `invocation`, `recipe`, `phase`, `what`, `done`, `total`, `started`, `updated`, `state` = `running`/`finished`/`failed`), replaced atomically at most once a second. |

Inputs, restored kept files and publications are bounded and validated;
increasing a bound does not add a missing syscall or compiler capability.
**A run writes into its own work space**: `NEEDS.work_max_bytes` (default
16 GiB, `--work-max-bytes` for one run) caps what it writes into its root, and
a run that fills it fails with the storage message. `storage_max_bytes` and
`storage_max_objects` bound the archive taken out of the instance (an output
over them fails the run with the storage message, after the fact). On a host
without overlay mounts the run is not capped (the helper and Recipe say so) and
only the free-space watchdog, which cancels a run whose host disk drops below
`max(2 GiB, 5 %)`, holds.
Network grants resolve and pin numeric TCP endpoints before the instance
is created and install the hostname map (`/etc/hosts`, always present, with
`localhost`). **A grant is a port**, not an address: the instance shares the
host network and the contract lists `tcp:PORT` for each distinct granted port,
so a program a recipe starts (`git`, `curl`, a build system) can connect to any
address on a granted port, with no connection or byte cap, and can see the
host's network. Recipe's own downloads are still held to the declared
`HOST:PORT` at the pinned addresses and to `NEEDS.network_max_bytes` (the worker
enforces both), and `network_usage` reports only what the worker counted.
There is no UDP, proxy or listening service.

`download(url, dest, sha256[, resume])` verifies staged bytes before replacing a
valid destination. `git_checkout(url, exact_dest, full_commit)` requires a full
40/64-hex commit and a direct repository URL: Git redirects are disabled, and
cached repository settings that override transport or execute hooks/filters are
rejected. HTTP download redirect destinations need explicit endpoint grants.
Scoped HTTPS acquisition retries transient 429/502/503/504 responses at most
twice. Numeric `Retry-After` delays up to five seconds are respected; longer
delays, HTTP-date values and malformed values defer automatic retry instead of
retrying before the origin's requested deadline.
Recipes own version/URL/digest facts and literal NEEDS authority. Variant TOML
keeps recipe selection and input path bindings. The Fedora rootfs/preseed declare
8192 MiB; Alpine declares 4096 MiB. Fedora rootfs declares 196608 objects and
Alpine rootfs declares 131072; use `inspect` on the selected recipe for its limits.
`memory_mib` bounds each process's virtual address space, not aggregate tree RAM.
Jobs select eligible real CPUs, not a virtual topology. Numeric IP/port grants
are not DNS/HTTP identities. Archive timestamps have whole-second precision. See
[supported runtime limits](runtime-limits.md) before claiming isolation or
Linux compatibility beyond these boundaries.

`remove` and `cleanup` never install a dependency and never run a dependency's
cleanup function; they act on the named program only. Use `install` to prepare
dependencies.

## Read authority without executing setup

```sh
recipe validate tools/recipe/examples/hello.rhai
recipe inspect tools/recipe/examples/hello.rhai
recipe explain tools/recipe/examples/hello.rhai network.connect
recipe explain /absolute/state/logs/INVOCATION network.connect
recipe diff tools/recipe/examples/hello.rhai tools/recipe/examples/threaded-hello.rhai
```

These commands never run recipe setup or launch a workload. Validation also
checks dependency declarations, their input bindings and compiled contracts.
Inspection lists resolved authority and pinned contract digests; it cannot know
which endpoints a future execution will use. Diff shows added/removed/changed
typed paths, endpoints, raised/lowered limits and contract digests. Invocation
explain reads the retained receipt and available audit observations, so later
source edits do not rewrite the explanation. A missing/truncated observation is
reported as unknown. Finished results include `contract` and `network_usage`;
`network_usage` is what the worker counted for Recipe's own downloads, so a
program's connections are not in it (they are `unobserved`, never labeled
unused), and a complete summary produces warnings for unused grants. Diagnostics do
not become success/protocol evidence or grant additional authority.

## Validation and limits

[Managed integration CI](ci.md) describes Ginux/image pins, runtime
privileges, catalog coverage and explicitly opted-in publication.

Run focused real CLI/integration cases with the actual Ginux and prepared
image (the preconditions are in the header of `tests/e2e.rs`: root or the sudoers
rule, the five Ginux files installed root-owned, `RECIPE_GINUX`, `RECIPE_IMAGE`,
`RECIPE_IMAGE_LAYOUT`). Build a worker snapshot before a run and keep it
unchanged for that run:

```sh
cargo test --offline -p levitate-recipe --features test-hooks --test e2e --no-run
RECIPE_TEST_BIN=/absolute/path/to/recipe cargo test --offline \
  -p levitate-recipe --features test-hooks --test e2e managed_target:: -- --test-threads=1
```

The `test-hooks` feature adds the hooks the `system_journal` cases stop a system
change with (`RECIPE_TEST_ABORT_AT=staging:N|committing:N`,
`RECIPE_TEST_FREE_BYTES=N`); the shipped binary is built without it. Those cases,
and the `system_route` cases, need no Ginux, image or sudo (`system_route` also
needs `flock` from util-linux on PATH):

```sh
cargo test -p levitate-recipe --features test-hooks --test e2e system_journal::
cargo test -p levitate-recipe --features test-hooks --test e2e system_route::
```

Licence: MIT OR Apache-2.0, at your option ([LICENSE-MIT](../LICENSE-MIT),
[LICENSE-APACHE](../LICENSE-APACHE)).
