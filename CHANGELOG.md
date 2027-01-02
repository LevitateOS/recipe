# Changelog

All notable changes to this project will be documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- On a system whose release lists its own programs, each of them is a package: `recipe --system installed` names it with its version, and `recipe --system remove` refuses the ones that are part of the system. `ABOUT.part_of_system` marks their recipes.
- The system's programs get updates between two system releases, from a signed list that Recipe fetches and checks itself. `recipe refresh system` looks for them, `recipe refresh` as root does too, and `recipe --system update NAME` looks before it installs. `--skip-revocation-check` and `--trust-revoked-key NAME` are its two overrides.
- `recipe notify-user` shows one desktop notice of the program updates that wait.
- A new version of a system program is started once before anything is written. One that does not start changes nothing.
- A program that is newer than the one of a new system release stays. When the release no longer trusts the key of its update, every updated program goes to the release's version.

### Changed

- The command line, help, errors and manual say that the shipped recipes are a starting set, not a gate: a recipe can be written or updated for any program, in your own folder or passed as a file. Not-found and empty-list messages say how, `update` says how to move to a newer version, and `ABOUT`/`PACKAGE` requirements name published and package recipes instead of calling every recipe a catalog recipe.
- Recipe no longer reads the program updates that recupdate kept in `/var/lib/recupdate/app-updates`. A system that has some gets each program from the next system release.
- `recipe --system release-state --json` no longer has the field `apps`.
- `recipe --system installed --json` gives each package `part_of_system`: one of the system's own programs, which is updated like any other and not removed.

### Fixed

- A group with an RPM that has files under `/lib64`, `/lib`, `/bin` or `/sbin` installs. They go in the same folder under `/usr`; the change was refused before with "directory conflicts with an unowned path".
- A download that failed on the way is tried again on new connections. After a redirect, as for a GitHub release file, the next attempt could be sent on an old connection that was dead too, and waited for its answer without a limit.

## [0.5.1] - 2026-12-28

### Added

- `--ginux-backend kernel` runs a recipe in Ginux with the limits enforced by the Linux kernel. It is experimental, off by default, and needs a Ginux that has this backend.

### Changed

- Files unpacked from an RPM keep the time the package gives them. Python takes a compiled module only when its source has the time recorded in it, so Python programs from a group, such as the Orca screen reader, compiled every module again at each start.
- After a build or install in Ginux, Recipe takes only the outputs out of the run, not the whole `/work` with its unpacked sources and object files. A result kept for a later install or for the recipe that needs it no longer holds `/work` either, in Ginux and on the host. `recipe download` and `--keep` keep it as before, and the storage bounds still count it.
- Installing a program for a user is faster on a disk with a write cache. Every file is still flushed on its own before the program becomes active, but the flushes now wait together instead of one after another: about 400 instead of 2,000 for a program of 1,000 files.
- After a system change, the icon caches it rebuilt are used. They were dated before the folder they were put in, so GTK programs, such as Firefox, passed them over and read every folder of the icon theme at each start.

### Fixed

- `recab copy` puts back a program and another one it needs in one go, whatever their names. When the program came first by name, what it needs was made a second time and reported as a failure, although it was there; the other root then could not be started until the copy was run again.
- GTK programs find the icon of a program installed with `--no-effects`, or when rebuilding the caches failed. They took the old icon cache, which lacks it. A cache whose time cannot be set no longer makes the change fail.

## [0.5.0] - 2026-12-27

### Added

- A recipe can say which of its commands are AI agents (`ABOUT.agents`). Typing such a command, or using its menu entry, starts it through `recagent open` where `/usr/bin/recagent` has `open` (recagent 0.6.0), and directly where it does not. `recipe info` shows them.
- Signed updates between two releases for the groups that are the system's own programs: `firewall` (recfirewall), `login-screen` (reclogin), `rec-apps` (Recipe and Recdirstat) and `web-console` (recweb). Such an update replaces the group's package, only where it is installed, and the next release's recipe replaces it again.
- A signed update of one of the system's tools can bring the tool's own files under `/usr` that changed, such as a service file or an app's menu entry, besides its programs.
- After such an update of a package with a service, on a system with one root, the answer says that what runs keeps the version it was started with (`restart_needed`). Recipe restarts nothing.

### Changed

