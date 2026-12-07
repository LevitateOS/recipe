# CI

The package declares Rust 1.93 as its MSRV and keeps a committed `Cargo.lock`.
`.github/workflows/ci.yml` has three jobs:

- `changes` calls the superproject's `detect-changes.yml` with `type: any`.
  Documentation-only pushes and pull requests skip the `ci` job.
- `ci` calls the superproject's `rust-ci.yml` with `msrv: '1.93'`. It builds
  with `cargo build`, runs `cargo clippy -- -D warnings` and
  `cargo fmt -- --check`, and runs `cargo check` on the MSRV, all with the
  committed `Cargo.lock`.
- `managed-integration` runs only on a manual dispatch, never on a push or a
  pull request. It is described below.

The two shared-workflow `uses:` lines name a commit in LevitateOS/LevitateOS, not
a branch or a tag. Changing shared workflow behavior is therefore a deliberate
update of that pin in `.github/workflows/ci.yml`; no other change runs a newer
version. Every action the shared workflows use is pinned by commit the same way.
The file is the source of truth for the pins, so this document does not copy
them.

## Managed integration

`managed-integration` runs on a manual dispatch (Actions > CI > Run workflow),
never on a push. The dispatch takes no inputs. It uses a disposable Ubuntu 24.04
hosted runner. The job uses `sudo` to apt-install the host prerequisites, builds
Ginux as the runner user, `sudo install`s the root-owned Ginux tools, and only
then compiles Recipe; it uses `sudo` again for integration execution, because
the public Ginux lifecycle runs its helper through `sudo` as root. Use a
disposable host.

The job builds the Ginux CLI, image tool, runtime and allocator, and installs
the helper from `scripts/ginux-host-instance-helper.sh`. The helper, image tool
and runtime are root-owned under `/usr/libexec/ginux` and the allocator under
`/usr/lib64/ginux`. The CLI stays at `.artifacts/managed-ci/ginux/ginux-cli` and
is passed as `RECIPE_GINUX`. The job produces the image layout and passes the
image reference and the layout as `RECIPE_IMAGE` and `RECIPE_IMAGE_LAYOUT`. The
preconditions of every Ginux suite are in the header of `tests/e2e.rs`.

The job reads the Ginux source, image manifest, output manifest digest and public
input URLs from [`bootstrap/managed-ci.json`](../bootstrap/managed-ci.json). Missing or
invalid pins fail the job. Each downloaded input is verified before the existing
Ginux and `recipe-image` producers assemble the selected image. The resulting
layout's `provenance.json` must carry the tracked manifest digest.

The managed catalog uses the pinned
[`ginux-e2e-image.json`](../bootstrap/ginux-e2e-image.json) C/runtime image. It keeps
GCC, Make, Git, cpio, ISO tools, `cmp` and `pkg-config`; the catalog does not invoke
Rust or Cargo. The separate GNU/musl Cargo consumer uses the full
[`ginux-acquisition-image.json`](../bootstrap/ginux-acquisition-image.json) image.
Both manifests use the same pinned base and RPM inputs. A changed image needs
verification with its matching manifest digest and Ginux/worker identities.

The script enumerates the current `e2e`, `library_backend` and `image_producer`
catalogs, rejects ignored cases, runs every selected case with retained logs,
checks results and owned process/scratch cleanup, then verifies artifact/source
hashes again. The worker is the same built `recipe` as the CLI. The public-library
case deliberately sets spoofed worker environment variables. No Recipe unit
tests or unit doctests execute.

The standalone job records exclusions for the `kernel_acquisition`,
`kernel_recipes`, `preseed_recipes` and `target_metadata` product modules. They
need actual distro-builder and superproject recipe inputs; they are not counted
as standalone passes. All other enumerated cases and both library/image catalogs
run. Product verification uses `--full-products`, which excludes nothing and
requires explicit `RECIPE_TEST_BUILDER`, `RECIPE_TEST_BUILDER_RECIPES` and
`RECIPE_TEST_REPO_ROOT` inputs.

Build without running unit harnesses:

```sh
mkdir -p .artifacts/managed-ci
cargo test --release --features test-hooks --test e2e --test library_backend --test image_producer \
  --no-run --message-format=json > .artifacts/managed-ci/build.json
sudo python3 scripts/managed-integration.py \
  --build-json .artifacts/managed-ci/build.json \
  --ginux-dir /absolute/path/to/the/five/ginux/files --ginux-source "$GINUX_SOURCE_SHA" \
  --image /absolute/path/to/image.oci.tar --image-digest "$RECIPE_IMAGE_DIGEST" \
  --output .artifacts/managed-ci/results
```

The output directory must be new. CI uploads catalogs, exclusions, command/env
and hash identities, every case's logs/receipts and final integrity/results.
Interrupted, failed and omitted cases are never passes. Fixture trees remain
in local output for investigation.

## Publishing

CI never publishes. A release is made on the owner's machine with

```sh
cargo xtask release recipe --publish
```

in the LevitateOS superproject (`xtask/src/tasks/recipe_release.rs`), after the
e2e and gate checks pass for the same Recipe commit. The command builds every
release format and creates the GitHub release in LevitateOS/recipe. `--publish`
refuses a build that is not official (dirty sources or a non-static input), a
commit that is not on the recipe repository's `master` branch, and a version that
already has a release. Pushing, hosted dispatches and publishing still require
the applicable user authorization.
