//! `recipe --system apply-release FOLDER` and `record-base`: a system release
//! applied to a root as one Recipe operation (`docs/release-engineering.md`
//! sections 6 and 10). The root is chosen as for any system change: the other
//! root of an A/B system, the running root of a system without A/B, or
//! `--root DIR`.
//!
//! 1. The manifest is read and checked against the root (its os-release
//!    `ID`, and a serial higher than the one the root records, or the same
//!    one while that release is not complete in the root or with
//!    --reinstall), and both
//!    archives against the manifest's SHA-256, before anything changes.
//! 2. The base: `base.tar.zst` is unpacked into a staging folder in the root
//!    and replaces the receipt entry `base` (`levitate_recipe::release`,
//!    `system::plan_base`). The manifest becomes the root's
//!    `usr/lib/levitate/release.json`, a file of `base`. A base already in
//!    the root is written again only where Recipe 1.0 wrote it: that one left
//!    files of it to packages step 3 updates ([`sources::unfinished`]).
//! 3. Every package the root's receipt holds (but `base` and the effects
//!    package) that the release has a recipe for is installed from it; one the
//!    root already holds from the same recipe is skipped, one the release has
//!    no recipe for stays, and so does one from a signed app update of this
//!    same release (`sources::APP_UPDATES`); a newer release replaces it. The base is in place by now (step 2 wrote it, or
//!    the root had it already), so the release's recipes are the root's own
//!    `usr/lib/recipe/system-recipes/` (base files, the same recipes as
//!    `recipes.tar.zst`): what the receipt records, and what later commands
//!    use as the release source. Only a base without release recipes has
//!    `recipes.tar.zst` unpacked into `/var/lib/recipe/release/SERIAL/`
//!    instead, for this apply, and removed at its end.
//! 4. The root's effects run once.
//!
//! A root without a `base` entry was installed from an image made before
//! releases existed: nothing says which of its files are the base's, so the
//! apply is refused and the release is installed from its ISO.
//!
//! On a running root (no A/B), the step being done is recorded first in
//! `/var/lib/recipe/apply-release.json` ([`release::Progress`]); running the
//! same command again finishes an interrupted apply: a base already recorded
//! is not applied again, base files already as the release has them count as
//! done, and groups already at the release's recipe are skipped. It also
//! finishes a release whose groups Recipe 1.0 left as they were
//! (`sources::RELEASE_RECIPES_1_0`). [`release_state`] says what is missing.
use anyhow::{Context, Result};
use levitate_recipe::system::{self, BASE_PACKAGE};
use levitate_recipe::{release, sources};
use std::path::{Path, PathBuf};

use super::cli::Cli;
use super::system_route::{
    Records, Roots, Site, booted_root, effects, finish, history_of, immutable, load_record, mend,
    now, pending_json, producer_args, record, recover_first, repair_modes, roots, roots_to_read,
    save_record, settle, store, tell, timed, with_waiting,
};

/// Where the root is, and what kind of root it is.
struct Target {
    root: PathBuf,
    /// `other-root`, `running` or `target`.
    route: &'static str,
    place: String,
    ab: Option<Roots>,
}

impl Target {
    fn site(&self) -> Site<'_> {
        match &self.ab {
            Some(roots) => Site::other(roots),
            None => Site::single(&self.root, self.place.clone()),
        }
    }
}