- A file whose connection is cut while it downloads is continued from the bytes that arrived, within the same run, instead of starting again from zero and then failing on the network byte limit. The attempts are counted anew each time a continued file got another twentieth of its size further. A cut early in a file, which leaves room under the limit to start again, still starts it again once. The SHA-256 of the complete file still decides.
- `recipe list`, `snapshot` and `source list` no longer compile a recipe again for every program that needs it. The answers are the same.

### Fixed

- A system change on a system with one root adds its accounts to the account files as they are when it is written, under the account locks, so a password or user changed meanwhile stays.
- A deleted or replaced file of one installed program no longer stops the install, update or removal of another; it is left out with a warning that names the repair.
- When the one write of several recipes cannot be made, `recipe --system` and `apply-release` write the finished programs one at a time; a stop keeps what was already finished.
- `recipe update` fails when the newer recipe of a program's source cannot be fetched, instead of saying the program is current.
- `recipe remove` succeeds when the program is removed and only its downloads and build material could not be deleted.
- A system update gives an existing folder the new owner and mode its package states, when the folder is unchanged and no other package records it.
- A program whose file under `etc/` is there already with no program owning it, such as an edited file of one that was removed, installs; its own version goes beside it as `NAME.recipe-new`.
- `sudo recipe install` of a recipe that runs in Ginux no longer fails with `invalid instance name`.
- A file download is no longer cut off after five minutes while it is still arriving.
- `recipe cleanup NAME` and `cleanup NAME --build` delete the program's unfinished outputs that `recipe storage` lists.
- A build in Ginux keeps its finished result until the program is installed and in place, so a failed activation or a stop there does not build it again.
- The lock shared with recab is created readable by its owner alone.
- Installing or removing a program no longer deletes the files a running program of the profile uses; a later change deletes them.
- Without systemd (AcornOS), an install or update for one account starts `recmcp connect --quiet` in the background when recmcp is there, so a new AI program is connected in the same terminal.
- `recipe install` for one account refuses a recipe whose only result is `system` or `tools`, which put no program in place, before anything is downloaded.
- `list`, `info` and `hash` print colour on a terminal only, not with `NO_COLOR` set, and `list` shows each recipe's description.
- A failed download says what happened: no longer served, not reachable, an undeclared redirect, or could not be fetched.
- An unpacking error names the system's reason (a full disk); a failed `write_file` names the file.
- `recipe --system state` says of a system tool of the base that it is part of the base.
- `recipe storage` shows the folder of the installed build image when that is all it counts.
- A closed error stream no longer stops a change with a panic.
- A signed update of recboot may bring `rec-power` (AcornOS).
- When an install fails after a needed program was built, the next try uses what that program's run kept instead of downloading and building it again.
- A system change gives a new account neither id 0 nor an id another account has, and says when an account joins `wheel`.
- A system change holds a fetched recipe to the release's rule for system groups also when its catalog entry leaves out the kind.
- A file in a folder that only looks like a signed app update is refused by `recipe --system`; only the update the release source holds counts as one, also for a program another recipe needs.
- A recipe that a remote source lists among a recipe's files is taken from the release, when the release carries it, also where the entry does not name it as needed.
- The installer run with `RECIPE_SUDOERS_GROUP=none` empties the sudoers rule a package brought, instead of leaving it while saying there is none.
- Under doas, Ginux's guard takes the caller from `DOAS_USER`, not as root.
- When a system change cannot be written and what it began cannot be repaired either, the failure says so.
- recab's refusal of a change of several programs ends with exit code 21 again.
- With several names, `--system` sends the failure events for a name that cannot be found.
- A name with a dot, such as `python3.12`, is no longer cut at the dot.
- An update keeps the `NAME.recipe-new` beside an edited file while the new version it holds is still the one shipped.
- A clean-up that was cut off no longer makes later runs of the recipe fail.
- `apply-release` removes the staging folder an interrupted run left.
- `recipe updates`, also with `--system`, lists a program whose source changed only its pins or another file beside its recipe.
- With a home or data folder reached through a link, `recipe update` no longer installs an unchanged program again.
- Two runs that fetch the same source at once no longer disturb each other's files.
- `recipe list` and `recipe storage` read again when an install or removal replaced the store under them.
- A description of kept files that a power loss left empty is written again.
- Removing a program from a remote source deletes its kept downloads and build material too.
- A git commit that no branch or tag holds is fetched from the server.
- Archives made of several compressed pieces, as pbzip2 makes them, are read whole.
- A tar archive that lists a read-only folder before its files unpacks.
- `enable_service` links a systemd unit where its `WantedBy=` and `RequiredBy=` say.
- After an update of recagent on AcornOS with one root, the answer says that a restart is needed.
- Listing programs no longer reads their kept downloads and build results completely, which took long for large ones.

