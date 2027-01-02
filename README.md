# Recipe

Recipe is a package manager for Linux. A new version of a program normally
reaches you when somebody has packaged it. With Recipe you do not wait: you, or
the coding agent you already use, write or update a short recipe, you read it,
and you install the new version the same day.

A recipe is a readable file. It says what the program is, where it comes from,
what every download must contain, and what it may use: which network addresses,
how much memory, disk and time. Recipe downloads, checks, builds where needed,
installs, updates and removes. It never contacts an AI service and never changes
a recipe by itself.

```rhai
const RECIPE_API = 1;
const NEEDS = #{ outputs: #{ program: "file" } };
const PACKAGE = #{ name: "hello", version: "1.0", description: "A one-line shell program" };

fn build(src, out) {
    write_file(out, "#!/bin/sh\nprintf 'hello\\n'\n");
    chmod(out, 0o755);
}
```

## Where it runs

Linux on x86_64. Recipe is part of
[LevitateOS, EmberOS, AcornOCI and AcornOS](https://levitateos.org), and it
installs beside the package manager of other distributions.

## Install

On LevitateOS, EmberOS, AcornOCI and AcornOS it is there already. On another
distribution:

```sh
curl -fsSL https://levitateos.org/recipe/install.sh -o recipe-install.sh
less recipe-install.sh
sh recipe-install.sh
```

The script picks an RPM, `.deb`, APK or tarball from the
[newest release](https://github.com/LevitateOS/recipe/releases), checks its
SHA-256 and installs it. `sh recipe-install.sh --dry-run` shows what it would
do. The packages are not signed yet; the checksum is the check.

The newest release is at present 0.2.0, which is older than the source and the
manual here. The commands under "Use" work with it; newer features are not in it.
The sandbox described below is that of the present source, and 0.2.0 does not
contain its files: use 0.2.0 for recipes that start no program, such as ripgrep.
For the rest, build from source.

## Use

```sh
recipe list                 # the recipes in the added sources
recipe info ripgrep         # what a recipe installs and what it may use
recipe install ripgrep      # for yourself, in ~/.local/share/recipe, no root needed
recipe updates              # what can be updated
recipe update ripgrep
recipe remove ripgrep
```

Open a new login shell after the first installation, so that installed programs
are on your `PATH`. Software for the whole computer is installed as root, with
`recipe --system install NAME`. On a system with two root partitions, A and B,
that goes into the partition that is not running and is active when you start it.

Recipe is for any program, not only the ones already written: a recipe is a
short readable file, and you or your agent can write or update one. The shipped
recipes are a starting set. The official source is
[LevitateOS/recipes](https://github.com/LevitateOS/recipes), which the packages
bring with them.

A folder of your own recipes is a source too. The user recipe folder is
`$XDG_DATA_HOME/recipe/recipes` (normally `~/.local/share/recipe/recipes`; for
a system change `/var/lib/recipe/recipes`), read as yours and overriding a
shipped recipe of the same name. Add another folder, or install one recipe file
directly:

```sh
recipe source add --path ~/my-recipes
recipe install ./NAME.rhai
```

## How recipes are kept in bounds

- A download is pinned by the recipe: a file by its SHA-256, a Git checkout by
  its commit.
- A recipe that starts no program runs as a confined process without root
  rights: it reaches only its own folders and the addresses it names, and it
  cannot start programs.
- A recipe that starts programs, such as a compiler, runs in a sandbox made by
  [Ginux](https://github.com/LevitateOS/ginux). That needs root, or membership of
  a group an administrator has given access to.

The sandbox has limits you should know, for example that a program in it can
reach any address on a network port the recipe asked for: see
[Supported execution boundaries](docs/runtime-limits.md). Read a recipe before
you install it.

## Build from source

You need Rust 1.93 or newer and a C compiler.

```sh
git clone --recurse-submodules https://github.com/LevitateOS/LevitateOS
cd LevitateOS
cargo build --release -p levitate-recipe
./target/release/recipe source add https://github.com/LevitateOS/recipes --branch master
./target/release/recipe install ripgrep
~/.local/share/recipe/profile/bin/rg --version
```

Where Recipe is installed already, the official source is there and the
`source add` line is not needed. This build is enough for recipes that start no
program. For the others Recipe also needs Ginux and a build image:
[Linux setup](docs/setup-linux.md).

## Documentation

- [Writing recipes](WRITING_RECIPES.md): the guide, for people and for agents
- [The recipe format](docs/recipe-format.md): every rule
- [Manual](docs/manual.md): commands, system software, sources, storage,
  recovery, settings
- [Helper functions](docs/helpers.md)
- [Changes](CHANGELOG.md)
- [Reporting a security problem](SECURITY.md)

## Package

[recipe.rhai](recipe.rhai) is its Recipe package. The archive is the installed tree: `usr/bin/recipe`, the guard, the five Ginux files, the sudo rule, the shell and session settings and the manual pages, as LevitateOS builds them, `usr/share/licenses/recipe/` with `LICENSE-MIT`, `LICENSE-APACHE` and the build's `THIRD-PARTY-LICENSES.txt`, and `usr/share/licenses/ginux/` with Ginux's.

## Licence

MIT OR Apache-2.0, at your option: [LICENSE-MIT](LICENSE-MIT),
[LICENSE-APACHE](LICENSE-APACHE). A recipe's `license` field is the licence of
the program it installs.
