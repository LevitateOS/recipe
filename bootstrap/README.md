# Prepared compiler image

`recipe-image` is an explicit bootstrap producer for the root a Recipe run's Ginux
instance is made from. It composes already acquired, pinned local artifacts;
it does not download packages, interpret recipes, or run package installation
scripts. Ordinary recipe execution consumes the resulting image.

Image reproducibility does not by itself establish every distro/tool consumer.
Use the exact Ginux tools and matching worker from the supported source, observe
[runtime boundaries](../docs/runtime-limits.md), and keep product/VM results
bound to those identities. The maintained source pair and setup are documented in
[Linux setup](../docs/setup-linux.md); this guide does not certify guest
installer/PTY/provider operation.

The manifest records the base image, compiler RPMs and optional Rust distribution
and selected components. Input paths are relative to `--input-root`. All inputs
are copied and verified against SHA-256 before use. RPM payloads are converted with the host's
`rpm2archive`; their paths are never extracted onto the host. The producer merges
`usr/` additions into the base archive, validates paths/links, normalizes timestamps
and numeric owners, and writes the result as the single uncompressed layer of a
one-layer OCI image. It publishes a fresh directory holding the OCI layout
(`oci-layout`, `index.json`, `blobs/sha256/*`), the same layout as one
uncompressed tar, `image.oci.tar` (what `ginux import-image` and `recipe runtime
stage` take), and `provenance.json`. The layout's JSON documents are byte-stable
(`levitate_recipe::image::write_layout`), so the same layer always gives the
same manifest digest, and that digest is the image's identity:
`provenance.json` records it as `manifest_digest`, beside `layer_sha256`.
A layer may hold no whiteout (`.wh.`) member, no `etc/hosts` (Recipe injects one
into every run, and Ginux never overwrites a path) and nothing under `inputs`,
`work` or `out`. Existing outputs are never overwritten. The initial bootstrap
uses native Rust tooling and already prepared artifacts so it does not depend on
running Rhai outside Ginux.

From the workspace root, with the manifest's artifacts present under
`.artifacts/ginux-env`:

```sh
cargo build --locked -p levitate-recipe --bin recipe-image
target/debug/recipe-image \
  --manifest tools/recipe/bootstrap/ginux-build-image.json \
  --input-root .artifacts/ginux-env \
  --output .artifacts/ginux-env/prepared-image
```