## [0.4.2] - 2026-12-26

### Added

- The desktop finds what is installed for one account: menu entries, icons, file types, links, settings schemas, fonts, shell completions and D-Bus services. `/etc/profile.d/recipe.sh` puts the profiles' `share` folders on `XDG_DATA_DIRS`, and the new `lib/environment.d/50-recipe.conf` does so for systemd's user manager, which starts D-Bus earlier. Both are files of the system, so they come with a system release.
- Every install, update and removal makes the profile's own databases: `mimeinfo.cache`, the MIME database (with this computer's `update-mime-database`) and the compiled settings schemas (`glib-compile-schemas`). One that a package ships is not shown, so two packages that ship one no longer conflict. A running KDE desktop is told of the change.
- Recipe says when a package brings a file that has no effect in a profile, such as a systemd unit, an autostart entry or a polkit rule: a line, the event `not_connected`, and `activation.not_connected` in the result.

### Fixed

- A program was not found by one with another `PATH`: a link in the browser did not open the program, so a sign-in that ends with such a link never arrived. Menu entries and D-Bus services in a profile now name their command by its full path. This holds for a root's own profile (`--system`) as well. The package keeps the file it shipped; a profile an earlier Recipe made gets this with the next change.

## [0.4.1] - 2026-12-26

### Fixed

- A file that a program writes into its own package folder no longer stops every later install, update and removal. wasm-pack, for one, writes `wasm-pack.stamp` next to its program, and the next install of anything failed with "package command is not executable: bin/wasm-pack.stamp". Such a file is not in the receipt, so it is not carried into the new profile, and Recipe names it. A file the receipt records that is missing or changed still stops the change.

## [0.4.0] - 2026-12-24

### Added

- On an A/B system the recipes of system changes are kept by digest in `system-kept/`, and `recipe replay` (run by `recab copy`) installs exactly them into the other root again after a copy, so the other root keeps its own programs.

### Changed

- On an A/B system the other root is open: `--system install`, `update` and `remove` write into it as it is, also when it lacks changes of the running root, and no longer print which software it lacks. Needs recab 0.4.0.

### Removed

- Recipe no longer writes a system change again that a copy took from the other root, so what `recab copy --fresh` threw away stays away. The A/B record `other-root.json` is gone, and with it `not_done` in `installed`, `state` and `apply-release` results. The receipts say what each root holds.

## [0.3.2] - 2026-12-24

### Fixed

- `put_link` over a file a package shipped works in a system recipe: the tree's target metadata now describes the new link, owned by root. Before, it still described the replaced file, and the change stopped with "target type changed without metadata update: usr/bin/ld": `dev-c`, and `dev-rust` which needs it, could not be installed. `put` over a link or a folder had the same fault. Other names of a replaced hard-linked file stay one file.
- On an A/B system, `recipe --system installed`, `state`, `updates` and `release-state` work without root and say the same as with it. `recab status` also reads the boot files, which only root may, so they failed with "Permission denied", or left the other root out. When recab stops for that reason, a report now finds which root is booted, which is the other and where it is mounted from what everyone may read. A change still needs recab's own answer.

## [0.3.1] - 2026-12-24

### Fixed

- A system update downloads and unpacks what several packages share once. Before, `recipe --system apply-release` fetched the shared desktop libraries again for every package that needs them and kept every copy on the disk until the end: an update of LevitateOS took over an hour, and failed with "No space left on device" on a 40 GB disk. `recipe --system update A B C` did the same when an older version of the shared package was installed.
- An update that was cut off no longer leaves its unpacked packages on the disk while the next one starts: `apply-release` deletes them before it writes anything.

## [0.3.0] - 2026-12-23

### Added