fn target(cli: &Cli) -> Result<Target> {
    if let Some(dir) = &cli.root {
        let root = std::fs::canonicalize(dir)
            .with_context(|| format!("the root {} does not exist", dir.display()))?;
        anyhow::ensure!(
            root.is_dir(),
            "the root {} is not a directory",
            root.display()
        );
        if immutable() {
            anyhow::ensure!(
                std::fs::canonicalize(booted_root()).ok().as_deref() != Some(root.as_path()),
                "{} is the booted root of this A/B system, which is locked; `recipe --system apply-release` without --root writes into the other root",
                root.display()
            );
        }
        return Ok(Target {
            place: format!("the target root {}", root.display()),
            root,
            route: "target",
            ab: None,
        });
    }
    if !immutable() {
        let root = std::fs::canonicalize(booted_root())?;
        return Ok(Target {
            root,
            route: "running",
            place: "this system's root".into(),
            ab: None,
        });
    }
    let roots = roots()?;
    // Accounts go into this computer's settings and the other root's own
    // account files alike (`system::share_accounts`).
    system::share_accounts(&roots.booted, &roots.other_name);
    Ok(Target {
        root: roots.other.clone(),
        route: "other-root",
        place: format!(
            "the other root ({}, {})",
            roots.other_name,
            roots.other.display()
        ),
        ab: Some(roots),
    })
}

/// The release of the running kernel (`uname -r`); `RECIPE_KERNEL_RELEASE`
/// names another.
fn running_kernel() -> Option<String> {
    if let Some(release) = std::env::var_os("RECIPE_KERNEL_RELEASE") {
        return release.into_string().ok();
    }
    let mut name: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut name) } != 0 {
        return None;
    }
    let release = unsafe { std::ffi::CStr::from_ptr(name.release.as_ptr()) };
    release.to_str().ok().map(str::to_owned)
}

/// A JSON line of `docs/release-engineering.md` section 10 on stdout, with
/// `--json` (or when stdout is not a terminal); the result object is the last
/// line.
fn event(cli: &Cli, value: serde_json::Value) {
    use std::io::{IsTerminal, Write};
    if cli.json || !std::io::stdout().is_terminal() {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{value}");
        let _ = out.flush();
    }
}

fn step_event(cli: &Cli, n: u32, text: &str) {
    event(
        cli,
        serde_json::json!({"event": "step", "n": n, "of": 4, "text": text}),
    );
}

/// How much of its release a root holds.
struct Held {
    /// [`sources::unfinished`].
    unfinished: Vec<String>,
    /// Nothing of the release is left to do: no unfinished package, the caches
    /// rebuilt, and no record of an apply of it that did not end.
    complete: bool,
}

/// What the root at `root` holds of the release `serial`, which it records.
/// `progress` is the record of an apply on a running root.
fn held(root: &Path, receipt: &system::Receipt, serial: u64, progress: Option<&Path>) -> Held {
    let unfinished = sources::unfinished(root, receipt);
    let ended = progress.is_none_or(|path| match release::Progress::load(path) {
        Ok(record) => record.is_none_or(|record| record.serial != serial),
        Err(_) => false,
    });
    Held {
        complete: ended
            && unfinished.is_empty()
            && !system::effects_due(root)
            && !system::ldconfig_due(root),
        unfinished,
    }
}

/// [`sources::unfinished`] where Recipe 1.0 wrote the root's base, which has
/// the empty folder that kept it from the packages then. The base lacks the
/// files these packages held with other contents, so it is written once more
/// before any of them changes.
pub(super) fn unfinished_by_1_0(root: &Path, receipt: &system::Receipt) -> Vec<String> {
    if receipt
        .packages
        .get(BASE_PACKAGE)
        .is_some_and(|base| base.files.contains_key(sources::RELEASE_RECIPES_1_0))
    {
        sources::unfinished(root, receipt)
    } else {
        Vec::new()
    }
}

/// The versions of the programs a signed app update may change
/// ([`sources::APP_UPDATE_NAMES`]) that this computer holds: the newer of the
/// two roots' on an A/B system, where an update waits in the other root for a
/// restart. recupdate offers what is newer.
fn apps(cli: &Cli, receipt: &system::Receipt) -> serde_json::Map<String, serde_json::Value> {
    let mut held = vec![receipt.clone()];
    if cli.root.is_none()
        && immutable()
        && let Ok(roots) = roots_to_read()
        && let Ok(mut other) = system::read_receipt(&roots.other)
        && with_waiting(cli, &roots, &mut other, &mut Vec::new()).is_ok()
    {
        held.push(other);
    }
    sources::APP_UPDATE_NAMES
        .iter()
        .filter_map(|name| {
            // A tool still as the release brought it is older than any update
            // signed for that release.
            let versions = held.iter().filter_map(|held| {
                held.packages
                    .get(*name)
                    .map(|package| package.version.as_str())
                    .or_else(|| {
                        sources::base_tools(held)
                            .any(|tool| tool == *name)
                            .then_some("0")
                    })
            });
            versions
                .reduce(|one, other| {
                    if levitate_recipe::updates::is_newer(other, one) {
                        other
                    } else {
                        one
                    }
                })
                .map(|version| ((*name).to_owned(), version.into()))
        })
        .collect()
}