Name the image with `RECIPE_IMAGE=local/recipe-compiler@sha256:<manifest_digest
from provenance.json>` (a reference needs a registry component such as `local/`,
and is named by the manifest digest) and its layout with
`RECIPE_IMAGE_LAYOUT=.artifacts/ginux-env/prepared-image/image.oci.tar` (the layout
tar; Ginux refuses the directory, which also holds `provenance.json`). The first run imports the layout into Ginux's cache under
the state root (`ginux import-image`, which checks every blob; the manifest digest
it prints must be the reference's); later runs need only the reference. The
worker binary is injected separately by Recipe, so updating Recipe does not
rebuild the compiler image.

The image includes the Rust compiler, Cargo, standard library, GCC, Make, GNU
Diffutils (including `cmp`) and pkgconf (including `pkg-config`).
The current local Ginux integration admits 32 tasks. Verified offline GNU and
musl checks use two concurrent Cargo clients with one job each, share the locked
target directory, and execute the compiled threaded program. The checks retain
default linker threading. Musl selects the image's Rust linker as shown below.
Other package and distro scenarios need their own verification.

The producer bounds each input/member at 16 GiB, aggregate input/expanded data
at 32 GiB, and archive entries at 500,000. Links cannot traverse above the image
root; addition hardlinks must name a selected regular file in the same archive.
Temporary payloads use private files without keeping one descriptor per entry.
Pre-publication failures leave no published output directory. Publication never
replaces an existing directory. A late error after the atomic rename can leave
a complete fresh directory; reject non-success rather than accepting a path's
existence. Interrupted processes can leave private temporary directories beside
the selected output.


## Managed integration C/runtime image

[`ginux-e2e-image.json`](ginux-e2e-image.json) selects the same base and RPMs as
the acquisition image below, with no Rust distribution or components. It keeps
GCC, Make, Git, cpio, ISO tools, `cmp` and `pkg-config` for the managed integration
catalog. Those cases execute C compilation and ordinary runtime tools; the
separate Cargo consumer still selects the full acquisition image.

With the pinned inputs already present, produce it from the workspace root:

```sh
target/debug/recipe-image \
  --manifest tools/recipe/bootstrap/ginux-e2e-image.json \
  --input-root .artifacts/ginux-env \
  --output .artifacts/ginux-env/prepared-image-e2e
```

[`managed-ci.json`](managed-ci.json) pins this manifest and its output digest for
CI. `scripts/prepare-managed-image.py` acquires its selected public inputs, checks
RPM signatures, invokes the existing image producers and verifies that digest.
The integration runner also accepts an explicit image and digest for local runs.
Select the full acquisition image whenever the workload needs Rust or Cargo.
`product-ci.json` pins that full image and its public acquisition inputs. Pass
`--spec bootstrap/product-ci.json` to `scripts/prepare-managed-image.py` for
product builds; the default specification remains the smaller standalone
acceptance image. The product image is pinned to the previously verified
`4ec20be0f93bdd650ba42b0fd08b18d5ae61494f83c805a6a714e2f361042eff` rootfs tar
before the cutover to OCI layouts; its manifest digest (`image_digest`) is a
placeholder of zeros until the image is produced again as a layout and pinned.

## Minimal runtime image

[`ginux-minimal-image.json`](ginux-minimal-image.json) keeps a few members of the
pinned Rocky base and nothing else: the merged-`/usr` links and the root folders a
domain uses (`dev`, `proc`, `sys`, `etc`, `tmp`, ...), `etc/passwd`, `etc/group` and
`os-release`, the C library and its loader, Bash as `sh`, GNU coreutils (the one
program and the command scripts that name it), findutils (`find`, `xargs`), sed and
grep, and the libraries those load (`libtinfo`, `libselinux`, `libpcre2-8`, `libacl`,
`libattr`, `libcap`). The Recipe worker runs in it too: a workspace-built (glibc)
`recipe` loads `libm`, `libgcc_s` and `liblzma`, which are kept; `libpthread` and
`libdl` are kept for downloaded glibc toolchains such as Bun. For the worker's own
downloads it keeps `etc/pki/tls/cert.pem` (the CA bundle Recipe's HTTPS client reads)
and `etc/nsswitch.conf` (`hosts: files ...`, so names resolve through the `/etc/hosts`
a Ginux run is given). It has no RPMs and no Rust. Its `keep` list names each member
exactly; `recipe-image` also keeps the directories above them and follows links (a
kept `usr/lib64/libacl.so.1` brings the file it names), and fails on a name the base
does not have. The result is about 9 MB in about 110 members, against 1.3 GB for the
compiler image.

A recipe declares `NEEDS.runtime: "minimal"` to run in it: one whose own programs are
only the tools of a root it is given, programs it downloads or Recipe's helpers. The root effects recipe of LevitateOS and AcornOS
(`distro/builder/os-recipes/root-effects.rhai`) is such a recipe: it runs the root's
own cache tools through the root's loader, and of its own uses `sh`, `ls`, `cp`, and
in `icon_cache_inputs` GNU `find`, `sort`, `sed`, `xargs`, `realpath`, `paste` and
`sha256sum`. A tool added to such a recipe must be in this list; add it with the
libraries its `DT_NEEDED` entries name (`readelf -d`).

[`minimal-runtime.json`](minimal-runtime.json) pins its output's manifest digest as
`image_digest`, in the form of `product-ci.json`, with no downloaded inputs besides the
Rocky base. The LevitateOS builder ships the pinned image with the installed Recipe
(`usr/share/recipe/runtime/minimal.oci.tar` and `minimal-reference`, through
`recipe runtime stage --minimal-reference REF --minimal-image FILE`) and reads it from
`.artifacts/ginux-env/prepared-image-minimal`. With the Rocky base already prepared
under `.artifacts/ginux-env/oci-cache` (as for the compiler image; the producer checks
its digest), produce it from the workspace root and pin the digest it records:

```sh
cargo build --locked -p levitate-recipe --bin recipe-image
target/debug/recipe-image \
  --manifest tools/recipe/bootstrap/ginux-minimal-image.json \
  --input-root .artifacts/ginux-env \
  --output .artifacts/ginux-env/prepared-image-minimal
jq -r .manifest_digest .artifacts/ginux-env/prepared-image-minimal/provenance.json
```

That digest is pinned in `minimal-runtime.json` as `image_digest` (a placeholder of
zeros until the image is produced again as a layout; the last rootfs tar pin was
`b748031a3080c9adacc43c947eff67da66ff5037663479b86afc42320abf3d09`); change the
manifest, and the pin with it. `scripts/prepare-managed-image.py --spec
bootstrap/minimal-runtime.json` reproduces it from public inputs as for the other
images, and checks the pin (on a mismatch it names the digest it made).

Select it with `RECIPE_MINIMAL_IMAGE=local/recipe-minimal@sha256:<manifest_digest from
provenance.json>` and `RECIPE_MINIMAL_IMAGE_LAYOUT` (its `image.oci.tar`), set as a pair
like the compiler image's.

## Acquisition and musl compiler image

[`ginux-acquisition-image.json`](ginux-acquisition-image.json) is the complete
manifest used for managed HTTP/Git, GNU/musl Rust builds and RPM extraction. It
adds Git's HTTPS executable, GNU cpio and the matching Rust musl standard library
to the compiler inputs above. `rust_additions` consumes separately pinned Rust
component archives using the same component selection and path validation; a
component cannot occur in two inputs. The musl component includes static libc,
libunwind and startup objects. The existing compiler supplies `rust-lld`.

Prepare the pinned Rocky base with public upstream Ginux commit
`53a54addea67969abaa240ea478def1b94130eee` and its explicit OCI producers.
Build its host assembler with standard host flags, then supply its existing
`GINUX_VFS_INDEX` override; the native default flags cannot link this std-based
host utility. For a new input root and a fresh upstream clone:

```sh
export INPUT_ROOT=/absolute/path/to/new-inputs
cd /absolute/path/to/upstream-ginux
# Obtain this exact public source, without importing a local integration.
git checkout --detach 53a54addea67969abaa240ea478def1b94130eee
env RUSTFLAGS='' cargo build --locked -p ginux-vfs-index
export GINUX_VFS_INDEX="$PWD/target/debug/ginux-vfs-index"
export GINUX_OCI_CACHE_DIR_OVERRIDE="$INPUT_ROOT/oci-cache"
export GINUX_OCI_WORK_DIR_OVERRIDE="$INPUT_ROOT/oci-work"
./scripts/fetch-rocky-oci.sh
./scripts/prepare-rocky-oci.sh
```

These require the documented host tools, including curl, jq, gzip and a SHA-256
utility. This source selection is for the public OCI assembler; it does not
supply Recipe's configured runtime; use the maintained version in Linux setup. The base is
`docker.io/rockylinux/rockylinux:10.2.20260525.0`, linux/amd64, OCI manifest
`sha256:e372170ca8630f0f03e9b70fdd0bf4a3ce3426b0de7cdba615f06337389de176`.
The derived rootfs SHA-256 is
`b93bfd0f6deea2a7a96216655cda3ebbd87a445231548ff491ee30aed20a36ab`, reproduced twice
from that exact public producer and fresh verified OCI objects. The maintained
Ginux fetch/prepare scripts produce the same bytes and fix the host-tool fallback;
they do not require a prebuilt assembler or the override above. The former
`1026f8d3…` pin is not its output and has been corrected. The pin identifies the
assembled tar, rather than claiming a publisher-supplied tar digest. OCI layer
hardlinks are materialized by the upstream assembler.

Acquire the exact files below under the manifest's relative `toolchain/` and
`packages/` paths; each expected SHA256 is in the manifest. Rust pins come from
the [official 1.99.0 distribution manifest](https://static.rust-lang.org/dist/channel-rust-1.99.0.toml),
dated 2026-10-01:

- [Rust GNU distribution](https://static.rust-lang.org/dist/2026-10-01/rust-1.99.0-x86_64-unknown-linux-gnu.tar.gz)
- [Matching musl standard library](https://static.rust-lang.org/dist/2026-10-01/rust-std-1.99.0-x86_64-unknown-linux-musl.tar.gz)

The original eight compiler/acquisition RPM pins were checked against the publisher's SHA256 fields in
Rocky 10 BaseOS primary metadata `76f4ee35ec89a1cfdbced3af0f0b24291d362b374e381e802107923509b34d51-primary.xml.gz`
and AppStream primary metadata `56c5886e36a7d3a5536d1b5cea97be8740edb537bd15ff7bd7db2e46aac7e582-primary.xml.gz`
on 2026-11-06. Rocky replaced those two metadata snapshots later in the 10.2
cycle, and neither `download.rockylinux.org/pub/rocky/10` nor the 10.2 vault
serves them now (checked 2026-12-07); the 2026-11-08 check below covers the same
pins. Each metadata filename is its compressed SHA256, verified against
`repomd.xml`; this is repository-metadata verification, not an RPM-signature claim.
The twelve existing pins were freshly checked against official BaseOS/AppStream
metadata on 2026-11-08. The five Diffutils/pkgconf pins were checked against
[official BaseOS primary metadata](https://dl.rockylinux.org/vault/rocky/10.2/BaseOS/x86_64/os/repodata/289dc9ca5dad8347c010b1fa65b78b94d3014156cc4457883e140bd190fddd0e-primary.xml.gz)
on 2026-11-10, with its compressed SHA256 verified against `repomd.xml`. Their
exact URLs are below. Repository updates can remove versioned URLs. Retain
verified publisher inputs for reproduction;
never silently substitute package versions. Download each URL to the manifest's
relative `packages/` path and verify its manifest SHA-256 before composition.

| Input | Source |
| --- | --- |
| `cpp-14.3.1-4.4.el10.x86_64.rpm` | [official RPM](https://dl.rockylinux.org/vault/rocky/10.2/AppStream/x86_64/os/Packages/c/cpp-14.3.1-4.4.el10.x86_64.rpm) |
| `gcc-14.3.1-4.4.el10.x86_64.rpm` | [official RPM](https://dl.rockylinux.org/vault/rocky/10.2/AppStream/x86_64/os/Packages/g/gcc-14.3.1-4.4.el10.x86_64.rpm) |
| `glibc-devel-2.39-145.el10_2.x86_64.rpm` | [official RPM](https://dl.rockylinux.org/vault/rocky/10.2/AppStream/x86_64/os/Packages/g/glibc-devel-2.39-145.el10_2.x86_64.rpm) |
| `kernel-headers-6.12.0-211.73.1.el10_2.x86_64.rpm` | [official RPM](https://dl.rockylinux.org/vault/rocky/10.2/AppStream/x86_64/os/Packages/k/kernel-headers-6.12.0-211.73.1.el10_2.x86_64.rpm) |
| `libmpc-1.3.1-7.el10.x86_64.rpm` | [official RPM](https://dl.rockylinux.org/vault/rocky/10.2/AppStream/x86_64/os/Packages/l/libmpc-1.3.1-7.el10.x86_64.rpm) |
| `make-4.4.1-9.el10.x86_64.rpm` | [official RPM](https://dl.rockylinux.org/vault/rocky/10.2/BaseOS/x86_64/os/Packages/m/make-4.4.1-9.el10.x86_64.rpm) |
| `diffutils-3.10-8.el10.x86_64.rpm` | [official RPM](https://dl.rockylinux.org/vault/rocky/10.2/BaseOS/x86_64/os/Packages/d/diffutils-3.10-8.el10.x86_64.rpm) |
| `libpkgconf-2.1.0-3.el10.x86_64.rpm` | [official RPM](https://dl.rockylinux.org/vault/rocky/10.2/BaseOS/x86_64/os/Packages/l/libpkgconf-2.1.0-3.el10.x86_64.rpm) |
| `pkgconf-2.1.0-3.el10.x86_64.rpm` | [official RPM](https://dl.rockylinux.org/vault/rocky/10.2/BaseOS/x86_64/os/Packages/p/pkgconf-2.1.0-3.el10.x86_64.rpm) |
| `pkgconf-m4-2.1.0-3.el10.noarch.rpm` | [official RPM](https://dl.rockylinux.org/vault/rocky/10.2/BaseOS/x86_64/os/Packages/p/pkgconf-m4-2.1.0-3.el10.noarch.rpm) |
| `pkgconf-pkg-config-2.1.0-3.el10.x86_64.rpm` | [official RPM](https://dl.rockylinux.org/vault/rocky/10.2/BaseOS/x86_64/os/Packages/p/pkgconf-pkg-config-2.1.0-3.el10.x86_64.rpm) |
| `git-core-2.52.0-1.el10.x86_64.rpm` | [official RPM](https://dl.rockylinux.org/vault/rocky/10.2/AppStream/x86_64/os/Packages/g/git-core-2.52.0-1.el10.x86_64.rpm) |
| `cpio-2.15-3.el10.x86_64.rpm` | [official RPM](https://dl.rockylinux.org/vault/rocky/10.2/BaseOS/x86_64/os/Packages/c/cpio-2.15-3.el10.x86_64.rpm) |
| `libburn-1.5.6-6.el10.x86_64.rpm` | [official RPM](https://dl.rockylinux.org/vault/rocky/10.2/AppStream/x86_64/os/Packages/l/libburn-1.5.6-6.el10.x86_64.rpm) |
| `libisoburn-1.5.6-6.el10.x86_64.rpm` | [official RPM](https://dl.rockylinux.org/vault/rocky/10.2/AppStream/x86_64/os/Packages/l/libisoburn-1.5.6-6.el10.x86_64.rpm) |
| `libisofs-1.5.6-6.el10.x86_64.rpm` | [official RPM](https://dl.rockylinux.org/vault/rocky/10.2/AppStream/x86_64/os/Packages/l/libisofs-1.5.6-6.el10.x86_64.rpm) |
| `xorriso-1.5.6-6.el10.x86_64.rpm` | [official RPM](https://dl.rockylinux.org/vault/rocky/10.2/AppStream/x86_64/os/Packages/x/xorriso-1.5.6-6.el10.x86_64.rpm) |

With the exact inputs present, run from the workspace root:

```sh
cargo build --locked -p levitate-recipe --bin recipe-image
target/debug/recipe-image \
  --manifest tools/recipe/bootstrap/ginux-acquisition-image.json \
  --input-root .artifacts/ginux-env \
  --output .artifacts/ginux-env/prepared-image-acquisition
export RECIPE_IMAGE_LAYOUT="$PWD/.artifacts/ginux-env/prepared-image-acquisition/image.oci.tar"
export RECIPE_IMAGE="local/recipe-compiler@sha256:$(jq -er '.manifest_digest' .artifacts/ginux-env/prepared-image-acquisition/provenance.json)"
```

The historical eight-RPM output SHA256 was
`c089f95c462582cc0fcc2a8b2ba86c7d2d64c22c82efa499ce20e3704a7fe15e`.
The current manifest adds four ISO-tool RPMs and the Diffutils/pkgconf packages,
so that historical digest does not identify its output (nor is a rootfs tar digest
an image identity any more). Use the actual `provenance.json` `manifest_digest` as above; changing the image requires verification of
that new combination. A fresh output directory is required.
For musl builds pass `--target x86_64-unknown-linux-musl` to Cargo and set
`RUSTFLAGS="-C linker=/usr/lib/rustlib/x86_64-unknown-linux-gnu/bin/rust-lld -C linker-flavor=ld.lld"`
in the command's environment options. The GNU fixture uses Cargo's default
linker configuration. Managed GNU compilation and musl static linking,
cache reuse, and threaded execution have been verified. C cross-compilation
needs its own target toolchain. Ordinary TLS
uses the image's certificate trust. Test-only CA images and keys are excluded.

The acquisition manifest also pins xorriso and its libburn/libisofs/libisoburn
closure for managed Alpine ISO extraction. Their SHA256 pins were checked against
the official Rocky 10 AppStream/BaseOS primary metadata on 2026-11-07. Rootfs
producers preserve package metadata using [target metadata](../docs/target-metadata.md),
rather than applying package ownership or special modes to the build host.

To extend an already-produced pinned compiler image, an image manifest may omit
`rust` and set `rust_components` to `[]`, selecting that image as `base` and
listing the additional pinned RPMs. The same composer validates and records all
inputs (the base is the earlier output's layer, `blobs/sha256/<layer_sha256>`, a
plain rootfs tar). Select the new
`manifest_digest` from `provenance.json` in `RECIPE_IMAGE`;
previous compiler-image digest examples above do not identify the extended image.

## Managed CI inputs

`managed-ci.json` pins the maintained Ginux source, expected acquisition image,
public URLs for the acquisition manifest's exact inputs, and the Rocky signing
key digest. The required hosted job builds its image rather than requiring an
unpublished image URL or repository variables. `scripts/prepare-managed-image.py`
verifies every downloaded/cached digest, checks all seventeen RPM signatures in a
private disposable RPM database, invokes Ginux's existing verified OCI producer,
and invokes `recipe-image`. The manifest digest in the provenance must match the
pinned `image_digest`. Existing outputs and wrong cached inputs fail without replacement.
`--offline` requires the same already-acquired artifacts and OCI blobs and still
runs the actual producers and all digest/signature checks. Ordinary builds use
public HTTPS and publisher inputs; no fixture CA or migration executable is used.