- The system's own tools (`recipe`, `recab`, `recab-gui`, `recagent`, `recboot`, `recmcp`, `recupdate`, `updater-gui`) update by themselves between two system releases, with a signed app update: `recipe --system updates` lists them and `--system update recab` takes one over from the root's base. A newer release takes them back. A name in the kept updates this Recipe does not know is left out, and no longer turns off the others.
- A signed app update that recupdate keeps for the installed system release (`/var/lib/recupdate/app-updates/SERIAL/`) replaces the release's recipe of `firefox`, and of no other name: `recipe --system updates` lists it (`app_version` has the program's version), `--system update firefox` and `install firefox` take it, and everything it needs comes from the release. It is used only when the folder, its parents and its files are root's alone and match the recorded SHA-256. It never makes a release incomplete; `apply-release` of the same serial leaves it, a newer release replaces it. `release-state --json` has `apps`, the installed versions of such programs.
- `--approve NAME=DIGEST` on `install`, `update`, `build` and `download`, repeatable: every recipe that would run, dependencies included, must be named with its `approval` from `recipe info --json`, one digest over the recipe file, its pins file, its base and the modules they import. Otherwise nothing is started, and the error (and the JSON `failure` of kind `not_approved`) names each with its digest. Refused with `--system`. It replaces `install --sha256`, which is removed.
- `recipe install NAME...` takes several names for one's own store: each is installed on its own, with the events and the result of `recipe update`. An install always answers with `outcomes` now, also of one name and also when it failed.
- `recipe list --json` and `recipe info --json` have `sha256`, `runs_in` (`host` or `ginux`) and `account_reason`: why this account cannot run the recipe for itself, because it or one it needs runs in Ginux and the account cannot use Ginux, else null. `recipe info` shows it too. `recipe info --json` also has `schema_version`, `runs_here` with its reason and override, `approval` and `also_reads`. `recipe index` writes `runs_in`, so an index made before is out of date for `recipe index --check`.
- Root in a user namespace whose id map has no host run id (a container of a rootless engine) gets an error that says so and that an ordinary account can install for itself, instead of `Invalid argument (os error 22)`.
- On an A/B system, recab's refusal of a write into the other root while the running root is not the boot default yet (`recab other-check`, exit 21) passes through: a change stops with recab's text and exits 21, and `installed` and `state` skip writing again what a copy wiped, say "The running root is not the boot default yet, so this reports the roots as they are now, without first writing again what a copy wiped from the other root." and still report.
- `recipe --system release-state` says whether the root's system release is installed as a whole (`--json`: `unfinished` names the packages still of an earlier release). `apply-release` takes the installed serial without `--reinstall` while it is not, which finishes an interrupted apply after its base was written and an update by the Recipe of release 1.0.
- A finished recovery (`recipe --system recover`, the install-medium rescue `recipe --system --root /mnt recover`, and the recovery a change does first) runs the root's effects recipe and rebuilds its library cache, as after any change.

