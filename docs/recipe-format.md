# The recipe format, API 1

This is the full contract of the recipe format.
[Writing recipes](../WRITING_RECIPES.md) is the practical guide; start there. The
format has one version, `RECIPE_API = 1`, and Recipe accepts no other number.
Where a rule could have been different, the reason stands beside it.

## 0. Principles

- `const RECIPE_API = 1;` is the first line of every recipe and every base a
  recipe extends. The engine accepts the number 1 and nothing else.
- One output by default, never named in the body of a normal recipe.
- `FILES` paths start with the source's name; with one source the name is
  left out. A path ending in `/` is a whole folder.
- `verify` only reads the result. It starts no program.
- No "go back", no kept earlier versions, no hold or unhold, no "Update all".
  An update is asked for one program at a time.
- Recipe never asks an AI. No declaration, function, helper, command or
  option calls a language model or starts an agent. A failure is reported;
  what the user does with it is theirs.
- Recipe only tells that upstream has a newer version. It never changes a
  recipe and never installs a version the recipe does not name.
- After a successful install Recipe deletes the downloads, the unpacked
  source, the build material and the kept results, unless the user chose to
  keep them. Files are moved into place, not copied, where both places are on
  the same disk.
- Nothing is hidden in storage reporting. Every step can be run alone. One
  action installs and one action removes.

## 1. A recipe at a glance

A recipe is a Rhai file. It states facts in literal declarations and writes
code only for what is unusual. Recipe downloads, checks, unpacks, places
files, unpacks distribution packages, finishes system trees, records what is
done, installs, removes and cleans up.

| Part | Form | Required |
|---|---|---|
| `RECIPE_API` | `const`, the number 1 | yes |
| `NEEDS` | `const`, literal map | yes, in every recipe and in every child |
| `ABOUT` | `const`, literal map | for a recipe in a published source (`recipe index`) |
| `PACKAGE` | `const`, literal map | for a `package` or `system` output |
| `SOURCES` | `const`, literal map | no |
| `FILES` | `const`, literal list | no |
| `PACKAGES` | `const`, literal list or map | no |
| `ACCOUNTS` | `const`, literal map | no |
| `UPSTREAM` | `const`, literal map | no |
| `RERUN` | `const`, `true` | no |
| `deps`, `build_deps` | `let`, literal list of names | no |
| `//! extends: FILE` | first line comment | no |
| `import "FILE" as NAME;` | Rhai import, literal path | no |
| `build(src, out)` | function | no |
| `configure(tree)` or `configure(tree, src)` | function | only with `PACKAGES` |
| `verify(out)` | function | no |
| `latest()` | function | no |
| `cleanup(reason)` | function | no |

"Literal" means what it means for `NEEDS` and `ABOUT`: plain data, no helper
calls, no variables, no arithmetic. Recipe reads every declaration without
running the recipe, so `recipe list`, `info`, `index`, `validate`, the pin
generator and the app can show them. A source publishes its index of recipes;
the recipes shipped with a system are a starting set, and a recipe in your own
folder or passed by file path works the same way.

A recipe may define other functions and constants of its own. The names
above are reserved. A recipe that defines a function named `acquire`,
`install`, `remove`, `is_acquired`, `is_built` or `is_installed`, or that uses
the reserved names `ctx` or `RUNTIME`, is refused with the line to change.

### What a function can see

- Its arguments.
- The engine's constants (section 4).
- The recipe's own top-level constants whose value is literal data, and its
  declarations (`PACKAGE`, `SOURCES`, ...).
- Imported modules, through their alias (`lock::packages()`).

This holds for the functions the engine calls, for every function they call,
for the base of `extends` and for imported modules. A value computed at the
top level (`let x = ...`, or `const X = f(...)`) is not visible inside a
function: compute it inside the function, or in a function of its own.

### Top-level code

Statements outside functions, other than declarations, run once per run,
before the first function, with the engine's constants set. They run only for
the steps that run recipe code (build, configure, verify, latest), never for
`list`, `info` or `download`. A throw there fails the run.

## 2. The declarations

### 2.1 `NEEDS`

What the recipe may use. Ginux and the host confinement enforce it
as far as each can (the limits below say how far); callers can only narrow it.

| Field | Meaning |
|---|---|
| `inputs` | name to `"file"`, `"directory"`, `"file?"` or `"directory?"` |
| `defines` | name to its default value (below) |
| `outputs` | name to `"file"` or `"directory"` |
| `network` | `"host:port"` endpoints, redirect hosts included. In Ginux the grant is the PORT of each endpoint (`tcp:PORT` on the shared host network), see below |
| `network_max_bytes` | bytes the recipe downloads, default 8 GiB; Recipe adds an allowance (below) |
| `memory_mib` | default 2048; the per-process address-space bound of the instance |
| `storage_max_objects` | default 16384; bounds the members of the archive taken out of the run |
| `storage_max_bytes` | default bounded by memory; bounds the bytes of the archive taken out of the run |
| `work_max_bytes` | the size of a Ginux run's work space, everything it writes into its root (`/work`, `/out`, temporary files); default 16 GiB, 256 MiB to 1 TiB (below) |
| `timeout_secs` | default 3600, 1 to 86400 |
| `runtime` | `"minimal"`, or left out: the image a Ginux run is unpacked from (below) |

`runtime: "minimal"` is for a recipe whose own programs are the tools of a root
it is given: its Ginux root is unpacked from the
minimal runtime image, a shell, GNU coreutils, findutils, sed and grep with
their libraries and what the Recipe worker needs for itself and its downloads
(about 9 MB), instead of the full compiler image (about 1.3 GB).
Each run still gets a private root made from its imported image (the import,
done as root by `sudo recipe runtime fetch`, verifies every blob and the
manifest digest).
Where no minimal image is named (`RECIPE_MINIMAL_IMAGE`, or the
`minimal-reference` an install ships), the run uses the full image. A recipe
that starts no program runs on the host either way.

`outputs` holds exactly one name in a normal recipe. The name tells Recipe and
the caller what the output is (`package`: a package activated in a profile;
`system`: a tree written into a system root; `tools`: put on the PATH of a
consumer; any other name: a product the caller picks up). The body never uses
the name (section 3.1). A few OS-building recipes declare several outputs
(section 3.2).

Every host of a `SOURCES` URL, and every redirect host, must be in `network`.
`recipe validate` and `recipe info` say which one is missing.

**The network byte cap.** `network_max_bytes` is the payload: the bytes of the
files the recipe downloads (with a recipe's own margin). A recipe
with `PACKAGES` adds the bytes of the pins in use (section 2.7). The run's cap
is that payload plus Recipe's allowance for what travels besides the files:

    cap = payload + 64 KiB × files + payload / 4

`files` is the number of `SOURCES` entries fetched on this system plus the
pins in use (declared bytes without a `SOURCES` entry count as one file).
64 KiB per file covers its connection's TLS handshake, the HTTP request and
response headers and one redirect to a mirror; a quarter of the payload covers
retries of transient failures and TLS record framing. A cut-off body is
continued from the bytes that arrived, which are counted once; a server that
cannot do that sends the file again, and that counts again. Recipe counts the
response bodies of its own downloads against the cap, in a Ginux run and in a
host run. The cap stays bounded by what the recipe declares and pins. A transfer stopped by the cap fails with "the run's network byte limit was
reached", the cap in bytes and the fields that set it. `--network-max-bytes`
narrows the cap.

**What Ginux does not enforce** ([runtime-limits.md](runtime-limits.md)). The
cap above is enforced by the worker on Recipe's own HTTP client (every download
and fetch helper): it reaches only the declared `HOST:PORT` at the pinned
addresses and counts the bodies it reads. Ginux itself grants only the PORTS of
the declared endpoints on the shared host network and counts nothing: a program
the recipe starts (`git`, `curl`, a build system) can connect to any address on
a granted port, with no connection or byte cap, and `network_usage` does not
include it. `storage_max_bytes` and `storage_max_objects` are not limits inside
a run; they bound the archive taken out of it, and an output over them fails
the run after the fact with the storage message.

**The work space.** `work_max_bytes` is the limit inside a Ginux run: its root
is an overlay whose writable layer is a file system of that size, so a run
that writes more gets "no space left on device" and fails in the `storage`
category with "the run's work space (16 GiB) is full. Raise
NEEDS.work_max_bytes in the recipe, or run again with --work-max-bytes 32G."
(with the run's own size, and twice it). Running out of inodes counts as
full as well. When the free space of the disk made the work space smaller
than its cap, the message says to free space there instead. Declare it when the build needs more
than 16 GiB of room, or less to leave room for parallel runs. Unlike the other
fields, the caller may raise it as well as lower it: `--work-max-bytes SIZE`
(`512M`, `32G`, `1T`, or bytes) replaces the declared value for one run, and
it is no part of the run's identity. Before the run the helper checks that
the work space fits beside the runs already going; when it does not, the run
is refused with the free space left, unless `--work-overcommit` is given.
On a host without overlay mounts the run is not capped (the helper and
Recipe say so once) and only the free-space watchdog holds: it cancels the
run when the free space of Ginux's state root falls below the larger of 2 GiB
and 5 %. A recipe that starts no program runs on the host, and this field
does not apply to it.

#### Defines

Defines are choices a caller makes, such as `KERNEL_TARGET` or
`INIT`. A recipe declares each define it reads, with its default, and reads it
as `DEFINES.NAME`.

```rhai
const NEEDS = #{
    defines: #{ KERNEL_TARGET: "levitate", INIT: () },
    // ...
};
```

Defines are declared in `NEEDS.defines`, name to default; a default of `()` means
required, and a run without it fails before anything runs. A define given on
the command line reaches every recipe of the graph that declares it (so
`tui-binary` and its dependency `bun-toolchain` can share one); a define no
recipe of the graph declares is refused. Names starting with `RECIPE_` are
the engine's own (`RECIPE_SYSTEM_CONTEXT`, `RECIPE_SYSTEM_PRESENT`) and
cannot be declared. Why: `NEEDS` is where everything a caller may bind is
declared, and some recipes cannot work without one: `prebuilt-fetch` needs
`BASE_URL`, `KEY` and `ARCHIVE`.

The number of parallel jobs is not a define: it is the engine's constant `JOBS`
(section 4).

### 2.2 `ABOUT`

What a front end shows, the author's claim, checked only for form (`kind`,
`category`, `libc`, `libc_carried`, `systems`, `details`, `homepage`,
`license`, `adds`, `agents`, `steps`, `keeps`, `part_of_system`).

`agents` is a list of command names, without slashes: the commands of the
package in `bin/` that are AI agents (section "AI agents"). A name the finished
package has no command for fails the install.

The keys of `ABOUT.steps` are the step
names of section 6: `download`, `build` and `install`. Why: these are the steps
an app shows.

`part_of_system: true` says that the program is one of the system's own: in
every image and every release, and never removed. Any other value is refused,
and so is the word in a recipe without a `system` output. It is a message to
whoever makes a system. On a computer only the list below counts, never what a
recipe says about itself. The recipe of such a program is an ordinary one:

```rhai
const RECIPE_API = 1;
const NEEDS = #{
    network: ["github.com:443", "release-assets.githubusercontent.com:443"],
    outputs: #{ system: "directory" },
};
const ABOUT = #{ kind: "system", part_of_system: true };
const PACKAGE = #{
    name: "recab",
    version: "0.9.0",
    description: "Two roots, so that a change can be undone",
};
const SOURCES = #{
    program: #{
        url: "https://github.com/LevitateOS/releases/releases/download/recab-0.9.0/recab-0.9.0.tar.zst",
        sha256: "5f0c1f7c0d1b8a4e6a2e3d9b7c4f8e1a0b2c3d4e5f60718293a4b5c6d7e8f901",
        strip: false,
    },
};
const FILES = [
    ["usr/bin/recab", "usr/bin/recab", 0o755],
    ["usr/share/licenses/recab/", "usr/share/licenses/recab/"],
];
```

The archive has the files where the system has them, under `usr/`. `strip: false`
keeps that folder: without it the only top folder of an archive is taken off.

#### The list of a system's own programs

