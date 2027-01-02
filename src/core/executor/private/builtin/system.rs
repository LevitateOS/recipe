//! Package groups and system trees (docs/recipe-format.md, sections 2.6 and
//! 2.8): unpacking the pinned packages into a group's tree and finishing
//! every `system` output. Together with the download step and `FILES` this
//! is what the ~218 lines of group code copied into 46 recipes did.

use super::fetch::{Fetched, FetchedPin};
use super::{Outputs, helper, remove_any, text};
use crate::core::output;
use crate::declarations::Declared;
use crate::helpers::{acquire, confine};
use crate::needs::PathKind;
use crate::pins::Format;
use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The folders a system package does not own: run-time data, mount points
/// and home folders. Removed from every `system` tree before it is finalized.
const NOT_OWNED: [&str; 12] = [
    "run",
    "tmp",
    "boot",
    "home",
    "root",
    "proc",
    "sys",
    "dev",
    "lost+found",
    "var/run",
    "var/tmp",
    "var/lock",
];

/// The links at the top of every system made of RPM packages. Its `filesystem`
/// package makes them, which no group carries, and some packages still name
/// their files through them (`/lib64/libtirpc.so.3`).
const RPM_LINKS: [(&str, &str); 4] = [
    ("bin", "usr/bin"),
    ("sbin", "usr/sbin"),
    ("lib", "usr/lib"),
    ("lib64", "usr/lib64"),
];

/// Section 2.6 step 2, for a recipe with `PACKAGES` and no `build`: every
/// pinned package into the one output tree, natively, without running its
/// scripts, in pin order: first the packages whose `var/` is not kept, then
/// `var/` is deleted, then the packages whose `var/` is kept as state seeds.
/// RPM packages unpack through [`RPM_LINKS`], as `rpm` itself does; the links
/// belong to the base and leave the tree again.
pub(crate) fn unpack_packages(
    declared: &Declared,
    fetched: &Fetched,
    outputs: &Outputs,
) -> Result<()> {
    if declared.packages.is_none() || declared.functions.contains(&"build") {
        return Ok(());
    }
    let [(_, PathKind::Directory, tree)] = outputs.as_slice() else {
        bail!("a recipe with PACKAGES and no build(src, out) has one directory output");
    };
    let format = fetched
        .format
        .context("the download step chose no pins section")?;
    // A fresh tree: what a restored earlier result left is not this run's.
    remove_any(tree)?;
    confine::mkdir_all(tree).with_context(|| format!("cannot create {}", tree.display()))?;
    let links: &[(&str, &str)] = match format {
        Format::Rpm => &RPM_LINKS,
        Format::Apk => &[],
    };
    for (link, folder) in links {
        confine::mkdir_all(&tree.join(folder))?;
        confine::symlink(Path::new(folder), &tree.join(link))?;
    }
    let total = fetched.packages.len() as u64;
    let mut done = 0u64;
    for kept in [false, true] {
        let phase: Vec<&FetchedPin> = fetched
            .packages
            .iter()
            .filter(|package| package.pin.var == kept)
            .collect();
        let workers = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .clamp(1, 8)
            .min(phase.len());
        if phase.len() < 4 || workers <= 1 {
            for package in phase {
                output::progress_report(done, total, "packages");
                let archive = text(&package.path)?;
                acquire::verify_sha256(archive, &package.pin.sha256)
                    .map_err(helper)
                    .with_context(|| format!("the pinned package {}", package.pin.name))?;
                match format {
                    Format::Rpm => crate::helpers::target::extract_rpm(archive, text(tree)?),
                    Format::Apk => crate::helpers::target::extract_apk(archive, text(tree)?),
                }
                .map_err(helper)
                .with_context(|| format!("unpacking the pinned package {}", package.pin.name))?;
                done += 1;
            }
        } else {
            done = unpack_phase_parallel(&phase, format, tree, workers, done, total)?;
        }
        if !kept {
            remove_any(&tree.join("var"))?;
        }
    }
    for (link, folder) in links {
        remove_any(&tree.join(link))?;
        // No package put anything there: the group does not own the folder.
        let folder = tree.join(folder);
        if fs::read_dir(&folder)?.next().is_none() {
            remove_any(&folder)?;
        }
    }
    output::progress_report(done, total, "packages");
    crate::target::flush_pending()
}

struct StagingCleanup(PathBuf);

impl Drop for StagingCleanup {
    fn drop(&mut self) {
        let _ = remove_any(&self.0);
    }
}

