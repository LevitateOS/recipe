# Recipe helper functions

The executable contract is `const RECIPE_API = 1;` ([recipe-format.md](recipe-format.md)). This catalog follows
`src/helpers/mod.rs::register_all`. A recipe that can reach a helper that starts
a program (`PROGRAM_HELPERS` in the same file) runs in Ginux, under its
configured filesystem, task, memory and network assignments. Any other recipe
runs on the host, where the program helpers are not registered at all and
every file helper is confined to the run's own directories. See "Execution
modes" in the [manual](manual.md).

Registration is an interface inventory, not successful execution of every
package/tool variant. Use the actual compiler/acquisition image and preserve
the consumer's locks and metadata checks. [Runtime limits](runtime-limits.md)
defines the supported clock, poll, resource, network and timestamp boundaries.

There are no readiness checks. A native helper error fails the run unless the recipe
handles it. A recipe reads the engine's constants (`PREFIX`, `JOBS`,
`HOST_LIBC`, `PACKAGE_FORMAT`, `INPUTS`, `DEFINES`, `DEPS`, `WORK`) for paths and
facts. An interrupted step starts again from its beginning; there is no `save`,
`saved`, `checkpoint` or `reached`.

## Registered helpers

| Helper | Owner | Signature | Behavior |
| --- | --- | --- | --- |
| `apk_add_repo` | ``helpers/util/process.rs`` | `apk_add_repo(url) -> ()` | Runs the matching package command inside the domain; requires its binary, assigned stores and explicit network grants where used. |
| `apk_download` | ``helpers/util/process.rs`` | `apk_download(packages:Array, dest_dir) -> Array` | Runs the matching package command inside the domain; requires its binary, assigned stores and explicit network grants where used. |
| `apk_install` | ``helpers/util/process.rs`` | `apk_install(packages:Array) -> ()` | Runs the matching package command inside the domain; requires its binary, assigned stores and explicit network grants where used. |
| `apk_installed` | ``helpers/util/process.rs`` | `apk_installed(name) -> bool` | Runs the matching package command inside the domain; requires its binary, assigned stores and explicit network grants where used. |
| `apk_package_available` | ``helpers/util/process.rs`` | `apk_package_available(name) -> bool` | Runs the matching package command inside the domain; requires its binary, assigned stores and explicit network grants where used. |
| `apk_version` | ``helpers/util/process.rs`` | `apk_version(name) -> String` | Runs the matching package command inside the domain; requires its binary, assigned stores and explicit network grants where used. |
| `append_file` | ``helpers/install/io.rs`` | `append_file(path, content) -> ()` |  |
| `append_line_if_missing` | ``helpers/install/io.rs`` | `append_line_if_missing(path, line) -> bool` | appends exact line once |
| `basename` | ``helpers/util/paths.rs`` | `basename(path) -> String` |  |
| `check_disk_space` | ``helpers/install/disk.rs`` | `check_disk_space(path, required_bytes) -> ()` | `df -k` based |
| `chmod` | ``helpers/install/filesystem.rs`` | `chmod(path, mode) -> ()` | unix mode |
| `command_exists` | `helpers/util/process.rs` | `command_exists(name) -> bool` | Probe current domain PATH. |
| `carry_libraries` | `helpers/install/carry.rs` | `carry_libraries(package, prefix, search:Array) -> Array` | Experimental. Copies into `package/lib/` the loader and every shared library that the programs in `package/bin/`, and the programs and plug-ins the recipe put under `package/lib/`, load, from `search` then the build image (the C library whole from the first folder holding its loader), and writes into each file its loader and library folder under `prefix` (`PREFIX`): into the room `carry_link_flags()` reserved, or by rewriting a file linked elsewhere with a new loadable segment and `$ORIGIN`-relative folders; then checks that every program and file under `lib/` finds all it needs, with its symbol versions, inside the package. |
| `carry_link_flags` | `helpers/install/carry.rs` | `carry_link_flags() -> String` | Experimental. Linker flags for every program and library of a package: a long stand-in library folder that reserves the room `carry_libraries` writes into. |
| `contains` | ``helpers/util/string.rs`` | `contains(s, pat) -> bool` |  |
| `copy_file` | ``helpers/install/filesystem.rs`` | `copy_file(src, dst) -> ()` | exact destination path |
| `copy_file_reflink` | `helpers/install/filesystem.rs` | `copy_file_reflink(src, dst) -> ()` | Attempts reflink; falls back to a checked copy. |
| `copy_first_existing` | ``helpers/install/filesystem.rs`` | `copy_first_existing(sources:Array, dst) -> String` | copies first existing source |
| `copy_into_dir` | ``helpers/install/filesystem.rs`` | `copy_into_dir(pattern, dest_dir) -> ()` | copies matching files into directory |
| `copy_tree_contents` | `helpers/install/filesystem.rs` | `copy_tree_contents(src, dest) -> ()` | Copies contents, preserving hardlink identity, symlink bytes and modes. |
| `debug` | Rhai built-in; callback in `helpers/mod.rs` | `debug(value) -> ()` | stderr, with source position |
| `dirname` | ``helpers/util/paths.rs`` | `dirname(path) -> String` |  |
| `dnf_add_repo` | ``helpers/util/process.rs`` | `dnf_add_repo(url) -> ()` | Runs the matching package command inside the domain; requires its binary, assigned stores and explicit network grants where used. |
| `dnf_download` | ``helpers/util/process.rs`` | `dnf_download(packages:Array, dest_dir, arches:Array[, resolve]) -> Array` | Runs the matching package command inside the domain; requires its binary, assigned stores and explicit network grants where used. |
| `dnf_install` | ``helpers/util/process.rs`` | `dnf_install(packages:Array) -> ()` | Runs the matching package command inside the domain; requires its binary, assigned stores and explicit network grants where used. |
| `dnf_install_allow_erasing` | ``helpers/util/process.rs`` | `dnf_install_allow_erasing(packages:Array) -> ()` | Runs the matching package command inside the domain; requires its binary, assigned stores and explicit network grants where used. |
| `dnf_package_available` | ``helpers/util/process.rs`` | `dnf_package_available(name) -> bool` | Runs the matching package command inside the domain; requires its binary, assigned stores and explicit network grants where used. |
| `download_exact` | `helpers/acquire/download.rs` | `download_exact(url, dest, sha256, size[, prefixes:Array]) -> String` | `download` that also requires the exact length. With 1 to 5 HTTPS `prefixes`, the URL and its redirects must stay under them, and no mirror is tried. |
| `download` | `helpers/acquire/download.rs` | `download(url, dest, sha256[, resume:bool]) -> String` | Required SHA256; staged verified replacement; failure preserves valid destination. A payload the offline cache holds (`CACHE/sha256/HEX`) is copied from there with no network. |
| `enable_service` | `helpers/tree.rs` | `enable_service(tree, unit, service) -> ()` | On an `rpm` tree the links `systemctl enable` makes for the systemd `unit`: its `WantedBy=` and `RequiredBy=` targets (`multi-user.target` when it names neither) and its `Alias=` names; on an `apk` tree the OpenRC `service` in the default runlevel; an empty name skips that system. |
| `enable_dbus_alias` | `helpers/tree.rs` | `enable_dbus_alias(tree, unit) -> ()` | On an `rpm` tree the `Alias=` links of the systemd `unit`, so it starts on demand and not at boot; nothing on an `apk` tree. |
| `ends_with` | ``helpers/util/string.rs`` | `ends_with(s, suffix) -> bool` |  |
| `env` | `helpers/util/env.rs` | `env(name) -> String` | Read the explicit worker environment; empty when absent. |
| `exec` | ``helpers/util/process.rs`` | `exec(cmd, args:Array [, options:Map]) -> int` | explicit exit status; child-only cwd/env/uid/gid |
| `exec_checked` | ``helpers/util/process.rs`` | `exec_checked(cmd, args:Array [, options:Map]) -> ()` | throws on nonzero; child-only cwd/env/uid/gid |
| `exec_output` | ``helpers/util/process.rs`` | `exec_output(cmd, args:Array [, options:Map]) -> String` | checked stdout capture; child-only cwd/env/uid/gid |
| `exists` | ``helpers/install/filesystem.rs`` | `exists(path) -> bool` |  |
| `extract` | `helpers/build/extract.rs` | `extract(archive, dest) -> ()` | Detect archive format; validate paths and reject invalid extraction. |
| `extract_with_format` | `helpers/build/extract.rs` | `extract_with_format(archive, dest, format) -> ()` | Explicit format; same checked extraction boundary. |
| `fetch_bounded` | `helpers/acquire/download.rs` | `fetch_bounded(url, dest, limit[, prefixes:Array]) -> String` | Fetch a small binary file of at most `limit` bytes (1 to 1048576) without checking a digest; the caller verifies it. With 1 to 5 HTTPS `prefixes`, the URL and its redirects must stay under them. |
| `fetch_sha256` | ``helpers/acquire/verify.rs`` | `fetch_sha256(url, filename) -> String` | parse checksum file |
| `git_checkout` | `helpers/acquire/git.rs` | `git_checkout(url, exact_dest, full_commit) -> String` | Exact destination and full 40/64-hex commit; validates origin and checkout. |
| `github_download_release` | `helpers/acquire/http/api.rs` | `github_download_release(repo, pattern, dest_dir, sha256) -> String` | Selects matching release asset into dest_dir/asset_name; required digest and staged verified download. |
| `github_latest_release` | ``helpers/acquire/http.rs`` | `github_latest_release(repo) -> String` | strips a leading `v` |
| `github_latest_tag` | ``helpers/acquire/http.rs`` | `github_latest_tag(repo) -> String` | strips a leading `v` |
| `glob_exists` | ``helpers/install/filesystem.rs`` | `glob_exists(pattern) -> bool` | true if any match |
| `glob_list` | ``helpers/install/io.rs`` | `glob_list(pattern) -> Array` | returns string paths |
| `http_get` | `helpers/acquire/http/api.rs` | `http_get(url) -> String` | Bounded metadata text; requires invocation network permission. |
| `is_dir` | `helpers/install/filesystem.rs` | `is_dir(path) -> bool` | Directory check in the domain view. |
| `is_file` | `helpers/install/filesystem.rs` | `is_file(path) -> bool` | Regular file check in the domain view. |
| `join_path` | ``helpers/util/paths.rs`` | `join_path(a, b) -> String` | Pure join |
| `ln` | ``helpers/install/filesystem.rs`` | `ln(target, link) -> ()` | symlink (unix) |
| `ln_force` | ``helpers/install/filesystem.rs`` | `ln_force(target, link) -> ()` | replace existing link/path |
| `log` | ``helpers/util/log.rs`` | `log(msg) -> ()` | diagnostic stream via `src/diagnostics.rs` |
| `mkdir` | ``helpers/install/filesystem.rs`` | `mkdir(path) -> ()` | side-effecting |
| `mv` | ``helpers/install/filesystem.rs`` | `mv(src, dst) -> ()` | rename |
| `parse_version` | ``helpers/acquire/http.rs`` | `parse_version(s) -> String` | strips v/release-/version- |
| `print` | Rhai built-in; callback in `helpers/mod.rs` | `print(value) -> ()` | a diagnostic line (stderr of `recipe`); keeps the final JSON on stdout intact |
| `progress` | ``helpers/util/log.rs`` | `progress(done, total[, what]) -> ()` | reports to the coordinator's `--progress-file`; `total` 0 is unknown |
| `put` | `helpers/tree.rs` | `put(tree, path, text, mode) -> ()` | Write `text` at `path` (relative, inside `tree`), replacing what is there, with `mode` in the target metadata. |
| `put_link` | `helpers/tree.rs` | `put_link(tree, path, target) -> ()` | A symbolic link at `path` in `tree` to `target`. |
| `read_file` | ``helpers/install/io.rs`` | `read_file(path) -> String` |  |
| `read_file_or_empty` | ``helpers/install/io.rs`` | `read_file_or_empty(path) -> String` |  |
| `replace` | ``helpers/util/string.rs`` | `replace(s, from, to) -> String` |  |
| `replace_in_file` | ``helpers/install/io.rs`` | `replace_in_file(path, from, to) -> ()` | whole-file text replacement |
| `rm` | ``helpers/install/filesystem.rs`` | `rm(pattern) -> ()` | glob delete |
| `rpm_installed` | ``helpers/util/process.rs`` | `rpm_installed(name) -> bool` | Runs the matching package command inside the domain; requires its binary, assigned stores and explicit network grants where used. |
| `rpm_version` | ``helpers/util/process.rs`` | `rpm_version(name) -> String` | Runs the matching package command inside the domain; requires its binary, assigned stores and explicit network grants where used. |
| `shell` | ``helpers/util/shell.rs`` | `shell(cmd) -> ()` | uses `sh -c` |
| `shell_in` | ``helpers/util/shell.rs`` | `shell_in(dir, cmd) -> ()` | run in directory |
| `shell_output` | ``helpers/util/shell.rs`` | `shell_output(cmd) -> String` | captures stdout |
| `shell_output_in` | ``helpers/util/shell.rs`` | `shell_output_in(dir, cmd) -> String` |  |
| `shell_status` | ``helpers/util/shell.rs`` | `shell_status(cmd) -> int` | returns exit code |
| `shell_status_in` | ``helpers/util/shell.rs`` | `shell_status_in(dir, cmd) -> int` |  |
| `split` | ``helpers/util/string.rs`` | `split(s, sep) -> Array` |  |
| `starts_with` | ``helpers/util/string.rs`` | `starts_with(s, prefix) -> bool` |  |
| `target_capture_apks` | `helpers/target.rs` | `target_capture_apks(root, archive_directories:Array) -> ()` | Read installed APK metadata and exact selected archives before recipe policy; does not grant host ownership changes. |
| `target_extract_rpm` | `helpers/target.rs` | `target_extract_rpm(archive, root) -> ()` | Retain verified RPM payload metadata/capabilities without package scriptlets; reads the RPM natively (header, cpio payload; zstd, xz, lzma, gzip, bzip2), starting no program. |
| `target_extract_rpm` | `helpers/target.rs` | `target_extract_rpm(archive, root, members) -> ()` | The same, and write the record of the extraction (`target::Members`: members in archive order, capabilities, created directory mode) to `members`, outside `root`, so `target::replay` can compose the package into another root later. |
| `target_pack_tree` | `helpers/target.rs` | `target_pack_tree(root, archive) -> ()` | Move the staging tree under `root` into a new tar `archive` (`target::write_tree`): paths, kinds, staging modes, times, link targets, hardlinks, the target metadata manifest; `root` is removed as it is written. |
| `target_unpack_tree` | `helpers/target.rs` | `target_unpack_tree(archive, root) -> ()` | Make the tree a `target_pack_tree`/`target::write_tree` archive holds under the empty `root` (created if absent), exactly; reports bytes read through `progress`. In a domain that offers Ginux archive import the tree goes as one stream, directories after their contents, with remaining modes and times applied after it; otherwise member by member, with the same result (`docs/target-metadata.md`). |
| `target_extract_apk` | `helpers/target.rs` | `target_extract_apk(archive, root) -> ()` | Extract the data segment of an Alpine `.apk` natively (signature and control segments skipped, no install script runs), recording modes, owner names and links like `target_extract_tar`; reads no account file, runs on the host. |
| `target_extract_tar` | `helpers/target.rs` | `target_extract_tar(archive, root) -> ()` | Extract staging payload while retaining target ownership, modes, links and SCHILY xattrs. |
| `target_finalize` | `helpers/target.rs` | `target_finalize(root) -> ()` | Resolve target accounts and bind final payload bytes to the target metadata manifest; run after recipe policy. |
| `target_finalize` | `helpers/target.rs` | `target_finalize(root, #{ owners: "apply", accounts: [lines], seed: "var" }) -> ()` | What Recipe does itself to every `system` output (a recipe does not call it on one). For such a tree: keep owner names for the root the system change writes, keep `var/` as state seeds (created there only where missing, never owned), and declare sysusers.d `u`/`g`/`m` lines to create there with the tree's own `usr/lib/sysusers.d` accounts. |
| `target_mode` | `helpers/target.rs` | `target_mode(root, relative_path, mode:int) -> ()` | Set intended target permissions independently of writable staging grants. |
| `target_owner` | `helpers/target.rs` | `target_owner(root, relative_path, user:String, group:String) -> ()` | Set intended target owner and group names (empty leaves one as it is); resolved against the target's account files at finalization or apply. |
| `target_remove` | `helpers/target.rs` | `target_remove(root, relative_path) -> ()` | Remove a member of the tree and record the path as intentionally absent (`docs/target-metadata.md`). |
| `target_move` | `helpers/target.rs` | `target_move(root, from, to) -> ()` | Move a file of the tree to a free path, with its recorded metadata. |
| `tree_text` | `helpers/tree.rs` | `tree_text(tree, path) -> String` | The text of a packaged file in `tree`; fails naming the file when the packages no longer ship it. |
| `trim` | ``helpers/util/string.rs`` | `trim(s) -> String` |  |
| `verify_blake3` | ``helpers/acquire/verify.rs`` | `verify_blake3(path, expected) -> ()` | explicit file |
| `verify_sha256` | ``helpers/acquire/verify.rs`` | `verify_sha256(path, expected) -> ()` | explicit file |
| `verify_sha512` | ``helpers/acquire/verify.rs`` | `verify_sha512(path, expected) -> ()` | explicit file |
| `warn` | ``helpers/util/log.rs`` | `warn(msg) -> ()` |  |
| `write_file` | ``helpers/install/io.rs`` | `write_file(path, content) -> ()` |  |