`/usr/lib/recipe/own-programs.json`, a file of the base, says which files of the
base belong to which program. Whoever makes the system writes it.

```json
{
  "schema_version": 1,
  "programs": [
    {
      "name": "recab",
      "version": "0.9.0",
      "recipe_digest": "0d5c6f1e2a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5",
      "files": ["usr/bin/recab", "usr/share/licenses/recab/LICENSE"]
    },
    {
      "name": "recab-gui",
      "version": "0.9.0",
      "recipe_digest": "a1b2c3d4e5f60718293a4b5c6d7e8f900d5c6f1e2a3b4c5d6e7f8091a2b3c4d5",
      "files": [
        "usr/bin/recab-gui",
        "usr/share/polkit-1/actions/org.levitateos.recab.policy"
      ],
      "for_1_3": {
        "menu_entry": "usr/share/applications/org.levitateos.recab.desktop",
        "icon": "usr/share/icons/hicolor/scalable/apps/org.levitateos.recab.svg"
      }
    }
  ]
}
```

| Field | Meaning |
|---|---|
| `name` | The program. Its recipe is `NAME.rhai` in `/usr/lib/recipe/system-recipes`. |
| `version` | `PACKAGE.version` of that recipe. |
| `recipe_digest` | What a receipt records of that recipe: `Declaration::producer_digest` in `src/needs.rs`. |
| `files` | Every file and link of the program in the base, relative to the root. Folders are not listed; they stay the base's. |
| `for_1_3` | Only for a default program whose files the base holds for computers that come from 1.3. Its two files are where 1.3's installer put them, and no package owns them. The program is there when its menu entry is, and it can be removed. A program without this field is part of the system. |

Any other field, a name or a path given twice, or a path a package cannot own
makes the list unusable: Recipe stops and names the fault. A list of another
`schema_version` is refused too, also by the Recipe of the release before, which
writes the new base. So a new number follows the two-release rule of
`REQUIREMENTS.md` ("Record schemas").

The list counts only when the base's entry in the root's receipt names it with
the checksum the file has. Then, for each program in it:

- Recipe shows it as a package, with its files taken out of the base. In the
  receipt on the disk a program that is still exactly the release's stays in the
  base's entry; one that was updated is a package of its own.
- `recipe --system remove NAME` is refused for a part of the system.
- A recipe of that name is installed only when it is the release's or one the
  signed list of program updates names.

A root without a list is one of release 1.3 or older: its programs are files of
its base, and it gets no update of them.

### 2.3 `PACKAGE`

```rhai
const PACKAGE = #{
    name: "ripgrep",
    version: "15.2.0",
    description: "Fast recursive text search with rg",
};
```

All three fields are literal strings. `version` is required for a recipe with
a `package` or `system` output, because receipts and updates compare it,
except for a recipe with `PACKAGES`, whose version comes from its pins file
(section 2.7). OS-building recipes may leave `version` out. A missing
`description` is shown as empty.

`PACKAGE.name` equals the file name without `.rhai`;
`name` may be left out and is then the file name. Why: the
receipt, `update NAME` and the sources all find a recipe by its file name, and
`install-tools`, whose name follows the `BIN` define, reads `DEFINES.BIN`.

### 2.4 `SOURCES`

What Recipe downloads before anything else. A map from a source name to one
source.

```rhai
const SOURCES = #{
    release: #{
        url: "https://github.com/BurntSushi/ripgrep/releases/download/15.2.0/ripgrep-15.2.0-x86_64-unknown-linux-musl.tar.gz",
        sha256: "33e15bcf1624b25cdd2a55813a47a2f95dbe126268203e76aa6a585d1e7b149c",
    },
    licence: #{
        url: "https://raw.githubusercontent.com/jqlang/jq/jq-1.8.2/COPYING",
        sha256: "ad2b4a266b2268939c1446979759706077421cf906a203aa188c6f396e8cfd74",
    },
};
```

| Field | Meaning |
|---|---|
| `url` | HTTPS address. Its host is in `NEEDS.network`. |
| `sha256` | 64 hex digits. Required for `url`. |
| `file` | the saved file's name; default the last part of the URL's path. Needed when the URL ends in a query (`muse`). |
| `unpack` | `false` keeps the download as one file even when it looks like an archive. |
| `format` | `tar.gz`, `tar.xz`, `tar.bz2`, `tar.zst`, `zip`, `rpm` or `deb`, when the file name does not say it. |
| `strip` | `false` keeps a single top folder (see below). |
| `libc` | `"glibc"` or `"musl"`: only fetched on that C library. |
| `git`, `commit` | a Git repository and a full commit id, instead of `url` and `sha256`. |
| `tag` | for `git`: informational only. |

How a source arrives:

- The download goes into Recipe's download store, named by its SHA-256. A
  source is downloaded when its file is there and matches. The offline cache
  (`RECIPE_CACHE_DIR`, `/usr/share/recipe/cache`) is used first, then the
  `url`, then each mirror (`RECIPE_MIRRORS`; by default the LevitateOS mirror,
  `https://github.com/LevitateOS/mirror/releases/download`), at
  `<base>/sha256-<first two hex digits>/<sha256>`. A mirror is tried only when
  the URL failed in a way that means the file moved (an HTTP error answer, a
  connection, TLS or name failure after the retries, a declared host that did
  not resolve, a redirect to an undeclared host, bytes that do not match the
  pin). Its bytes are checked against `sha256` like any download. The mirror
  is not part of `NEEDS.network` and of no identity ([manual](manual.md), "Mirror").