- System changes are journalled (`usr/lib/recipe/change.json` inside the root written, schema 1). A change stages every new file, link and account file beside its final path as `.recipe-write-NAME` (moved from the producer's output on the same filesystem, copied otherwise; digest, mode, owner and attributes set), a path that becomes a folder as one staged folder, and the receipt as `system.json.new`, then flushes once; only then does it rename everything into place (a folder that becomes a file or link is moved aside as `.recipe-old-NAME`), make hardlinks through a temp name, and remove the old files, folders and empty folders, so new files exist before old ones go and a symlink replacing a file is replaced atomically. A change cut off while staging is undone ("An interrupted system change (install firefox) was undone. Nothing of it had been put in place."), one cut off while committing is finished ("... was finished."): at the start of every `install`, `update`, `remove` and `apply-release` (once the change lock is held; an `apply-release` step is recovered at file level before its step record is read), and by the new command `recipe --system [--root DIR] recover [--abandon]`. A path that holds neither version stops recovery with the path and the way forward; `--abandon` deletes the journal and the staged files and keeps the root with the old receipt. `installed` and `state` never recover: they add "A system change (OPERATION) is running." or "... was interrupted. Run 'recipe --system recover' to undo or finish it; the next system change does this too." and, with `--json`, the field `system_change`. A folder that becomes a file while it holds a file the change does not remove is refused before anything is written. Every install and update now takes files an interrupted change already put in place as exactly the incoming version as done, for a package the receipt does not hold yet too (no other package owns the path, not a folder), so a retry without a journal (an older Recipe, or after `--abandon`) works for most interruptions. Before staging, the copied files, the account files and the receipt must fit in the root's free space less a 5% reserve ("This change needs 1.6 GiB free on /, and 0.9 GiB is free. Free some space, or run again with --no-space-check."); `--no-space-check` skips the check. A mutable root that no longer boots is recovered from the install medium: `recipe --system --root /mnt recover`. New cargo feature `test-hooks` (never in a shipped binary): `RECIPE_TEST_ABORT_AT=staging:N|committing:N` and `RECIPE_TEST_FREE_BYTES=N`; the e2e suite is built with `--features test-hooks`. New e2e cases: `tests/e2e/system_journal.rs` (no root, no sudo, no Ginux).
- The user store receipt (`.installed.json`) is read through the shared versioned reader and in schema 1 or 2. Schema 2 records each file as `{"path": ...}`, with `"link"` for a symbolic link; a schema 1 receipt is lifted into that form on read and never rewritten by a read. This release follows the two-release rule: a new store and a store found at schema 1 are written as schema 1 and refuse package symlinks (the message names the link and says to copy its target or use a launcher in `bin/`); a store found at schema 2 is written back as schema 2, keeps its links, and takes new ones that are relative and resolve inside the package by `openat2(RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS | RESOLVE_NO_XDEV)` to a regular file or folder, a command's link to an executable file (`docs/recipe-format.md`, section 3.1, "Package symlinks"). A receipt newer than schema 2 is refused with the way forward. `recipe installed --json` lists `files` in the schema 2 form.
- A notice when a package's command hides a system command of the same name on `PATH` (`/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin`, by name, folders reached twice looked at once): on install or update, `ripgrep's 'rg' now comes before /usr/bin/rg on your PATH. Run /usr/bin/rg for the system one, or 'recipe remove ripgrep'.`, or with `--json`/`--machine-events` the event `{"event": "shadows", "package", "command", "hidden"}`; the install result's `activation.hidden`, `hidden` in `recipe list --json` and `recipe installed --json`, a column in `recipe list`, and a line on the Recipe app's package page. A `--system` change tells the same for the system profile of a root with the immutable-system marker. Nothing is refused for it. New e2e cases: `tests/e2e/packages_links.rs` (no root, no sudo, no Ginux).

- A pinned download falls over to a mirror when its URL no longer serves the file: the offline cache, then the URL, then each mirror at `<base>/sha256-<first two hex digits>/<hex>`. The built-in mirror is the LevitateOS mirror (GitHub release assets in `LevitateOS/mirror`); `RECIPE_MIRRORS` replaces the list (at most 2, empty turns it off). The fallback follows a failure that means the file moved (an HTTP error answer, a connection, TLS or name failure after the retries, a declared host that did not resolve, a redirect to an undeclared host, bytes that do not match the pin), never an interruption, a write error, the byte limit or an undeclared URL host. Mirror endpoints are Recipe's own, outside `NEEDS.network`, and enter no saved-state identity; a Ginux run uses a mirror only on ports `NEEDS.network` already declares. With a mirror present, a declared host that cannot be resolved is left out with a warning instead of failing the run. When every source fails, the error lists each attempt and the way forward.

### Fixed

- A run's network byte cap has room for more than the payload: it is the declared bytes (and a group's pins) plus 64 KiB per file (TLS handshake, HTTP headers, a redirect) plus a quarter of the payload (retries, record framing), one rule for Ginux runs, which count every byte sent and received, and host runs (`docs/recipe-format.md`, section 2.1). A package group no longer fails near the end of its pinned downloads with "Disk quota exceeded"; `SOURCES` recipes get the same allowance on top of their declared `network_max_bytes`. A transfer stopped by the cap now says that the run's network byte limit was reached, with the cap and the fields that set it.
- The recipe digest of a produced package (receipt `recipe_digest`, "already holds" in a system change) and the state key name the recipe's content and its files' names beside it (recipe, pins, base, modules), not the folder it lies in: the medium's copy and a release's copy of the same group match, so `apply-release` no longer produces every group again. `--system installed --json` reports `from_release` for a package installed from any copy of a recipe the release carries with the same content.
- An update by name of a package with no recipe in any source no longer uses a recipe path the receipt recorded that is gone (such as the install medium's): it says so and how to give the recipe.
- `record-base` no longer records the staged tree's `.recipe-target-metadata.json` in the base entry (it rewrote that file afterwards, so a later `apply-release` saw it as changed); `apply-release` neither writes nor compares it, nor any other path the base never holds, also where an older base entry recorded it.

### Changed

- A system change that wrote only Recipe's profile (`usr/lib/recipe/profile`, where `package` outputs go) no longer runs the root's effects recipe, which copied the whole root three times: no cache is made from the profile. JSON `effects.status` is `unchanged` then. The library cache is still rebuilt, and effects an earlier change left due (`usr/lib/recipe/effects-due`) still run. `--no-effects` now leaves the effects due, so the last change without it runs them whatever that change is, and `recover --abandon` of a change that was partly put in place runs them.
- A root's effects recipe runs on the host, on the root itself, instead of in Ginux on a copy of it: nothing of the root is copied, hashed or archived. Its worker runs under a host run's own uid in a mount namespace where the root and the running system are read-only, can open no socket, and starts only programs of that root (`exec`, `exec_checked`, `exec_output`). Only root can ask for it, and only for that root's own `/usr/lib/recipe/effects.rhai`, one file nobody else may write. Where the kernel refuses the namespace Recipe says so and the uid alone protects the root. Effects recipes that use a shell or other program helpers no longer run.
- A release carries its group recipes in `usr/lib/recipe/system-recipes/`; `usr/lib/recipe/release-recipes/`, where the Recipe of release 1.0 looks for them, is shipped empty, so that Recipe writes only the base and the next update installs the groups. A file of a new base that a package updated with it owned with other contents becomes the base's instead of going with that package's update.
- Downloads (`download`, `download_exact`, the metadata fetches, and the built-in fetch of `SOURCES` and pinned packages) are tried again after a transient network failure: name lookup, refused/reset/timed-out connection, cut-off body, HTTP 408, 425, 429, 500, 502, 503, 504. Up to 4 attempts, after 1, 3 and 9 s, each retry printed with host, path and reason; the final error says how many attempts were made. A 404, a checksum mismatch, a refused host or a size limit still fails at once.
- The stdio frame protocol between coordinator and worker is gone. The coordinator stages the request as the reserved input `.recipe-request.json`; the worker writes its result as the file `/work/.recipe-result.json` (written atomically, naming its version and invocation id); diagnostics and progress are JSON lines on the worker's stdout, and a line that is not such a record is kept as plain log text. A host-mode worker learns its root from `RECIPE_HOST_ROOT`. The records version is 14. `RECIPE_FRAME_TIMEOUT_SECS` is renamed `RECIPE_OUTPUT_TIMEOUT_SECS` (same default 300 s and range): the limit is now how long the worker may go without a complete output line. Internally `src/launch.rs` is `src/launch/` (`configured::run` is the one entry point of the configured `ginux launch`), and `src/needs/contract.rs` holds the runtime pins in one table.
- Recipe runs recipes on Ginux's public lifecycle (`create`, `inject`, `start --wait`, `status`, `extract`, `delete`) with the native configured runtime and contract catalog 2, not on the downstream `ginux launch` (catalog 1002); `GINUX_BEHAVIOUR` is 2, the worker records version is 15 and every saved state changes once. Each run is an instance `recipe-<uid>-<pid>-<random>` that is always deleted, and the next Ginux-using command deletes the leftovers of dead runs. Privileges: every privileged step is the Ginux helper run through `sudo`, so Ginux runs need root or the sudoers rule `recipe runtime stage --sudoers GROUP` writes (`/etc/sudoers.d/recipe-ginux`, `%wheel` or `%sudo`); recipes that start no program still run on the host for everyone. Environment: `RECIPE_GINUX` (the `ginux` CLI), `RECIPE_GINUX_STATE_ROOT` (default `/var/lib/recipe/ginux`), `RECIPE_GINUX_RUN_ROOT`, `RECIPE_IMAGE` (`local/recipe-compiler@sha256:<manifest digest>`) with `RECIPE_IMAGE_LAYOUT`, `RECIPE_MINIMAL_IMAGE[_LAYOUT]`, and `GINUX_INSTANCE_HELPER` passed through; Recipe stops on `GINUX_BIN`, `GINUX_ROOT`, `GINUX_ROOTFS`, `GINUX_MINIMAL_ROOT` and `GINUX_MINIMAL_ROOTFS` and names the replacement. The compiler image is an OCI image layout whose identity is its manifest digest (`recipe-image` writes `oci-layout`, `index.json`, `blobs/sha256/…`, `image.oci.tar` and a `provenance.json` with `manifest_digest` and `layer_sha256`; the runtime asset is `image.oci.tar.zst`), imported once per host. `recipe runtime stage` takes `--ginux-cli`, `--ginux-helper`, `--ginux-image`, `--ginux-runtime`, `--ginux-allocator` and `--sudoers GROUP`; `recipe runtime status` reports the files, the state root, the import and the sudo rule. Limits, stated in `docs/runtime-limits.md`: there is no storage limit inside a run (`storage_max_bytes` and `storage_max_objects` bound the archive taken out, and a free-space watchdog cancels a run on a nearly full disk); network grants are per port on the shared host network (a program a recipe starts can reach any address on a granted port, with no connection or byte cap; only Recipe's own downloads are held to the declared `HOST:PORT` and the byte cap, and `network_usage` is what the worker counted); live system roots are copied, not bound; the offline cache reaches a run only by declared pin; inputs and outputs carry no hard links; each run expands the image where the state root has no reflinks.
- The sudoers rule `recipe runtime stage --sudoers GROUP` writes names Recipe's guard, `/usr/libexec/recipe/recipe-ginux-guard` (root-owned 0755; `runtime stage` ships it with the new required `--recipe-guard FILE`, `runtime status` reports it and checks the rule with the full form of a call, and the standalone installer installs it with its directory), no longer the Ginux helper. A rule naming the helper gave every group member passwordless root through any helper verb (`prepare-root /`). The guard allows only Recipe's instance verbs on instances named `recipe-<uid>-*`, sanitises the imported instance config (`recipe-ginux-guard --check-config FILE` runs that check without root), clears the environment and then runs the helper; instance directories are root-private (0700) and the helper streams the console output to the caller. The result is a passwordless sandbox for group members, not a passwordless root; `docs/runtime-limits.md` lists the remaining exposure. New e2e cases: `tests/e2e/guard.rs` (no root, no sudo).
- The guard takes the caller only from `SUDO_UID`/`SUDO_GID`, reads the imported config with the caller's identity and re-renders it from validated fields. For a caller other than root the image's exact reference must be listed in the root-owned allowlist `/usr/libexec/recipe/runtime-images`, which `recipe runtime stage`, `sudo recipe runtime fetch` and the standalone installer write (`recipe runtime status` reports it). `import-image` is not available through the guard: images are imported as root by `sudo recipe runtime fetch` (the installer runs it), and a run by anyone else without an imported image stops and says to run it. Instance directories are root-private (0700), `start --wait --stream-console` streams the console to the caller, and on a non-zero outcome the helper appends the last 64 KiB of the audit log to standard error. The e2e harness imports the image once per test process with `sudo recipe runtime fetch` when it does not run as root. Give the sudoers rule only to people you would also trust with root (`docs/runtime-limits.md`, "Privileges").

### Removed

- Checkpoints: the recipe helpers `save`, `saved`, `checkpoint` and `reached`, the coordinator's snapshot control channel (`--control-fd`) and the checkpoint and acknowledgement operations of the worker protocol. An interrupted step (download, build, install, cleanup) starts again from its beginning; finished steps keep their results as before (`docs/recipe-format.md`, section 7). The kept-state record format is now version 3 (no saved values; earlier records are not read), `recipe state --json` `on_disk` no longer has `unfinished`, and the `unfinished` storage kind now means only published outputs no command took. `--restore-file` stays as the way to seed kept downloads and the target view into a run; it restores no checkpoint. The kernel recipe `linux` (distro/builder) is split into `linux-source`, `linux-compile` and `linux` so a long compile is kept as a finished result.
- The downstream launcher path: `src/launch/configured.rs` and `ginux launch`, the launcher's `GINUX_BIN`, `GINUX_ROOT`, `GINUX_ROOTFS`, `GINUX_MINIMAL_ROOT` and `GINUX_MINIMAL_ROOTFS`, `RECIPE_ARCHIVE_IMPORT` and `RECIPE_RANDOM_DEVICES` with the launcher probes, the one-stream archive import (`[storage] archive_import`), owned `memory:` storage and its limits, the mediated network (endpoints, connection and byte caps in the instance), read-only binds of live roots and of the offline cache, the Recipe-side image unpacking (`image_cache`, `VerifiedImage`, `prepare_root`) and the user-namespace launch with its AppArmor profile (`recipe runtime stage --apparmor`, `data/apparmor-ginux`), the `refused` field of failed `--machine-events` and the `ginux: network-summary` and denial-summary reports.

## [0.2.0] - 2026-11-17

- First release under the package name `recipe-pm`, for any x86_64 Linux, as a tarball, RPM, .deb and APK (plus AUR and Void build files).
- Recipe format API 1 (`docs/recipe-format.md`) replaces API 2/3, `ctx`, `RUNTIME` and the hooks.

### Added

- After every system change to a root (`--system install`, `update`, `remove`,
  `apply-release`, and a part written again after `recab copy`), Recipe rebuilds
  the root's glibc library cache `/etc/ld.so.cache` with the root's own
  `ldconfig -X -i -r ROOT`, with or without `--no-effects`; a musl root is left
  alone. JSON `effects.library_cache`; a failure is reported and keeps the change.
  `etc/ld.so.cache` is a machine file, never part of `base`.
  A part written again after `recab copy` now ends through the same root effects
  as every other change: the root's effects recipe (unless `--no-effects`) and then
  the library cache, once after all such parts; a failure is a warning and the
  parts stay written.
- `ABOUT.libc` (a list from `"glibc"` and `"musl"`) names the C libraries a
  recipe's build works with, and `RUNTIME.host.libc` gives the C library of the
  system the package is installed on, decided from its dynamic loaders (`"unknown"`
  when both or neither are present). `install` and `update` compare them for the
  recipe and its runtime dependencies before acquiring anything, and on a
  difference state the facts and the flag that installs anyway, `--any-libc`
  (JSON failure kind `libc_mismatch`). `ABOUT.libc_carried: true` marks a
  package that brings its own C library and loader; the facts then say where it
  was made and tried. `recipe info` shows both; `list --json` and `index` carry
  them in `about`. `list --json` also has `host_libc` at the top and, per
  recipe, `runs_here` and `not_runnable_reason` (the message an install would give).
- `RUNTIME.paths.prefix`: the folder a package output will live in once
  activated (unit with `--no-activate`); it keys saved state, so a build
  belongs to its store.
- `carry_libraries` rewrites files linked elsewhere (upstream prebuilt
  releases) with a new loadable segment for their loader and `$ORIGIN`
  library folders, takes the C library whole from the folder of its loader,
  and checks that the package holds everything it loads.

### Changed

- API 2 recipes run under coordinator-owned state, checkpointing and
  publication, either in a Ginux domain or, when no code of the recipe can start
  a program, as a confined host process (`--execution auto|ginux|host`); see
  `docs/manual.md`, "Execution modes".
- Worker protocol v7: one failure record per result, optional ack generations,
  cleanup reasons only on cleanup. Saved state from earlier versions is not reused.
- Default destinations are per recipe under the state directory.
- The library API returns the final context as JSON.

- `--system` scope: on an A/B system, install, update and remove write into the
  unlocked other root (found with `recab status --json`), keep
  `other-root.json` in the package root, and write again only the system part
  that `recab copy` wiped; `installed` and `isinstalled` say which software is
  in the booted root and which in the other root.

### Removed

- `recipe install --autofix` and its options, `--llm-profile`, `recipe/llm.toml` and the
  LLM providers were removed; Recipe never asks an AI.
- `recipe go-back`, `recipe hold`/`unhold`, `recipe storage --clear-earlier` and the
  `held`/`kept` fields were removed; the package store keeps only the active generation.

### Fixed

- A host run moves its outputs into publication instead of archiving and
  unpacking them, wherever the run's directory and the state root share a disk
  (before, only a system change's producer did): a result is no longer on disk
  three times at the end of a run. With saved state the run's archive is still
  kept as the result until cleanup. Placing `FILES` was already a rename in both
  kinds of run; `docs/recipe-format.md` section 6.5 now says what is still copied
  (a Ginux run's outputs are unpacked from its export archive).
- A recipe that states `PACKAGE.name` no longer fails in the worker with
  "the file is main.rhai": the coordinator sends the worker the recipe's name
  (request `recipe_name`, transport 12), and the worker no longer takes it from
  the staged `main.rhai`. Events and messages of a recipe without
  `PACKAGE.name` name the recipe instead of `main`.
- Tar hardlink members extract relative to the destination.
- Zip symlink members extract as links; archive modes drop setuid/setgid/sticky.
- `git apply` during autofix no longer writes to the CLI's JSON stdout.

## [0.1.4] - 2026-03-13

### Added

- Reproducible Podman test runners for Alpine, Fedora, and Rocky
- Alpine `.apk` packaging script for release artifacts

### Changed

- Added LLM-oriented man pages and improved CLI help coverage
- Added pure file and package helper coverage, including Alpine `apk_*` helpers
- Package-manager helpers now fail fast on missing host tooling and support `doas`

## [0.1.0] - 2026-01-16

- Initial release (an S-expression recipe format later replaced by Rhai recipes;
  see the git history for the original feature list).