/// Decompress and unpack a phase's packages in parallel into per-package
/// directories on the same filesystem as `tree`, then replay them into `tree`
/// in exact pin order (hardlinking files O(1)).
fn unpack_phase_parallel(
    phase: &[&FetchedPin],
    format: Format,
    tree: &Path,
    workers: usize,
    done_before: u64,
    total: u64,
) -> Result<u64> {
    let tree_name = tree
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    let staging = tree
        .parent()
        .unwrap_or(tree)
        .join(format!(".{tree_name}.unpack-{}", std::process::id()));
    remove_any(&staging)?;
    confine::mkdir_all(&staging).with_context(|| format!("cannot create {}", staging.display()))?;
    let _cleanup = StagingCleanup(staging.clone());
    let dir_mode = crate::helpers::target::probe_dir_mode(&staging)?;

    let extracted: Mutex<Vec<Option<(PathBuf, crate::target::Members)>>> =
        Mutex::new(vec![None; phase.len()]);
    let next = AtomicUsize::new(0);
    let failed: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let progress = Mutex::new(done_before);
    output::progress_report(done_before, total, "packages");

    std::thread::scope(|scope| {
        for _ in 0..workers {
            let (staging, extracted, next, failed, progress) =
                (&staging, &extracted, &next, &failed, &progress);
            scope.spawn(move || {
                loop {
                    if failed.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
                        return;
                    }
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(package) = phase.get(index) else {
                        return;
                    };
                    let step = (|| -> Result<(PathBuf, crate::target::Members)> {
                        let archive = text(&package.path)?;
                        acquire::verify_sha256(archive, &package.pin.sha256)
                            .map_err(helper)
                            .with_context(|| format!("the pinned package {}", package.pin.name))?;
                        let pkg_dir = staging.join(index.to_string());
                        let members = match format {
                            Format::Rpm => crate::helpers::target::extract_rpm_to_members(
                                &package.path,
                                &pkg_dir,
                                dir_mode,
                            ),
                            Format::Apk => crate::helpers::target::extract_apk_to_members(
                                &package.path,
                                &pkg_dir,
                                dir_mode,
                            ),
                        }
                        .with_context(|| {
                            format!("unpacking the pinned package {}", package.pin.name)
                        })?;
                        Ok((pkg_dir, members))
                    })();
                    match step {
                        Ok(result) => {
                            extracted.lock().unwrap_or_else(|e| e.into_inner())[index] =
                                Some(result);
                        }
                        Err(error) => {
                            failed
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get_or_insert(error);
                            return;
                        }
                    }
                    let mut done = progress.lock().unwrap_or_else(|e| e.into_inner());
                    *done += 1;
                    output::progress_report(*done, total, "packages");
                }
            });
        }
    });

    if let Some(error) = failed.into_inner().unwrap_or_else(|e| e.into_inner()) {
        return Err(error);
    }

    let extracted = extracted.into_inner().unwrap_or_else(|e| e.into_inner());
    let mut manifest = crate::target::load_deferred(tree)?;
    for (package, result) in phase.iter().zip(extracted) {
        let (pkg_dir, members) = result
            .with_context(|| format!("the pinned package {} was not unpacked", package.pin.name))?;
        crate::target::replay(&pkg_dir, &members, tree, &mut manifest, true)
            .with_context(|| format!("placing the pinned package {}", package.pin.name))?;
        remove_any(&pkg_dir)?;
    }
    crate::target::defer_save(tree, manifest)?;
    Ok(done_before + phase.len() as u64)
}

/// Finish every `system` output (section 2.8): remove the folders a system
/// package does not own, then finalize the tree with owner names resolved in
/// the root it is written into, `var/` as state seeds, and the `ACCOUNTS` of
/// this system's C library.
pub(crate) fn finish_system(declared: &Declared, outputs: &Outputs, host_libc: &str) -> Result<()> {
    for (name, kind, tree) in outputs {
        if name != "system" {
            continue;
        }
        if *kind != PathKind::Directory {
            bail!("the system output is a directory");
        }
        for folder in NOT_OWNED {
            remove_any(&tree.join(folder))?;
        }
        let accounts = declared
            .accounts
            .get(host_libc)
            .cloned()
            .unwrap_or_default();
        crate::target::finalize_at_apply(tree, accounts, true)
            .context("finishing the system tree")?;
    }
    Ok(())
}