- An archive (by `format`, else by the file name's ending) is unpacked into
  its own folder. An `rpm` source is unpacked natively, without scripts, like
  `target_extract_rpm`. A `deb` source is unpacked natively, without scripts:
  its `ar` archive's `data.tar.gz`, `data.tar.xz` or `data.tar.zst` is
  unpacked with the tar path's limits and refusals, its control files ignored.
  Anything else stays one file.
- A `git` source is checked out at `commit`, with the checks `git_checkout`
  makes. Its download is the checkout.
- In `build(src, out)`, `src.NAME` is the path of the unpacked folder, of the
  single file, or of the checkout.

Who relies on what: every prebuilt shipped recipe (archives and plain files:
`jq`, `claude-code` and `muse` download single programs; `rclone` and `ninja`
are `zip`), `gxx` (three `rpm` sources unpacked into one tree), `rec-apps`
and the `xlibre` group (`libc`), `steam` (Valve's tarball beside packages),
OS `xlibre` (two `git` sources, the only `git` user).

A single top folder is left out when an archive is unpacked. When every entry
of an archive sits under one top folder, `src.NAME` is that folder;
`strip: false` keeps it. Why: a `ripgrep` recipe then writes `"rg"`, not
`"ripgrep-15.2.0-x86_64-unknown-linux-musl/rg"`; such a folder name would also
repeat the version in the paths of `bat`, `fd`, `gh`, `cmake`, `python`,
`steam` (`steam-launcher/`) and `antigravity` (`Antigravity-x64/`). An archive
that holds one file (`codex`) has no such folder.

#### Choosing a source by C library or target

`libc` is for a source that fits one C library: `rec-apps` takes one prebuilt
per C library, the `xlibre` group a musl prebuilt, `steam` a glibc tarball. A source with `libc` is fetched only
when `HOST_LIBC` matches; a recipe whose every source and pin is left out on
this system has no build for it, which `ABOUT.libc` already says.

There is no `target:` field; `libc` is the only choice a source can declare. A
recipe that chooses by something else declares no `SOURCES` and downloads
inside `build`:

- `linux-source` and `linux-prebuilt` choose by the `KERNEL_TARGET` define,
  their pins are in `kernel/metadata.rhai`, which the builder also evaluates,
  and an optional `kernel_archive` input replaces the download.
- `bun-toolchain` chooses by the contents of its `runtime_target` input.

### 2.5 `FILES`

Which files of the sources go where in the output. A list of
`[from, to]` or `[from, to, mode]`.

```rhai
const FILES = [
    ["release/rg",          "bin/rg", 0o755],
    ["release/doc/rg.1",    "share/man/man1/rg.1"],
    ["release/COPYING",     "share/licenses/ripgrep/COPYING"],
    ["docs/",               "share/doc/ripgrep/"],
];
```

- `from` starts with the source's name. With exactly one source the name is
  left out: `["rg", "bin/rg", 0o755]`.
- `from` ending in `/` is a whole folder, everything in it; `"NAME/"` is the
  whole source, and with one source `""` is. `to` ending in `/` (or `""`, the
  output's top) is the folder it goes into. Single files can be listed beside
  a folder to rename one or to set a mode.
- `to` is relative to the output: the package folder (`bin/...`,
  `share/...`), the system tree (`usr/...`, `etc/...`), or any other
  directory output.
- A single file without a mode gets 0644. Files of a whole folder keep their
  mode from the source. Setuid and setgid bits are refused in a `package`
  output.
- In a `system` output the mode goes into the tree's target metadata, as
  `target_mode` does (so the `xlibre` group's setuid `Xorg.wrap` keeps
  working).
- Files are moved from the unpacked source into the output. A source file
  named by two entries is copied for the later one (`steam` puts the 48-pixel
  icon in two places).
- A `from` that does not exist fails the run, naming it.

`FILES` names a source that is one plain file, and
a `file` output, like this: a plain-file source is named by its source name
even when it is the only source (there is no path inside it); in a recipe
whose output is a `file`, the entry whose `to` is `""` makes the output
itself (9.7). `FILES` is only for recipes with one output. Why: a download that
is a single program (`claude-code`, `muse`) has no path inside it to name.

A recipe may have both `FILES` and `build`;
`FILES` are placed first, then `build(src, out)` runs on the result. Why:
`pi` places a whole folder and writes a launcher, and `antigravity` places a
whole folder, removes `chrome-sandbox`, adds the runtime's data, and then
`carry_libraries` rewrites the placed files, which needs them in place first.

A recipe lists no checksum per file: the archive's checksum covers its
contents, and Recipe records every installed file's checksum in the receipt.

### 2.6 `PACKAGES`

The distribution packages a group is made of: the seeds the pin generator
starts from. The generator adds what they need and writes the pins file
(section 2.7). Recipe reads only the pins file; the seeds are for the
generator and for people.

```rhai
const PACKAGES = #{
    glibc: ["NetworkManager", "NetworkManager-wifi", "wpa_supplicant"],
    musl:  ["networkmanager", "networkmanager-cli", "networkmanager-wifi", "wpa_supplicant"],
};
```

- A map from C library to seeds: `glibc` (Fedora RPMs, LevitateOS) and `musl`
  (Alpine APKs, AcornOS). A C library left out, or with an empty list, has no
  build there.
- A plain list instead of a map: the same packages on every system. This is
  `desktop-runtime`, whose Fedora RPM set is pinned whatever the host's C
  library, because it is a build dependency that brings its own glibc.
- `glibc_i686`: 32-bit seeds, glibc only (`lib32`).

What Recipe does with them, in this order, for a recipe with `PACKAGES` and
no `build` function (every shipped group except `lib32`):

1. Download every pin for this system, as sources (offline cache first).
2. Unpack every package into the output tree, natively, without scripts, in
   pin order: first the packages whose `var/` is not kept, then delete
   `var/`, then the packages whose `var/` is kept as state seeds. What an RPM
   has under `/bin`, `/sbin`, `/lib` or `/lib64` goes in the same folder under
   `/usr`, where those links lead on the system.
3. Place `FILES`.
4. Call `configure(tree)` or `configure(tree, src)`.
5. Finish the tree (section 2.8).

`configure` exists only with `PACKAGES`. Its first argument is the tree (the
output folder); the second, when the function takes two, is `src`, the
recipe's other `SOURCES` (`steam` takes Valve's tarball, the
`xlibre` group its prebuilt server).

#### Packages in a recipe with its own `build`

Two recipes need the pinned packages but not the steps above:

- `desktop-runtime` makes an `sdk` folder from 80-odd Fedora RPMs: it keeps
  the shared libraries flat, compiles GSettings schemas and checks the
  library closure.
- `lib32` unpacks the i686 packages first and thins them to their 32-bit
  libraries before the 64-bit ones go in, because the two builds share
  identical non-library files.

A recipe with `PACKAGES` does its own unpacking like this:
when it defines `build(src, out)`, Recipe still downloads the pins,
skips steps 2 to 4, and gives `src.packages`: a list, in pin order, of
`#{ name, path, sha256, bytes, keep_var, licence }` (`path` is the downloaded
package file, `keep_var` whether its `var/` is kept). The recipe unpacks with
`target_extract_rpm` or `target_extract_apk`. A `system` output is still
finished by Recipe afterwards. `packages` is then a reserved source name. Why:
it covers both recipes with one rule, and it keeps the
pins, the download store and the disk rules the same for them.

### 2.7 The pins file

The pins a group installs are in a file beside the recipe, never in the
recipe text.

- Name: `NAME.pins`, beside `NAME.rhai` (`network.pins`).
- Written only by the generator: `cargo xtask base groups <distro>` for the
  groups, `recipes/generators/desktop-runtime-pins.py` for `desktop-runtime`.
  Recipe never writes it; nobody edits it by hand.
- It counts toward the recipe's identity: it is staged with the recipe, so a
  change to it is a different build, and `recipe index` records its SHA-256
  and size with the recipe (the index already lists the files beside a recipe
  that share its name). A remote source downloads it with the recipe and
  checks it against the index.

Form: plain text, one line per package, sections per C library.

```
# network.pins: written by `cargo xtask base groups`; do not edit.
# glibc: Fedora 45, locked 2026-11-16. musl: Alpine v3.24, locked 2026-11-16.
version 2026.11.16

[glibc rpm]
NetworkManager d671027360305dbedf54553eb37d49a9072c2ce291d29bc7c800d21f47cfeb47 2440040 var https://dl.fedoraproject.org/pub/fedora/linux/releases/45/Everything/x86_64/os/Packages/n/NetworkManager-1.58.1-3.fc45.x86_64.rpm GPL-2.0-or-later AND LGPL-2.1-or-later
NetworkManager-libnm 2a678dcf3676c22ae0f4bcbf6635d7216a3eff34266f3b9f739527037aed85b0 2293523 - https://dl.fedoraproject.org/pub/fedora/linux/releases/45/Everything/x86_64/os/Packages/n/NetworkManager-libnm-1.58.1-3.fc45.x86_64.rpm LGPL-2.1-or-later

[musl apk]
networkmanager e94d73bfaeceed7cbae6c10d7197ac7258a6b32b158117c84c2f91f32fcff92b 1491034 var https://dl-cdn.alpinelinux.org/alpine/v3.24/community/x86_64/networkmanager-1.52.2-r0.apk GPL-2.0-or-later
```

- `#` starts a comment line.
- `version V`: the group's version (see below).
- `[LIBC FORMAT]`: `LIBC` is `glibc`, `musl` or `any`; `FORMAT` is `rpm` or
  `apk`. `PACKAGE_FORMAT` is the format of the section in use.
- A package line: `NAME SHA256 BYTES VAR URL LICENCE`, separated by single
  spaces. `VAR` is `var` (its `var/` is kept as state seeds) or `-`.
  `LICENCE` is the rest of the line (it may contain spaces), `-` when not
  known. The file name is the last part of the URL. A `.i686.rpm` URL is a
  32-bit package.
- A pin is fetched like a `SOURCES` file (section 2.4): the offline cache, the
  URL, then the mirrors, by its SHA-256.

A group's version and network budget come as follows: the version is the pins file's `version` line, and a recipe
with `PACKAGES` declares none; Recipe adds the bytes of the pins in use to
`NEEDS.network_max_bytes`, so the recipe declares only the budget for its
other sources (`steam`: Valve's 20 MB tarball; 0 or nothing for plain
groups). The mirror hosts stay literal in `NEEDS.network`. Why: the pin
generator writes the pins file and never edits recipe text.

### 2.8 `ACCOUNTS` and the finished system tree

```rhai
const ACCOUNTS = #{ musl: ["g plugdev -"] };
```

A map from C library to sysusers.d lines (`u`, `u!`, `g`, `m`), for accounts a
system tree needs that its packages' own `usr/lib/sysusers.d` does not make
(Alpine packages make theirs in scripts, which never run). It means
the same as the `accounts` option of `target_finalize`.

Every `system` output is finished by Recipe after `configure` or `build`:
the folders a system package does not own are removed (`run`, `tmp`, `boot`,
`home`, `root`, `proc`, `sys`, `dev`, `lost+found`, `var/run`, `var/tmp`,
`var/lock`), and the tree is finalized with owners resolved in the root it is
written into, `var/` as state seeds, and `ACCOUNTS`. A recipe does not call
`target_finalize` on a `system` output. This covers the groups, `rec-apps`
and `root-effects`. Trees for images (`rootfs`, `overlay`, `medium`, the
package-effects archive) are not `system` outputs; their recipes finalize
them.

### 2.9 `UPSTREAM` and `latest()`

Where the newest version can be found. Recipe asks only when the user asks
(`recipe updates --upstream`), never by itself, and only tells.

```rhai
const UPSTREAM = #{ github: "sharkdp/bat", prefix: "v" };
```

| Field | Meaning |
|---|---|
| `github` | `OWNER/REPO`. The newest version is the newest release that is not a pre-release. |
| `prefix` | text to take off the tag (`"v"` for `v0.26.1`, `"jq-"`, `"rust-v"`); default none. |

For a release page Recipe cannot read this way, the recipe defines
`latest()`, which returns the newest version as a string:

```rhai
// go: go.dev says the current version on its first line ("go1.27.4").
fn latest() {
    http_get("https://go.dev/VERSION?m=text").split("\n")[0].sub_string(2)
}
```

A recipe has `UPSTREAM`, `latest()`, or neither. Groups have neither: their
versions follow the locks.

The upstream check uses this network:
`UPSTREAM.github` is asked by Recipe itself, over HTTPS to GitHub's API, like
`recipe refresh`, without `NEEDS`; `latest()` runs alone on the host, may not
start programs, sees no inputs and no output, and reaches only
`NEEDS.network` (so `go` uses `go.dev:443`, which it declares). Why:
a GitHub API host in `NEEDS` would also be granted to the build, while
`latest()` is recipe code and stays inside the recipe's grants.

### 2.10 `RERUN`

```rhai
const RERUN = true;
```

The recipe is run every time it is asked for; a result is never reused and
it is never "built". Only `root-effects` needs it: it rebuilds a root's
caches after every system change that went beyond Recipe's profile. Its input
`root` is that root itself, read-only, and it runs on the host with that root's
own programs ([manual](manual.md), "Root effects").

### 2.11 `deps`, `build_deps`

The recipes this one needs:

```rhai
let deps = ["desktop-libs"];
let build_deps = ["desktop-runtime"];
```

`deps` and `build_deps` are both built before the recipe, and neither is
installed: their outputs are there while it builds, and a program that needs
files when it runs carries them in its own `package`. `deps` are the ones it
needs at run time as far as the C library check goes. Each dependency runs
separately under its own `NEEDS`. A dependency's outputs reach the consumer through `DEPS`
(section 4); a `tools` output is also put on the consumer's `PATH`.

### 2.12 `extends` and `import`

`//! extends: base.rhai` on the first line makes the file a child of a base
recipe. The base holds the shared code; the child completes it. A function
the child defines replaces the base's of the same name and arity; a function
the base calls and only the child defines is the child's part of the
template. One level only: a base that extends fails.

Declarations combine between a base and its child like this: a declaration is
taken whole from the child when the child has it, else whole from the base;
maps are never merged field by field. `NEEDS` must be in the child. Why: the
templates in use (`locked-preseed`, `package-effects`, `rootfs-producer`) need
no merging, and a merge rule would make it hard to see what a child may use.

Templates in use:

- `locked-preseed`: the child declares its `NEEDS` with its
  output's name, imports its lock and defines `rows()`; the base's `build`
  downloads every row into the output.
- `package-effects`: the base's `build` calls the child's
  `verify_inputs()`, `unpack(root)` and `package_effects(root)`.
- `rootfs-producer`: the child sets the init system as a
  literal constant, `const INIT_SYSTEM = "systemd";`, which the base's
  `build` reads.

`import "path.rhai" as name;` takes a literal path relative to the recipe's
folder. A module has no `RECIPE_API` and no `NEEDS`; `recipe list` skips it. A
module's functions see the engine's constants (section 1). A lock module of the
OS set defines `fn packages()`, which returns `[name, id, URL, SHA256]` rows;
the builder reads it too.

Shared modules:

- `recipes/look.rhai`: the palette, colour scheme and terminal scheme code
  of `konsole`, `qterminal`, `pcmanfm-qt`, `lxqt` and `plasma`.
- `recipes/os-facts.rhai`: generated by `cargo xtask base groups` from each
  variant's `distro.toml`, used by the recipes above and by `firefox`.
- `system-files.rhai`, `installed-system.rhai`, `kernel/metadata.rhai` in the
  OS set.

A remote source must carry the modules its recipes import; `recipe index`
lists them beside the recipes, and fetching a recipe fetches its modules.

There is no engine constant `OS`; recipes import
`os-facts.rhai`, the module only. A recipe reads the facts with `os_facts::of(PACKAGE_FORMAT)`
(`rpm`: LevitateOS, `apk`: AcornOS), by the format of the pins. Why: Recipe is
also released for other distributions and should not carry LevitateOS's colours,
and a module is one generated file.

## 3. The functions

### 3.1 `build(src, out)`

The recipe's own work: compiling, adjusting, writing. Optional.

- `src`: a map from source name to path (section 2.4); `src.packages` with
  `PACKAGES` (section 2.6). An empty map when there are no sources.
- `out`: the output. For a `directory` output, the path of the folder, which
  exists and holds the placed `FILES` (or a copy of the `target` input,
  section 3.6). For a `file` output, the path where the file must be made;
  its folder exists.
- It returns nothing. A throw fails the run.
- It may replace the whole output folder (`rm(out); mv(dir, out)`).

It may start programs (then the recipe runs in Ginux), download
when the recipe has no `SOURCES` (below), and use `WORK` for
anything that is not the result.

```rhai
// A compiled program (an illustration).
fn build(src, out) {
    if PREFIX == () { throw "htop is built for the folder it is activated in; install it with activation"; }
    let dir = src.source;
    exec_checked("./configure", ["--prefix=" + PREFIX], #{ cwd: dir });
    exec_checked("make", ["-j" + JOBS], #{ cwd: dir });
    let staged = join_path(WORK, "staged");
    exec_checked("make", ["install", "DESTDIR=" + staged], #{ cwd: dir });
    rm(out);
    mv(staged + PREFIX, out);
}
```

The program is configured for `PREFIX`, where the package will be once
activated, and installed through a staging folder, because `out` is the
package folder itself: `make install DESTDIR=out` with `--prefix=PREFIX`
would put the files under `out/PREFIX/...`.

#### Package symlinks

A `package` output holds `bin/`, `share/` and `lib/` and nothing else at its
top: `bin/COMMAND` files are the commands, `share/` is linked into the
profile, and `lib/` is the package's own (linked nowhere). A program with
files of its own goes under `lib/NAME/`, with its command in `bin/`. There is
no `libexec/`. Setuid and setgid files and special files are refused.

A symbolic link in a package is placed only in a package folder whose receipt
is schema 2. Recipe keeps the schema it finds and writes schema 1 into a new
folder. In a schema 1 folder every link is refused, with the link named; the
way forward there is to copy the target in place of the link, or to put a small
launcher script in `bin/` that runs the program. Where links are placed, each
one must:

- have a relative target;
- resolve inside the package: Recipe opens the package folder and the link's
  path with `openat2(RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS | RESOLVE_NO_XDEV)`,
  so the kernel follows every link on the way, earlier links to folders
  included, and refuses any step that leaves the package. With
  `lib/up -> ..`, the link `share/x -> ../lib/up/../../../etc` is refused,
  though its text names `etc` inside the package;
- lead to a regular file or a folder (not dangling, not a loop);
- under `bin/`, lead to an executable regular file, which may be under
  `lib/`: `bin/node -> ../lib/node/bin/node` is allowed.

Refused links (absolute, leaving the package, dangling, looping, a command
that leads nowhere executable) fail the install with the link and its target
named. A placed link is made again in each new generation (never
hard-linked), and the receipt records it as `{"path": "bin/node", "link":
"../lib/node/bin/node"}`. A profile link to a package's link resolves through
it.

#### AI agents

For a command named in `ABOUT.agents`, the profile's `bin/NAME` is not a link but
a script:

```sh
#!/bin/sh
# made by Recipe: NAME is an AI agent, and starts as the person's AI
if /usr/bin/recagent open --help >/dev/null 2>&1; then exec /usr/bin/recagent open 'COMMAND' "$@"; fi
exec 'COMMAND' "$@"
```

Without a recagent that has `open` (none, or an older one), the program starts
directly.

`COMMAND` is the full path of the command in its installed package, so a start
script that finds its package with `readlink -f "$0"` still does. A menu entry
that starts an agent shows `Exec=env RECAGENT_WINDOW=1 ...`, so that recagent
asks in a window. D-Bus services are as for any command. Recipe keeps the names
in the package's `lib/recipe-agents`, so do not ship a file of that name.

In a root's own profile (`--system`) the package's files are not kept apart, so
the program moves to `libexec/NAME` of the profile and the script takes
`bin/NAME`. A `system` output is left as the recipe made it.

#### What the desktop finds

The profile's `share` is on `XDG_DATA_DIRS`, so a package installed for one
account is found by the desktop as one of the system is. A recipe ships
upstream's files and does nothing more for it:

| In the package | What Recipe does |
|---|---|
| `share/applications/*.desktop`, `share/dbus-1/services/*.service` | The profile shows a copy in which `Exec` (and `TryExec`) name the command by its full path: `Exec=prog %U` or `Exec=/usr/bin/prog %U`, where `bin/prog` is in the package, and the same after `env NAME=VALUE`. Any other command is left as it is. Do not write a path of the profile into it yourself |
| `MimeType=` in a menu entry | `mimeinfo.cache` of the profile |
| `share/mime/packages/*.xml` | the MIME database, with this computer's `update-mime-database` |
| `share/glib-2.0/schemas/*.gschema.xml` | `gschemas.compiled`, with this computer's `glib-compile-schemas` |
| `share/icons`, `share/fonts`, `share/man`, `share/bash-completion` | linked; nothing to make |

The databases are made anew with every change to the profile. One that a
package ships (`mimeinfo.cache`, `icon-theme.cache`, `gschemas.compiled`, the
files `update-mime-database` writes) stays in the package.

Files that work only at a system path have no effect in a package: systemd
units, autostart entries, services and rules of the system bus, polkit and udev
rules, login sessions. Recipe installs the program and says so (the event
`not_connected`). A program that needs one is a system recipe.

In a root's own profile (`--system` with a `package` output) the entries get
their full path too, but no database is made: a program for everyone that opens
file types or links has the output `system`, whose caches the root's effects
recipe makes.

#### Downloading inside `build`

A recipe that declares no `SOURCES` may download in `build` with `download`,
`download_exact`, `fetch_bounded`, `git_checkout` and their relatives, within
`NEEDS.network`. Recipe then cannot tell "downloaded" apart for it: the
recipe has no download step, and its downloads are build material.

Who needs it:

| Recipe | Why its sources cannot be declared |
|---|---|
| the preseeds (through `locked-preseed`) and `linux-deps` | rows come from a lock module; the preseeds take files from the builder's `store` input before the network |
| `release-medium` | URLs come from its `pins` input; also the `store` input |
| `prebuilt-fetch` | URL and digest come from defines and a downloaded manifest |
| `linux-source`, `linux-prebuilt` | chosen by a define, pins in `kernel/metadata.rhai`, replaced by the `kernel_archive` input when given |
| `bun-toolchain` | chosen by its `runtime_target` input |
| `tui-binary` | `bun install` fetches the frozen package graph itself |

### 3.2 Several outputs

A recipe that declares several outputs gets `out` as a map from output name to
path; its `build` uses each by name. Recipe chooses the paths. The recipes that
do:

| Recipe | Outputs |
|---|---|
| `install-tools` | `program` (file), `rootfs` (directory) |
| `bun-toolchain` | `compiler` (file), `runtime` (file) |
| `prebuilt-fetch` | `files` (directory), `manifest` (file) |
| `release-medium` | `medium` (directory), `cache` (directory) |
| `tui-binary` | `program` (file), `notice` (file) |

One output never points into another. A product whose parts lie inside one
folder, such as the kernel bundle of `linux` and `linux-prebuilt`, is one
output, and its consumer finds the parts in it.

### 3.3 `configure(tree)`, `configure(tree, src)`

Only in a recipe with `PACKAGES` and no `build`. `tree` is the system tree
after the packages and `FILES` are in it; `src` is the other sources. It
writes the group's own configuration into the tree, with the tree helpers
(section 5) and the constants `PACKAGE_FORMAT` and `HOST_LIBC`.

```rhai
fn configure(tree) {
    enable_service(tree, "NetworkManager.service", "networkmanager");
}
```

### 3.4 `verify(out)`

An optional check of the result, after `build` or `configure` and before
installing. It only reads (files and their contents) and starts no program.
A throw fails the run. It is not run again later;
"installed" is Recipe's record (section 6).

```rhai
// rootfs-producer: every command the capabilities input lists is in the tree.
fn verify(out) {
    for line in read_file(INPUTS.capabilities).split("\n") {
        let line = trim(line);
        if !line.starts_with("command ") { continue; }
        let command = trim(line.sub_string(8));
        let found = false;
        for dir in ["usr/bin", "usr/sbin", "bin", "sbin"] {
            if exists(join_path(out, dir + "/" + command)) { found = true; }
        }
        if !found { throw "the rootfs lacks the command " + command; }
    }
}
```

Checks that run a program (`install-tools`' `--version`, for example) belong in
`build`.

### 3.5 `latest()`

Section 2.9. No arguments; returns the newest upstream version as a string.

### 3.6 Writing into the caller's tree

An input named `target` is the caller's existing tree, and it seeds the output
before `build` runs, so a recipe can add to it (`linux` keeps the previous
bundle when it already holds the build). With one output, `out` starts as a
copy of `INPUTS.target`.

### 3.7 `cleanup(reason)`

An optional function for a recipe that has something of its own to delete.
Recipe deletes the build material itself (6.5), whether or not a recipe defines
it.

It receives one argument, `reason`, a string:
`manual` and `auto.<phase>.success` or `auto.<phase>.failure`, where `<phase>`
is the step that just ended (`download`, `build` or `install`). `manual` is
what `recipe cleanup` passes; there is no other manual value (6.3). It returns nothing.

Recipe calls it once at the end of a run: after a successful run or a failed
one (the `auto` reasons), and on `recipe cleanup` (`manual`). It runs after
the engine's own clean-up decisions (6.5) and cannot stop the engine from
deleting material. It sees the constants of section 4 and may use the
helpers; it has no `src` and no `out`. The limits of `verify` do not apply
(it may delete files and start programs), but it must not delete installed
files: the program Recipe installed stays. A failure of `cleanup` after a
success fails the command; after a failure it is reported next to the first
error.

## 4. The engine's constants

All are read-only and visible everywhere (section 1).

| Constant | Value |
|---|---|
| `PREFIX` | where the `package` output will live once activated (`PROFILE/.packages/NAME` through the profile's link); `()` with `--no-activate`, for a dependency, and for other outputs. It is part of the identity. |
| `JOBS` | how many jobs the user asked for, an integer from 1 to 16 (`"-j" + JOBS` makes `"-j4"`; `JOBS.to_string()` for an environment value) |
| `HOST_LIBC` | `"glibc"`, `"musl"` or `"unknown"`: the C library of the system the result is installed on, from its dynamic loaders (for a system change, the root written into) |
| `PACKAGE_FORMAT` | `"rpm"` or `"apk"`: the format of the pins in use; `()` without `PACKAGES` |
| `INPUTS` | map from each declared input to its read-only path; `()` for an optional input not given |
| `DEFINES` | map from each declared define to its value (given, else the default) |
| `DEPS` | map from each dependency name to the path of its output (read-only); for a dependency with several outputs, a map from output name to path |
| `WORK` | a private folder for build material, deleted after a successful run unless kept |

This is the whole list. `WORK` is one folder for build material; a `DEPS` path or
`PATH` covers what a dependency brings.

`DEPS["desktop-runtime"]` is `antigravity`'s `sdk`;
`DEPS["bun-toolchain"].compiler` is `tui-binary`'s compiler.

An entry of `DEPS` is a map only for a dependency with several outputs, so a
consumer never names a normal recipe's output either.

## 5. Helpers

The helper catalog is `recipe-helpers(7)`. There are no `ready` and
`needs_work` helpers: a recipe checks nothing about its own state.

These helpers write into a system tree, with the tree as the first argument:

| Helper | Does |
|---|---|
| `put(tree, path, text, mode)` | writes `text` at `path` in the tree, replacing what is there, with `mode` in the target metadata |
| `put_link(tree, path, target)` | a symbolic link at `path` to `target` |
| `tree_text(tree, path)` | the text of a packaged file; fails naming the file when the packages no longer ship it |
| `enable_service(tree, unit, service)` | on an `rpm` tree the links `systemctl enable` makes for the systemd `unit`: its `WantedBy=` and `RequiredBy=` targets (`multi-user.target` when it names neither) and its `Alias=` names; on an `apk` tree the OpenRC `service` in the default runlevel; an empty name skips that system |

## 6. Steps, states and commands

### 6.1 The four steps

| Step | What Recipe does |
|---|---|
| download | fetches `SOURCES` and the pins for this system into the download store |
| build | unpacks the sources, unpacks the packages, places `FILES`, runs `build` or `configure`, finishes a `system` tree, runs `verify`, and keeps the result |
| install | activates a `package` output, writes a `system` output into the root, or publishes a producer's outputs |
| cleanup | deletes the program's downloads, unpacked sources, build material and kept results |

`install` does every step still missing, in order, and then cleanup, unless
the user chose to keep the material. Each step can also be run alone.

A recipe without `SOURCES` and `PACKAGES` has no download step of its own. A
recipe without a `build` function shows no build step; its unpacking and placing still
happen, as part of install.

### 6.2 The states of a program

| State | Meaning |
|---|---|
| `none` | nothing of it here, or only part of its downloads |
| `downloaded` | all its sources and pins for this system are in the download store |
| `built` | a result with the current identity is kept, not installed |
| `installed` | the receipt lists it (any version) |

Recipe decides the state from its own records: a download by its
SHA-256 in the store; a result by its identity and the recorded size of its
archive; an installed program by its receipt. No recipe code runs to decide
it. A run checks the archive's SHA-256 before it uses the result.

The identity of a build is the recipe's text, its base, its
modules, its pins file, the checksums of the selected sources and pins, its
inputs' contents, its defines, its dependencies' identities, `PREFIX`, the
root image and the engine's behaviour versions.

Beside the state, Recipe reports what the program holds on disk: its
downloads, its build material (unpacked sources, `WORK`, a result not
installed). An installed program with
the keep option on holds material too.

### 6.3 Commands

| Command | Does |
|---|---|
| `recipe download NAME` | the download step only |
| `recipe build NAME` | download what is missing, then build; does not install |
| `recipe install NAME...` | every missing step, then cleanup unless kept. Several names install each on its own |
| `recipe update NAME...` | installs the version the recipe as fetched names, replacing the installed one; never edits a recipe. Several names update each on its own |
| `recipe remove NAME...` | removes the installed files by the receipt, then whatever is left of its downloads and build material. Several names remove each on its own |
| `recipe cleanup NAME` | deletes the program's downloads, build material and unfinished outputs; the installed program stays |
| `recipe cleanup NAME --downloads` | its downloads only |
| `recipe cleanup NAME --build` | its build material only (kept results and unfinished outputs) |
| `recipe cleanup` | the downloads and build material of every program |
| `recipe cleanup --logs` | the diagnostic logs |
| `recipe state NAME` | prints the program's state (section 8.5) |
| `recipe runtime remove` | deletes the cached build image; it is fetched again when a recipe needs it |

The other commands: `list`, `installed`, `updates` (with `--upstream`),
`storage`, `history`, `info`, `index`, `validate`, `inspect`, `explain`,
`diff`, `hash`, `source`, `refresh`, `notify-user`, `runtime status|fetch|stage`, and the
system scope (`--system install|update|remove|installed|state|updates|history`,
`recover`, `repair-modes`, `check-libraries`, `release-state`, `--root`, `apply-release`, `record-base`,
`--no-effects`).

To redo a step, clean it up and run it again.

The entries of `recipe history` have `at`, `what`, `package`, `from`, `to` and
`source`; `what` is `install`, `update` or `remove`, and `source` is the source
the recipe came from, as `updates` names it: a remote or folder source, `local`
for the recipe folder, null for a recipe file that lies in none.

`recipe state NAME` exits 0 and prints the state, whatever it is.

`recipe remove` removes the installed program and all its material;
`recipe remove NAME --keep` removes only the installed program and keeps its
downloads and build material. With the default settings nothing else is left
after an install anyway.

### 6.4 The keep option

`--keep` on `install`, `update` or `build`: the downloads and build material
stay after a successful install. Off by default. It is remembered per
program: later installs and updates of that program keep too.

The keep option is undone like this: `--no-keep` on
`install`, `update` or `build` turns it off and deletes the material at once
when the program is installed; `recipe remove NAME` forgets it; plain
`recipe cleanup` (and `recipe cleanup NAME`) deletes kept material too but
leaves the setting on, so the next install keeps again.

### 6.5 Disk rules

- Downloads, unpacked sources, `WORK` and kept results exist only between
  steps. After a successful install they are deleted, unless kept.
- A result moves into the package store, and a placed file moves from the
  unpacked source, wherever both are on the same disk.
  - Placing `FILES` from an unpacked source is a rename in both kinds of run.
    In Ginux, `/work` and `/out` are two folders of one instance root, and a
    rename between them moves the name, not the bytes. A plain-file source and
    a `git` checkout are the downloads themselves and are copied (section 2.5).
  - A host run moves its outputs from the run's directory into publication
    where that directory and the state root share a disk. When the result is
    to stay (`build`, a needed recipe, `install --keep`) it first archives the
    run's `out` as the kept result (with `--keep` its `work` too), so the
    result's bytes are on disk twice until cleanup deletes it. An `install` that does not keep, and
    a run without kept records, keeps no archive.
  - A Ginux run hands back one archive (`ginux extract`, bounded by
    `storage_max_bytes` and `storage_max_objects`), and its outputs are
    unpacked from that archive. It holds `/out`. `/work` is in it for
    `recipe download` and with `--keep`, and also when the run's work layer is
    fuller than the two bounds, which count `/work` and `/out` together, so
    that a run over them fails. While the run lives, its
    files are on the host disk in the instance root; Recipe deletes the
    instance when the run ends. Until cleanup deletes the kept result (or,
    without kept records, until the run ends) the result's bytes are on disk
    twice, in the archive and unpacked. The same holds when an install
    publishes a result kept by an earlier `build`. Hard links do not survive
    the trip (the archive and the injector carry only directories, regular
    files and symlinks).
- An interrupted step keeps nothing: its step starts again from its
  beginning. The part of a file a cut connection left is kept only while the
  download step still runs, to continue from. Only finished steps (downloads, a
  finished result) leave records, and they are deleted when the install succeeds.
- A download two programs name is deleted only when neither still needs it.
- `recipe remove` frees the program's space at once: there are no earlier
  versions. While a program from the profile is running, the files it runs
  from stay, and a later install or removal deletes them.

These rules also apply to producer runs
(`--no-activate`, the OS builder), the same rules, with
"install" meaning "outputs published"; the builder passes `--keep` where it
wants material kept. Why: the builder keeps its own stamps keyed by identity
and reads only published outputs, so nothing it uses is lost, and one rule is
simpler than two.

### 6.6 Single steps and the app

The app's page for a program shows the state and two buttons, Install (or
Update) and Remove. Behind "One step at a time" it shows download, build,
install and cleanup, each with its button and what it holds on disk, taken
from `steps` in `recipe list --json` and from `recipe state`.

## 7. Interruption and restarting

A step that is interrupted (the user cancels, the deadline passes, the
machine stops) keeps nothing of its own. The next run of that step starts it
again from its beginning, with the kept downloads if the download step
finished, otherwise from nothing. A step that finished keeps its result, so
`install` after an interruption does only the steps still missing (section
6.1). One exception: an `install` without `--keep` that builds on the host
keeps no finished result of its own recipe, so when it is stopped, or putting
the program in place fails, the next `install` builds again. Top-level code
runs again each time, so current facts stay current.

There is no `save`, `saved`, `checkpoint` or `reached`: a recipe cannot keep a
value across an interruption, and `build` is always called from its top. What
`--no-persist-state` turns off is the kept downloads and results, not
managed execution or publication.

A build that is long enough to be worth restarting in parts is written as
several recipes that depend on one another (`deps`, `build_deps`): each finished recipe
keeps its result, and only the interrupted one starts again. The kernel does
this in `distro/builder` (`linux-source`, `linux-compile`, `linux`).

## 8. JSON

Every command below prints JSON with `--json`, and when its output is piped.
`schema_version` is 1 in each. `recipe snapshot` always prints JSON: the answers
of 8.1 (`list`), 8.2 (`installed`), 8.3 (`updates`) and the history (`history`)
in one call, and 8.4 (`storage`) with `--include-storage`, when it can be read.

### 8.1 `recipe list --json`

Every recipe Recipe can find, read without running anything. Top level: `schema_version`, `host_libc`, `collections`, `sources`, `recipes`,
`problems`.

Each recipe:

| Field | Meaning |
|---|---|
| `name`, `version`, `description` | from `PACKAGE` (a group's version from its pins file) |
| `path` | the recipe file |
| `source` | the source it comes from |
| `about` | `ABOUT` as written, or `null` |
| `needs` | `NEEDS`, with defaults filled in |
| `deps`, `build_deps` | names |
| `steps` | the steps it has, from `download`, `build`, `install`, `cleanup` |
| `functions` | the functions it defines, from `build`, `configure`, `verify`, `latest` |
| `upstream` | `UPSTREAM` as written; `{"latest": true}` when it defines `latest()`; else `null` |
| `sha256` | the recipe file's SHA-256 |
| `runs_in` | where the recipe itself runs, `host` or `ginux`; `null` when a remote source's index does not say |
| `runs_here`, `not_runnable_reason`, `not_runnable_override` | whether it can run here, why not, and what installs it anyway |
| `account_reason` | why this account cannot run it for itself: it or a recipe it needs runs in Ginux and the account cannot use Ginux, or root has no id to run it as; else `null` |
| `state` | `none`, `downloaded`, `built` or `installed`, on this system |
| `installed_version` | the installed version, or `null` |
| `keep` | whether the keep option is on |
| `hidden` | for an installed package, the system commands its commands come before on `PATH`: `[{"command": "rg", "hidden": "/usr/bin/rg"}]`; empty otherwise. `recipe list` shows them in a column |

```json
{"schema_version": 1, "host_libc": "glibc", "collections": ["/home/u/.local/share/recipe/recipes"],
 "sources": [{"name": "levitate", "kind": "remote", "title": "LevitateOS recipes", "path": null, "checked": 1795300000, "problem": null}],
 "recipes": [
  {"name": "ripgrep", "version": "15.2.0", "description": "Fast recursive text search with rg",
   "path": "/home/u/.local/share/recipe/sources/levitate/ripgrep.rhai", "source": "levitate",
   "about": {"kind": "tool", "category": "utilities", "adds": {"programs": ["rg"], "menu": []}},
   "needs": {"inputs": {}, "defines": {}, "outputs": {"package": "directory"},
             "network": ["github.com:443", "release-assets.githubusercontent.com:443"],
             "network_max_bytes": 8388608, "memory_mib": 2048, "storage_max_objects": 16384,
             "storage_max_bytes": null, "timeout_secs": 300},
   "deps": [], "build_deps": [], "steps": ["download", "install", "cleanup"], "functions": [],
   "upstream": {"github": "BurntSushi/ripgrep"},
   "runs_here": true, "not_runnable_reason": null, "not_runnable_override": null,
   "state": "installed", "installed_version": "15.2.0", "keep": false}],
 "problems": []}
```

### 8.2 `recipe installed --json`

What is installed for this user. `recipe --system installed --json` answers for
the roots instead: `schema_version` (1) and, on an A/B system, `booted` and
`other` (each with `root` and `packages`); on one root, or with
`--root DIR`, `root` and `packages`. A system package has `name`, `version`,
`recipe`, `recipe_digest`, `dependencies`, `sessions`, `from_release`,
`not_in_release` and `part_of_system` (one of the system's own programs, which
`remove` refuses).

| Field | Meaning |
|---|---|
| `schema_version`, `profile` | 1, and the profile folder |
| `packages` | one entry per installed program |

Each package:

| Field | Meaning |
|---|---|
| `name`, `version` | installed |
| `recipe`, `source`, `commit`, `sha256` | which recipe file installed it; `source` and `commit` are the remote source and commit it was fetched from, null for a recipe file on this computer |
| `needs` | the `NEEDS` it had when installed |
| `installed_on` | seconds since 1970 |
| `size_bytes` | its installed files |
| `files` | its files, `[{"path": "bin/rg"}]`, with `"link"` for a symbolic link (section 3.1, "Package symlinks") |
| `hidden` | the system commands its commands come before on `PATH`, as in `list --json` |
| `keep` | the keep option |
| `on_disk` | `{"downloads": BYTES, "build": BYTES}`: material it holds beside the installed files |
| `update` | `null`, or `{"to": VERSION, "reason": "version" or "recipe", "source": NAME}`: the recipe as last fetched names another version, or it or a file its source lists with it (its pins, a module) is another file. Nothing is fetched to know it. |

"Newer upstream" is not here: it is
known only when the user asks (section 8.3).

```json
{"schema_version": 1, "profile": "/home/u/.local/share/recipe/profile",
 "packages": [
  {"name": "bat", "version": "0.26.0", "recipe": "/home/u/.local/share/recipe/sources/levitate/bat.rhai",
   "source": "levitate", "commit": "4c1e9a0", "sha256": "9f2b...", "needs": {"outputs": {"package": "directory"}},
   "installed_on": 1795300000, "size_bytes": 6291456, "keep": false,
   "on_disk": {"downloads": 0, "build": 0},
   "update": {"to": "0.26.1", "reason": "version", "source": "levitate"}}]}
```

`installed --json` carries the "Update" mark: the offline mark as above, so the Installed page needs one
call; "Newer upstream" comes only from `updates --upstream`. Why: asking
upstream must stay a separate request.

### 8.3 `recipe updates --json`

Without `--upstream`: what `recipe update` would change, from the recipes as
last fetched; nothing is fetched or run. With `--upstream`
(optionally with names): Recipe also asks upstream for each installed
program, or each named recipe, and tells what it found. The two marks are
in separate lists and never mixed.

| Field | Meaning |
|---|---|
| `schema_version` | 1 |
| `upstream_checked` | whether upstream was asked in this run |
| `updates` | installable updates: `name`, `source`, `from`, `to`, `reason` (`version` or `recipe`), `changes` (what the newer recipe may use that the installed one may not; `null` when it is not known) and `changes_known` (whether it is: `false` for a package installed before Recipe recorded its NEEDS, which must not read as "nothing asked for") |
| `upstream` | only with `--upstream`: `name`, `installed` (version or `null`), `recipe_version`, `latest` (or `null`), `newer` (whether `latest` is newer than `recipe_version`), `how` (`github` or `latest()`), `error` (or `null`) |
| `problems` | `name`, `problem`: an installed package whose recipe cannot be found or read; with `source` as well, a remote source whose list is not on this computer, so what it holds is not known (`name` is then the source, and `recipe refresh NAME` fetches it) |

Which recipe a package is compared with is the one `recipe update NAME` runs:
the source it was installed from, else the recipe folder's, else the one source
that has the name, else the recipe file it was installed from. While the source it
was installed from is there but its list is not on this computer, the package is in
`problems`, and `update` changes nothing: no other source updates it. An older
version another source has is a problem too, not an update; `recipe install
SOURCE:NAME` takes it.

```json
{"schema_version": 1, "upstream_checked": true,
 "updates": [{"name": "bat", "source": "levitate", "from": "0.26.0", "to": "0.26.1", "reason": "version", "changes": [], "changes_known": true}],
 "upstream": [{"name": "bat", "installed": "0.26.0", "recipe_version": "0.26.1", "latest": "0.27.0", "newer": true, "how": "github", "error": null},
              {"name": "muse", "installed": "1.4.18-R8587.1", "recipe_version": "1.4.18-R8587.1", "latest": null, "newer": false, "how": null, "error": "the recipe says nowhere where its newest version is"}],
 "problems": []}
```

#### `recipe --system updates --json`

What `recipe --system update` would change in the root system changes go to
(the other root on an A/B system, the running root without A/B, or the tree
`--root DIR` names), in the shape above, from the recipes as last fetched.
It only reads: nothing is fetched, run or written, it waits for no lock, and
whoever asks reads the system's own records and sources under `/var/lib/recipe`
(or the `--package-root` given), never a person's store. `--upstream` is refused
(it asks about software installed for one user).

| Field | Meaning |
|---|---|
| `schema_version`, `upstream_checked`, `updates`, `problems` | as above |
| `root` | the root asked about: a path |
| `root_name` | `A` or `B` on an A/B system, else `null` |
| `unknown_changes` | `name`, `reason`: a program about which something is not known. Either it is in `updates` and what its installed recipe asked for was not recorded, or it is not, and Recipe cannot tell whether its source changed the recipe without changing the version |
| `system_change` | only when a system change is running or was interrupted: `operation`, `state` (`running`, `interrupted`, or `unknown` when the process that makes it is in another process-number namespace, a container), `root`, `message` |

Recipe keeps what each installed system recipe
asked for, by `recipe_digest`, in `system-recipes.json` under `/var/lib/recipe`
(`DIR/var/lib/recipe` with `--root`): the receipt cannot hold it, because an
older Recipe refuses a receipt field it does not know. A package installed
before Recipe kept this has no record: `changes` is `null` and
`changes_known` is `false`, which must not read as "nothing asked for". A
package the release carries is at the release's version and is never listed,
except a program that the signed list of program updates has a newer version of: its
`app_version` is then the program's own version, and `null` for every other entry;
neither is one from an earlier release that the current one no longer carries.
A package has an update when the newer recipe names another version, when its
recipe's content digest differs from the installed `recipe_digest`, or when
the source publishes another recipe file than the one it was installed from, or
another file listed with it (its pins, a module).
The recipe is the one `recipe --system update NAME` runs: the release's, else
that of the source it was installed from while that is there (and no other's, also
when its list is not on this computer: then the package is in `problems`), else that
of the system's recipe folder (`/var/lib/recipe/recipes`), else that of the only
source that has the name unless its version is older (a problem too), else the recipe
file it was installed from.

```json
{"schema_version": 1, "root": "/run/recab/other", "root_name": "B", "upstream_checked": false,
 "updates": [{"name": "bat", "source": "levitate", "from": "0.26.0", "to": "0.27.0",
              "reason": "version", "changes": [{"field": "network", "before": "none", "after": "go.dev:443", "kind": "added"}],
              "changes_known": true},
             {"name": "gh", "source": "levitate", "from": "2.103.3", "to": "2.104.0",
              "reason": "version", "changes": null, "changes_known": false}],
 "problems": [{"name": "extra", "source": "extra", "problem": "no index fetched yet; run 'recipe refresh extra' as root"}],
 "unknown_changes": [{"name": "gh", "reason": "Recipe has no record of what the installed recipe asked for, so what the newer one newly asks for is not known, which is not the same as nothing"}]}
```

### 8.4 `recipe storage --json`

Everything Recipe holds on disk, by kind. Each byte is counted once.

| Field | Meaning |
|---|---|
| `schema_version`, `profile`, `state_dir` | |
| `total_bytes` | the sum of all kinds |
| `kinds` | one entry per kind, always all seven, in this order |

Each kind: `kind`, `bytes`, `removable`, `remove` (the command that removes
it, or `null`), `programs` (per program: `name`, `bytes`; empty for the last
two kinds), `path` (for `build_image` and `logs`, else `null`).

| Kind | What | Removed by |
|---|---|---|
| `installed` | installed programs' files | `recipe remove NAME` |
| `downloaded` | downloads of programs not installed | `recipe cleanup NAME --downloads` |
| `built` | build material and results of programs not installed | `recipe cleanup NAME --build` |
| `kept` | material of installed programs with the keep option | `recipe cleanup NAME` |
| `unfinished` | published outputs no command took (left by an interrupted run, or a producer's outputs its caller did not take) | `recipe cleanup NAME --build`; `recipe cleanup --build` for those that name no program |
| `build_image` | the cached compiler image (about 1.3 GB) | `recipe runtime remove`; `removable` is false for an image installed with the system |
| `logs` | diagnostic logs | `recipe cleanup --logs` |

```json
{"schema_version": 1, "profile": "/home/u/.local/share/recipe/profile", "state_dir": "/home/u/.local/state/recipe",
 "total_bytes": 1396703232,
 "kinds": [
  {"kind": "installed", "bytes": 12582912, "removable": true, "remove": "recipe remove NAME", "programs": [{"name": "ripgrep", "bytes": 6291456}, {"name": "bat", "bytes": 6291456}], "path": null},
  {"kind": "downloaded", "bytes": 8312345, "removable": true, "remove": "recipe cleanup NAME --downloads", "programs": [{"name": "gh", "bytes": 8312345}], "path": null},
  {"kind": "built", "bytes": 0, "removable": true, "remove": "recipe cleanup NAME --build", "programs": [], "path": null},
  {"kind": "kept", "bytes": 0, "removable": true, "remove": "recipe cleanup NAME", "programs": [], "path": null},
  {"kind": "unfinished", "bytes": 0, "removable": true, "remove": "recipe cleanup NAME --build", "programs": [], "path": null},
  {"kind": "build_image", "bytes": 1363148800, "removable": true, "remove": "recipe runtime remove", "programs": [], "path": "/home/u/.cache/recipe/images"},
  {"kind": "logs", "bytes": 12659175, "removable": true, "remove": "recipe cleanup --logs", "programs": [], "path": "/home/u/.local/state/recipe/logs"}]}
```

`recipe cleanup --logs` and `recipe runtime remove`
are the ways to remove the last two kinds, so that each kind can be removed.

### 8.5 `recipe state NAME --json`

```json
{"schema_version": 1, "name": "gh", "version": "2.103.3", "state": "downloaded", "installed_version": null,
 "keep": false, "steps": ["download", "install", "cleanup"],
 "on_disk": {"downloads": 8312345, "build": 0}}
```

`version` is the recipe's; `installed_version` the installed one or `null`.

### 8.6 A finished run

`install`, `update`, `download`, `build`, `remove` and `cleanup` print one
result at the end (and write it to `--json-output FILE`).

| Field | Meaning |
|---|---|
| `schema_version` | 1 |
| `operation` | `download`, `build`, `install`, `update`, `remove` or `cleanup` |
| `name`, `version` | the recipe's |
| `state` | the program's state after the run |
| `steps` | per step of this run: `step`, `status` (`done`, `already` when it was done before, `none` when the recipe has no such step) |
| `outputs` | output name to absolute published path, for a run that built or published; `{}` otherwise. The builder reads this. |
| `activation` | `{"profile", "bin"}` when a package was activated, else `null`; with `not_connected`, the package's files that have no effect in a profile (`package`, `path`, `why`; one per folder) |
| `kept` | whether the material was kept |
| `freed_bytes` | bytes deleted by cleanup or remove in this run |
| `dependencies` | per dependency that ran: `name`, `state`, `steps` |
| `contract`, `network_usage` | the Ginux contract the run was checked against, as Recipe prints it: `catalog`, `digest` and the `contract` itself (`catalog`, `allow`, `deny`: a few short rule names); absent for a run on the host. And the network summary: what the worker counted for Recipe's own downloads (a program's connections are not counted) |

A failed run exits nonzero. `install` and `update` then print
`{"failure": {...}}` when the program was not made for this system
(`libc_mismatch`, `system_mismatch`). With `--approve`, `install`, `update`, `build`,
`download` and `cleanup` print it (`not_approved`, with `recipes`: `name`, `path`,
`approval` as it is now, `given`) when a recipe that would run is not approved.

`update`, and `install` for one's own store, always print a result, of one name or several, also when one or all
failed, and `outcomes` in it has one entry per recipe asked for, in order (a
name given twice is one recipe). `remove` of several names does the same; of one
name it prints its finished run, without `outcomes`, and nothing when it failed:

| `outcomes` entry | Fields |
|---|---|
| done | `recipe` (the name asked for), `name` (the package), `ok` `true`, `changed` (`false` when it was current already, or for a removal not installed), `version` |
| not changed, because the system release no longer carries it (`--system`) | the same with `changed` `false`, and `not_in_release` `true` and `reason` |
| failed | `recipe`, `name`, `ok` `false`, `error`: the cause, in the words that are on standard error |
| stopped | the same with `stopped` `true`: it was running when the stop came and nothing of it was written, or it was not begun |

`stopped` `true` beside `outcomes` says that the run was stopped. One failure
neither undoes nor stops the others. The exit is 0 when every entry is `ok`, 143
after a stop that left something undone, 21 when recab refused and every failure
is that refusal (A/B, see the [manual](manual.md); also when only the caches that were still due
failed, for it), else 1.

For one's own store an update or install of one program that succeeded is its finished run,
the table above, with `outcomes` added. One that failed is
`schema_version`, `operation` and `outcomes`, with `failure` beside them for a
mismatch or a recipe not approved. Several names answer together:

```json
{"schema_version": 1, "operation": "update",
 "outcomes": [{"recipe": "bat", "name": "bat", "ok": true, "changed": true, "version": "0.27.0"},
              {"recipe": "gh", "name": "gh", "ok": false, "error": "package gh is not installed"}]}
```

A `--system` change (`install`, `update`, `remove`) has `outcomes` in the same
form, whatever the number of names, and beside them what it did to the root:

| Field | Meaning |
|---|---|
| `schema_version`, `operation`, `outcomes`, `stopped` | as above |
| `package`, `state` | the first program of the run and its state in the root afterwards |
| `packages` | every package written, dependencies included |
| `present` | what the root already held |
| `effects` | the root's effects recipe and library cache: `status` (`done`, `none`, `skipped`, `unchanged` when nothing beyond Recipe's profile was written, `failed`), `library_cache` |
| `kept_config`, `new_config_beside`, `accounts_created`, `var_seeded`, `freed_bytes` | what it left alone, made and freed |
| `root`, `receipt` | one root: where it was written |
| `other_root`, `other_mount`, `running_root`, `active_now`, `in_other_root` | A/B: the same |

An `install` of several names ends at its first failure; the names after it are
entries with `ok` `false`. A change that ends before it comes to its recipes
(stopped while it waited for another, say) prints only the first row and an
empty `packages`.

```json
{"schema_version": 1, "operation": "update", "package": "bat", "packages": ["bat"], "present": [],
 "outcomes": [{"recipe": "bat", "name": "bat", "ok": true, "changed": true, "version": "0.27.0"},
              {"recipe": "gh", "name": "gh", "ok": false, "stopped": true, "error": "gh was not updated: the run was stopped before it"}],
 "stopped": true, "state": "installed", "effects": {"status": "none", "recipe": "usr/lib/recipe/effects.rhai", "library_cache": {"status": "none"}},
 "freed_bytes": 8887, "kept_config": [], "new_config_beside": [], "accounts_created": [], "var_seeded": [],
 "other_root": "B", "other_mount": "/run/recab/other", "running_root": "A", "active_now": false, "in_other_root": true}
```

**Stopping.** A signal, or with `--stop-on-stdin-close` the closed standard
input, stops `install`, `update`, `remove`, `download` and `build` at the next
safe point, with exit 143. In a `--system` change that is: before anything is
written into the root the running recipe ends and nothing of it is written; once
its write has begun it is finished, and the stop takes effect before the next
recipe. What was written then still gets the root's effects. The `stoppable`
event (8.7) says when a stop has to wait. `apply-release` is not stopped.

Every answer of a `--system` command carries `schema_version`.

A `--system` change writes its history and what each recipe asked for; see 8.8.

A finished install:

```json
{"schema_version": 1, "operation": "install", "name": "ripgrep", "version": "15.2.0", "state": "installed",
 "steps": [{"step": "download", "status": "done"}, {"step": "build", "status": "none"},
           {"step": "install", "status": "done"}, {"step": "cleanup", "status": "done"}],
 "outputs": {"package": "/home/u/.local/share/recipe/store/ripgrep"},
 "activation": {"profile": "/home/u/.local/share/recipe/profile", "bin": "/home/u/.local/share/recipe/profile/bin"},
 "kept": false, "freed_bytes": 8925511, "dependencies": [],
 "contract": {"catalog": 2, "digest": "sha256:5d1c...", "contract": {"catalog": 2, "allow": ["syscall.*", "filesystem.path.read", "..."], "deny": ["..."]}},
 "network_usage": {"complete": true, "bytes": 2179134}}
```

A recipe reports no values: the builder knows the kernel release from its pin
(`pin(variant)?.release` in `pipeline/kernel.rs`).

### 8.7 Events

With `--machine-events`, one JSON object per line with an `event` field:

- `plan`: every recipe of the run in order, with its `steps`.
- `step`: `recipe`, `step`, `status`, `msg`. `status` is exactly one of
  `running`, `done`, `already`, `none`, `skipped`, `failed`.
- `fetch`: `recipe`, `source`, `bytes`, `total` (null when unknown).
- `progress`: `recipe`, `phase`, `what`, `done`, `total`.
- `stoppable`: `value`, and with `false` also `part` (what is being done, as a
  sentence) and `seconds` (about how long it takes at most): from here a stop
  waits, until the event with `true`. Only a `--system` `install`, `update` or
  `remove` emits it, around each write into the root and around its effects
  (there `seconds` follows from the size of the root's files that are copied):
  `{"event":"stoppable","value":false,"part":"Writing bat into the other root","seconds":10}`.
- `done`: `recipe`; the last event of a run that succeeded. Of a run asked for
  several, each recipe has one, and the last has `recipe` null.
- `shadows`: `package`, `command`, `hidden`: an installed package's command
  comes before the system command `hidden` (a full path) on `PATH`. Told once,
  when the package is activated (also with `--json`); without either option
  the line is `ripgrep's 'rg' now comes before /usr/bin/rg on your PATH. Run
  /usr/bin/rg for the system one, or 'recipe remove ripgrep'.` Nothing is
  refused for it. A `--system` change tells the same for the system profile
  of the root it writes, naming `recipe --system remove`.
- `not_connected`: `package`, `path`, `why`: a file of an installed package has
  no effect in a profile ("What the desktop finds", section 3.1). Told once per
  folder, when the package is activated. Nothing is refused for it.
- `failed`: `recipe`, `step` (null when no step failed) and `reason`; the last
  event of a run that failed. Of a run asked for several, each recipe that
  failed has one, and the last has `recipe` null.

The engine emits no `output` or `say` event, and there is no `agent` event.

A run of several names begins with one `plan` event that lists all of them with
their steps. Each recipe that runs then emits its own events, its own `plan`
(the recipe and its dependencies) among them: it adds to the first and does not
replace it. Each failure is a `step` event with `status` `failed`, the recipe's
name and the step that failed (when no step had begun, `install`, or `remove` for a
removal). Each recipe
has its own `done` or `failed`, except one a stop kept from beginning. The run
ends with one `done` or `failed` whose `recipe` is null. This is the same for
one's own store and for `--system`.

In a `--system` change the recipe runs as a command of its own before its files
are written into the root, so its own `done` or `failed` comes first, then the
`stoppable` pair around the write (and a `failed` after the `done` when the write
failed), and the run's last event is the one before the exit. For one recipe
whose own run failed, that run's `failed` is the last one.
The result (8.6) comes at the exit.

### 8.8 `recipe --system history --json`

Every system change that is in a root, newest first, from
`system-history.jsonl` under `/var/lib/recipe` (the `/var` both roots share) or
`DIR/var/lib/recipe` with `--root`: one JSON object per line, as the store's
log (`recipe history`, 6.3), with `root` naming the root it went into (`A` or `B`
on an A/B system, the root's path otherwise). There is one entry for each package
a change wrote or removed, written as soon as the root holds it, so also when a
later step of the same command failed: `install`, `update` and `remove`, the base
and each group of a release (`apply-release`, the base as `base`), an image
tree's base (`record-base`), and a change that was interrupted and then finished.
A change that wrote nothing writes nothing. `source` is the
source the recipe came from, as `updates` names it: a remote or folder source,
`system` for the release, `local` for the system's recipe folder, null for a recipe file
that lies in none. The file is
readable by everyone and holds the newest entries (about 256 KiB when it passes
512 KiB). Reading it needs neither recab nor a lock, and whoever asks reads the
system's (or that of the `--package-root` given).

```json
{"schema_version": 1, "history": [
 {"at": 1795400000, "what": "install", "package": "bat", "from": null, "to": "0.27.0", "source": "levitate", "root": "B"},
 {"at": 1795300000, "what": "update", "package": "gh", "from": "2.103.3", "to": "2.104.0", "source": "levitate", "root": "B"}]}
```

The store's own `recipe history --json` has no `root` field.

## 9. Examples

The API line is in every example; comments are short.

### 9.1 A prebuilt program (`ripgrep`, shape a)

```rhai
const RECIPE_API = 1;
const NEEDS = #{
    outputs: #{ "package": "directory" },
    network: ["github.com:443", "release-assets.githubusercontent.com:443"],
    network_max_bytes: 8388608,
    timeout_secs: 300,
};
const ABOUT = #{
    kind: "tool", category: "utilities",
    details: "Searches the files under a folder for a text pattern, fast.",
    homepage: "https://github.com/BurntSushi/ripgrep", license: "MIT OR Unlicense",
    adds: #{ programs: ["rg"], menu: [] }, keeps: [],
};
const PACKAGE = #{ name: "ripgrep", version: "15.2.0", description: "Fast recursive text search with rg" };
const UPSTREAM = #{ github: "BurntSushi/ripgrep" };
const SOURCES = #{
    release: #{
        url: "https://github.com/BurntSushi/ripgrep/releases/download/15.2.0/ripgrep-15.2.0-x86_64-unknown-linux-musl.tar.gz",
        sha256: "33e15bcf1624b25cdd2a55813a47a2f95dbe126268203e76aa6a585d1e7b149c",
    },
};
// One source: paths are inside it; its single top folder is left out.
const FILES = [
    ["rg",          "bin/rg", 0o755],
    ["doc/rg.1",    "share/man/man1/rg.1"],
    ["COPYING",     "share/licenses/ripgrep/COPYING"],
    ["LICENSE-MIT", "share/licenses/ripgrep/LICENSE-MIT"],
    ["UNLICENSE",   "share/licenses/ripgrep/UNLICENSE"],
];
```

### 9.2 A whole folder and a launcher (`pi`)

```rhai
const RECIPE_API = 1;
const NEEDS = #{ outputs: #{ "package": "directory" }, network: ["github.com:443", "release-assets.githubusercontent.com:443"], network_max_bytes: 62914560, timeout_secs: 3600 };
const PACKAGE = #{ name: "pi", version: "1.5.2", description: "pi terminal coding agent" };
const UPSTREAM = #{ github: "earendil-works/pi", prefix: "v" };
const SOURCES = #{
    release: #{ url: "https://github.com/earendil-works/pi/releases/download/v1.5.2/pi-linux-x64.tar.gz",
                sha256: "811c6f2c9e7aaee252b5404252e556fb713aa209c1f7f924226aa77d4ef70cb5" },
};
const FILES = [["", "lib/pi/"]];   // everything in the release, under lib/pi
const LAUNCHER = `#!/bin/sh
set -eu
tool_root=$(CDPATH= cd -- "$(dirname -- "$(readlink -f -- "$0")")/.." && pwd)
export PI_PACKAGE_DIR="$tool_root/lib/pi"
exec "$PI_PACKAGE_DIR/pi" "$@"
`;

fn build(src, out) {
    let launcher = join_path(out, "bin/pi");
    mkdir(dirname(launcher));
    write_file(launcher, LAUNCHER);
    chmod(launcher, 0o755);
}
```

### 9.3 A compiled program

Section 3.1 shows `build`; the declarations are those of 9.1 with
`SOURCES = #{ source: #{ url: "...", sha256: "..." } }`, no `FILES`, and the
compilers it needs in `build_deps` or the build image.

### 9.4 A package group (`network`, shape c)

```rhai
const RECIPE_API = 1;
const NEEDS = #{
    outputs: #{ system: "directory" },
    network: ["dl.fedoraproject.org:443", "dl-cdn.alpinelinux.org:443"],
    memory_mib: 4096, storage_max_objects: 262144, timeout_secs: 7200,
};
const ABOUT = #{
    kind: "system", category: "utilities", libc: ["glibc", "musl"], systems: ["levitateos", "acornos"],
    details: "NetworkManager and its WiFi support over wpa_supplicant; nmcli comes with it.",
    homepage: "https://networkmanager.dev", license: "GPL-2.0-or-later AND LGPL-2.1-or-later AND BSD-3-Clause",
    keeps: [],
};
const PACKAGE = #{ name: "network", description: "NetworkManager, with WiFi" };   // version: network.pins
const PACKAGES = #{
    glibc: ["NetworkManager", "NetworkManager-wifi", "wpa_supplicant"],
    musl:  ["networkmanager", "networkmanager-cli", "networkmanager-wifi", "wpa_supplicant"],
};
const ACCOUNTS = #{ musl: ["g plugdev -"] };
let deps = ["desktop-libs"];

fn configure(tree) {
    enable_service(tree, "NetworkManager.service", "networkmanager");
}
```

### 9.5 A group with a second, non-package source (`steam`)

```rhai
const RECIPE_API = 1;
const NEEDS = #{
    outputs: #{ system: "directory" },
    network: ["dl.fedoraproject.org:443", "repo.steampowered.com:443"],
    network_max_bytes: 20971520,           // Valve's tarball; the pins' bytes are added by Recipe
    memory_mib: 4096, storage_max_objects: 262144, timeout_secs: 7200,
};
const PACKAGE = #{ name: "steam", description: "Valve's Steam launcher and what it needs" };
const PACKAGES = #{ glibc: ["zenity", "xz"] };
const SOURCES = #{
    valve: #{ url: "https://repo.steampowered.com/steam/archive/stable/steam_1.0.0.87.tar.gz",
              sha256: "649375d2f9377f8009aaf3e2ff09978041eb9114897d9c5a3886f1d82e27ba1f", libc: "glibc" },
};
let deps = ["desktop-libs", "lib32", "graphics-drivers"];
// From Valve's tarball into the tree (its top folder steam-launcher/ is left out).
const FILES = [
    ["valve/bootstraplinux_ubuntu12_32.tar.xz", "usr/lib/steam/bootstraplinux_ubuntu12_32.tar.xz"],
    ["valve/steam.desktop",                     "usr/share/applications/steam.desktop"],
    ["valve/icons/48/steam.png",                "usr/share/icons/hicolor/48x48/apps/steam.png"],
    ["valve/icons/48/steam.png",                "usr/share/pixmaps/steam.png"],
    ["valve/subprojects/steam-devices/60-steam-input.rules", "usr/lib/udev/rules.d/60-steam-input.rules"],
    // ... the rest of VALVE_FILES, without the per-file digests
];
const NOFILE_CONF = "[Manager]\nDefaultLimitNOFILE=1024:1048576\n";

fn configure(tree, src) {
    // Valve's launcher, without the block that copies steam.desktop onto the desktop.
    let text = read_file(join_path(src.valve, "bin_steam.sh"));
    let from = text.index_of("\t# put the Steam icon on the user's desktop\n");
    let to = text.index_of("\t# Restore the umask\n");
    if from < 0 || to < from { throw "Valve's bin_steam.sh changed; compare it with RPM Fusion's steam-no-icon-on-desktop.patch"; }
    put(tree, "usr/lib/steam/bin_steam.sh", text.sub_string(0, from) + text.sub_string(to), 0o755);
    put_link(tree, "usr/bin/steam", "/usr/lib/steam/bin_steam.sh");
    put(tree, "usr/lib/systemd/system.conf.d/01-steam.conf", NOFILE_CONF, 0o644);
    put(tree, "usr/lib/systemd/user.conf.d/01-steam.conf", NOFILE_CONF, 0o644);
}
```

### 9.6 Packages with an own build (`desktop-runtime`, sketch)

```rhai
const PACKAGES = ["glibc", "glibc-common", "gtk3", "nss" /* ... the seeds */];   // any C library
const NEEDS = #{ outputs: #{ sdk: "directory" }, network: ["dl.fedoraproject.org:443"], memory_mib: 4096 };

fn build(src, out) {
    let unpacked = join_path(WORK, "unpacked");
    for pin in src.packages { target_extract_rpm(pin.path, unpacked); }   // `package` is a reserved word in Rhai
    // ... keep the shared libraries flat in out/lib, compile the schemas, check the closure
}
```

### 9.7 A file output from one plain file (an illustration)

```rhai
const RECIPE_API = 1;
const NEEDS = #{ outputs: #{ busybox: "file" }, network: ["busybox.net:443"] };
const PACKAGE = #{ name: "busybox-static", version: "1.35.0", description: "Static busybox for the initramfs" };
const SOURCES = #{
    busybox: #{ url: "https://busybox.net/downloads/binaries/1.35.0-x86_64-linux-musl/busybox",
                sha256: "6e123e7f3202a8c1e9b1f94d8941580a25135382b99e8d3e34fb858bba311348" },
};
const FILES = [["busybox", "", 0o755]];   // the source file becomes the output file
```

### 9.8 An OS-building recipe with inputs, defines and two outputs (`install-tools`, shortened)

```rhai
const RECIPE_API = 1;
const NEEDS = #{
    inputs: #{ source: "directory", program: "file?", catalog: "directory?", launcher: "file?",
               runtime_image: "file?", runtime_reference: "file?", minimal_image: "file?",
               minimal_reference: "file?", dist: "directory?", keys: "directory?" },
    defines: #{ BIN: "recstrap", INSTALL_PATH: "", INIT: "" },
    outputs: #{ program: "file", rootfs: "directory" },
    memory_mib: 8192,
    storage_max_bytes: 6442450944,
};
const PACKAGE = #{ name: "install-tools", description: "One install tool as a static musl program, and the tree it installs" };
const RUST_TARGET = "x86_64-unknown-linux-musl";

fn build(src, out) {
    let bin = DEFINES.BIN;
    if INPUTS.program != () {
        copy_file(INPUTS.program, out.program);        // an input is read-only: copied
    } else {
        mv(compile(bin), out.program);
    }
    chmod(out.program, 0o755);
    let path = if DEFINES.INSTALL_PATH == "" { "usr/bin/" + bin } else { DEFINES.INSTALL_PATH };
    let installed = join_path(out.rootfs, path);
    mkdir(dirname(installed));
    copy_file(out.program, installed);
    chmod(installed, 0o755);
    if bin == "recipe" { recipe_runtime(out); }
    if bin == "recupdate" { recupdate_files(out.rootfs, DEFINES.INIT); }
}

fn compile(bin) {
    exec_checked("cargo", ["build", "--release", "--locked", "--offline", "--bin", bin, "--target", RUST_TARGET,
        "--manifest-path", join_path(INPUTS.source, "Cargo.toml"), "--target-dir", join_path(WORK, "target")],
        #{ cwd: INPUTS.source, env: #{ CARGO_HOME: join_path(WORK, "cargo"), CARGO_BUILD_JOBS: JOBS.to_string() } });
    let built = join_path(WORK, "target/" + RUST_TARGET + "/release/" + bin);
    let version = trim(exec_output(built, ["--version"]));
    if !version.starts_with(bin + " ") { throw "unexpected " + bin + " program: " + version; }
    built
}

fn verify(out) {
    if !is_file(out.program) { throw "the program is missing"; }
}
// recipe_runtime(out) and recupdate_files(root, init) are not shown.
```

### 9.9 A template child (`fedora-rpm-preseed` over `locked-preseed`)

The base, `locked-preseed.rhai`:

```rhai
const RECIPE_API = 1;
const NEEDS = #{};
// A child imports its lock and defines rows(): the lock's [name, id, URL, SHA256] rows.
// Each file goes into the output, named by its URL's last part; the builder's
// content-addressed store (the optional `store` input) is used before the network.
fn build(src, out) {
    let rows = rows();
    let done = 0;
    progress(0, rows.len(), "files");
    for row in rows {
        let file = join_path(out, basename(row[2]));
        let kept = if INPUTS.store == () { "" } else { join_path(INPUTS.store, row[3].to_lower()) };
        if kept != "" && is_file(kept) {
            copy_file(kept, file);
            verify_sha256(file, row[3]);
        } else {
            try { download(row[2], file, row[3]); }
            catch (err) { throw "downloading " + row[1] + " failed (" + err + "); the lock may need refreshing"; }
        }
        done += 1;
        progress(done, rows.len(), "files");
    }
}
```

The child, `fedora-rpm-preseed.rhai`:

```rhai
//! extends: locked-preseed.rhai
const RECIPE_API = 1;
const NEEDS = #{ inputs: #{ store: "directory?" }, outputs: #{ rpms: "directory" },
                 network: ["dl.fedoraproject.org:443", "kojipkgs.fedoraproject.org:443"], memory_mib: 8192 };
const PACKAGE = #{ name: "fedora-rpm-preseed", description: "The locked Fedora RPM set" };
import "sources/levitate-rpm-lock.rhai" as lock;
fn rows() { lock::packages() }
```

### 9.10 Run every time (`root-effects`)

```rhai
const RECIPE_API = 1;
const NEEDS = #{ inputs: #{ root: "directory" }, outputs: #{ system: "directory" } };
const PACKAGE = #{ name: "root-effects", version: "1", description: "The whole-root caches of a LevitateOS or AcornOS root" };
const RERUN = true;
fn build(src, out) {
    // runs the root's own cache tools against INPUTS.root and keeps only what they generate in out;
    // Recipe finishes the system tree afterwards
}
```

## 10. Further rules

Rules for cases the sections above do not cover. They are part of the format.

- `package` is a reserved word in Rhai: loop variables over `src.packages` are
  named `pin`, as in 9.6.
- `PACKAGES_SOURCE = "packages"` is the reserved source name for
  `src.packages`. With `PACKAGES` present, the packages count as a source for
  the "one source, name left out" rule in `FILES`.
- Network budget: with `PACKAGES` present the budget is 0 plus the pins' bytes;
  `network_max_bytes` is left out of plain groups.
- `UPSTREAM`: groups have none; only programs from upstream releases do.
- Archive endings are the listed formats and their short forms (`.tgz`, `.txz`,
  `.tbz2`, `.tzst`); `.tar` and `.apk` stay single files.
- A source host missing from `NEEDS.network` is an error.
- Declaration rules: `ACCOUNTS` only with a `system` output; `configure` only
  with `PACKAGES` and no `build`; `PACKAGES` without `build` needs exactly one
  directory output; a whole-folder `from` goes to a folder `to` without a mode;
  a `file` output takes exactly one `[from, ""]` entry; a pins file beside a
  recipe without `PACKAGES` is refused.
- The pins file is staged at the recipe's domain name with `.pins` (`main.pins`
  for the main recipe). The main recipe itself is staged as `main.rhai`; the
  worker reads it under the name the coordinator sends (the request's
  `recipe_name`, the real file name), so `PACKAGE.name` is checked against the
  real file name and events name the recipe, not `main`. A group whose `PACKAGES` lists are empty but whose pins
  file has a section for that C library is a shared group filled by the
  generator (`desktop-libs`). A C library with no seeds has its key left out of
  `PACKAGES`.
- A run-a-program check does not belong in `verify`; it goes in `build`.
  `verify` cannot check link targets (no read-link helper).
- A download's saved name allows letters, digits, `.`, `_`, `+` and `-`; a URL
  ending in anything else needs an explicit `file:`.
- Several whole folders named into one output merge; later entries do not
  replace the tree. `FILES` keeps symbolic links inside a whole folder.
  Whole-folder entries keep the archive's own file modes.
- A `FILES` list cannot name a different source per C library: a recipe that
  needs that reads `src.glibc` and `src.musl` in `build`. `ACCOUNTS` is a map
  from C library.
- `PACKAGE` must be literal, so a description that names a release has it in
  its text. Functions see the literal `PACKAGE` constant
  (`PACKAGE.version`).
- Top-level code also runs before `cleanup(reason)`. The `<phase>` in a cleanup
  reason is the worker's last step: `build` when the recipe defines `build()`,
  else `install`; `auto.install.*` appears only for recipes without `build`.
- With a single output, `out` is placed at `/out/NAME` and the `target` input
  seeds that folder; `target` with other output shapes is refused.
- `latest` runs as a worker operation on the host. `verify`'s
  read-only rule is not enforced by the engine.
- Visibility of the engine's constants is a variable resolver, not a module
  (Rhai's optimizer would inline module variables over same-named parameters).
- The `step` event has a fixed set of statuses: `running`, `done`, `already`,
  `none`, `skipped`, `failed`; the `failed` event's field is `step`. The engine
  emits no `output` or `say` event. `recipe updates
  --upstream` takes recipe names as plain arguments.
- State and disk figures for programs not installed come from the computer's
  store; a person's own store may differ. A kept program's material counts under
  `kept`.
- The `--system` scope has `state` only; it has no `download`, `build` or
  `cleanup`.
- A cleanup result (8.6) carries `outputs: {}`. The builder passes the same
  `--define` and `--input` flags to `cleanup` as to install, so recipes with
  required ones load.
- A group whose `PACKAGES` lists are empty but whose pins file has a section for
  that C library (`desktop-libs`) is a shared group: the generator fills it, and
  a pins section is refused only for a C library whose key is not in `PACKAGES`.
- A `FILES` entry that names a source of another C library (not fetched on this
  system) is skipped together with its source.
- The pins file's `VAR` column is `keep_var` in `src.packages` (`var` is a
  reserved word in Rhai).
- Each program keeps its own downloads; there is no download store shared
  between programs. `recipe download` keeps them in the program's download slot,
  named by its state key (not by the full identity of a build, which also names
  the dependencies' outputs), so a build or install of the same key starts from
  them. They are kept beside a build's result: `recipe cleanup
  NAME --downloads` removes only the downloads, `--build` only the result; the
  cleanup after an install and `recipe remove` remove both.
- The state key and the identity of a build name `HOST_LIBC`. A receipt records
  the state key it was built with; `recipe install` of an installed program finds
  nothing missing only when the recipe file, the version and the state key are
  the same.
- A `FILES` file or folder entry beside a folder entry of the same source
  renames it: it is not also at its old place inside the folder. Only a path two
  entries name exactly is copied for the later one.
- A `RERUN` recipe's successful run leaves no kept result.
- `latest()` runs without inputs; an input or a define without a default that it
  is not given is `()` there.
- A producer's (`--no-activate`) run result says `installed`: its outputs are
  published. `recipe state` reflects only receipts and kept
  material, so it says `none` for that producer afterwards.
- Published outputs no command took (an interrupted run's, or a producer's that
  its caller left in the state root) count under `unfinished` in `recipe
  storage`; `recipe cleanup` deletes them, and `recipe cleanup NAME` those of one
  program, unless a running invocation holds them.
- A recipe whose `RECIPE_API` is any number but 1 is refused: "Recipe accepts
  only RECIPE_API = 1".