/// `recipe --system release-state`: whether the release the root records is
/// installed as a whole. Reads only; the root is `--root`, else the booted one.
pub(crate) fn release_state(cli: &Cli) -> Result<()> {
    let root = cli.root.clone().unwrap_or_else(booted_root);
    let Some(installed) = release::installed(&root)? else {
        return finish(
            cli,
            serde_json::json!({"schema_version": 1, "root": root, "os": null, "version": null,
                "serial": null, "unfinished": [], "complete": true, "apps": {}}),
            format!("{} records no system release.", root.display()),
        );
    };
    let receipt = system::read_receipt(&root)?;
    let progress = (cli.root.is_none() && !immutable())
        .then(|| progress_path(cli))
        .transpose()?;
    let state = held(&root, &receipt, installed.serial, progress.as_deref());
    let name = format!(
        "{} {} (serial {})",
        installed.os, installed.version, installed.serial
    );
    let text = if state.complete {
        format!("{name} is installed completely.")
    } else if state.unfinished.is_empty() {
        format!("Installing {name} has not ended; applying the release again finishes it.")
    } else {
        format!(
            "{name} is partly installed; still of the earlier release: {}. Updating the system again finishes it.",
            state.unfinished.join(", ")
        )
    };
    finish(
        cli,
        serde_json::json!({"schema_version": 1, "root": root, "os": installed.os,
            "version": installed.version, "serial": installed.serial,
            "unfinished": state.unfinished, "complete": state.complete,
            "apps": apps(cli, &receipt)}),
        text,
    )
}

fn progress_path(cli: &Cli) -> Result<PathBuf> {
    Ok(store(cli)?.join("apply-release.json"))
}

/// What the base step did.
#[derive(Default)]
struct BaseDone {
    applied: bool,
    files: usize,
    removed: usize,
    adopted: usize,
    left_out: usize,
    left_to_others: Vec<(String, String)>,
    kept: Vec<String>,
    beside: Vec<String>,
    created: Vec<(String, system::Account)>,
    seeded: Vec<String>,
    /// The running kernel and how many of its module files were kept.
    kept_modules: Option<(String, usize)>,
}

impl BaseDone {
    fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "status": if self.applied { "applied" } else { "already" },
            "files": self.files,
            "removed": self.removed,
            "adopted": self.adopted,
            "left_out": self.left_out,
            "left_to_others": self.left_to_others.iter().map(|(path, package)| serde_json::json!({"path": path, "package": package})).collect::<Vec<_>>(),
            "kept_config": self.kept,
            "new_config_beside": self.beside.iter().map(|p| format!("{p}.recipe-new")).collect::<Vec<_>>(),
            "accounts_created": self.created.iter().map(|(p, a)| serde_json::json!({"package": p, "kind": a.kind, "name": a.name, "id": a.id, "group": a.group})).collect::<Vec<_>>(),
            "var_seeded": self.seeded,
            "previous_kernel": self.kept_modules.as_ref().map(|(release, files)| serde_json::json!({"release": release, "files": files, "package": system::PREVIOUS_KERNEL_PACKAGE})),
        })
    }
}