## Acquisition and publication

`download` requires a full SHA256. Its optional fourth boolean requests checked
resume. Errors in status, length, range identity, hash or destination publication
cannot replace a previously valid destination. A transient network failure (name lookup, connection refused/reset/timed out, cut-off body, HTTP 408/425/429/500/502/503/504) is retried up to 4 attempts in all (pauses of 1, 3 and 9 s); a cut-off body of known length is continued with a range request when the server allows it (else the file starts again), and the attempts are counted anew each time a continued file got another twentieth of its size further; other statuses, a checksum mismatch, a refused host and a size limit fail at once, and the final error names the attempts made. `git_checkout` requires a full
commit, exact destination and direct repository URL; Git redirects are disabled.
Cached includes, URL rewrites, transport overrides, filters and duplicate origins
are rejected intact. Hooks, fsmonitor, replacement objects and submodule
recursion are disabled. URL/version/digest facts remain recipe-owned.

Network helpers and external clients need recipe-declared NEEDS endpoints,
subject to caller-only narrowing. Metadata helpers are bounded conveniences; downloading a payload
and then trusting a digest calculated from those same unauthenticated bytes is
not source verification. HTTP download redirect targets also need grants.

`extract` is a checked archive operation, not a success marker. External RPM
pipelines must check the converter and extractor independently. Runtime support
for an actual binary/archive must be demonstrated with the selected image.

## Commands

`exec` returns a status. `exec_checked` and `exec_output` throw on nonzero exit;
the latter returns captured stdout. Each accepts an argument array and optional
`#{cwd: "/work/build", env: #{KEY: "value"}}` with child-only scope. Shell
variants use a shell string and need quoting for variable data. All command,
recipe and helper diagnostics go to stderr; stdout remains final JSON.

## Paths and products

Build material goes in `WORK`; imported inputs are `INPUTS.NAME`; dependency
outputs are `DEPS`; `build(src, out)` receives the output (`out`) and
`configure(tree)` the system tree. On a host run every file helper refuses a
path outside those. Published generations and imported inputs are immutable.
Recipe validates the output before publishing it. See
[WRITING_RECIPES.md](../WRITING_RECIPES.md) for the format and examples.
