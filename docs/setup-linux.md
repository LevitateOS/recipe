# Linux setup for recipes that start programs

Recipes that start no program need only the `recipe` command. A recipe that runs
a compiler or another program runs in a Ginux sandbox, which needs Linux on
x86_64, `sudo`, the `ginux` command, five root-owned files and a build image.
LevitateOS, EmberOS and AcornOS have these. The newest release for other
distributions, 0.2.0, does not contain them; there you build them as described
here.

## Tools

On Rocky Linux 10 or Fedora:

```sh
sudo dnf install gcc gcc-c++ make git curl jq rpm-build python3 tar xz bzip2 gzip binutils zstd
```

Install a current stable Rust from https://rustup.rs. `recipe-image` also needs
the `rpm2archive` command, which comes with RPM.

## Build Recipe

```sh
git clone --recurse-submodules https://github.com/LevitateOS/LevitateOS
cd LevitateOS
cargo build --release -p levitate-recipe
```

This makes `recipe`, `recipe-image` and `recipe-ginux-guard` in
`target/release`. The commands below are run from the `LevitateOS` folder.

## Ginux

Build the revision of https://github.com/LevitateOS/ginux that `ginux_revision`
in [`bootstrap/product-ci.json`](../bootstrap/product-ci.json) names. The job
`managed-integration` in [`.github/workflows/ci.yml`](../.github/workflows/ci.yml)
holds the exact build and install commands. The files belong here, owned by root
and writable by nobody else:

| File | Place |
| --- | --- |
| Recipe's guard | `/usr/libexec/recipe/recipe-ginux-guard` |
| Ginux's helper, image tool and runtime | `/usr/libexec/ginux/ginux-helper`, `ginux-image`, `ginux-runtime` |
| Ginux's allocator | `/usr/lib64/ginux/libginux_allocator.so` |

`recipe runtime stage --help` shows the command that puts them into a folder
tree for a package.

## The build image

[The bootstrap guide](../bootstrap/README.md) describes how `recipe-image` makes
the image from pinned packages. Then select it, with the `ginux` command you
built:

```sh
export RECIPE_GINUX=/path/to/ginux-cli
export RECIPE_WORKER_BIN="$PWD/target/release/recipe"
export RECIPE_IMAGE_LAYOUT=/path/to/image/image.oci.tar
export RECIPE_IMAGE="local/recipe-compiler@sha256:$(jq -er .manifest_digest /path/to/image/provenance.json)"
```

## Try it

```sh
sudo env RECIPE_GINUX="$RECIPE_GINUX" RECIPE_WORKER_BIN="$RECIPE_WORKER_BIN" \
  RECIPE_IMAGE="$RECIPE_IMAGE" RECIPE_IMAGE_LAYOUT="$RECIPE_IMAGE_LAYOUT" \
  "$RECIPE_WORKER_BIN" --no-activate install tools/recipe/examples/threaded-hello.rhai \
  --build-dir ./hello-work
```

The first run imports the image into `/var/lib/recipe/ginux` (about 1.3 GB). Who
may run recipes in the sandbox, and all settings, are in the
[manual](manual.md#privileges); what the sandbox does not limit is in
[Supported execution boundaries](runtime-limits.md).