/// Replace the root's `base` with the release's base tree.
fn apply_base(
    cli: &Cli,
    folder: &Path,
    release: &release::Release,
    target: &Target,
) -> Result<BaseDone> {
    let site = target.site();
    // The staging folder is the first write into the root.
    super::recab_lock::before_write()?;
    let old = system::read_receipt(&target.root)?;
    let old_base = old.packages.get(BASE_PACKAGE).map(|p| &p.files);
    let dir = release::staging(&target.root)?;
    let result = (|| -> Result<BaseDone> {
        eprintln!("Unpacking the release's base...");
        let unpacked = timed("unpack base", || {
            release::unpack_base(folder, release, &target.root, &dir, old_base)
        })?;
        let mut payload = unpacked.payload;
        let verified_untouched = unpacked.verified_untouched;
        // Only a base Recipe 1.0 wrote has this folder: see
        // `unfinished_by_1_0`.
        payload.package.files.remove(sources::RELEASE_RECIPES_1_0);
        eprintln!("Comparing the base with what the root holds...");
        // On the running root the kernel that runs stays as the second boot
        // entry, so its modules stay with it.
        let kernel = (target.route == "running").then(running_kernel).flatten();
        let based = timed("plan base", || {
            // The packages this apply installs from the release's recipes
            // next, read from the base that was just unpacked.
            let updating = sources::Release::of(&dir)
                .map(|release| release.changes(&old))
                .unwrap_or_default();
            system::plan_base(
                &target.root,
                &old,
                &mut payload,
                &updating,
                kernel.as_deref(),
                Some(&verified_untouched),
            )
        })?;
        if based.kept_modules > 0 {
            eprintln!(
                "Kept the modules of the running kernel {} ({} paths) as {}: it stays as the second boot entry.",
                kernel.as_deref().unwrap_or_default(),
                based.kept_modules,
                system::PREVIOUS_KERNEL_PACKAGE
            );
        }
        let payloads = std::slice::from_ref(&payload);
        // Drop untouched files from the staging folder before `system::apply`
        // runs `syncfs` so the kernel does not flush gigabytes of doomed files
        // to disk right before `release::discard` unlinks them.
        for rel in &based.plan.untouched {
            if let Some(entry) = payload.package.files.get(rel)
                && entry.kind != "dir"
            {
                let _ = std::fs::remove_file(dir.join(rel));
            }
        }
        eprintln!("Writing the base...");
        let records = Records {
            history: history_of(cli, &based.plan.changes),
            ..Records::default()
        };
        let journalled = serde_json::to_value(&records)?;
        let seeded = timed("apply base", || {
            system::apply(
                &target.root,
                Some(site.state_root),
                payloads,
                &based.plan,
                journalled,
            )
        })?;
        // It is in the root: recorded before anything that can fail.
        record(cli, &site, records, None, &based.plan.receipt)?;
        system::written(&target.root, true, true)?;
        let created: Vec<(String, system::Account)> = payload
            .package
            .accounts
            .iter()
            .map(|a| (BASE_PACKAGE.to_owned(), a.clone()))
            .collect();
        tell(&based.plan, &created);
        for (path, package) in &based.left_to_others {
            eprintln!(
                "Left /{path} to {package}, which owns it; the release's version of it was not written."
            );
        }
        Ok(BaseDone {
            applied: true,
            files: payload.package.files.len(),
            removed: based.plan.removals.len(),
            adopted: based.adopted.len(),
            left_out: unpacked.left_out,
            left_to_others: based.left_to_others,
            kept: based.plan.kept.clone(),
            beside: based.plan.beside.iter().cloned().collect(),
            created,
            seeded,
            kept_modules: kernel
                .filter(|_| based.kept_modules > 0)
                .map(|k| (k, based.kept_modules)),
        })
    })();
    release::discard(&dir);
    result
}

pub(crate) fn apply_release(cli: &mut Cli, folder: &Path, reinstall: bool) -> Result<()> {
    let result = apply(cli, folder, reinstall);
    if let Err(error) = &result {
        let line = format!("{error:#}");
        event(
            cli,
            serde_json::json!({"event": "failed", "error": line.lines().next().unwrap_or_default()}),
        );
    }
    result
}

fn apply(cli: &mut Cli, folder: &Path, reinstall: bool) -> Result<()> {
    let folder = std::fs::canonicalize(folder)
        .with_context(|| format!("the release folder {} does not exist", folder.display()))?;
    let release = release::read(&folder.join("release.json"))?;
    let m = release.manifest.clone();
    let target = target(cli)?;
    let root = target.root.clone();
    // A change cut off in this root (a step of an earlier apply among them)
    // is undone or finished at file level before anything else, and before
    // the step record is looked at.
    recover_first(cli, &target.site())?;
    // Changes waiting for the other root that a copy wiped are written
    // first, so the release lands on top of them. Where Recipe 1.0 wrote the
    // base they come last: until this apply ends, what it still has to update
    // takes no other change.
    let wiped_last = !unfinished_by_1_0(&root, &system::read_receipt(&root)?).is_empty();
    let settle_wiped = |cli: &Cli| -> Result<Vec<(String, String)>> {
        let not_done = match &target.ab {
            Some(roots) => settle(cli, roots, None)?.failed,
            None => Vec::new(),
        };
        for (package, why) in &not_done {
            eprintln!(
                "{package} was waiting to be written into the other root and writing it again failed: {why}"
            );
        }
        Ok(not_done)
    };
    let mut not_done = if wiped_last {
        Vec::new()
    } else {
        settle_wiped(cli)?
    };
    let host = levitate_recipe::clibrary::detect_root(&root);
    anyhow::ensure!(
        host.os_id.as_deref() == Some(m.os.as_str()),
        "this is a release of {}, and {} is {} ({})",
        m.os,
        target.place,
        host.os_id.as_deref().unwrap_or("of no known system"),
        host.os_found
    );
    let receipt = system::read_receipt(&root)?;
    let running = target.route == "running";
    let progress = progress_path(cli)?;
    let previous = release::installed(&root)?;
    if let Some(previous) = &previous {
        let unfinished = || {
            let state = held(
                &root,
                &receipt,
                m.serial,
                running.then_some(progress.as_path()),
            );
            if !state.complete {
                eprintln!(
                    "{} holds {} {} in part; finishing it.",
                    target.place, m.os, m.version
                );
            }
            !state.complete
        };
        anyhow::ensure!(
            m.serial > previous.serial
                || (m.serial == previous.serial && (reinstall || unfinished())),
            "{} runs {} {} (serial {}), which is not older than this release, {} (serial {}); releases are not applied backwards{}",
            target.place,
            previous.os,
            previous.version,
            previous.serial,
            m.version,
            m.serial,
            if reinstall {
                ""
            } else {
                " (pass --reinstall to apply the installed release again)"
            },
        );
    }
    let Some(base) = receipt.packages.get(BASE_PACKAGE) else {
        anyhow::bail!(
            "{} has no entry `{BASE_PACKAGE}` in /{}: it was installed from an image made before releases could be applied, so nothing records which of its files are the release's and which were added since. Updating it is not possible; install {} {} from its ISO instead (the data in /home and /var can be kept with a backup).",
            target.place,
            system::RECEIPT,
            m.os,
            m.version
        );
    };
    let base_current = base.recipe_digest == release.digest;
    let mut record = release::Progress {
        schema: release::Progress::SCHEMA,
        root: root.clone(),
        folder: folder.clone(),
        os: m.os.clone(),
        version: m.version.clone(),
        serial: m.serial,
        step: "base".into(),
        started_at: now(),
    };
    if running && let Some(earlier) = release::Progress::load(&progress)? {
        if earlier.folder == folder {
            eprintln!(
                "Finishing the update to {} {} that was interrupted (step: {}).",
                earlier.os, earlier.version, earlier.step
            );
            record.started_at = earlier.started_at;
        } else {
            eprintln!(
                "An update to {} {} from {} was interrupted (step: {}) and is not finished. Applying {} {} instead: files the interrupted update wrote that are in neither release are reported as changed, and the apply stops there.",
                earlier.os,
                earlier.version,
                earlier.folder.display(),
                earlier.step,
                m.os,
                m.version
            );
        }
    }
    // What a killed apply left of its groups goes before the base needs room.
    super::system_route::take_outputs(cli)?;
    step_event(cli, 1, "Checking the release's archives");
    eprintln!("Checking the release's archives...");
    timed("verify release", || {
        release::verify_before_unpack(&folder, &release)
    })?;
    let step = |record: &mut release::Progress, step: &str| -> Result<()> {
        record.step = step.into();
        if running {
            record.save(&progress)?;
        }
        Ok(())
    };
    // 1. The base.
    step(&mut record, "base")?;
    step_event(cli, 2, "Replacing the base");
    repair_modes(&root, &receipt)?;
    let base = if base_current && unfinished_by_1_0(&root, &receipt).is_empty() {
        eprintln!(
            "The base of {} is {} {} already.",
            target.place, m.os, m.version
        );
        BaseDone::default()
    } else {
        apply_base(cli, &folder, &release, &target)?
    };
    // 2. The groups, from the release's recipes.
    step(&mut record, "groups")?;
    step_event(cli, 3, "Installing the release's groups");
    let unpacked = store(cli)?.join("release").join(m.serial.to_string());
    if std::fs::symlink_metadata(&unpacked).is_ok() {
        levitate_recipe::fsx::make_removable(&unpacked);
        std::fs::remove_dir_all(&unpacked)?;
    }
    let recipes = if let Some(carried) = sources::Release::of(&root) {
        std::fs::canonicalize(&carried.path)?
    } else {
        eprintln!(
            "The release's base has no /{}; using the recipes of {} for this apply.",
            sources::RELEASE_RECIPES,
            release::RECIPES_ARCHIVE
        );
        std::fs::create_dir_all(&unpacked)?;
        release::unpack_recipes(&folder, &unpacked)?;
        unpacked.clone()
    };
    let saved_path = cli.recipes_path.replace(recipes.clone());
    // Read once after the base: each write hands on the receipt it wrote.
    let mut receipt = system::read_receipt(&root)?;
    let site = target.site();
    let mut written = Vec::new();
    let mut not_in_release = Vec::new();
    let mut failed: Vec<(String, String)> = Vec::new();
    let args = producer_args(cli)?;
    let mut seen = std::collections::BTreeSet::new();
    let mut group_batch = Vec::new();
    // With what the earlier groups produced (`ProducedBatchItem::enter`).
    let mut batch_held = receipt.clone();
    for name in release::groups(&receipt) {
        if seen.contains(&name) {
            continue;
        }
        // The release applied again over a signed app update of it, which is
        // newer than its own recipe.
        if receipt.packages.get(&name).is_some_and(|installed| {
            sources::app_update_serial(&installed.recipe) == Some(m.serial)
        }) {
            eprintln!("{name} came with a signed update to this release; it stays as it is.");
            seen.insert(name);
            continue;
        }
        let path = recipes.join(format!("{name}.rhai"));
        if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
            not_in_release.push(name);
            continue;
        }
        let canonical = match std::fs::canonicalize(&path) {
            Ok(canonical) => canonical,
            Err(e) => {
                failed.push((name, format!("{}: {e}", path.display())));
                continue;
            }
        };
        // Pre-skip groups whose release recipe digest already matches the root
        // receipt so unchanged groups do not spawn a child producer process.
        if let Some(installed) = receipt.packages.get(&name)
            && let Ok(decl) = levitate_recipe::needs::declaration(&canonical, Some(&recipes))
            && let Ok(digest) = decl.producer_digest()
            && digest == installed.recipe_digest
        {
            seen.insert(name);
            continue;
        }
        eprintln!("Installing {name} from the release's recipes...");
        match super::system_route::produce_for_batch(
            cli,
            &site,
            &batch_held,
            &name,
            &canonical,
            &args,
        ) {
            Ok(item) => {
                item.enter(&mut batch_held);
                seen.insert(name);
                seen.extend(item.present.iter().cloned());
                seen.extend(item.payloads.iter().map(|p| p.package.name.clone()));
                group_batch.push(item);
            }
            Err(e) => {
                failed.push((name, format!("{e:#}")));
            }
        }
    }
    if !group_batch.is_empty() {
        let names_in_batch: Vec<String> = group_batch.iter().map(|i| i.named.clone()).collect();
        match super::system_route::write_produced_batch(
            cli,
            &site,
            &receipt,
            group_batch,
            &args,
            None,
        ) {
            Ok((w, wrote)) => {
                receipt = wrote;
                written.extend(w);
            }
            Err(e) => {
                let finished;
                (receipt, finished) = mend(cli, &site)?;
                if !finished {
                    for name in names_in_batch {
                        failed.push((name, format!("{e:#}")));
                    }
                }
            }
        }
    }
    cli.recipes_path = saved_path;
    if recipes == unpacked {
        levitate_recipe::fsx::make_removable(&unpacked);
        let _ = std::fs::remove_dir_all(&unpacked);
        // The folder above it holds nothing else.
        if let Some(parent) = unpacked.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
    for name in &not_in_release {
        eprintln!("{name} is not in the release's recipes; it stays as it is.");
    }
    // A change waiting in Recipe's A/B record for a package the release has
    // just replaced is done with: written again after a copy, it would bring
    // back the older recipe. One the release left alone waits on, with the
    // dependencies it shares with the release as they are now. A tool's update
    // for another release goes: this release's base has its own.
    if target.ab.is_some() {
        let mut record = load_record(cli)?;
        record.changes.retain(|c| {
            let stale = sources::tool_programs(&c.package).is_some()
                && c.recipe
                    .as_deref()
                    .and_then(sources::app_update_serial)
                    .is_some_and(|serial| serial != m.serial);
            if stale {
                return false;
            }
            c.action == "remove"
                || c.expects.get(&c.package).is_none_or(|digest| {
                    receipt
                        .packages
                        .get(&c.package)
                        .is_none_or(|p| &p.recipe_digest == digest)
                })
        });
        for change in &mut record.changes {
            for (name, digest) in &mut change.expects {
                if let Some(held) = receipt.packages.get(name) {
                    digest.clone_from(&held.recipe_digest);
                }
            }
        }
        save_record(cli, &record)?;
    }
    if wiped_last {
        not_done = settle_wiped(cli)?;
        receipt = system::read_receipt(&root)?;
    }
    // 3. The effects, once.
    step(&mut record, "effects")?;
    step_event(cli, 4, "Rebuilding the root's caches");
    super::recab_lock::before_write()?;
    // Whatever was written: an update by an older Recipe may have left the
    // root without the mark.
    system::mark_effects_due(&root)?;
    system::mark_ldconfig_due(&root)?;
    let effects = effects(cli, &root, &target.place, &receipt);
    let merged = super::system_route::Written::merge(written);
    let updated: Vec<String> = merged.expects.keys().cloned().collect();
    let done = failed.is_empty() && !effects.failed();
    if running && done {
        let _ = std::fs::remove_file(&progress);
    }
    let mut value = serde_json::json!({
        "action": "apply-release",
        "route": target.route,
        "root": root,
        "os": m.os,
        "version": m.version,
        "serial": m.serial,
        "previous": previous.as_ref().map(|p| serde_json::json!({"version": p.version, "serial": p.serial})),
        "base": base.json(),
        "groups": {
            "updated": updated,
            "present": merged.present,
            "not_in_release": not_in_release,
            "failed": failed.iter().map(|(p, e)| serde_json::json!({"package": p, "error": e})).collect::<Vec<_>>(),
            "kept_config": merged.kept,
            "new_config_beside": merged.beside.iter().map(|p| format!("{p}.recipe-new")).collect::<Vec<_>>(),
            "var_seeded": merged.seeded,
        },
        "effects": effects.json(),
        "receipt": root.join(system::RECEIPT),
        "freed_bytes": merged.freed,
        "restart_needed": running,
        "active_now": false,
    });
    if let Some(roots) = &target.ab {
        value["other_root"] = roots.other_name.clone().into();
        value["other_mount"] = serde_json::json!(roots.other);
        value["running_root"] = roots.booted_name.clone().into();
        value["not_done"] = pending_json(&not_done).into();
    }
    if running {
        value["progress_record"] = serde_json::json!(progress);
    }
    let mut text = format!(
        "Applied {} {} (serial {}) to {}.",
        m.os, m.version, m.serial, target.place
    );
    if base.applied {
        text.push_str(&format!(
            " Base: {} paths, {} removed.",
            base.files, base.removed
        ));
    }
    if !updated.is_empty() {
        text.push_str(&format!(
            " Installed from the release's recipes: {}.",
            updated.join(", ")
        ));
    }
    if !merged.present.is_empty() {
        text.push_str(&format!(
            " Already at the release's recipes: {}.",
            merged.present.join(", ")
        ));
    }
    if !not_in_release.is_empty() {
        text.push_str(&format!(
            " Not in the release, left as they are: {}.",
            not_in_release.join(", ")
        ));
    }
    match &target.ab {
        Some(roots) => text.push_str(&format!(
            " It becomes active when root {} is booted.",
            roots.other_name
        )),
        None if running => text.push_str(
            " Running programs keep their old files until they start again: restart the computer.",
        ),
        None => {}
    }
    finish(cli, value, text)?;
    if !failed.is_empty() {
        let list = failed
            .iter()
            .map(|(p, e)| format!("{p}: {e}"))
            .collect::<Vec<_>>()
            .join("\n");
        anyhow::bail!(
            "the release's base is written, and installing these from its recipes failed:\n{list}\nRunning the same command again finishes the update."
        );
    }
    effects.result()
}

pub(crate) fn record_base(cli: &Cli, manifest: &Path) -> Result<()> {
    let dir = cli.root.as_ref().context(
        "record-base writes into an image tree: recipe --system --root TREE record-base --release FILE",
    )?;
    let tree = std::fs::canonicalize(dir)
        .with_context(|| format!("the tree {} does not exist", dir.display()))?;
    if immutable() {
        anyhow::ensure!(
            std::fs::canonicalize(booted_root()).ok().as_deref() != Some(tree.as_path()),
            "{} is the booted root of this A/B system, which is locked",
            tree.display()
        );
    }
    let mut held = system::read_receipt(&tree)?;
    // A staged tree keeps its modes in its target metadata, not on the files.
    if !tree.join(levitate_recipe::target::MANIFEST).exists() {
        repair_modes(&tree, &held)?;
    }
    let from = held.packages.remove(BASE_PACKAGE).map(|base| base.version);
    let recorded = release::record_base(&tree, manifest)?;
    let after = system::read_receipt(&tree)?;
    if let Some(base) = after.packages.get(BASE_PACKAGE) {
        let change = system::Changed {
            what: if from.is_some() { "update" } else { "install" }.into(),
            package: base.name.clone(),
            from,
            to: Some(base.version.clone()),
            recipe: base.recipe.clone(),
            recipe_digest: base.recipe_digest.clone(),
        };
        let site = Site::single(&tree, format!("the tree {}", tree.display()));
        let records = Records {
            history: history_of(cli, &[change]),
            ..Records::default()
        };
        record(cli, &site, records, None, &after)?;
    }
    finish(
        cli,
        serde_json::json!({"action": "record-base", "root": tree, "package": BASE_PACKAGE,
            "version": recorded.version, "serial": recorded.serial, "files": recorded.files,
            "receipt": tree.join(system::RECEIPT), "release": tree.join(release::INSTALLED)}),
        format!(
            "Recorded the base of {}: {} paths, release {} (serial {}).",
            tree.display(),
            recorded.files,
            recorded.version,
            recorded.serial
        ),
    )
}
