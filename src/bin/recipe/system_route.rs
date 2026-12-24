//! System scope: software that belongs to the computer's root, not to one user.
//!
//! On an A/B system the booted root is locked and the other root is unlocked,
//! mounted read-write where `recab status --json` says (`other_mount`). A system
//! change is written there and nowhere else; it becomes active when that root
//! is booted. Recipe keeps a record of what it wrote (`other-root.json` in the
//! package root, on the shared `/var`) so that, when `recab copy` overwrites the
//! other root, only that system part is applied again. A change dropped on
//! purpose (`recab copy --discard-changes`) is forgotten instead.
//!
//! A system without `recab.immutable` on its kernel command line has one root,
//! the running one, and no recab: a system change is written into it with its
//! receipt (`usr/lib/recipe/system.json`), as into any root. `--root DIR` writes
//! into a root that is not running (an installer's target, an image tree) the
//! same way. Neither calls recab or keeps the A/B record.
use anyhow::{Context, Result};
use levitate_recipe::bin_support;
use levitate_recipe::needs::Needs;
use levitate_recipe::system::{self, Receipt};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::{IsTerminal, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

use super::behind::{self, Behind};
use super::cli::{Cli, Commands};
use super::commands::{Lookup, history_line, resolve_recipe_path};
use super::outcome::{Outcomes, failed_step, past, recipe_ended};
use super::system_records::{self, Change as Recorded};
use levitate_recipe::sources::{self, Sources};

/// What Recipe wrote into the other root, so it can write it again if a copy
/// of the running system wipes it.
#[derive(Default, Serialize, Deserialize)]
pub(super) struct Record {
    pub(super) schema_version: u32,
    pub(super) changes: Vec<Change>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Change {
    /// The package the change is about.
    pub(super) package: String,
    /// `install`, `update` or `remove`.
    pub(super) action: String,
    /// The recipe that produced it (install and update).
    pub(super) recipe: Option<PathBuf>,
    /// The options the producer ran with, to run it the same way again.
    pub(super) producer_args: Vec<String>,
    /// Package name -> recipe digest that the other root's receipt holds once
    /// the change is in it (install and update; empty for remove).
    pub(super) expects: BTreeMap<String, String>,
    pub(super) written_at: u64,
}

pub(super) struct Roots {
    pub(super) booted_name: String,
    pub(super) other_name: String,
    pub(super) booted: PathBuf,
    pub(super) other: PathBuf,
    /// What `recab status --json` said.
    status: serde_json::Value,
    /// The person consented to a change although the other root lacks
    /// something ([`behind`]), so nothing more is said about that.
    spoken: bool,
    /// Recipe read them itself ([`roots_to_read`]): enough for a report,
    /// never for a write.
    only_reads: bool,
}

#[derive(PartialEq)]
pub(super) enum State {
    /// The booted root holds it: that root was booted into. Nothing to do.
    Booted,
    /// The other root holds it.
    InOther,
    /// Neither root holds it: it was in the other root and a copy wiped it.
    Wiped,
}

pub(super) fn immutable() -> bool {
    let file = std::env::var_os("RECIPE_KERNEL_CMDLINE").unwrap_or_else(|| "/proc/cmdline".into());
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .split_whitespace()
        .any(|p| p == "recab.immutable")
}

/// The system's store: the sources and recipes of system changes, and Recipe's
/// records of them. On an A/B system it is on the `/var` both roots share.
const SYSTEM_STORE: &str = "/var/lib/recipe";

/// The store this command reads or writes: `--package-root`, else the
/// system's. What an ordinary user asks about the system (`installed`,
/// `state`, `updates`, `history`, `list`) is read there too, never in that user's own store; a
/// change such a user makes (into a `--root` tree) keeps its records there.
pub(super) fn store(cli: &Cli) -> Result<PathBuf> {
    if let Some(dir) = &cli.package_root {
        return Ok(std::path::absolute(dir)?);
    }
    if cli.root.is_none()
        && matches!(
            cli.command,
            Commands::Installed
                | Commands::State { .. }
                | Commands::Updates { .. }
                | Commands::History
                | Commands::ReleaseState
                | Commands::List
        )
    {
        return Ok(SYSTEM_STORE.into());
    }
    super::metadata::default_package_root()
}

fn record_path(cli: &Cli) -> Result<PathBuf> {
    Ok(store(cli)?.join("other-root.json"))
}

/// The root a system change goes into, and how it is named.
pub(super) struct Site<'a> {
    pub(super) root: &'a Path,
    /// Whose `var/` is the system's `/var` (seeds go there): the running root
    /// on an A/B system, else the root itself.
    pub(super) state_root: &'a Path,
    /// `RECIPE_SYSTEM_CONTEXT` of the recipes that run for it.
    pub(super) context: &'static str,
    /// In a sentence: `the other root`, `this system's root`.
    pub(super) place: String,
    /// In the history: the slot's name on an A/B system, else the root's path.
    pub(super) label: String,
    /// The booted root of an A/B system; None for a single root.
    pub(super) booted: Option<&'a Path>,
}

impl<'a> Site<'a> {
    pub(super) fn other(roots: &'a Roots) -> Self {
        Site {
            root: &roots.other,
            state_root: &roots.booted,
            context: "other-root",
            place: "the other root".into(),
            label: roots.other_name.clone(),
            booted: Some(&roots.booted),
        }
    }

    pub(super) fn single(root: &'a Path, place: String) -> Self {
        Site {
            root,
            state_root: root,
            context: "root",
            place,
            label: root.display().to_string(),
            booted: None,
        }
    }
}

/// Whether a stop (a signal, or the closed standard input) ends this command
/// at its next safe point: a change of programs. A release is applied to its
/// end, and a report ends by itself.
fn stops(cli: &Cli) -> bool {
    matches!(
        cli.command,
        Commands::Install { .. }
            | Commands::Update { .. }
            | Commands::Remove { .. }
            | Commands::Replay { .. }
    )
}

/// Fails when a stop was asked of a command that [`stops`].
pub(super) fn check_stop(cli: &Cli) -> Result<()> {
    if stops(cli) {
        bin_support::check_stop()?;
    }
    Ok(())
}

/// One event for a front end (`--machine-events`). A front end that is gone
/// is a stop already; the write that finds out is ignored.
pub(super) fn event(cli: &Cli, value: serde_json::Value) {
    if cli.machine_events {
        let _ = writeln!(std::io::stderr(), "{value}");
    }
}

/// While it lives, the command cannot be stopped: front ends are told with
/// the `stoppable` event, and told again when it ends.
struct Unstoppable<'a>(&'a Cli);

/// Begin a part that is finished once it has begun; `seconds` is about how
/// long it takes at most.
fn unstoppable<'a>(cli: &'a Cli, part: &str, seconds: u64) -> Unstoppable<'a> {
    event(
        cli,
        serde_json::json!({"event": "stoppable", "value": false, "part": part, "seconds": seconds}),
    );
    Unstoppable(cli)
}

impl Drop for Unstoppable<'_> {
    fn drop(&mut self) {
        event(
            self.0,
            serde_json::json!({"event": "stoppable", "value": true}),
        );
    }
}

/// The A/B record's schema. It lives under the shared `/var`, so both roots'
/// Recipes read and write it (the two-release rule, REQUIREMENTS.md).
const RECORD_SCHEMA: u32 = 1;
const RECORD_KIND: levitate_recipe::schema::Kind<'static> = levitate_recipe::schema::Kind {
    what: "record of system changes in the other root",
    field: "schema_version",
    current: RECORD_SCHEMA,
    newest: RECORD_SCHEMA,
    oldest: RECORD_SCHEMA,
    migrations: &[],
    newer: "Boot the root whose Recipe wrote it, or run 'recab copy' to make the other root a copy of this one.",
    older: "Run 'recab copy' to make the other root a copy of this one, then make the system changes again.",
};

pub(super) fn load_record(cli: &Cli) -> Result<Record> {
    let path = record_path(cli)?;
    match std::fs::read_to_string(&path) {
        Ok(text) => levitate_recipe::schema::read::<Record>(&text, &RECORD_KIND)
            .map(|read| read.value)
            .with_context(|| format!("{} is not a usable record", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Record::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

pub(super) fn save_record(cli: &Cli, record: &Record) -> Result<()> {
    let path = record_path(cli)?;
    levitate_recipe::fsx::shared_dir(path.parent().unwrap())?;
    let temp = path.with_extension("json.new");
    let mut out = levitate_recipe::fsx::shared_file(&temp)?;
    // Written back in the schema it was read in (a new record: this
    // release's): never older, never newer than found.
    out.write_all(&serde_json::to_vec_pretty(&Record {
        schema_version: record.schema_version.max(RECORD_SCHEMA),
        changes: record.changes.clone(),
    })?)?;
    out.sync_all()?;
    std::fs::rename(temp, path)?;
    Ok(())
}

pub(super) fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The release source of the root a system change targets, found when it is
/// first needed: DIR of `--root`, the other root of an A/B system (the booted
/// root when recab cannot say where the other one is), or the running root.
pub(super) fn target_release(
    dir: Option<PathBuf>,
) -> impl Fn() -> Option<sources::Release> + 'static {
    move || {
        let root = match &dir {
            Some(dir) => std::fs::canonicalize(dir).ok()?,
            None => match immutable().then(roots_to_read) {
                Some(Ok(roots)) => roots.other,
                _ => booted_root(),
            },
        };
        release_of(dir.is_some(), &root)
    }
}

pub(super) fn booted_root() -> PathBuf {
    std::env::var_os("RECIPE_BOOTED_ROOT").map_or_else(|| "/".into(), PathBuf::from)
}

/// The release source of `root`, with the signed app updates kept for it.
/// Both roots of an A/B system share one `/var`, which only the booted one has
/// mounted; a root `given` with `--root` has its own.
fn release_of(given: bool, root: &Path) -> Option<sources::Release> {
    let release = sources::Release::of(root)?;
    Some(if !given && immutable() {
        release.with_updates(&booted_root())
    } else {
        release.with_updates(root)
    })
}

/// Where `recipe` finds the recipes it needs when they are not beside it
/// ([`sources::Release::search`]); `root` is the root it is for.
pub(super) fn search_folder(recipe: &Path, root: &Path) -> Option<PathBuf> {
    if sources::app_update_serial(recipe).is_some()
        && let Some(release) = sources::Release::of(root)
    {
        return Some(release.search(recipe));
    }
    recipe.parent().map(Path::to_owned)
}

/// recab's exit status when it needs root (its `permission` class).
const RECAB_NEEDS_ROOT: i32 = 13;

/// `recab status` ended because only root may read what it reads.
#[derive(Debug)]
struct RecabNeedsRoot(String);

impl std::fmt::Display for RecabNeedsRoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "recab status failed: {}", self.0)
    }
}

impl std::error::Error for RecabNeedsRoot {}

/// [`roots`] for a report, which everyone may ask for: `recab status` also
/// reads the boot files, which only root may, and Recipe needs nothing of
/// them. When recab ends for that reason, Recipe reads the three facts where
/// recab has them from. Every other failure of recab stays one.
pub(super) fn roots_to_read() -> Result<Roots> {
    match roots() {
        Err(error) if error.is::<RecabNeedsRoot>() => {
            let status = status_for_everyone().with_context(|| {
                format!("{error}\nWithout root, Recipe cannot tell which root is which; run it with sudo")
            })?;
            Ok(Roots {
                only_reads: true,
                ..roots_in(status)?
            })
        }
        other => other,
    }
}

/// `booted`, `other` and `other_mount` of `recab status --json`, from what
/// everyone may read: recab's installation record names the partitions of
/// root A and root B, the kernel command line the one that was booted, and
/// the other root is mounted at `/run/recab/other`.
fn status_for_everyone() -> Result<serde_json::Value> {
    use std::os::unix::fs::MetadataExt;
    let root = booted_root();
    let file = root.join("var/lib/recab/installation.json");
    let text =
        std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
    let record: serde_json::Value =
        serde_json::from_str(&text).with_context(|| format!("reading {}", file.display()))?;
    let cmdline =
        std::env::var_os("RECIPE_KERNEL_CMDLINE").unwrap_or_else(|| "/proc/cmdline".into());
    let cmdline = std::fs::read_to_string(cmdline).context("reading the kernel command line")?;
    // The kernel takes the last `root=`.
    let booted = cmdline
        .split_whitespace()
        .filter_map(|word| word.strip_prefix("root="))
        .next_back()
        .and_then(|value| value.strip_prefix("PARTUUID="))
        .context("the kernel command line names no root=PARTUUID=")?;
    let is = |slot: usize| {
        record["roots"][slot]
            .as_str()
            .is_some_and(|partition| partition.eq_ignore_ascii_case(booted))
    };
    let (booted, other) = match (is(0), is(1)) {
        (true, false) => ("A", "B"),
        (false, true) => ("B", "A"),
        _ => anyhow::bail!(
            "{} does not say which root has the booted partition {booted}",
            file.display()
        ),
    };
    // Mounted: another filesystem than the folder it is in, and not the
    // booted root itself.
    let folder = root.join("run/recab");
    let point = folder.join("other");
    let mounted = match std::fs::metadata(&point) {
        Ok(at) => {
            at.dev() != std::fs::metadata(&folder)?.dev()
                && at.dev() != std::fs::metadata(&root)?.dev()
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", point.display()));
        }
    };
    Ok(serde_json::json!({"booted": booted, "other": other,
        "other_mount": mounted.then_some(point)}))
}

/// `recab status --json`.
pub(super) fn recab_status() -> Result<serde_json::Value> {
    let bin = std::env::var_os("RECIPE_RECAB_BIN").unwrap_or_else(|| "recab".into());
    let out = super::recab_lock::recab()
        .args(["status", "--json"])
        .output()
        .with_context(|| {
            format!(
                "cannot run {} to find the other root",
                Path::new(&bin).display()
            )
        })?;
    let said = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    if out.status.code() == Some(RECAB_NEEDS_ROOT) {
        return Err(anyhow::Error::new(RecabNeedsRoot(said)));
    }
    anyhow::ensure!(out.status.success(), "recab status failed: {said}");
    serde_json::from_slice(&out.stdout).context("recab status did not print JSON")
}

/// Which root is booted and where the other one is mounted.
pub(super) fn roots() -> Result<Roots> {
    roots_in(recab_status()?)
}

/// The roots `status` (`recab status --json`) names.
fn roots_in(status: serde_json::Value) -> Result<Roots> {
    let name = |key: &str| {
        status[key]
            .as_str()
            .map(str::to_owned)
            .with_context(|| format!("recab status names no {key} root"))
    };
    let (booted_name, other_name) = (name("booted")?, name("other")?);
    let Some(mount) = status["other_mount"].as_str() else {
        anyhow::bail!(
            "The other root ({other_name}) is not mounted, so there is nowhere to write system changes. `recab copy` recreates it."
        );
    };
    let other = PathBuf::from(mount);
    anyhow::ensure!(
        other.is_dir(),
        "The other root ({other_name}) is not mounted at {mount}, so there is nowhere to write system changes. `recab copy` recreates it."
    );
    Ok(Roots {
        booted_name,
        other_name,
        booted: std::env::var_os("RECIPE_BOOTED_ROOT").map_or_else(|| "/".into(), PathBuf::from),
        other,
        status,
        spoken: false,
        only_reads: false,
    })
}

pub(super) fn state(change: &Change, booted: &Receipt, other: &Receipt) -> State {
    if change.action == "remove" {
        return if !booted.packages.contains_key(&change.package) {
            State::Booted
        } else if !other.packages.contains_key(&change.package) {
            State::InOther
        } else {
            State::Wiped
        };
    }
    let holds = |r: &Receipt| {
        change
            .expects
            .iter()
            .all(|(n, d)| r.packages.get(n).is_some_and(|p| &p.recipe_digest == d))
    };
    if holds(booted) {
        State::Booted
    } else if holds(other) {
        State::InOther
    } else {
        State::Wiped
    }
}

/// When the changes of the other root were last dropped on purpose (unix
/// seconds, `discarded_before` in recab's base record); None when they were
/// not, or recab has no such record.
fn discarded_before() -> Option<u64> {
    let base = std::fs::read(booted_root().join("var/lib/recab/base.json")).ok()?;
    serde_json::from_slice::<serde_json::Value>(&base).ok()?["discarded_before"].as_u64()
}

/// Compare Recipe's record with both roots' receipts. A change the booted root
/// now holds is done and forgotten. A change neither root holds was wiped from
/// the other root: write that part again (only that part), unless it was
/// dropped on purpose ([`discarded_before`]): then it is forgotten.
pub(super) fn settle(cli: &Cli, roots: &Roots, skip: Option<&str>) -> Result<Settled> {
    let names: Vec<String> = load_record(cli)?
        .changes
        .into_iter()
        .map(|change| change.package)
        .collect();
    if names.is_empty() {
        return Ok(Settled::default());
    }
    let site = Site::other(roots);
    let booted = system::read_receipt(&roots.booted)?;
    let mut failed = Vec::new();
    let mut rewrote = false;
    let mut ended = None;
    let discarded = discarded_before();
    for name in names {
        if Some(name.as_str()) == skip {
            continue;
        }
        // Read again each time: writing one change again brings the record
        // of the others up to date.
        let Some(change) = load_record(cli)?
            .changes
            .into_iter()
            .find(|change| change.package == name)
        else {
            continue;
        };
        let other = system::read_receipt(&roots.other)?;
        match state(&change, &booted, &other) {
            State::Booted => {
                let mut record = load_record(cli)?;
                record.changes.retain(|kept| kept.package != name);
                save_record(cli, &record)?;
            }
            State::InOther => {}
            State::Wiped if discarded.is_some_and(|before| change.written_at <= before) => {
                let mut record = load_record(cli)?;
                record.changes.retain(|kept| kept.package != name);
                save_record(cli, &record)?;
                eprintln!(
                    "The waiting {} of {name} was dropped on purpose with the other root's changes, so Recipe does not make it again.",
                    change.action
                );
            }
            State::Wiped => {
                eprintln!(
                    "{name} is no longer in the other root ({}): a copy of the running system replaced it. Applying that system part again.",
                    roots.other_name
                );
                let again = check_stop(cli).and_then(|()| {
                    if change.action == "remove" {
                        remove_from(cli, &site, &name, &other, &change.producer_args)
                    } else {
                        let recipe = change.recipe.as_ref().context("the record has no recipe")?;
                        write_into(
                            cli,
                            &site,
                            &other,
                            &sources::recorded(recipe, release_of(false, &roots.other).as_ref()),
                            &change.producer_args,
                            Some(&change.action),
                        )
                    }
                });
                match again {
                    Ok(_) => rewrote = true,
                    // recab refuses every write into the other root while
                    // the booted root is unproven, and a stop ends the run:
                    // every change stays recorded for a later settle, and
                    // the caller decides.
                    Err(e) if super::recab_lock::refused(&e) || check_stop(cli).is_err() => {
                        ended = Some(e);
                        break;
                    }
                    Err(e) => match mend(cli, &site)? {
                        (_, true) => rewrote = true,
                        _ => failed.push((name, format!("{e:#}"))),
                    },
                }
            }
        }
    }
    // The copy brought the running root's caches: the root the parts were
    // written into again ends as every system change does, once, after all
    // of them (the effects recipe unless --no-effects, then the library
    // cache). A change that follows does it at its own end and answers for
    // it; otherwise a failure is a warning, and they stay due.
    let goes_on = ended.is_none()
        && match cli.command {
            Commands::Installed | Commands::State { .. } => false,
            Commands::ApplyRelease { .. } => true,
            _ => failed.is_empty(),
        };
    if rewrote
        && !goes_on
        && let Err(error) = system::read_receipt(&roots.other)
            .and_then(|held| effects(cli, &roots.other, site.place.as_str(), &held).result())
    {
        eprintln!("recipe: warning: {error:#}");
    }
    match ended {
        Some(error) => Err(error),
        None => Ok(Settled { failed, rewrote }),
    }
}

/// What [`settle`] did.
#[derive(Default)]
pub(super) struct Settled {
    /// The changes that are still not in the other root, with why.
    pub(super) failed: Vec<(String, String)>,
    /// It wrote: the root's effects are to run at the end of the change.
    rewrote: bool,
}

/// After a recipe failed: the receipt as the root holds it now. A write that
/// was cut off is undone or finished first, and what the failed recipe did
/// write stays recorded; the next recipe writes on this receipt, never on the
/// one from before. True when the write that failed was finished all the same.
pub(super) fn mend(cli: &Cli, site: &Site<'_>) -> Result<(Receipt, bool)> {
    let finished = recover_first(cli, site)?;
    Ok((system::read_receipt(site.root)?, finished))
}

/// Keep `change` in the A/B record, now that the other root's receipt is
/// `after`. `change.expects` is what was written; what an earlier change of
/// the same package brought and the root still holds stays expected. Every
/// other change is brought up to date with what this one wrote or removed, so
/// none of them reads as wiped. A change the booted root holds too needs no
/// record.
pub(super) fn remember(
    cli: &Cli,
    site: &Site<'_>,
    mut change: Change,
    after: &Receipt,
) -> Result<()> {
    let Some(booted) = site.booted else {
        return Ok(());
    };
    let mut record = load_record(cli)?;
    let earlier = record
        .changes
        .iter()
        .position(|kept| kept.package == change.package)
        .map(|at| record.changes.remove(at));
    if change.action == "remove" {
        for kept in &mut record.changes {
            kept.expects.remove(&change.package);
        }
        record
            .changes
            .retain(|kept| kept.action == "remove" || !kept.expects.is_empty());
        record.changes.push(change);
        return save_record(cli, &record);
    }
    for kept in &mut record.changes {
        for (name, digest) in &mut kept.expects {
            if let Some(written) = change.expects.get(name) {
                digest.clone_from(written);
            }
        }
    }
    record
        .changes
        .retain(|kept| kept.action != "remove" || !change.expects.contains_key(&kept.package));
    let wrote = !change.expects.is_empty();
    let before = earlier
        .iter()
        .filter(|earlier| earlier.action != "remove")
        .flat_map(|earlier| earlier.expects.keys())
        .chain(std::iter::once(&change.package));
    for name in before {
        if !change.expects.contains_key(name)
            && let Some(held) = after.packages.get(name)
        {
            change
                .expects
                .insert(name.clone(), held.recipe_digest.clone());
        }
    }
    if !wrote {
        // Already there: how it came there is what is to be done again.
        if let Some(earlier) = earlier.filter(|earlier| earlier.action != "remove") {
            change = Change {
                expects: change.expects,
                ..earlier
            };
        } else if state(&change, &system::read_receipt(booted)?, after) == State::Booted {
            return save_record(cli, &record);
        }
    }
    record.changes.push(change);
    save_record(cli, &record)
}

/// What Recipe records of a change once the root holds it. The change's journal
/// carries it, so a change that was cut off is recorded exactly as the command
/// that made it would have.
#[derive(Default, Serialize, Deserialize)]
pub(super) struct Records {
    /// For the A/B record.
    pub(super) change: Option<Change>,
    /// For the history: one entry for each package.
    pub(super) history: Vec<Recorded>,
    /// What the recipes asked for: digest, file digest, NEEDS.
    pub(super) recipes: Vec<(String, Option<String>, Needs)>,
}

/// The history entries of `changes`.
pub(super) fn history_of(cli: &Cli, changes: &[system::Changed]) -> Vec<Recorded> {
    changes
        .iter()
        .filter(|change| {
            change.package != EFFECTS_PACKAGE && change.package != system::PREVIOUS_KERNEL_PACKAGE
        })
        .map(|change| Recorded {
            what: change.what.clone(),
            package: change.package.clone(),
            from: change.from.clone(),
            to: change.to.clone(),
            source: if change.package == BASE_PACKAGE {
                Some(sources::RELEASE.into())
            } else {
                source_name(cli, &change.recipe)
            },
        })
        .collect()
}

/// Write `records` of a change that is in the root, whose receipt is now
/// `after`. `since` is when a recovered change began: what was recorded of it
/// from then on is not recorded twice. Fails when the A/B record cannot be
/// written; the others only warn.
pub(super) fn record(
    cli: &Cli,
    site: &Site<'_>,
    records: Records,
    since: Option<u64>,
    after: &Receipt,
) -> Result<()> {
    let remembered = match records.change {
        Some(change) => remember(cli, site, change, after),
        None => Ok(()),
    };
    let live = live_digests(cli, site, after);
    system_records::note(
        cli,
        &site.label,
        &records.history,
        &records.recipes,
        live.as_ref(),
        since,
    );
    remembered
}

/// Every recipe digest the records still speak of: those of `after`, and on
/// an A/B system those of the booted root and of the changes waiting for the
/// other one. None when that cannot be read, or while recab has a plan to
/// combine the roots that still names others, so nothing is dropped.
fn live_digests(cli: &Cli, site: &Site<'_>, after: &Receipt) -> Option<BTreeSet<String>> {
    let digests = |receipt: &Receipt| -> Vec<String> {
        receipt
            .packages
            .values()
            .map(|package| package.recipe_digest.clone())
            .collect()
    };
    let mut live: BTreeSet<String> = digests(after).into_iter().collect();
    if let Some(booted) = site.booted {
        let planned = match std::fs::read_dir(booted.join("var/lib/recab/combine")) {
            Ok(mut plan) => plan.next().is_some(),
            Err(error) => error.kind() != std::io::ErrorKind::NotFound,
        };
        if planned {
            return None;
        }
        live.extend(digests(&system::read_receipt(booted).ok()?));
        live.extend(
            load_record(cli)
                .ok()?
                .changes
                .into_iter()
                .flat_map(|change| change.expects.into_values()),
        );
    }
    Some(live)
}

/// On an A/B system, keep the recipes `produced` was made from, so that
/// `recipe replay` can install exactly them again: before the root is written,
/// so a change that is cut off has them too. A recipe that cannot be kept
/// never fails the change.
fn keep_recipes(cli: &Cli, site: &Site<'_>, produced: &serde_json::Value, args: &[String]) {
    if site.booted.is_none() {
        return;
    }
    for producer in produced["system_producers"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let producer = &producer["producer"];
        let (Some(recipe), Some(digest)) = (
            producer["recipe"].as_str().map(Path::new),
            producer["recipe_digest"].as_str(),
        ) else {
            continue;
        };
        let search = cli
            .recipes_path
            .clone()
            .or_else(|| search_folder(recipe, site.root));
        if let Err(error) =
            system_records::keep_recipe(cli, recipe, digest, search.as_deref(), args)
        {
            eprintln!(
                "recipe: warning: the change goes on, but Recipe cannot keep a copy of the recipe {}, which `recab combine` needs to put this program back: {error:#}",
                recipe.display()
            );
        }
    }
}

/// The source the recipe file `recipe` came from, as `updates` names it;
/// None for a file that is in none.
fn source_name(cli: &Cli, recipe: &Path) -> Option<String> {
    source_in(
        &Sources::new(&store(cli).ok()?),
        &folders(cli).ok()?,
        recipe,
    )
}

/// Where a system change looks for a bare name before the sources: the
/// explicit collection, else `recipes` in the system's store. Never the recipe
/// folder of whoever asks, so that everyone gets the same answer.
pub(super) fn folders(cli: &Cli) -> Result<Vec<PathBuf>> {
    if explicit(cli) {
        return Ok(super::metadata::recipe_paths(cli.recipes_path.clone()));
    }
    Ok(vec![store(cli)?.join("recipes")])
}

/// The same for given `sources` and recipe `folders`.
pub(super) fn source_in(sources: &Sources, folders: &[PathBuf], recipe: &Path) -> Option<String> {
    if let Some(source) = sources.source_of(recipe) {
        return Some(source);
    }
    let folder = recipe.parent()?;
    folders
        .iter()
        .any(|path| path == folder || path.canonicalize().is_ok_and(|real| real == folder))
        .then(|| sources::LOCAL.to_owned())
}

/// Run the recipe as a producer: its outputs are made and published, nothing is
/// activated anywhere. The result lists what it produced.
fn produce(
    cli: &Cli,
    root: &Path,
    held: &Receipt,
    recipe: &Path,
    args: &[String],
    context: &str,
) -> Result<serde_json::Value> {
    produce_with(cli, root, Some(held), recipe, args, context)
}

/// `produce`; with `held` (the root's receipt), a recipe the root holds at
/// the same digest and version is not produced again; without, everything
/// runs (the effects recipe always runs).
fn produce_with(
    cli: &Cli,
    root: &Path,
    held: Option<&Receipt>,
    recipe: &Path,
    args: &[String],
    context: &str,
) -> Result<serde_json::Value> {
    let (base, state, build) = take_outputs(cli)?;
    // A folder of this run's own: a producer whose command was killed may
    // still be ending, and never writes into another run's.
    let runs = base.join("runs");
    let _ = std::fs::remove_dir_all(&runs);
    std::fs::create_dir_all(&runs)?;
    let run = tempfile::Builder::new().prefix("run-").tempdir_in(&runs)?;
    let result = run.path().join("result.json");
    // What the root holds, so the producer skips a recipe (or dependency) it
    // already holds at the same recipe digest and version.
    let present = run.path().join("present.json");
    std::fs::write(
        &present,
        serde_json::to_vec(
            &held
                .into_iter()
                .flat_map(|held| held.packages.values())
                .map(|p| {
                    serde_json::json!({"name": p.name, "version": p.version,
                        "recipe_digest": p.recipe_digest})
                })
                .collect::<Vec<_>>(),
        )?,
    )?;
    let outcome = run.path().join("outcome.json");
    // An app update's recipe has only itself in its folder.
    let release = (sources::app_update_serial(recipe).is_some()
        && !args.iter().any(|arg| arg == "--recipes-path"))
    .then(|| search_folder(recipe, root))
    .flatten();
    // The effects recipe belongs to a change already written: it runs to its
    // end. Any other recipe is stopped as one of a person's own store is.
    let stoppable = context != "effects" && stops(cli);
    let piped = stoppable && cli.stop_on_stdin_close;
    let mut command = Command::new(levitate_recipe::runtime::own_program());
    command
        .arg("install")
        .arg(recipe)
        .args(args)
        .args(
            release
                .iter()
                .flat_map(|folder| [OsStr::new("--recipes-path"), folder.as_os_str()]),
        )
        .args(["--no-activate", "--json", "--state-dir"])
        .arg(std::path::absolute(state)?)
        .arg("--build-dir")
        .arg(std::path::absolute(build)?)
        .arg("--json-output")
        .arg(&result)
        .arg("--define")
        .arg(format!("RECIPE_SYSTEM_CONTEXT={context}"))
        // The root written into decides what the recipe sees of "this
        // system" (HOST_LIBC, the libc and systems checks), and a
        // refusal names the command the user gave.
        .env(levitate_recipe::clibrary::ROOT_ENV, root)
        // Read by the producer's graph (`backend::SYSTEM_PRESENT_ENV`).
        .env("RECIPE_SYSTEM_PRESENT", &present)
        // Its published outputs are written into the root and deleted here.
        .env("RECIPE_EPHEMERAL_OUTPUTS", "1")
        .env(super::commands::SYSTEM_OUTCOME_ENV, &outcome)
        .env(
            super::commands::SYSTEM_PREFIX_ENV,
            match &cli.root {
                Some(dir) => format!("--system --root {}", dir.display()),
                None => "--system".into(),
            },
        )
        .stdin(if piped {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::null());
    if piped {
        command.arg("--stop-on-stdin-close");
    }
    if !stoppable {
        // A Ctrl-C goes to the terminal's whole process group.
        command.process_group(0);
    }
    // Nobody takes what it makes once this process is gone.
    let parent = std::process::id();
    // SAFETY: prctl and getppid are async-signal-safe, as pre_exec needs.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() as u32 != parent {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
    let mut child = command.spawn().context("starting the recipe")?;
    let mut told = false;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let signal = bin_support::signal();
        if stoppable && !told && signal != 0 {
            told = true;
            // Its standard input closes, or it gets the signal this one got.
            if child.stdin.take().is_none() {
                unsafe { libc::kill(child.id() as libc::pid_t, signal) };
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    if !status.success() {
        let said: serde_json::Value = std::fs::read(&outcome)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        return Err(ProducerFailure {
            step: said["step"].as_str().map(str::to_owned),
            reason: said["reason"].as_str().map_or_else(
                || format!("the recipe ended without saying why ({status})"),
                str::to_owned,
            ),
            told: said["reason"].is_string(),
        }
        .into());
    }
    let file = std::fs::File::open(&result)?;
    anyhow::ensure!(
        file.metadata()?.len() <= 8 * 1024 * 1024,
        "the recipe result exceeds 8 MiB"
    );
    Ok(serde_json::from_reader(file)?)
}

/// A recipe that failed while it was produced, in its own words: nothing of
/// it was written into the root.
#[derive(Debug)]
pub(super) struct ProducerFailure {
    /// The step that failed; None when none had begun.
    step: Option<String>,
    reason: String,
    /// It said so itself, as its own last event.
    pub(super) told: bool,
}

impl std::fmt::Display for ProducerFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for ProducerFailure {}

/// [`producer_dirs`], with the producer's published outputs this process's to
/// write and delete until it ends: a `recipe cleanup` leaves them meanwhile.
/// The first call deletes what a change that was cut off left there.
pub(super) fn take_outputs(cli: &Cli) -> Result<(PathBuf, PathBuf, PathBuf)> {
    let (base, state, build) = producer_dirs(cli)?;
    levitate_recipe::fsx::shared_dir(&base)?;
    std::fs::create_dir_all(&state)?;
    let kept = std::path::absolute(&state)?;
    if cli.state_dir.is_none() {
        // Only system changes publish there.
        levitate_recipe::state::take_publications(&kept)?;
    } else {
        levitate_recipe::state::hold_publications(Some(&kept))?;
    }
    Ok((base, state, build))
}

/// The producer's directory, state directory and build directory.
pub(super) fn producer_dirs(cli: &Cli) -> Result<(PathBuf, PathBuf, PathBuf)> {
    let base = store(cli)?.join("system-producer");
    let state = cli.state_dir.clone().unwrap_or_else(|| base.join("state"));
    let build = cli.build_dir.clone().unwrap_or_else(|| base.join("build"));
    Ok((base, state, build))
}

/// Run `f`; with `RECIPE_TIMING` set, say how long it took.
pub(super) fn timed<T>(what: &str, f: impl FnOnce() -> T) -> T {
    let start = std::time::Instant::now();
    let result = f();
    if std::env::var_os("RECIPE_TIMING").is_some() {
        eprintln!(
            "recipe: timing: {what} took {:.1} s",
            start.elapsed().as_secs_f64()
        );
    }
    result
}

/// Delete the producer's published outputs once they are written into a root:
/// they would otherwise keep a second copy of everything installed. Only
/// publications in the producer's own `<state>/exports` are deleted. Its
/// downloads, build material and saved state the producer run deleted itself
/// once it published (decision 23: a producer's install is its published
/// outputs; a system change passes no `--keep`); a failed run keeps its saved
/// state, so the next attempt continues. Returns the bytes deleted.
pub(super) fn discard_outputs(cli: &Cli, produced: &serde_json::Value) -> Result<u64> {
    let (_, state, _) = producer_dirs(cli)?;
    let Ok(exports) = std::path::absolute(state)?.join("exports").canonicalize() else {
        return Ok(0);
    };
    let mut freed = 0;
    let mut done = std::collections::BTreeSet::new();
    let producers = produced["system_producers"]
        .as_array()
        .into_iter()
        .flatten();
    for outputs in producers
        .map(|p| &p["outputs"])
        .chain(std::iter::once(&produced["outputs"]))
    {
        for path in outputs
            .as_object()
            .into_iter()
            .flat_map(|o| o.values())
            .filter_map(|v| v.as_str())
        {
            let Some(publication) = Path::new(path).parent() else {
                continue;
            };
            if publication.parent() != Some(exports.as_path()) || !done.insert(publication) {
                continue;
            }
            freed += tree_bytes(publication);
            levitate_recipe::fsx::make_removable(publication);
            std::fs::remove_dir_all(publication).with_context(|| {
                format!("removing the producer output {}", publication.display())
            })?;
        }
    }
    Ok(freed)
}

/// The bytes of the regular files under `path`, each inode once.
fn tree_bytes(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let mut seen = std::collections::HashSet::new();
    walkdir::WalkDir::new(path)
        .follow_links(false)
        .into_iter()
        .filter_map(|entry| entry.ok()?.metadata().ok())
        .filter(|metadata| metadata.is_file() && seen.insert((metadata.dev(), metadata.ino())))
        .map(|metadata| metadata.len())
        .sum()
}

/// Tell what a change left alone: configuration files the administrator
/// changed, and the accounts it created.
pub(super) fn tell(plan: &system::Plan, created: &[(String, system::Account)]) {
    for path in &plan.kept {
        if plan.beside.contains(path) {
            eprintln!(
                "Kept /{path}: it was changed since it was installed. The new version is /{path}.recipe-new."
            );
        } else if plan.untouched.contains(path) {
            eprintln!(
                "Kept /{path}: it was changed since it was installed; the new version brings nothing new for it."
            );
        } else {
            eprintln!(
                "Kept /{path}: it was changed since it was installed, so it was not removed."
            );
        }
    }
    // In shared mode the accounts are this computer's (the running /etc),
    // and the root's own account files get them too.
    let shared = plan.running_accounts.as_ref();
    for (package, account) in created {
        let place = match shared {
            None => String::new(),
            Some(r)
                if r.both
                    .contains(&format!("{}:{}", account.kind, account.name)) =>
            {
                format!(
                    " in this computer's settings and in root {}'s own account files",
                    r.root_name
                )
            }
            Some(r) => format!(
                " in this computer's settings (root {}'s own account files have it already)",
                r.root_name
            ),
        };
        match &account.group {
            Some(group) => eprintln!(
                "Added user {} to group {group} ({}) for {package}{place}.",
                account.name, account.id
            ),
            None => eprintln!(
                "Created {} {} ({}) for {package}{place}.",
                account.kind, account.name, account.id
            ),
        }
    }
    if let Some(r) = shared {
        for account in &r.own_only {
            match &account.group {
                Some(group) => eprintln!(
                    "Added user {} to group {group} in root {}'s own account files, as in this computer's settings.",
                    account.name, r.root_name
                ),
                None => eprintln!(
                    "Added {} {} ({}), which this computer's settings have, to root {}'s own account files.",
                    account.kind, account.name, account.id, r.root_name
                ),
            }
        }
    }
}

/// What writing a change into a root did.
pub(super) struct Written {
    /// The package the change is about.
    pub(super) name: String,
    /// Package name -> recipe digest, for every package written.
    pub(super) expects: BTreeMap<String, String>,
    pub(super) kept: Vec<String>,
    pub(super) beside: Vec<String>,
    pub(super) created: Vec<(String, system::Account)>,
    /// State seeds made under `/var`.
    pub(super) seeded: Vec<String>,
    /// Packages the root already held at the same recipe digest and version:
    /// not produced or written again.
    pub(super) present: Vec<String>,
    /// Bytes the producer run deleted: its downloads and build material once
    /// its outputs were published (decision 23), and the published outputs
    /// once they were written into the root.
    pub(super) freed: u64,
    /// The root's receipt as this change wrote it; None when it wrote none.
    pub(super) receipt: Option<Receipt>,
}

impl Written {
    /// A change of `name` that failed and was then finished: the root's
    /// receipt is `now`.
    fn finished(name: &str, now: Receipt) -> Written {
        Written {
            name: name.to_owned(),
            expects: now
                .packages
                .get(name)
                .map(|package| (package.name.clone(), package.recipe_digest.clone()))
                .into_iter()
                .collect(),
            receipt: Some(now),
            ..Written::merge(Vec::new())
        }
    }

    /// One record of several changes.
    pub(super) fn merge(all: Vec<Written>) -> Written {
        let mut merged = Written {
            name: all.first().map(|w| w.name.clone()).unwrap_or_default(),
            expects: BTreeMap::new(),
            kept: Vec::new(),
            beside: Vec::new(),
            created: Vec::new(),
            seeded: Vec::new(),
            present: Vec::new(),
            freed: 0,
            receipt: None,
        };
        for w in all {
            merged.freed += w.freed;
            if w.receipt.is_some() {
                merged.receipt = w.receipt;
            }
            merged.expects.extend(w.expects);
            merged.kept.extend(w.kept);
            merged.beside.extend(w.beside);
            merged.created.extend(w.created);
            merged.seeded.extend(w.seeded);
            for p in w.present {
                if !merged.present.contains(&p) && !merged.expects.contains_key(&p) {
                    merged.present.push(p);
                }
            }
        }
        merged
    }

    pub(super) fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "kept_config": self.kept,
            "new_config_beside": self.beside.iter().map(|p| format!("{p}.recipe-new")).collect::<Vec<_>>(),
            "accounts_created": self.created.iter().map(|(p, a)| serde_json::json!({"package": p, "kind": a.kind, "name": a.name, "id": a.id, "group": a.group})).collect::<Vec<_>>(),
            "var_seeded": self.seeded,
            "present": self.present,
            "freed_bytes": self.freed,
        })
    }
}

/// Produce `recipe` and write it, with the runtime dependencies it brings, into
/// the root of `site`, whose receipt is `held`. `action` is what the A/B
/// One produced recipe waiting for a batched [`write_produced_batch`] commit.
pub(super) struct ProducedBatchItem {
    pub(super) named: String,
    pub(super) name: String,
    pub(super) recipe: PathBuf,
    pub(super) produced: serde_json::Value,
    pub(super) payloads: Vec<system::Payload>,
    pub(super) present: Vec<String>,
}

impl ProducedBatchItem {
    /// Enter what this recipe produced in `view`, what the root holds once the
    /// batch is committed, in place of an older version: the batch's later
    /// recipes then find a dependency they share present instead of producing
    /// it again and keeping one more copy of it on disk until the commit. The
    /// commit itself takes the root's own receipt.
    pub(super) fn enter(&self, view: &mut Receipt) {
        for payload in &self.payloads {
            let package = payload.package.clone();
            view.packages.insert(package.name.clone(), package);
        }
    }
}

/// Produce a single recipe's payloads without committing them yet, for batched
/// multi-recipe installs/updates (`>= 2` recipes committed in one journalled
/// `system::apply` transaction).
pub(super) fn produce_for_batch(
    cli: &Cli,
    site: &Site<'_>,
    held: &Receipt,
    named: &str,
    recipe: &Path,
    args: &[String],
) -> Result<ProducedBatchItem> {
    release_first(site, held, |names| {
        let search = cli
            .recipes_path
            .clone()
            .or_else(|| search_folder(recipe, site.root));
        let nodes =
            levitate_recipe::needs::declarations(recipe, search.as_deref()).unwrap_or_default();
        names.retain(|name| {
            nodes.iter().any(|node| {
                node.name() == name
                    && node
                        .producer_digest()
                        .is_ok_and(|digest| digest != held.packages[name].recipe_digest)
            })
        });
    })?;
    let produced = timed("produce", || {
        produce(cli, site.root, held, recipe, args, site.context)
    })?;
    keep_recipes(cli, site, &produced, args);
    let present: Vec<String> = produced["system_present"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v["name"].as_str().map(str::to_owned))
        .collect();
    let payloads = (|| -> Result<Vec<system::Payload>> {
        if produced["system_producers"]
            .as_array()
            .is_none_or(|a| a.is_empty())
        {
            return Ok(Vec::new());
        }
        let payloads = system::payloads(&produced, site.context)?;
        for p in &payloads {
            anyhow::ensure!(
                p.package.architecture == std::env::consts::ARCH,
                "the recipe builds for {}, this system is {}",
                p.package.architecture,
                std::env::consts::ARCH
            );
        }
        Ok(payloads)
    })()
    .inspect_err(|_| {
        // Nothing takes these outputs any more.
        if let Err(error) = discard_outputs(cli, &produced) {
            eprintln!("recipe: warning: {error:#}; 'recipe cleanup' deletes it");
        }
    })?;
    let name = produced["name"]
        .as_str()
        .or_else(|| payloads.last().map(|p| p.package.name.as_str()))
        .unwrap_or(named)
        .to_owned();
    Ok(ProducedBatchItem {
        named: named.to_owned(),
        name,
        recipe: recipe.to_path_buf(),
        produced,
        payloads,
        present,
    })
}

/// Commit a batch of produced recipes in a single journalled `system::apply`
/// transaction (2 `syncfs` total instead of `2K`, 1 `system.json` rewrite
/// instead of `K`). Discards all producer outputs afterward.
pub(super) fn write_produced_batch(
    cli: &Cli,
    site: &Site<'_>,
    old: &Receipt,
    mut batch: Vec<ProducedBatchItem>,
    args: &[String],
    action: Option<&str>,
) -> Result<(Vec<Written>, Receipt)> {
    let root = site.root;
    let mut combined_payloads: Vec<system::Payload> = Vec::new();
    let mut seen_pkg = std::collections::BTreeSet::new();
    let mut all_present: Vec<String> = Vec::new();
    let mut all_recipes = Vec::new();
    let mut item_expects: Vec<BTreeMap<String, String>> = Vec::with_capacity(batch.len());
    for item in &mut batch {
        all_present.extend(item.present.iter().cloned());
        all_recipes.extend(
            item.produced["system_producers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| {
                    let producer = &p["producer"];
                    Some((
                        producer["recipe_digest"].as_str()?.to_owned(),
                        producer["file_sha256"].as_str().map(str::to_owned),
                        serde_json::from_value(producer["needs"].clone()).ok()?,
                    ))
                }),
        );
        let expects_map: BTreeMap<String, String> = item
            .payloads
            .iter()
            .map(|p| (p.package.name.clone(), p.package.recipe_digest.clone()))
            .collect();
        item_expects.push(expects_map);
        for p in std::mem::take(&mut item.payloads) {
            if seen_pkg.insert(p.package.name.clone()) {
                combined_payloads.push(p);
            }
        }
    }
    let result = (|| -> Result<(Vec<Written>, Receipt)> {
        repair_modes(root, old)?;
        if combined_payloads.is_empty() {
            if let Some(act) = action {
                for item in &batch {
                    let change = Change {
                        package: item.name.clone(),
                        action: act.into(),
                        recipe: Some(item.recipe.clone()),
                        producer_args: args.to_vec(),
                        expects: BTreeMap::new(),
                        written_at: now(),
                    };
                    remember(cli, site, change, old)?;
                }
            }
            let written = batch
                .iter()
                .map(|item| Written {
                    name: item.name.clone(),
                    expects: BTreeMap::new(),
                    kept: Vec::new(),
                    beside: Vec::new(),
                    created: Vec::new(),
                    seeded: Vec::new(),
                    present: item.present.clone(),
                    freed: 0,
                    receipt: None,
                })
                .collect();
            return Ok((written, old.clone()));
        }
        let mut plan = timed("accounts, observe, reconcile (batch)", || {
            system::plan(root, old, &mut combined_payloads, None)
        })?;
        let bytes: u64 = combined_payloads.iter().map(|p| tree_bytes(&p.root)).sum();
        check_stop(cli)?;
        super::recab_lock::before_write()?;
        let _unstoppable = unstoppable(
            cli,
            &format!(
                "Writing {} packages into {}",
                combined_payloads.len(),
                site.place
            ),
            10 + bytes / (50 * 1024 * 1024),
        );
        check_stop(cli)?;
        let records = Records {
            change: None,
            history: history_of(cli, &plan.changes),
            recipes: all_recipes,
        };
        let journalled = serde_json::to_value(&records)?;
        let seeded = timed("apply (batch)", || {
            system::apply(
                root,
                Some(site.state_root),
                &combined_payloads,
                &plan,
                journalled,
            )
        })?;
        let receipt = std::mem::take(&mut plan.receipt);
        // Record each recipe's A/B change entry (if any) and history once.
        let mut remembered = record(cli, site, records, None, &receipt);
        if let Some(act) = action
            && remembered.is_ok()
        {
            for (item, expects_map) in batch.iter().zip(item_expects.iter()) {
                let per = Records {
                    change: Some(Change {
                        package: item.name.clone(),
                        action: act.into(),
                        recipe: Some(item.recipe.clone()),
                        producer_args: args.to_vec(),
                        expects: expects_map.clone(),
                        written_at: now(),
                    }),
                    ..Records::default()
                };
                if let Err(err) = record(cli, site, per, None, &receipt) {
                    remembered = Err(err);
                    break;
                }
            }
        }
        system::written(root, plan.beyond_profile(), plan.affects_library_cache())?;
        for found in levitate_recipe::packages::hidden_in_system_profile(
            root,
            combined_payloads.iter().flat_map(|p| {
                p.package
                    .files
                    .keys()
                    .map(|path| (p.package.name.as_str(), path.as_str()))
            }),
        ) {
            if cli.json || cli.machine_events {
                eprintln!("{}", found.event());
            } else {
                eprintln!("{}", found.notice("recipe --system remove"));
            }
        }
        if !seeded.is_empty() {
            eprintln!(
                "Made {} missing state path(s) under {}/var (seeds; never overwritten or removed).",
                seeded.len(),
                site.state_root.display()
            );
        }
        let created = combined_payloads
            .iter()
            .flat_map(|p| {
                p.package
                    .accounts
                    .iter()
                    .map(|a| (p.package.name.clone(), a.clone()))
            })
            .collect::<Vec<_>>();
        tell(&plan, &created);
        remembered.with_context(|| {
            format!(
                "packages were written into {}, but Recipe cannot record them in other-root.json",
                site.place
            )
        })?;
        let written = batch
            .iter()
            .enumerate()
            .map(|(i, item)| Written {
                name: item.name.clone(),
                expects: item_expects[i].clone(),
                kept: if i == 0 {
                    plan.kept.clone()
                } else {
                    Vec::new()
                },
                beside: if i == 0 {
                    plan.beside.iter().cloned().collect()
                } else {
                    Vec::new()
                },
                created: if i == 0 { created.clone() } else { Vec::new() },
                seeded: if i == 0 { seeded.clone() } else { Vec::new() },
                present: item.present.clone(),
                freed: 0,
                receipt: if i + 1 == batch.len() {
                    Some(receipt.clone())
                } else {
                    None
                },
            })
            .collect();
        Ok((written, receipt))
    })();
    let mut freed_per_item = Vec::with_capacity(batch.len());
    for item in &batch {
        let mut freed = item.produced["freed_bytes"].as_u64().unwrap_or(0);
        freed += timed("discard producer output", || {
            discard_outputs(cli, &item.produced)
        })
        .unwrap_or_else(|error| {
            eprintln!("recipe: warning: {error:#}; 'recipe cleanup' deletes it");
            0
        });
        freed_per_item.push(freed);
    }
    let (mut written, receipt) = result?;
    for (w, freed) in written.iter_mut().zip(freed_per_item) {
        w.freed += freed;
    }
    Ok((written, receipt))
}

/// record calls the change; None for a release's groups, which need no record.
pub(super) fn write_into(
    cli: &Cli,
    site: &Site<'_>,
    held: &Receipt,
    recipe: &Path,
    args: &[String],
    action: Option<&str>,
) -> Result<Written> {
    release_first(site, held, |names| {
        // A recipe that cannot be read is the producer's to report.
        let search = cli
            .recipes_path
            .clone()
            .or_else(|| search_folder(recipe, site.root));
        let nodes =
            levitate_recipe::needs::declarations(recipe, search.as_deref()).unwrap_or_default();
        names.retain(|name| {
            nodes.iter().any(|node| {
                node.name() == name
                    && node
                        .producer_digest()
                        .is_ok_and(|digest| digest != held.packages[name].recipe_digest)
            })
        });
    })?;
    let produced = timed("produce", || {
        produce(cli, site.root, held, recipe, args, site.context)
    })?;
    keep_recipes(cli, site, &produced, args);
    let kept = |package: &str, expects: BTreeMap<String, String>| {
        action.map(|action| Change {
            package: package.to_owned(),
            action: action.into(),
            recipe: Some(recipe.to_path_buf()),
            producer_args: args.to_vec(),
            expects,
            written_at: now(),
        })
    };
    let written = write_produced(cli, site, held, &produced, &kept);
    // Written or not, nothing takes the producer's outputs any more. Left
    // behind they cost space only, and the next attempt produces them again.
    let discarded = timed("discard producer output", || {
        discard_outputs(cli, &produced)
    })
    .unwrap_or_else(|error| {
        eprintln!("recipe: warning: {error:#}; 'recipe cleanup' deletes it");
        0
    });
    let mut written = written?;
    written.freed += discarded;
    Ok(written)
}

/// A package that waits for its release to be finished
/// ([`super::release_route::unfinished_by_1_0`]) changes only with that
/// release: its update alone would take files with it that the base lacks.
/// `change` keeps those of them the change is about.
fn release_first(
    site: &Site<'_>,
    held: &Receipt,
    change: impl FnOnce(&mut Vec<String>),
) -> Result<()> {
    let mut names = super::release_route::unfinished_by_1_0(site.root, held);
    if !names.is_empty() {
        change(&mut names);
    }
    anyhow::ensure!(
        names.is_empty(),
        "the system release in {} is only partly installed, and this would change {}, which it still has to update. Finish the release first (`recab update` on an A/B system, `recupdate apply` on one without A/B; no newer release is needed), restart, and run this again.",
        site.place,
        names.join(", ")
    );
    Ok(())
}

/// Once for each root, before its first change by a Recipe that knows of
/// this: set the set-user-ID and set-group-ID bits Recipe up to 0.2.0 left
/// out of the files of the programs in it (its receipt is `held`), which
/// would pass for an administrator's edit. The root is marked then, here or
/// with the change that follows ([`system::written`]), and from there on a
/// missing bit is such an edit.
pub(super) fn repair_modes(root: &Path, held: &Receipt) -> Result<()> {
    if system::modes_checked(root) {
        return Ok(());
    }
    let paths = system::without_set_id(root, held)?;
    if paths.is_empty() {
        return Ok(());
    }
    super::recab_lock::before_write()?;
    system::give_set_id(root, held, &paths)?;
    system::mark_modes_checked(root)?;
    eprintln!(
        "Gave /{} back the set-user-ID or set-group-ID bit the receipt says: missing, as Recipe up to 0.2.0 wrote such files. This root is not looked through for that again; a bit you take away from now on counts as your edit of the file.",
        paths.join(", /"),
    );
    Ok(())
}

/// `recipe --system --root DIR repair-modes`: [`repair_modes`] alone, for the
/// initramfs, which runs it in the root it is about to lock. DIR is always
/// given and never chosen as a change's root is. Unlike a change, it also
/// marks a root in which nothing was missing. It writes nothing but the bits
/// and the mark.
fn repair_modes_command(cli: &Cli) -> Result<()> {
    let dir = cli.root.as_ref().context(
        "repair-modes needs the root to repair: recipe --system --root DIR repair-modes",
    )?;
    let root = std::fs::canonicalize(dir)
        .with_context(|| format!("the root {} does not exist", dir.display()))?;
    // The change lock where there is one. It is not made: in an initramfs
    // /var may be the root's bare folder.
    let lock = producer_dirs(cli)?.0.join("change.lock");
    let _change = if lock.exists() {
        let lock = levitate_recipe::fsx::open_lease(&lock, false)?;
        anyhow::ensure!(
            fs2::FileExt::try_lock_exclusive(&lock).is_ok(),
            "a system change is running; it looks for the missing bits itself"
        );
        Some(lock)
    } else {
        None
    };
    let text = if system::modes_checked(&root) {
        "was looked through before; nothing was done.".to_owned()
    } else if let Some(operation) = system::pending_change(&root) {
        // Its files and its receipt may not be of the same moment.
        format!(
            "has an interrupted system change ({operation}); nothing was done. 'recipe --system recover' comes first."
        )
    } else {
        let held = system::read_receipt(&root)?;
        if held.packages.is_empty() {
            "has no system software; nothing was done.".to_owned()
        } else {
            repair_modes(&root, &held)?;
            if !system::modes_checked(&root) {
                system::mark_modes_checked(&root)?;
            }
            "was looked through for missing set-user-ID and set-group-ID bits.".to_owned()
        }
    };
    finish(
        cli,
        serde_json::json!({"action": "repair-modes", "root": root,
            "modes_checked": system::modes_checked(&root)}),
        format!("{} {text}", root.display()),
    )
}

/// How the A/B record keeps a change: from a name and its details.
type KeptChange<'a> = dyn Fn(&str, BTreeMap<String, String>) -> Option<Change> + 'a;

/// Write what `produced` (a producer run's result) holds into the root.
/// `kept` makes the change the A/B record keeps of it.
fn write_produced(
    cli: &Cli,
    site: &Site<'_>,
    old: &Receipt,
    produced: &serde_json::Value,
    kept: &KeptChange<'_>,
) -> Result<Written> {
    let root = site.root;
    let freed = produced["freed_bytes"].as_u64().unwrap_or(0);
    let present: Vec<String> = produced["system_present"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n["name"].as_str().map(str::to_owned))
        .collect();
    repair_modes(root, old)?;
    if produced["system_producers"]
        .as_array()
        .is_some_and(|p| p.is_empty())
    {
        // Everything it would write is in the root already.
        let name = produced["name"]
            .as_str()
            .or(present.last().map(String::as_str))
            .unwrap_or_default()
            .to_owned();
        if let Some(change) = kept(&name, BTreeMap::new()) {
            remember(cli, site, change, old)?;
        }
        return Ok(Written {
            name,
            expects: BTreeMap::new(),
            kept: Vec::new(),
            beside: Vec::new(),
            created: Vec::new(),
            seeded: Vec::new(),
            present,
            freed,
            receipt: None,
        });
    }
    let mut payloads = system::payloads(produced, site.context)?;
    for p in &payloads {
        anyhow::ensure!(
            p.package.architecture == std::env::consts::ARCH,
            "the recipe builds for {}, this system is {}",
            p.package.architecture,
            std::env::consts::ARCH
        );
    }
    let mut plan = timed("accounts, observe, reconcile", || {
        system::plan(root, old, &mut payloads, None)
    })?;
    let name = produced["name"]
        .as_str()
        .or_else(|| payloads.last().map(|p| p.package.name.as_str()))
        .unwrap()
        .to_owned();
    let bytes: u64 = payloads.iter().map(|p| tree_bytes(&p.root)).sum();
    check_stop(cli)?;
    super::recab_lock::before_write()?;
    // From here on the recipe is finished: nothing of it is in the root
    // before, and all of it is after.
    let _unstoppable = unstoppable(
        cli,
        &format!("Writing {name} into {}", site.place),
        10 + bytes / (50 * 1024 * 1024),
    );
    check_stop(cli)?;
    let expects: BTreeMap<String, String> = payloads
        .iter()
        .map(|p| (p.package.name.clone(), p.package.recipe_digest.clone()))
        .collect();
    let records = Records {
        change: kept(&name, expects.clone()),
        history: history_of(cli, &plan.changes),
        recipes: produced["system_producers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| {
                let producer = &p["producer"];
                Some((
                    producer["recipe_digest"].as_str()?.to_owned(),
                    producer["file_sha256"].as_str().map(str::to_owned),
                    serde_json::from_value(producer["needs"].clone()).ok()?,
                ))
            })
            .collect(),
    };
    let journalled = serde_json::to_value(&records)?;
    let seeded = timed("apply", || {
        system::apply(root, Some(site.state_root), &payloads, &plan, journalled)
    })?;
    let receipt = std::mem::take(&mut plan.receipt);
    // It is in the root: say so in every record before anything else.
    let remembered = record(cli, site, records, None, &receipt);
    system::written(root, plan.beyond_profile(), plan.affects_library_cache())?;
    // Commands of the system profile that come before the root's own on
    // PATH are told once (root-safety design, section 7).
    for found in levitate_recipe::packages::hidden_in_system_profile(
        root,
        payloads.iter().flat_map(|p| {
            p.package
                .files
                .keys()
                .map(|path| (p.package.name.as_str(), path.as_str()))
        }),
    ) {
        if cli.json || cli.machine_events {
            eprintln!("{}", found.event());
        } else {
            eprintln!("{}", found.notice("recipe --system remove"));
        }
    }
    if !seeded.is_empty() {
        eprintln!(
            "Made {} missing state path(s) under {}/var (seeds; never overwritten or removed).",
            seeded.len(),
            site.state_root.display()
        );
    }
    let created = payloads
        .iter()
        .flat_map(|p| {
            p.package
                .accounts
                .iter()
                .map(|a| (p.package.name.clone(), a.clone()))
        })
        .collect::<Vec<_>>();
    tell(&plan, &created);
    remembered.with_context(|| {
        format!(
            "{name} is written into {}, but Recipe cannot record it in other-root.json, so it is lost when `recab copy` overwrites that root",
            site.place
        )
    })?;
    Ok(Written {
        name,
        expects,
        kept: plan.kept.clone(),
        beside: plan.beside.iter().cloned().collect(),
        created,
        seeded,
        present,
        freed,
        receipt: Some(receipt),
    })
}

/// Remove the package `name` from the root of `site`, whose receipt is `old`.
pub(super) fn remove_from(
    cli: &Cli,
    site: &Site<'_>,
    name: &str,
    old: &Receipt,
    args: &[String],
) -> Result<Written> {
    let root = site.root;
    let name = old.find(Path::new(name))?.name.clone();
    anyhow::ensure!(
        name != EFFECTS_PACKAGE,
        "{EFFECTS_PACKAGE} holds the root's caches, made by /{EFFECTS_RECIPE} after each system change; it is not removed by itself"
    );
    anyhow::ensure!(name != BASE_PACKAGE, "{}", base_refusal("removed"));
    anyhow::ensure!(
        name != system::PREVIOUS_KERNEL_PACKAGE,
        "{} keeps the modules of the kernel this system ran before its last update, which stays as the second boot entry; the next update gives them back to the base and removes them",
        system::PREVIOUS_KERNEL_PACKAGE
    );
    anyhow::ensure!(
        sources::tool_programs(&name).is_none()
            || sources::app_update_serial(&old.packages[&name].recipe).is_none(),
        "{name} is a tool of the system itself, updated since its release; removing it would leave the system without it. A newer update or system release replaces it."
    );
    release_first(site, old, |names| names.retain(|waiting| *waiting == name))?;
    repair_modes(root, old)?;
    let mut plan = system::plan(root, old, &mut [], Some(&name))?;
    let had_session = has_session(root);
    check_stop(cli)?;
    super::recab_lock::before_write()?;
    let _unstoppable = unstoppable(cli, &format!("Removing {name} from {}", site.place), 10);
    check_stop(cli)?;
    let records = Records {
        change: Some(Change {
            package: name.clone(),
            action: "remove".into(),
            recipe: None,
            producer_args: args.to_vec(),
            expects: BTreeMap::new(),
            written_at: now(),
        }),
        history: history_of(cli, &plan.changes),
        recipes: Vec::new(),
    };
    system::apply(root, None, &[], &plan, serde_json::to_value(&records)?)?;
    let receipt = std::mem::take(&mut plan.receipt);
    let remembered = record(cli, site, records, None, &receipt);
    system::written(root, plan.beyond_profile(), plan.affects_library_cache())?;
    tell(&plan, &[]);
    if had_session && !has_session(root) {
        eprintln!(
            "{name} was the last desktop in this root: it now starts to a text login. Install a desktop with Recipe to get a graphical session back."
        );
    }
    remembered.with_context(|| {
        format!(
            "{name} is removed from {}, but Recipe cannot record it in other-root.json, so it comes back when `recab copy` overwrites that root",
            site.place
        )
    })?;
    Ok(Written {
        name,
        expects: BTreeMap::new(),
        kept: plan.kept.clone(),
        beside: Vec::new(),
        created: Vec::new(),
        seeded: Vec::new(),
        present: Vec::new(),
        freed: 0,
        receipt: Some(receipt),
    })
}

/// Whether `root` holds a desktop session a login screen can start.
fn has_session(root: &Path) -> bool {
    ["usr/share/wayland-sessions", "usr/share/xsessions"]
        .iter()
        .any(|dir| {
            std::fs::read_dir(root.join(dir)).is_ok_and(|entries| {
                entries
                    .flatten()
                    .any(|entry| entry.path().extension().is_some_and(|x| x == "desktop"))
            })
        })
}

/// The options a producer run is given, from this invocation's.
pub(super) fn producer_args(cli: &Cli) -> Result<Vec<String>> {
    let mut args: Vec<String> = Vec::new();
    let mut push = |a: &str, v: Option<String>| {
        args.push(a.into());
        args.extend(v);
    };
    if let Some(path) = &cli.recipes_path {
        push(
            "--recipes-path",
            Some(std::path::absolute(path)?.to_string_lossy().into_owned()),
        );
    }
    push("--target-os", Some(cli.target_os.clone()));
    push("--target-arch", Some(cli.target_arch.clone()));
    push("--jobs", Some(cli.jobs.to_string()));
    if cli.execution != levitate_recipe::ExecutionMode::Auto {
        push("--execution", Some(cli.execution.as_str().into()));
    }
    for (flag, value) in [
        ("--timeout-secs", cli.timeout_secs),
        ("--memory-mib", cli.memory_mib),
        ("--storage-max-objects", cli.storage_max_objects),
        ("--storage-max-bytes", cli.storage_max_bytes),
        ("--network-max-bytes", cli.network_max_bytes),
    ] {
        if let Some(value) = value {
            push(flag, Some(value.to_string()));
        }
    }
    for (flag, on) in [
        ("--no-network", cli.no_network),
        ("--any-libc", cli.any_libc),
        ("--any-system", cli.any_system),
        ("--no-persist-state", cli.no_persist_state),
        ("--exact-identity", cli.exact_identity),
        ("--machine-events", cli.machine_events),
    ] {
        if on {
            push(flag, None);
        }
    }
    for host in &cli.network_hosts {
        push("--network-host", Some(host.clone()));
    }
    for define in &cli.defines {
        push("--define", Some(define.clone()));
    }
    for input in &cli.inputs {
        let (name, path) = input.split_once('=').context("input must be NAME=PATH")?;
        push(
            "--input",
            Some(format!("{name}={}", std::path::absolute(path)?.display())),
        );
    }
    if let Some(path) = &cli.progress_file {
        push(
            "--progress-file",
            Some(std::path::absolute(path)?.to_string_lossy().into_owned()),
        );
    }
    Ok(args)
}

/// Whether the answer is read by a program: `--json`, a file for it, or
/// standard output that is no terminal.
fn answers_json(cli: &Cli) -> bool {
    cli.json || !std::io::stdout().is_terminal() || cli.json_output.is_some()
}

/// Print a system command's answer. Every one carries `schema_version`.
pub(super) fn finish(cli: &Cli, mut value: serde_json::Value, text: String) -> Result<()> {
    if value.get("schema_version").is_none() {
        value["schema_version"] = levitate_recipe::catalog::SCHEMA_VERSION.into();
    }
    ANSWERED.store(true, Ordering::Relaxed);
    let json = answers_json(cli);
    if let Some(path) = &cli.json_output {
        std::fs::write(path, serde_json::to_string(&value)?)?;
        if !json {
            println!("{text}");
        }
    } else if json {
        writeln!(std::io::stdout(), "{}", serde_json::to_string(&value)?)?;
    } else {
        println!("{text}");
    }
    Ok(())
}

/// The receipt's packages for `--json`: all but the effects package. The
/// base is there with the serial of the release the root at `root` records.
///
/// `from_release` says a package was installed from a release's recipes;
/// `not_in_release` that the root's release source no longer carries it, so
/// it stays as it is until it is removed (no other source updates it).
fn summary(r: &Receipt, root: &Path) -> Vec<serde_json::Value> {
    let release = sources::Release::of(root);
    r.packages
        .values()
        .filter(|p| p.name != EFFECTS_PACKAGE && p.name != system::PREVIOUS_KERNEL_PACKAGE)
        .map(|p| {
            if p.name == BASE_PACKAGE {
                let serial = levitate_recipe::release::installed(root)
                    .ok()
                    .flatten()
                    .map(|i| i.serial);
                return serde_json::json!({"name": p.name, "version": p.version, "serial": serial,
                    "release": true, "recipe": p.recipe, "recipe_digest": p.recipe_digest,
                    "dependencies": p.dependencies});
            }
            // Desktop sessions this package provides: a front end warns
            // before the last package with one is removed.
            let sessions = p
                .files
                .keys()
                .filter(|path| {
                    (path.starts_with("usr/share/wayland-sessions/")
                        || path.starts_with("usr/share/xsessions/"))
                        && path.ends_with(".desktop")
                })
                .count();
            let from_release = sources::installed_from_release(p, release.as_ref());
            let not_in_release = from_release
                && sources::tool_programs(&p.name).is_none()
                && release
                    .as_ref()
                    .is_some_and(|release| release.carries(&p.name).is_none());
            serde_json::json!({"name": p.name, "version": p.version, "recipe": p.recipe,
            "recipe_digest": p.recipe_digest, "dependencies": p.dependencies,
            "sessions": sessions, "from_release": from_release,
            "not_in_release": not_in_release})
        })
        .collect()
}

/// Packages the human list leaves out: the effects caches, the base and the
/// kept modules of the previous kernel.
fn hidden(name: &str) -> bool {
    name == EFFECTS_PACKAGE || name == BASE_PACKAGE || name == system::PREVIOUS_KERNEL_PACKAGE
}

fn list(r: &Receipt) -> String {
    if r.packages.keys().all(|n| hidden(n)) {
        return "  (none)\n".into();
    }
    r.packages
        .values()
        .filter(|p| !hidden(&p.name))
        .map(|p| format!("  {} {}\n", p.name, p.version))
        .collect()
}

/// Software the running system holds that the other root's receipt lacks,
/// without the packages a person is not shown ([`hidden`]).
fn missing_in_other(booted: &Receipt, other: &Receipt) -> Vec<String> {
    booted
        .packages
        .keys()
        .filter(|n| !hidden(n) && !other.packages.contains_key(*n))
        .cloned()
        .collect()
}

/// What a system-installed recipe is, and whether this machine holds the
/// newer copy's files (so its content can be compared without fetching).
struct Candidate {
    entry: serde_json::Value,
    /// The recipe's own digest of content, when its files are here.
    digest: Option<String>,
}

/// The recipe `recipe --system update NAME` would run for `package`, as a
/// catalog entry, without fetching anything: the release's copy of a name it
/// carries, a folder of the recipe collection, the source it was installed
/// from or the only one that holds the name, or the recipe file it was
/// installed from. [`resolve_for`] chooses the same way.
fn update_entry(
    package: &system::Package,
    lookup: &Lookup<'_>,
    catalog: &sources::Catalog,
) -> Result<Option<Candidate>> {
    let local = |file: &Path, search: &Path, source: Option<&str>| -> Result<Candidate> {
        let declaration = levitate_recipe::needs::declaration(file, Some(search))?;
        let mut entry = levitate_recipe::catalog::entry_of(&declaration);
        entry["source"] = source.into();
        Ok(Candidate {
            entry,
            digest: Some(declaration.producer_digest()?),
        })
    };
    let release = lookup.sources.and_then(Sources::release);
    if let Some(release) = release
        && let Some(file) = release.carries(&package.name)
    {
        return local(&file, &release.search(&file), Some(sources::RELEASE)).map(Some);
    }
    let holders = catalog.holders(&package.name);
    let installed_from = lookup
        .sources
        .and_then(|all| all.source_of(&package.recipe));
    // The source it was installed from updates it while that is there, and no
    // other ([`update_path`] chooses the same way).
    let own = installed_from
        .as_deref()
        .filter(|source| catalog.knows(source));
    if let Some((source, problem)) = own.and_then(|own| Some((own, catalog.unread(own)?))) {
        anyhow::bail!("{}", sources::unread_source(source, problem));
    }
    if own.is_none() {
        for folder in lookup.folders {
            let file = folder.join(format!("{}.rhai", package.name));
            if file.is_file() {
                return local(&file, folder, Some(sources::LOCAL)).map(Some);
            }
        }
    }
    // An explicit collection uses no sources, and an update then takes
    // nothing from anywhere else.
    if lookup.sources.is_none() {
        return Ok(None);
    }
    let source = own.or(match holders.as_slice() {
        [only] => Some(only.as_str()),
        _ => None,
    });
    if let Some(source) = source
        && let Some((entry, file)) = catalog.entry(source, &package.name)?
    {
        let version = entry["version"].as_str().unwrap_or_default();
        if own.is_none() {
            sources::not_older(&package.name, &package.version, source, version)?;
        }
        if let Some(file) = file {
            let search = file.parent().unwrap_or(Path::new("/"));
            return local(&file, search, Some(source)).map(Some);
        }
        if let Some(release) = release
            && let Some(reason) = sources::release_refusal(&entry, release)
        {
            anyhow::bail!("{reason}");
        }
        return Ok(Some(Candidate {
            entry,
            digest: None,
        }));
    }
    if package.recipe.is_file() {
        let search = package.recipe.parent().unwrap_or(Path::new("/"));
        return local(&package.recipe, search, installed_from.as_deref()).map(Some);
    }
    if own.is_none() && holders.len() > 1 {
        anyhow::bail!(
            "{} is in more than one source, and the one it was installed from is not known; name the one you mean: {}",
            package.name,
            holders
                .iter()
                .map(|source| format!("{source}:{}", package.name))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(None)
}

/// Put what waits in the A/B record into `receipt`, the other root's: a copy
/// wiped it there, and the next system change writes it again before anything
/// else. Nothing is written here. A waiting recipe that cannot be read is a
/// problem of its own.
pub(super) fn with_waiting(
    cli: &Cli,
    roots: &Roots,
    receipt: &mut Receipt,
    problems: &mut Vec<serde_json::Value>,
) -> Result<()> {
    let changes = load_record(cli)?.changes;
    if changes.is_empty() {
        return Ok(());
    }
    let booted = system::read_receipt(&roots.booted)?;
    let release = release_of(false, &roots.other);
    let discarded = discarded_before();
    for change in changes {
        if state(&change, &booted, receipt) != State::Wiped
            || discarded.is_some_and(|before| change.written_at <= before)
        {
            continue;
        }
        if change.action == "remove" {
            receipt.packages.remove(&change.package);
            continue;
        }
        let Some(recipe) = &change.recipe else {
            continue;
        };
        let recipe = &sources::recorded(recipe, release.as_ref());
        let read = || -> Result<Vec<system::Package>> {
            let search = change
                .producer_args
                .iter()
                .position(|arg| arg == "--recipes-path")
                .and_then(|at| change.producer_args.get(at + 1))
                .map(PathBuf::from)
                .or_else(|| search_folder(recipe, &roots.other));
            levitate_recipe::needs::declarations(recipe, search.as_deref())?
                .iter()
                .filter(|node| change.expects.contains_key(node.name()))
                .map(|node| {
                    Ok(system::Package {
                        name: node.name().to_owned(),
                        version: node.version().unwrap_or_default().to_owned(),
                        recipe: node.recipe.clone(),
                        recipe_digest: node.producer_digest()?,
                        architecture: std::env::consts::ARCH.into(),
                        target: String::new(),
                        dependencies: Vec::new(),
                        files: BTreeMap::new(),
                        accounts: Vec::new(),
                    })
                })
                .collect()
        };
        match read() {
            Ok(packages) => receipt
                .packages
                .extend(packages.into_iter().map(|p| (p.name.clone(), p))),
            Err(error) => problems.push(serde_json::json!({"name": change.package,
                "problem": format!("it waits to be written into the other root again, and its recipe {} cannot be read: {error:#}", recipe.display())})),
        }
    }
    Ok(())
}

/// `recipe --system updates --json`: what `recipe --system update` would
/// change in the root system changes go to, from the recipes as last fetched.
/// It only reads: nothing is fetched, run or written, and it waits for no
/// lock. What the newer recipe newly asks for is known only for a package
/// whose installed recipe's NEEDS Recipe recorded when it installed it.
fn updates_command(cli: &Cli) -> Result<()> {
    let mut problems = Vec::new();
    let ab = cli.root.is_none() && immutable();
    let (root, label, receipt) = if ab {
        let roots = roots_to_read()?;
        let mut receipt = system::read_receipt(&roots.other)?;
        with_waiting(cli, &roots, &mut receipt, &mut problems)?;
        (roots.other, Some(roots.other_name), receipt)
    } else {
        let dir = cli.root.clone().unwrap_or_else(|| {
            std::env::var_os("RECIPE_BOOTED_ROOT").map_or_else(|| "/".into(), PathBuf::from)
        });
        let root = std::fs::canonicalize(&dir)
            .with_context(|| format!("the root {} does not exist", dir.display()))?;
        let receipt = system::read_receipt(&root)?;
        (root, None, receipt)
    };
    let release = release_of(cli.root.is_some(), &root);
    let recorded = system_records::recipes(cli).unwrap_or_else(|error| {
        eprintln!("recipe: warning: {error:#}; what the installed recipes asked for is not known");
        BTreeMap::new()
    });
    let carried = release.clone();
    let all = Sources::new(&store(cli)?)
        .with_release(move || carried.clone())
        .for_system_change();
    let paths = folders(cli)?;
    let lookup = Lookup {
        folders: &paths,
        sources: (!explicit(cli)).then_some(&all),
        purpose: sources::Purpose::Look,
        system: true,
    };
    let catalog = sources::Catalog::read(lookup.sources);
    let mut updates = Vec::new();
    let mut unknown = Vec::new();
    // A source's list matters when a program is looked for in the sources.
    let mut looked = false;
    // A tool still in the base is no package yet: only a signed update of it
    // is something to say.
    if let Some(release) = &release
        && !explicit(cli)
    {
        for tool in sources::base_tools(&receipt) {
            let Some((file, version)) = release.update(tool) else {
                continue;
            };
            match levitate_recipe::needs::declaration(&file, Some(&release.path)) {
                Ok(update) => updates.push(serde_json::json!({"name": tool,
                    "source": sources::RELEASE,
                    "from": release.title,
                    "to": update.version().unwrap_or_default(),
                    "reason": "version",
                    "app_version": version,
                    // It replaces files of the base, which asked for nothing.
                    "changes": levitate_recipe::updates::changes(&update.needs, &update.needs),
                    "changes_known": true})),
                Err(error) => problems
                    .push(serde_json::json!({"name": tool, "problem": format!("{error:#}")})),
            }
        }
    }
    for package in receipt.packages.values() {
        if hidden(&package.name) {
            continue;
        }
        // The release carries it: it is at the release's version, and only a
        // newer release changes it, or a signed app update.
        let signed = release
            .as_ref()
            .and_then(|release| release.update(&package.name))
            .map(|(_, version)| version);
        if stays(cli, Path::new(&package.name), &receipt, &root).is_some()
            || (signed.is_none() && sources::installed_from_release(package, release.as_ref()))
        {
            continue;
        }
        let found = update_entry(package, &lookup, &catalog);
        looked |=
            !matches!(&found, Ok(Some(candidate)) if candidate.entry["source"] == sources::LOCAL);
        let candidate = match found {
            Ok(Some(candidate)) => candidate,
            Ok(None) => {
                problems.push(serde_json::json!({"name": package.name,
                "problem": if catalog.missing.is_empty() {
                    "no recipe for it is in the collection or the sources any more"
                } else {
                    "no recipe for it is in the collection or the sources whose list is here"
                }}));
                continue;
            }
            Err(error) => {
                problems.push(
                    serde_json::json!({"name": package.name, "problem": format!("{error:#}")}),
                );
                continue;
            }
        };
        let entry = &candidate.entry;
        let to = entry["version"].as_str().unwrap_or_default();
        let record = recorded.get(&package.recipe_digest);
        // A source publishes the SHA-256 of each recipe file; a folder or the
        // release only has the file itself. Either tells whether the recipe
        // changed although its version did not.
        let published = entry["files"][0]["sha256"].as_str();
        let taken = record
            .and_then(|record| record.file_sha256.clone())
            .or_else(|| sources::origin(&package.recipe).map(|origin| origin.sha256));
        let reason = if !to.is_empty() && to != package.version {
            "version"
        } else if let Some(digest) = &candidate.digest {
            if *digest == package.recipe_digest {
                continue;
            }
            "recipe"
        } else {
            match (published, &taken) {
                (Some(published), Some(taken)) if published != taken => "recipe",
                (Some(_), Some(_)) => continue,
                // Saying nothing would read as "it is current".
                _ => {
                    unknown.push(serde_json::json!({"name": package.name,
                        "reason": format!("Recipe has no record of the recipe file {} {} was installed from, so it cannot tell whether {} changed that recipe without changing the version", package.name, package.version, entry["source"].as_str().unwrap_or("its source"))}));
                    continue;
                }
            }
        };
        let before = record.map(|record| &record.needs);
        let after: Option<Needs> = serde_json::from_value(entry["needs"].clone()).ok();
        let (changes, known) = match (before, &after) {
            (Some(before), Some(after)) => (
                serde_json::to_value(levitate_recipe::updates::changes(before, after))?,
                true,
            ),
            // Installed before Recipe kept this: say that it is not known,
            // never that nothing is asked for.
            _ => (serde_json::Value::Null, false),
        };
        if !known {
            unknown.push(serde_json::json!({"name": package.name,
                "reason": "Recipe has no record of what the installed recipe asked for, so what the newer one newly asks for is not known, which is not the same as nothing"}));
        }
        updates.push(serde_json::json!({"name": package.name,
            "source": entry["source"],
            "from": package.version,
            "to": if to.is_empty() { package.version.as_str() } else { to },
            "reason": reason,
            "app_version": signed,
            "changes": changes,
            "changes_known": known}));
    }
    if looked {
        for (source, problem) in &catalog.missing {
            problems
                .push(serde_json::json!({"name": source, "source": source, "problem": problem}));
        }
    }
    let place = match &label {
        Some(name) => format!("the other root ({name}, {})", root.display()),
        None => format!("the root {}", root.display()),
    };
    let mut text = format!("System updates in {place}:");
    if updates.is_empty() {
        text.push_str(if problems.is_empty() && unknown.is_empty() {
            "\n  Every installed program is at its recipe's version."
        } else {
            "\n  None found."
        });
    }
    for update in &updates {
        text.push_str(&format!(
            "\n  {} {} -> {}{} ({})",
            update["name"].as_str().unwrap_or("?"),
            update["from"].as_str().unwrap_or("?"),
            update["to"].as_str().unwrap_or("?"),
            update["app_version"]
                .as_str()
                .map(|version| format!(", which is {version}, signed like a release"))
                .unwrap_or_default(),
            if update["reason"] == "version" {
                "a newer version"
            } else {
                "another recipe file, the same version"
            }
        ));
    }
    for (line, field) in problems
        .iter()
        .map(|line| (line, "problem"))
        .chain(unknown.iter().map(|line| (line, "reason")))
    {
        text.push_str(&format!(
            "\n  {}: {}",
            line["name"].as_str().unwrap_or("?"),
            line[field].as_str().unwrap_or_default()
        ));
    }
    let mut value = serde_json::json!({
        "root": root,
        "root_name": label,
        "upstream_checked": false,
        "updates": updates,
        "problems": problems,
        "unknown_changes": unknown,
    });
    pending_report(cli, &root, false);
    noted(&mut value, &mut text);
    finish(cli, value, text)
}

/// `recipe --system history --json`: every system change Recipe recorded,
/// newest first, with the root it went into. The log is in the records of the
/// root asked for (`--root DIR`), else in `/var/lib/recipe` on the `/var`
/// both roots share; reading it needs neither recab nor a lock.
fn history_command(cli: &Cli) -> Result<()> {
    if let Some(dir) = &cli.root {
        anyhow::ensure!(dir.is_dir(), "the root {} does not exist", dir.display());
    }
    let entries = system_records::history(cli)?;
    let text = if entries.is_empty() {
        "No system change has been recorded yet.".to_owned()
    } else {
        entries
            .iter()
            .map(history_line)
            .collect::<Vec<_>>()
            .join("\n")
    };
    finish(
        cli,
        serde_json::json!({"schema_version": 1, "history": entries}),
        text,
    )
}

/// Run a system-scope command. Returns true when it was handled here, false
/// when the ordinary route applies.
pub(crate) fn route(cli: &mut Cli) -> Result<bool> {
    let handled = route_system(cli);
    if let Err(error) = &handled {
        unanswered(cli, error);
    }
    handled
}

fn route_system(cli: &mut Cli) -> Result<bool> {
    // What a journalled change records, and how its messages name the
    // command to run.
    system::describe_change(&command_prefix(cli), &operation_of(cli));
    if cli.no_space_check {
        system::skip_space_check();
    }
    if let Commands::Replay { receipt, plan } = &cli.command {
        super::replay::replay(cli, receipt, plan)?;
        return Ok(true);
    }
    if cli.system {
        match &cli.command {
            // The catalog as a system change on the target root sees it.
            Commands::List => return Ok(false),
            Commands::Recover { abandon } => {
                recover_command(cli, *abandon)?;
                return Ok(true);
            }
            Commands::RepairModes => {
                repair_modes_command(cli)?;
                return Ok(true);
            }
            Commands::ApplyRelease { folder, reinstall } => {
                let folder = folder.clone();
                let reinstall = *reinstall;
                // Into the other root of an A/B system: recab's lock first,
                // then the change lock, and the marks around the writes. No
                // `recab other-prepare`: `recab update`, which runs this, has
                // made its own copy of the running system, and an interrupted
                // release is finished in the root as it is.
                let ab = cli.root.is_none() && immutable();
                if ab {
                    super::recab_lock::recab_lock(true)?;
                }
                let _change = change_lock(cli, true)?;
                let _marks = ab.then(super::recab_lock::WriteMarks::new);
                super::release_route::apply_release(cli, &folder, reinstall)?;
                return Ok(true);
            }
            Commands::RecordBase { release } => {
                let release = release.clone();
                let _change = change_lock(cli, true)?;
                super::release_route::record_base(cli, &release)?;
                return Ok(true);
            }
            Commands::ReleaseState => {
                super::release_route::release_state(cli)?;
                return Ok(true);
            }
            Commands::CheckLibraries => {
                // Reads only: no lock, no recab. The root the programs run in: --root, else the
                // running root.
                let root = cli.root.clone().unwrap_or_else(|| {
                    std::env::var_os("RECIPE_BOOTED_ROOT").map_or_else(|| "/".into(), PathBuf::from)
                });
                let receipt = system::read_receipt(&root)?;
                let report = levitate_recipe::libraries::check(&root, &receipt);
                let text = if report.broken.is_empty() {
                    format!(
                        "Every installed program in {} finds the libraries it needs.",
                        root.display()
                    )
                } else {
                    report
                        .broken
                        .iter()
                        .map(|b| b.message())
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                finish(cli, serde_json::to_value(&report)?, text)?;
                return Ok(true);
            }
            Commands::Install {
                recipe, more, keep, ..
            } => {
                anyhow::ensure!(!keep.keep, "{}", KEEP_REFUSAL);
                for recipe in std::iter::once(recipe).chain(more) {
                    anyhow::ensure!(
                        stem(recipe) != BASE_PACKAGE,
                        "{}",
                        base_refusal("installed")
                    );
                }
            }
            Commands::Update {
                recipe, more, keep, ..
            } => {
                anyhow::ensure!(!keep.keep, "{}", KEEP_REFUSAL);
                for recipe in std::iter::once(recipe).chain(more) {
                    anyhow::ensure!(stem(recipe) != BASE_PACKAGE, "{}", base_refusal("updated"));
                }
            }
            // It only reads, so it waits for no lock and settles nothing.
            Commands::Updates { upstream, .. } => {
                anyhow::ensure!(
                    !upstream,
                    "asking upstream applies to software installed for one user; --system updates says what 'recipe --system update' would change in the root system changes go to"
                );
                updates_command(cli)?;
                return Ok(true);
            }
            // The log is in the records of the root asked for, and reading it
            // needs neither recab nor a lock.
            Commands::History => {
                history_command(cli)?;
                return Ok(true);
            }
            _ => {}
        }
    }
    let command = match &cli.command {
        Commands::Install { recipe, .. } => Some(Some(recipe.clone())),
        Commands::Update { recipe, .. } | Commands::Remove { recipe, .. } => {
            Some(Some(recipe.clone()))
        }
        Commands::Installed => Some(None),
        Commands::State { recipe } => Some(Some(recipe.clone())),
        _ => None,
    };
    let ab = immutable();
    let wanted = cli.system
        || (!cli.no_activate
            && command.is_some()
            && cli.package_root.is_none()
            && unsafe { libc::geteuid() } == 0
            && ab);
    if !wanted {
        anyhow::ensure!(
            !cli.command.without_copy(),
            "--without-copy belongs to system changes (recipe --system install, update or remove): it goes on although the other root lacks changes of the running one. For your own software, run the command without it. Nothing was started."
        );
        return Ok(false);
    }
    if let Commands::Remove { more, .. } = &cli.command {
        anyhow::ensure!(
            more.is_empty(),
            "a system change removes one program at a time; give 'recipe --system remove' one name. Nothing was removed."
        );
    }
    // It would hold for the recipes named and not for the rest of the change.
    anyhow::ensure!(
        cli.command.approvals().is_empty(),
        "--approve applies to software installed for one user: a system change also runs the root's effects recipe, and first finishes an earlier change that was cut off, with recipes nobody named. Nothing was started."
    );
    let recipe = command.context(
        "--system supports install, update, remove, installed, state, updates and history",
    )?;
    // A change waits for the one running; a report (installed, state) never
    // waits: it takes the lock only to settle the other root below, and skips
    // that while a change runs. On the A/B route recab's lock comes first,
    // always (`recab_lock`): a change waits for a copy or update.
    let reporting = matches!(cli.command, Commands::Installed | Commands::State { .. });
    // Before any lock, fetch or write: a change into a root that lacks
    // something of the running one is consented to first.
    let consented = !reporting && ab && cli.root.is_none() && behind::ask(cli)?;
    let _change = if reporting {
        None
    } else {
        if ab && cli.root.is_none() {
            super::recab_lock::recab_lock(true)?;
        }
        change_lock(cli, true)?
    };
    if let Some(dir) = cli.root.clone() {
        // A root that is not running (an installer's target, an image tree).
        root_route(cli, &dir, "target", recipe)?;
        return Ok(true);
    }
    if !ab {
        // One root, the running one, and no recab: the change is written into
        // it with its receipt, like any root.
        let booted =
            std::env::var_os("RECIPE_BOOTED_ROOT").map_or_else(|| "/".into(), PathBuf::from);
        root_route(cli, &booted, "running", recipe)?;
        return Ok(true);
    }
    // A change that was cut off is finished first: `recab other-prepare` and
    // the pause are about a whole other root. Then the pause, if one is due,
    // rests on a full check.
    let mut cut_off = false;
    if !reporting {
        let mut status = recab_status()?;
        if status["unfinished"] == "recipe" {
            cut_off = finish_cut_off(cli)?;
            status = recab_status()?;
        }
        if !consented {
            behind::compare(&status)?;
        }
    }
    let prepared = if !reporting && takes(cli) {
        super::recab_lock::other_prepare()?
    } else {
        Default::default()
    };
    // A copy is told at once: the older system is gone. What recab only
    // notes is not said on top of the pause's facts.
    if prepared.copied
        && let Some(note) = &prepared.note
    {
        eprintln!("{note}");
    }
    let mut roots = if reporting {
        roots_to_read()?
    } else {
        roots()?
    };
    // Both of the next steps, settling and recovery, write into the other
    // root.
    if !reporting && !prepared.copied {
        roots.spoken = behind::check(cli, &roots.status, consented)?;
    }
    if !prepared.copied
        && !roots.spoken
        && let Some(note) = &prepared.note
    {
        eprintln!("{note}");
    }
    // Settling writes the other root and the record: only under the locks,
    // and a report skips it while recab (copy or update) or a change holds
    // one; recab's lock is tried first. A caller that may not take the change
    // lock (a person, who reads the system's records) may not write either:
    // it reports only.
    let (_report_lock, busy, only_reads) = if reporting && !roots.only_reads {
        if !super::recab_lock::recab_lock(false).unwrap_or(true) {
            (None, true, false)
        } else {
            match change_lock(cli, false) {
                Ok(Some(lock)) => (Some(lock), false, false),
                Ok(None) => {
                    super::recab_lock::release();
                    (None, true, false)
                }
                Err(_) => (None, false, true),
            }
        }
    } else {
        (None, false, roots.only_reads)
    };
    // Accounts go into this computer's settings and the other root's own
    // files; recab hears of the writes into the other root.
    system::share_accounts(&roots.booted, &roots.other_name);
    let _marks = super::recab_lock::WriteMarks::new();
    // A change first undoes or finishes an interrupted one in the other
    // root; a report only tells of it and writes nothing there.
    let (journal, finished) = if reporting {
        let journal = pending_report(cli, &roots.other, _report_lock.is_some());
        (journal, false)
    } else {
        (false, recover_first(cli, &Site::other(&roots))?)
    };
    let Settled { failed, rewrote } = if busy {
        eprintln!(
            "A system change is running; this reports the roots as they are now, without first writing again what a copy wiped from the other root."
        );
        Settled::default()
    } else if journal || only_reads {
        Settled::default()
    } else {
        match settle(cli, &roots, skipped(&cli.command).as_deref()) {
            Ok(settled) => settled,
            // A report still prints when recab refuses the write (the booted
            // root is not the boot default yet); a change stops with exit 21.
            Err(error) if reporting && super::recab_lock::refused(&error) => {
                eprintln!(
                    "The running root is not the boot default yet, so this reports the roots as they are now, without first writing again what a copy wiped from the other root."
                );
                Settled::default()
            }
            Err(error) => return Err(error),
        }
    };
    let booted = system::read_receipt(&roots.booted)?;
    match &cli.command {
        Commands::Installed => report(cli, &roots, &booted, &failed)?,
        Commands::State { .. } => program_state(cli, &roots, &booted, &recipe.unwrap(), &failed)?,
        _ => {
            if let Some((package, why)) = failed.first() {
                anyhow::bail!(
                    "{package} was in the other root and is gone, and writing it again failed: {why}\nThe system change you asked for was not made."
                );
            }
            let rewrote = rewrote || cut_off || finished;
            if !forget_waiting(cli, &roots, rewrote)? {
                change(cli, &Site::other(&roots), Some(&roots), rewrote)?
            }
        }
    }
    Ok(true)
}

/// recab knows of a Recipe change into the other root that was cut off: finish
/// or undo it, as [`recover_first`] does, and tell recab the root is whole,
/// also when no journal was left. True as there. What it leaves to do (the
/// root's effects) is marked in that root, for whichever change comes next.
fn finish_cut_off(cli: &Cli) -> Result<bool> {
    let roots = roots()?;
    system::share_accounts(&roots.booted, &roots.other_name);
    let _marks = super::recab_lock::WriteMarks::new();
    super::recab_lock::before_write()?;
    recover_first(cli, &Site::other(&roots))
}

/// Whether the running system has something to do for this change, which is
/// what a fresh copy of it would have: a name nobody knows must not cost the
/// other root, and with it the way back.
fn takes(cli: &Cli) -> bool {
    let Some((action, names)) = asked(&cli.command) else {
        return false;
    };
    let root = booted_root();
    let site = Site::single(&root, "the running system".into());
    system::read_receipt(&root).is_ok_and(|held| {
        names.iter().any(|named| {
            matches!(
                prepare(cli, &site, action, named, &held),
                Ok(Prepared::Run(_))
            )
        })
    })
}

/// The lock that lets one command write system state at a time: a root's
/// receipt (a change reads it once and writes it back as it changed it; a
/// second writer in between would be lost from it), Recipe's A/B record and
/// the system producer's state. Taken once per process, in [`route`], and
/// held until the command ends. With `wait`, waits for the command holding
/// it; without, returns None while one does.
pub(super) fn change_lock(cli: &Cli, wait: bool) -> Result<Option<std::fs::File>> {
    use fs2::FileExt;
    let (base, _, _) = producer_dirs(cli)?;
    levitate_recipe::fsx::shared_dir(&base)?;
    let lock = levitate_recipe::fsx::open_lease(&base.join("change.lock"), true)?;
    if lock.try_lock_exclusive().is_err() {
        if !wait {
            return Ok(None);
        }
        eprintln!("Waiting for another system change to finish...");
        super::recab_lock::wait_for(&lock)
            .context("waiting for another system change to finish; nothing was changed")?;
    }
    // Only root opens the lock, so nobody else can hold it; everyone may read
    // who does. Only reports read it: a full disk must not stop the removal
    // that makes room.
    if let Err(error) = note_holder(&base.join(CHANGE_HOLDER)) {
        eprintln!(
            "recipe: warning: cannot note which process makes this change, so a report cannot tell that it is running: {error:#}"
        );
    }
    Ok(Some(lock))
}

/// Beside the change lock: the process that took it last, `PID START NAMESPACE`
/// (the inode of its process-number namespace).
const CHANGE_HOLDER: &str = "change.holder";

/// Write this process as the holder of the change lock. What cannot be written
/// leaves an empty note, not that of an earlier holder.
fn note_holder(path: &Path) -> Result<()> {
    let pid = std::process::id();
    let note = format!(
        "{pid} {} {}",
        started(pid).unwrap_or_default(),
        pid_namespace().unwrap_or_default()
    );
    let temp = path.with_extension("new");
    let written = levitate_recipe::fsx::shared_file(&temp).and_then(|mut file| {
        let written = file.write_all(note.as_bytes());
        std::fs::rename(&temp, path)?;
        Ok(written?)
    });
    if written.is_err() && path.exists() {
        std::fs::File::create(path)?;
    }
    written
}

/// The namespace this process's numbers of processes are of.
fn pid_namespace() -> Option<u64> {
    let namespace = std::fs::metadata("/proc/self/ns/pid").ok()?;
    Some(std::os::unix::fs::MetadataExt::ino(&namespace))
}

/// When the process `pid` started, in the kernel's ticks, so that another one
/// with the same number is told apart; None when it ended or cannot be seen.
fn started(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The second field, the program's name, may hold anything but is in
    // brackets. After it: the state (field 3), ... the start (field 22).
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    (!matches!(*fields.first()?, "Z" | "X")).then(|| fields.get(19).map(|s| (*s).to_owned()))?
}

/// Whether another command makes a system change now, for a report: from the
/// note of the lock's holder, without a lock, so anyone may ask. None when the
/// note does not tell: its process is of another process-number namespace (a
/// container), or it could not be written.
fn change_running(cli: &Cli) -> Option<bool> {
    let Some(note) = producer_dirs(cli)
        .ok()
        .and_then(|(base, _, _)| std::fs::read_to_string(base.join(CHANGE_HOLDER)).ok())
    else {
        // No change was ever begun with this package root.
        return Some(false);
    };
    let mut fields = note.split(' ');
    let pid = fields.next()?.parse::<u32>().ok()?;
    let start = fields.next()?;
    if fields.next()?.parse::<u64>().ok()? != pid_namespace()? {
        return None;
    }
    Some(match started(pid) {
        Some(now) => now == start,
        // Processes of others may be hidden (`hidepid`), but not that they are.
        None => {
            let signalled = unsafe { libc::kill(pid as libc::pid_t, 0) };
            signalled != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        }
    })
}

/// A system change keeps no material: its producer's downloads and build
/// material go once its outputs are published (decision 23).
const KEEP_REFUSAL: &str = "a system change keeps no downloads or build material: its producer run deletes them once the change is produced; --keep applies to a person's own installs (recipe install NAME --keep)";

/// A removal does not first re-apply the package it removes.
fn skipped(command: &Commands) -> Option<String> {
    match command {
        Commands::Remove { recipe, .. } => Some(stem(recipe)),
        _ => None,
    }
}

fn stem(recipe: &Path) -> String {
    let text = recipe
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    match text.split_once(':') {
        Some((source, name)) if levitate_recipe::catalog::is_source_name(source) => name.to_owned(),
        _ => text,
    }
}

/// Whether the answer of this command is out. A change that fails before it
/// comes to its recipes still names each of them ([`unanswered`]).
static ANSWERED: AtomicBool = AtomicBool::new(false);
/// Whether the last word on the one recipe asked for was said already: its
/// own run told the front end how it failed.
static TOLD: AtomicBool = AtomicBool::new(false);

/// Whether the event that ends this command is out already.
pub(super) fn told() -> bool {
    TOLD.load(Ordering::Relaxed)
}

/// The operation of a change and the recipes it names; None for any other
/// command.
fn asked(command: &Commands) -> Option<(&'static str, Vec<PathBuf>)> {
    let (action, first, more): (_, _, &[PathBuf]) = match command {
        Commands::Install { recipe, more, .. } => ("install", recipe, more),
        Commands::Update { recipe, more, .. } => ("update", recipe, more),
        Commands::Remove { recipe, .. } => ("remove", recipe, &[]),
        _ => return None,
    };
    Some((
        action,
        std::iter::once(first).chain(more).cloned().collect(),
    ))
}

/// A change that ended in `error` before it came to its recipes (a lock it
/// did not get, an earlier change it could not write again): its answer
/// names each of them all the same.
fn unanswered(cli: &Cli, error: &anyhow::Error) {
    let Some((action, names)) = asked(&cli.command) else {
        return;
    };
    if ANSWERED.load(Ordering::Relaxed) || !answers_json(cli) {
        return;
    }
    let mut outcomes = Outcomes::new(action, names.len() == 1);
    for name in &names {
        outcomes.failed(&stem(name), anyhow::anyhow!("{error:#}"));
    }
    let mut value = serde_json::json!({"packages": []});
    outcomes.fill(&mut value);
    if let Some(behind) = error.downcast_ref::<Behind>() {
        value["failure"] = behind.json();
    }
    if let Err(error) = finish(cli, value, String::new()) {
        eprintln!("recipe: warning: {error:#}");
    }
}

/// What each recipe named turned out to be, before anything ran.
enum Prepared {
    /// The recipe to run; for a removal, the package to remove.
    Run(PathBuf),
    /// An update of a package the root's release no longer carries: it
    /// changes only with a system release.
    NotInRelease {
        package: String,
        version: String,
        why: String,
    },
    Failed(anyhow::Error),
}

fn prepare(
    cli: &Cli,
    site: &Site<'_>,
    action: &str,
    named: &Path,
    held: &Receipt,
) -> Result<Prepared> {
    let installed = held
        .find(named)
        .or_else(|_| held.find(Path::new(&stem(named))));
    if action == "update"
        && installed.is_err()
        && !explicit(cli)
        && let Some(tool) = sources::base_tools(held).find(|tool| *tool == stem(named))
    {
        // It is in the base, as the release brought it: its first signed
        // update makes it a package.
        let update = release_of(cli.root.is_some(), site.root)
            .and_then(|release| release.update(tool).map(|(file, _)| file));
        return update.map(Prepared::Run).with_context(|| {
            format!(
                "{tool} is as this system's release brought it, and no signed update of it is here; `recupdate app-updates` looks for one"
            )
        });
    }
    if action != "install" && installed.is_err() {
        anyhow::bail!("{} is not installed in {}", stem(named), site.place);
    }
    if action == "remove" {
        return Ok(Prepared::Run(installed?.name.clone().into()));
    }
    if action == "update"
        && let Some((package, why)) = stays(cli, named, held, site.root)
    {
        return Ok(Prepared::NotInRelease {
            version: held.packages[&package].version.clone(),
            package,
            why,
        });
    }
    resolve_for(cli, named, action, held, &site.place, site.root).map(Prepared::Run)
}

/// Whether the root holds what `recipe` makes already, so running it writes
/// nothing.
fn holds(held: &Receipt, recipe: &Path, root: &Path) -> bool {
    levitate_recipe::needs::declaration(recipe, search_folder(recipe, root).as_deref())
        .and_then(|declaration| {
            let digest = declaration.producer_digest()?;
            Ok(held
                .packages
                .get(declaration.name())
                .is_some_and(|package| package.recipe_digest == digest))
        })
        .unwrap_or(false)
}

/// Install, update or remove programs in the root of `site`; `roots` are both
/// roots of an A/B system. Every recipe is a change of its own: an update goes
/// on after a failure, an install ends at it. A stop takes effect before
/// anything of the running recipe is written, else before the next recipe.
/// `rewrote`: the root was written before this already ([`settle`],
/// [`recover_first`]).
fn change(cli: &Cli, site: &Site<'_>, roots: Option<&Roots>, rewrote: bool) -> Result<()> {
    let (action, names) = asked(&cli.command).context("not a change")?;
    let mut held = system::read_receipt(site.root)?;
    // What the person consented to is not said again.
    if let Some(roots) = roots.filter(|roots| !roots.spoken) {
        let lacking = missing_in_other(&system::read_receipt(&roots.booted)?, &held);
        if !lacking.is_empty() {
            eprintln!(
                "The running system has {}, which the other root ({}) does not; `recab copy` makes the other root a copy of the running system.",
                lacking.join(", "),
                roots.other_name
            );
        }
    }
    let args = producer_args(cli)?;
    let before = held.clone();
    // Every name resolved before anything runs: the plan event lists all of
    // them, and a name with no recipe is that recipe's own failure. A name
    // given twice is one recipe.
    let mut prepared: Vec<(String, Prepared)> = Vec::new();
    for named in &names {
        let name = stem(named);
        let this = prepare(cli, site, action, named, &held).unwrap_or_else(Prepared::Failed);
        let again = prepared.iter().any(|(other, that)| match (&this, that) {
            (Prepared::Run(this), Prepared::Run(that)) => this == that,
            _ => *other == name,
        });
        if !again {
            prepared.push((name, this));
        }
    }
    if names.len() > 1 {
        let plan: Vec<serde_json::Value> = prepared
            .iter()
            .map(|(named, this)| {
                let steps = match this {
                    Prepared::Run(path) => levitate_recipe::needs::declaration(
                        path,
                        search_folder(path, site.root).as_deref(),
                    )
                    .map(|declaration| declaration.declared.steps())
                    .unwrap_or_default(),
                    _ => Vec::new(),
                };
                serde_json::json!({"name": named, "steps": steps})
            })
            .collect();
        event(cli, serde_json::json!({"event": "plan", "recipes": plan}));
    }
    let single = names.len() == 1;
    let mut outcomes = Outcomes::new(action, single);
    let first = match prepared.first() {
        Some((_, Prepared::NotInRelease { package, .. })) => package.clone(),
        Some((named, _)) => named.clone(),
        None => String::new(),
    };
    let mut all: Vec<Written> = Vec::new();
    let mut removed = false;
    // Why no more recipes can run: recab's refusal (it refuses every write of
    // this run alike), a failed install, or a root that cannot be read.
    let mut refused: Option<anyhow::Error> = None;
    let mut ended: Option<String> = None;
    let batch_mode = action != "remove"
        && prepared
            .iter()
            .filter(|(_, p)| matches!(p, Prepared::Run(_)))
            .count()
            > 1;
    let mut batch_items: Vec<ProducedBatchItem> = Vec::new();
    // With what the batch's earlier recipes produced ([`ProducedBatchItem::enter`]).
    let mut batch_held = held.clone();
    for (named, this) in prepared {
        if check_stop(cli).is_err() {
            outcomes.not_begun(&named);
            continue;
        }
        if let Some(why) = &ended {
            outcomes.failed(&named, anyhow::anyhow!("{why}"));
            continue;
        }
        if batch_mode {
            match this {
                Prepared::NotInRelease {
                    package,
                    version,
                    why,
                } => {
                    eprintln!("{why}");
                    outcomes.not_in_release(&named, &package, &version, &why);
                    if cli.machine_events && !single {
                        recipe_ended(&named, Ok(()));
                    }
                }
                Prepared::Failed(error) => {
                    if action == "install" && ended.is_none() {
                        ended = Some(format!("not begun, because {named} failed before it"));
                    }
                    outcomes.failed(&named, error);
                }
                Prepared::Run(path) => {
                    match produce_for_batch(cli, site, &batch_held, &named, &path, &args) {
                        Ok(item) => {
                            item.enter(&mut batch_held);
                            batch_items.push(item);
                        }
                        Err(error) => {
                            if action == "install" && ended.is_none() {
                                ended =
                                    Some(format!("not begun, because {named} failed before it"));
                            }
                            let own = error.downcast_ref::<ProducerFailure>();
                            let said = own.is_some_and(|failure| failure.told);
                            if cli.machine_events {
                                let step = own.and_then(|f| f.step.as_deref());
                                failed_step(&named, step.unwrap_or("install"), &error);
                            }
                            if !said {
                                if cli.machine_events {
                                    recipe_ended(&named, Err(&error));
                                }
                                eprintln!("{named} was not {}: {error:#}", past(action));
                            }
                            outcomes.failed(&named, error);
                        }
                    }
                }
            }
            continue;
        }
        let written = match this {
            Prepared::NotInRelease {
                package,
                version,
                why,
            } => {
                eprintln!("{why}");
                outcomes.not_in_release(&named, &package, &version, &why);
                if cli.machine_events && !single {
                    recipe_ended(&named, Ok(()));
                }
                continue;
            }
            Prepared::Failed(error) => Err(error),
            Prepared::Run(path) => match refused.as_ref() {
                Some(refusal) if !holds(&held, &path, site.root) => {
                    Err(super::recab_lock::refusal_of(refusal)
                        .unwrap_or_else(|| anyhow::anyhow!("{refusal:#}")))
                }
                _ if action == "remove" => {
                    remove_from(cli, site, &path.to_string_lossy(), &held, &args)
                }
                _ => write_into(cli, site, &held, &path, &args, Some(action)),
            },
        };
        let written = written.or_else(|error| match mend(cli, site) {
            Ok((now, true)) => {
                eprintln!("recipe: warning: {named}: {error:#}; it was finished all the same");
                Ok(Written::finished(&named, now))
            }
            // What the next recipe writes on is the root as it is now.
            Ok((now, false)) => {
                held = now;
                Err(error)
            }
            Err(problem) => {
                ended = Some(format!("{problem:#}"));
                Err(error)
            }
        });
        match written {
            Ok(mut written) => {
                if let Some(wrote) = written.receipt.take() {
                    held = wrote;
                }
                removed |= action == "remove";
                let version = if action == "remove" {
                    before.packages.get(&written.name)
                } else {
                    held.packages.get(&written.name)
                }
                .map(|package| package.version.as_str());
                outcomes.done(
                    &named,
                    &written.name,
                    action == "remove" || !written.expects.is_empty(),
                    version,
                );
                all.push(written);
            }
            Err(error) => {
                if refused.is_none() && super::recab_lock::refused(&error) {
                    refused = super::recab_lock::refusal_of(&error);
                }
                if action == "install" && ended.is_none() {
                    ended = Some(format!("not begun, because {named} failed before it"));
                }
                // Its own run said how it failed; for one recipe that is the
                // last event.
                let own = error.downcast_ref::<ProducerFailure>();
                let said = own.is_some_and(|failure| failure.told);
                if single && said {
                    TOLD.store(true, Ordering::Relaxed);
                } else if cli.machine_events {
                    let step = own.and_then(|f| f.step.as_deref());
                    let begun = if action == "remove" {
                        "remove"
                    } else {
                        "install"
                    };
                    failed_step(&named, step.unwrap_or(begun), &error);
                }
                if !single && !said {
                    if cli.machine_events {
                        recipe_ended(&named, Err(&error));
                    }
                    eprintln!("{named} was not {}: {error:#}", past(action));
                }
                outcomes.failed(&named, error);
            }
        }
    }
    if !batch_items.is_empty() {
        let named_list: Vec<String> = batch_items.iter().map(|i| i.named.clone()).collect();
        match write_produced_batch(cli, site, &held, batch_items, &args, Some(action)) {
            Ok((written_list, wrote)) => {
                held = wrote;
                for (named, written) in named_list.into_iter().zip(written_list) {
                    let version = held
                        .packages
                        .get(&written.name)
                        .map(|package| package.version.as_str());
                    outcomes.done(&named, &written.name, !written.expects.is_empty(), version);
                    all.push(written);
                }
            }
            Err(error) => {
                let (now, finished) = match mend(cli, site) {
                    Ok(m) => m,
                    Err(_) => (held.clone(), false),
                };
                held = now;
                if finished {
                    for named in named_list {
                        let w = Written::finished(&named, held.clone());
                        let version = held
                            .packages
                            .get(&w.name)
                            .map(|package| package.version.as_str());
                        outcomes.done(&named, &w.name, false, version);
                        all.push(w);
                    }
                } else {
                    for (i, named) in named_list.into_iter().enumerate() {
                        let err = if i == 0 {
                            anyhow::anyhow!("{error:#}")
                        } else {
                            anyhow::anyhow!("batched commit failed: {error:#}")
                        };
                        if cli.machine_events {
                            failed_step(&named, "install", &err);
                            recipe_ended(&named, Err(&err));
                        }
                        outcomes.failed(&named, err);
                    }
                }
            }
        }
    }
    // By the receipts, not by the outcomes: a recipe that failed after its
    // commit, or was finished by a recovery, changed the root too.
    let digests = |receipt: &Receipt| -> BTreeMap<String, String> {
        receipt
            .packages
            .values()
            .map(|package| (package.name.clone(), package.recipe_digest.clone()))
            .collect()
    };
    let changed = rewrote
        || removed
        || all.iter().any(|written| !written.expects.is_empty())
        || digests(&before) != digests(&held)
        // An earlier change's effects failed or were cut off.
        || system::effects_due(site.root)
        || system::ldconfig_due(site.root);
    let mut effects = if changed {
        effects(cli, site.root, &site.place, &held)
    } else {
        Effects::unchanged()
    };
    let after = effects.receipt.take().unwrap_or(held);
    let merged = Written::merge(all);
    let written: Vec<String> = merged.expects.keys().cloned().collect();
    let package = if merged.name.is_empty() {
        first
    } else {
        merged.name.clone()
    };
    let mut value = serde_json::json!({"package": package, "packages": written,
        // Section 8.6: the program's state in the root written.
        "state": if after.packages.contains_key(&package) { "installed" } else { "none" }});
    match roots {
        Some(roots) => {
            value["other_root"] = serde_json::json!(roots.other_name);
            value["other_mount"] = serde_json::json!(roots.other);
            value["running_root"] = serde_json::json!(roots.booted_name);
            value["active_now"] = false.into();
            value["in_other_root"] = after.packages.contains_key(&package).into();
        }
        None => {
            value["root"] = serde_json::json!(site.root);
            value["receipt"] = serde_json::json!(site.root.join(system::RECEIPT));
        }
    }
    if let (Some(map), serde_json::Value::Object(more)) = (value.as_object_mut(), merged.json()) {
        map.extend(more);
    }
    outcomes.fill(&mut value);
    value["effects"] = effects.json();
    let place = match roots {
        Some(roots) => format!(
            "{} ({}, {})",
            site.place,
            roots.other_name,
            roots.other.display()
        ),
        None => site.place.clone(),
    };
    let booted_next = roots.map_or(String::new(), |roots| roots.other_name.clone());
    let mut text = if removed {
        match roots {
            Some(_) => format!(
                "Removed {package} from {place}. It stays in the running system until root {booted_next} is booted."
            ),
            None => format!("Removed {package} from {place}."),
        }
    } else if written.is_empty() {
        if outcomes.all_ok() && !merged.present.is_empty() {
            format!(
                "Nothing to write: {place} already holds {}.",
                merged.present.join(", ")
            )
        } else {
            format!("Nothing was written into {place}.")
        }
    } else {
        let verb = if action == "update" {
            "Updated"
        } else {
            "Installed"
        };
        let names = written.join(", ");
        match roots {
            Some(_) => format!(
                "{verb} {names} in {place}, not into the running system. It becomes active when root {booted_next} is booted."
            ),
            None => format!("{verb} {names} in {place}."),
        }
    };
    if !written.is_empty() && !merged.present.is_empty() {
        text.push_str(&format!(" Already there: {}.", merged.present.join(", ")));
    }
    if !single {
        for line in outcomes.failures() {
            text.push_str(&format!("\n{line}"));
        }
    }
    // One recipe that failed has nothing to say on a terminal but its error.
    if !outcomes.all_ok() && single && !answers_json(cli) {
        ANSWERED.store(true, Ordering::Relaxed);
    } else {
        finish(cli, value, text)?;
    }
    let effects = effects.result();
    match outcomes.result() {
        Ok(()) => effects,
        Err(error) => {
            if let Err(effects) = effects
                && !(super::recab_lock::refused(&effects) && super::recab_lock::refused(&error))
            {
                eprintln!("recipe: warning: {effects:#}");
            }
            Err(error)
        }
    }
}

/// A removal of a program that waits for the other root and is not in it:
/// nothing to remove there, it only stops waiting. True when that was so.
/// `rewrote` as for [`change`].
fn forget_waiting(cli: &Cli, roots: &Roots, rewrote: bool) -> Result<bool> {
    let Commands::Remove { recipe, .. } = &cli.command else {
        return Ok(false);
    };
    let name = stem(recipe);
    let other = system::read_receipt(&roots.other)?;
    if other.find(recipe).is_ok() || other.find(Path::new(&name)).is_ok() {
        return Ok(false);
    }
    let mut record = load_record(cli)?;
    let before = record.changes.len();
    // A removal that waits goes on waiting: it is what was asked for.
    record
        .changes
        .retain(|kept| kept.package != name || kept.action == "remove");
    if record.changes.len() == before {
        return Ok(false);
    }
    save_record(cli, &record)?;
    let mut outcomes = Outcomes::new("remove", true);
    outcomes.done(&name, &name, false, None);
    let mut value = serde_json::json!({"package": name, "packages": [], "state": "none",
        "other_root": roots.other_name, "other_mount": roots.other,
        "running_root": roots.booted_name, "active_now": false, "in_other_root": false});
    outcomes.fill(&mut value);
    let effects = if rewrote {
        effects(cli, &roots.other, "the other root", &other)
    } else {
        Effects::unchanged()
    };
    value["effects"] = effects.json();
    finish(
        cli,
        value,
        format!("{name} was not in the other root; it is no longer waiting to be written."),
    )?;
    effects.result().map(|()| true)
}

/// Whether the collection is explicit (`--recipes-path`, `$RECIPE_PATH`):
/// it stays isolated, with no sources and no release source.
fn explicit(cli: &Cli) -> bool {
    cli.recipes_path.is_some() || std::env::var_os("RECIPE_PATH").is_some()
}

/// For an update by name of a package the root holds from its release's
/// recipes: the package and why it stays as it is, when the root's release
/// source no longer carries it (such a package changes only with a system
/// release, so no other source updates it), or when it came with a signed app
/// update and what is here now is older. None for anything else, and with an
/// explicit collection or a recipe given as a file.
fn stays(cli: &Cli, recipe: &Path, installed: &Receipt, root: &Path) -> Option<(String, String)> {
    if explicit(cli) || recipe.is_file() || recipe.components().count() != 1 {
        return None;
    }
    let release = release_of(cli.root.is_some(), root)?;
    let package = installed
        .find(recipe)
        .or_else(|_| installed.find(Path::new(&stem(recipe))))
        .ok()?;
    if release.updated(package) {
        let kept = release.update(&package.name).and_then(|(file, _)| {
            levitate_recipe::needs::declaration(&file, Some(&release.path)).ok()
        });
        let older = kept.is_none_or(|kept| {
            let version = kept.version().unwrap_or_default();
            levitate_recipe::updates::is_newer(&package.version, version)
        });
        let back = if sources::tool_programs(&package.name).is_some() {
            String::new()
        } else {
            format!(
                "; `recipe --system install {}` puts the copy of this system's release, {}, back",
                package.name, release.title
            )
        };
        return older.then(|| (
            package.name.clone(),
            format!(
                "{} {} came with a signed update, and nothing newer is here, so it stays as it is. `recupdate app-updates` looks for a newer one{back}.",
                package.name, package.version
            ),
        ));
    }
    if release.carries(&package.name).is_some()
        || !sources::installed_from_release(package, Some(&release))
    {
        return None;
    }
    Some((
        package.name.clone(),
        format!(
            "{} {} came with an earlier system release, and this root's release, {}, no longer carries it; it changes only with a system release, so it is not updated from any other source and stays as it is (`recipe --system remove {}` removes it).",
            package.name, package.version, release.title, package.name
        ),
    ))
}

/// The recipe an install or update runs: the catalog's, or for an update with
/// no catalog entry, the recipe the package was installed from (`installed`).
/// A name the release source of `root` carries is its recipe (see `Lookup`).
fn resolve_for(
    cli: &Cli,
    recipe: &Path,
    action: &str,
    installed: &Receipt,
    place: &str,
    root: &Path,
) -> Result<PathBuf> {
    let paths = folders(cli)?;
    let root = root.to_path_buf();
    let given = cli.root.is_some();
    let sources = Sources::new(&store(cli)?)
        .with_release(move || release_of(given, &root))
        .for_system_change();
    let explicit = explicit(cli);
    let lookup = Lookup {
        folders: &paths,
        sources: (!explicit).then_some(&sources),
        purpose: sources::Purpose::Install,
        system: true,
    };
    if action == "update"
        && !explicit
        && !recipe.is_file()
        && !recipe.to_string_lossy().contains(['/', ':'])
        && let Ok(package) = installed
            .find(recipe)
            .or_else(|_| installed.find(Path::new(&stem(recipe))))
    {
        return update_path(package, &lookup, &sources, place);
    }
    let path = resolve_recipe_path(recipe, &lookup)?;
    Ok(std::fs::canonicalize(path)?)
}

/// The recipe that updates the installed `package` by name: the release's
/// where that carries it, else that of the source it was installed from while
/// that is there, and no other's ([`update_entry`] chooses the same way). A
/// package of no source here takes the recipe folder's, else the one source's
/// that has it (an older version only when that source is named), else the
/// recipe it came from. The receipt's path is a note of where that copy lay
/// (on an install medium, it is gone once the system runs).
fn update_path(
    package: &system::Package,
    lookup: &Lookup<'_>,
    sources: &Sources,
    place: &str,
) -> Result<PathBuf> {
    let name = &package.name;
    let carried = sources
        .release()
        .is_some_and(|release| release.carries(name).is_some());
    let own = sources
        .source_of(&package.recipe)
        .filter(|_| !carried)
        .and_then(|source| sources.get(&source).ok());
    let named = match &own {
        Some(own) => PathBuf::from(format!("{}:{name}", own.name)),
        None => name.into(),
    };
    let error = match resolve_recipe_path(&named, lookup) {
        Ok(path) => {
            let path = std::fs::canonicalize(path)?;
            if !carried
                && own.is_none()
                && let Some(source) = sources.source_of(&path)
            {
                let declared = levitate_recipe::needs::declaration(&path, path.parent())?;
                let version = declared.version().unwrap_or_default();
                sources::not_older(name, &package.version, &source, version)?;
            }
            return Ok(path);
        }
        Err(error) => error,
    };
    // Its source has it no longer, or nothing here has it: it stays as the
    // recipe it came from made it.
    let gone = match &own {
        Some(own) => sources.dropped(own, name),
        None => sources.find(name).is_empty(),
    };
    if package.recipe.is_file() && (gone || own.is_none()) {
        return Ok(package.recipe.clone());
    }
    if !gone {
        return Err(error);
    }
    anyhow::bail!(
        "{name} {} was installed in {place} from {}, which is no longer there, and no recipe source here has a recipe named {name}; add a source that has it (recipe source add), or give the recipe with --recipes-path FOLDER or as a file",
        package.version,
        package.recipe.display(),
    )
}

/// System scope on one root that is written directly: a target given with
/// `--root` (`kind` "target"), or the running root of a system without A/B
/// (`kind` "running"). The change goes into that root with its receipt; recab
/// is not called and no A/B record is kept.
fn root_route(cli: &Cli, dir: &Path, kind: &str, recipe: Option<PathBuf>) -> Result<()> {
    let root = std::fs::canonicalize(dir)
        .with_context(|| format!("the root {} does not exist", dir.display()))?;
    anyhow::ensure!(
        root.is_dir(),
        "the root {} is not a directory",
        root.display()
    );
    if kind == "target" && immutable() {
        let booted =
            std::env::var_os("RECIPE_BOOTED_ROOT").map_or_else(|| "/".into(), PathBuf::from);
        anyhow::ensure!(
            std::fs::canonicalize(&booted).ok().as_deref() != Some(root.as_path()),
            "{} is the booted root of this A/B system, which is locked; `recipe --system` without --root writes into the other root",
            root.display()
        );
    }
    let place = if kind == "target" {
        format!("the target root {}", root.display())
    } else {
        "this system's root".to_owned()
    };
    let receipt = system::read_receipt(&root)?;
    let site = match &cli.command {
        Commands::Installed => {
            let mut text = format!("System software in {place}:\n{}", list(&receipt));
            if text.ends_with('\n') {
                text.pop();
            }
            // The library check's findings for the installed release, as `recupdate
            // after-update` recorded them (only `check-libraries` runs the check).
            let broken = levitate_recipe::libraries::recorded(&root);
            for entry in broken.iter().flatten() {
                text.push_str(&format!("\n{}", entry.message()));
            }
            let mut value = serde_json::json!({"root": root, "packages": summary(&receipt, &root), "broken_libraries": broken});
            pending_report(cli, &root, false);
            noted(&mut value, &mut text);
            return finish(cli, value, text);
        }
        Commands::State { .. } => {
            let recipe = recipe.unwrap();
            let found = receipt
                .find(&recipe)
                .or_else(|_| receipt.find(Path::new(&stem(&recipe))))
                .ok()
                .map(|p| p.version.clone());
            let name = stem(&recipe);
            let mut text = match &found {
                Some(v) => format!("{name} {v} is installed in {place}."),
                None => format!("{name} is not installed in {place}."),
            };
            let mut value = state_json(cli, &recipe, found.as_deref(), &receipt, &place, &root);
            value["root"] = serde_json::json!(root);
            pending_report(cli, &root, false);
            noted(&mut value, &mut text);
            return finish(cli, value, text);
        }
        _ => Site::single(&root, place),
    };
    // An interrupted change is undone or finished first (the change lock is
    // held).
    let finished = recover_first(cli, &site)?;
    change(cli, &site, None, finished)
}

/// Where a root keeps the recipe that rebuilds its whole-root caches.
const EFFECTS_RECIPE: &str = system::EFFECTS_RECIPE;
/// The reserved package its output is recorded as.
const EFFECTS_PACKAGE: &str = system::EFFECTS_PACKAGE;
/// The reserved package that is the root's base tree.
const BASE_PACKAGE: &str = system::BASE_PACKAGE;

/// Why the base is not installed, updated or removed like a package.
fn base_refusal(verb: &str) -> String {
    format!(
        "{BASE_PACKAGE} is the root's base tree, the files of the system release it runs; it is not {verb} like a package. A newer release replaces it: `recab update` on an A/B system, `recupdate apply` on one without A/B (both end in `recipe --system apply-release FOLDER`)."
    )
}

/// What ran after a system change to a root: its effects recipe, then its
/// library cache.
pub(super) struct Effects {
    recipe: Run,
    cache: Cache,
    /// The root's receipt as the effects recipe's output wrote it; None when
    /// that wrote none.
    pub(super) receipt: Option<Receipt>,
    /// Why nothing ran although it was due: the root may not be written now
    /// (`recab other-check`). It stays due.
    refused: Option<anyhow::Error>,
}

/// What running the root's effects recipe did.
enum Run {
    /// Nothing the caches are made from changed, so nothing ran.
    Unchanged,
    /// `--no-effects`.
    Skipped,
    /// The root has no effects recipe.
    None,
    /// It ran; the number of files `system-effects` holds now.
    Done(usize),
    /// It failed; the change itself stays written.
    Failed(String),
}

/// What rebuilding the root's glibc library cache (`etc/ld.so.cache`) did.
enum Cache {
    /// Nothing changed, so nothing ran.
    Unchanged,
    /// Not a glibc root with `etc/ld.so.conf` and its own `ldconfig`.
    None,
    Done,
    /// It failed; the change itself stays written.
    Failed(String),
}

impl Effects {
    /// Nothing was written, so nothing ran.
    pub(super) fn unchanged() -> Self {
        Effects {
            recipe: Run::Unchanged,
            cache: Cache::Unchanged,
            receipt: None,
            refused: None,
        }
    }

    pub(super) fn failed(&self) -> bool {
        self.refused.is_some()
            || matches!(self.recipe, Run::Failed(_))
            || matches!(self.cache, Cache::Failed(_))
    }

    pub(super) fn json(&self) -> serde_json::Value {
        if let Some(error) = &self.refused {
            return serde_json::json!({"status": "failed", "error": format!("{error:#}"),
                "library_cache": self.cache.json()});
        }
        let mut value = match &self.recipe {
            Run::Unchanged => serde_json::json!({"status": "unchanged"}),
            Run::Skipped => serde_json::json!({"status": "skipped"}),
            Run::None => serde_json::json!({"status": "none", "recipe": EFFECTS_RECIPE}),
            Run::Done(files) => serde_json::json!({"status": "done", "recipe": EFFECTS_RECIPE,
                "package": EFFECTS_PACKAGE, "files": files}),
            Run::Failed(error) => {
                serde_json::json!({"status": "failed", "recipe": EFFECTS_RECIPE,
                "error": error})
            }
        };
        value["library_cache"] = self.cache.json();
        value
    }

    pub(super) fn result(self) -> Result<()> {
        if let Some(error) = self.refused {
            return Err(error);
        }
        let mut failures = Vec::new();
        if let Run::Failed(error) = &self.recipe {
            failures.push(format!(
                "rebuilding the root's caches with /{EFFECTS_RECIPE} failed: {error}"
            ));
        }
        if let Cache::Failed(error) = &self.cache {
            failures.push(format!(
                "rebuilding the root's library cache (/{LIBRARY_CACHE}) with its own ldconfig failed: {error}"
            ));
        }
        anyhow::ensure!(
            failures.is_empty(),
            "the system change is written, but {}\nThe next system change runs it again.",
            failures.join("; and ")
        );
        Ok(())
    }
}

/// The root's library cache, which Recipe rebuilds itself after every system
/// change ([`system::rebuild_library_cache`]).
const LIBRARY_CACHE: &str = "etc/ld.so.cache";

impl Cache {
    fn of(root: &Path) -> Cache {
        match system::rebuild_library_cache(root) {
            Ok(true) => Cache::Done,
            Ok(false) => Cache::None,
            Err(error) => Cache::Failed(format!("{error:#}")),
        }
    }

    fn json(&self) -> serde_json::Value {
        match self {
            Cache::Unchanged => serde_json::json!({"status": "unchanged"}),
            Cache::None => serde_json::json!({"status": "none"}),
            Cache::Done => serde_json::json!({"status": "done", "path": LIBRARY_CACHE}),
            Cache::Failed(error) => {
                serde_json::json!({"status": "failed", "path": LIBRARY_CACHE, "error": error})
            }
        }
    }
}

/// After a system change to `root` (`place`, for a person): run the root's
/// effects recipe if it is due ([`system::effects_due`]; a change of Recipe's
/// profile alone makes it not so) and not put off (`--no-effects`), then
/// rebuild the root's glibc library cache. The cache is rebuilt every time:
/// it is not part of that recipe; it takes a moment, and every change leaves
/// the root's libraries findable. When the other root may not be written now,
/// nothing runs and it all stays due.
/// `held` is the root's receipt as the change left it.
pub(super) fn effects(cli: &Cli, root: &Path, place: &str, held: &Receipt) -> Effects {
    if let Err(error) = super::recab_lock::before_write().and_then(|()| repair_modes(root, held)) {
        return Effects {
            refused: Some(error),
            ..Effects::unchanged()
        };
    }
    let (recipe, receipt) = if system::effects_due(root) {
        effects_recipe(cli, root, place, held)
    } else {
        (Run::Unchanged, None)
    };
    let cache = if system::ldconfig_due(root)
        || std::fs::symlink_metadata(root.join(LIBRARY_CACHE)).is_err()
    {
        Cache::of(root)
    } else {
        Cache::Unchanged
    };
    let effects = Effects {
        recipe,
        cache,
        receipt,
        refused: None,
    };
    if !effects.failed() && !matches!(effects.recipe, Run::Skipped) {
        system::effects_ran(root);
    }
    if matches!(effects.cache, Cache::Done | Cache::None) {
        system::ldconfig_ran(root);
    }
    effects
}

/// Run the root's effects recipe (`usr/lib/recipe/effects.rhai`), if it has
/// one, with the root as its read-only input `root`, and write its `system`
/// output into the root as the reserved package `system-effects`, replacing
/// that package's previous files.
fn effects_recipe(cli: &Cli, root: &Path, place: &str, held: &Receipt) -> (Run, Option<Receipt>) {
    if cli.no_effects {
        return (Run::Skipped, None);
    }
    let recipe = root.join(EFFECTS_RECIPE);
    if !std::fs::symlink_metadata(&recipe).is_ok_and(|m| m.is_file()) {
        return (Run::None, None);
    }
    let mut wrote = None;
    let mut run = || -> Result<usize> {
        eprintln!("Rebuilding the root's caches with /{EFFECTS_RECIPE}...");
        let _unstoppable = stops(cli).then(|| {
            let part = format!("Rebuilding the caches of {place}");
            unstoppable(cli, &part, 60)
        });
        let mut args = producer_args(cli)?;
        // Read where it is, with its own programs (README, "Root effects").
        args.push("--effects-root".into());
        args.push(root.display().to_string());
        let produced = produce_with(cli, root, None, &recipe, &args, "effects")?;
        let applied = apply_effects(root, held, &produced);
        // Written or not, nothing takes the producer's outputs any more.
        let discarded = discard_outputs(cli, &produced);
        let (files, receipt) = applied?;
        wrote = Some(receipt);
        discarded?;
        Ok(files)
    };
    let run = match run() {
        Ok(files) => Run::Done(files),
        Err(error) => {
            // The output may have been written before the failure (the
            // receipt is in place, then its folder's flush failed; or the
            // producer's outputs were not discarded): what follows reads
            // the receipt on the disk.
            if wrote.is_none() {
                wrote = system::read_receipt(root).ok();
            }
            Run::Failed(format!("{error:#}"))
        }
    };
    (run, wrote)
}

/// Write the effects recipe's output (`produced`) into the root, whose
/// receipt is `held`, as the package `system-effects`. Returns how many files
/// that package holds and the receipt written.
fn apply_effects(
    root: &Path,
    held: &Receipt,
    produced: &serde_json::Value,
) -> Result<(usize, Receipt)> {
    let mut payloads = system::payloads(produced, "effects")?;
    anyhow::ensure!(
        payloads.len() == 1,
        "the effects recipe has runtime dependencies; it must produce one system output"
    );
    payloads[0].package.name = EFFECTS_PACKAGE.into();
    payloads[0].package.dependencies.clear();
    let plan = system::plan(root, held, &mut payloads, None)?;
    // Nothing is recorded of the caches.
    let records = serde_json::to_value(Records::default())?;
    system::apply(root, None, &payloads, &plan, records)?;
    system::written(root, false, plan.affects_library_cache())?;
    let files = plan
        .receipt
        .packages
        .get(EFFECTS_PACKAGE)
        .map_or(0, |p| p.files.len());
    Ok((files, plan.receipt))
}

pub(super) fn pending_json(failed: &[(String, String)]) -> Vec<serde_json::Value> {
    failed
        .iter()
        .map(|(p, why)| serde_json::json!({"package": p, "error": why}))
        .collect()
}

fn report(cli: &Cli, roots: &Roots, booted: &Receipt, failed: &[(String, String)]) -> Result<()> {
    let other = system::read_receipt(&roots.other)?;
    let mut text = format!(
        "System software in the running root ({}, locked):\n{}\nSystem software in the other root ({}, unlocked; it becomes active when root {} is booted):\n{}",
        roots.booted_name,
        list(booted),
        roots.other_name,
        roots.other_name,
        list(&other)
    );
    for (package, why) in failed {
        text.push_str(&format!(
            "\nNot done yet: {package} was in the other root and is gone; writing it again failed: {why}\n"
        ));
    }
    // The running root's library check for its release, as `recupdate after-update` recorded
    // it (only `check-libraries` runs the check).
    let broken = levitate_recipe::libraries::recorded(&roots.booted);
    for entry in broken.iter().flatten() {
        text.push_str(&format!("\n{}", entry.message()));
    }
    let mut value = serde_json::json!({
        "booted": {"root": roots.booted_name, "packages": summary(booted, &roots.booted), "broken_libraries": broken},
        "other": {"root": roots.other_name, "mount": roots.other, "packages": summary(&other, &roots.other)},
        "not_done": pending_json(failed),
    });
    noted(&mut value, &mut text);
    finish(cli, value, text)
}

/// `recipe --system state NAME` (docs/recipe-format.md, section 8.5): the
/// state the roots' receipts give, installed or none. The downloads and
/// build material of system changes are not kept (their producer runs delete
/// them once their outputs are published, and a system change takes no
/// `--keep`), so `keep` is false and `on_disk` is empty. Exits 0 whatever
/// the state.
fn program_state(
    cli: &Cli,
    roots: &Roots,
    booted: &Receipt,
    recipe: &Path,
    failed: &[(String, String)],
) -> Result<()> {
    let other = system::read_receipt(&roots.other)?;
    let find = |r: &Receipt| {
        r.find(recipe)
            .or_else(|_| r.find(Path::new(&stem(recipe))))
            .ok()
            .map(|p| p.version.clone())
    };
    let (in_booted, in_other) = (find(booted), find(&other));
    let name = stem(recipe);
    let not_done = failed.iter().any(|(p, _)| *p == name);
    let text = match (&in_booted, &in_other) {
        (Some(v), Some(_)) => format!(
            "{name} {v} is in the running root ({}) and in the other root ({}).",
            roots.booted_name, roots.other_name
        ),
        (Some(v), None) => format!(
            "{name} {v} is in the running root ({}), not in the other root ({}).",
            roots.booted_name, roots.other_name
        ),
        (None, Some(v)) => format!(
            "{name} {v} is in the other root ({}) only; it becomes active when root {} is booted. It is not in the running root ({}).",
            roots.other_name, roots.other_name, roots.booted_name
        ),
        (None, None) if not_done => format!(
            "{name} is not in either root: it was in the other root ({}) and is gone, and writing it again has not succeeded.",
            roots.other_name
        ),
        (None, None) => format!("{name} is not in the running root or the other root."),
    };
    let installed = in_other.as_deref().or(in_booted.as_deref());
    let mut value = state_json(
        cli,
        recipe,
        installed,
        &other,
        "the other root",
        &roots.other,
    );
    value["booted"] = serde_json::json!({"root": roots.booted_name, "installed": in_booted.is_some(), "version": in_booted});
    value["other"] = serde_json::json!({"root": roots.other_name, "installed": in_other.is_some(), "version": in_other});
    value["not_done"] = not_done.into();
    let mut text = text;
    noted(&mut value, &mut text);
    finish(cli, value, text)
}

/// The 8.5 fields of a system program's state: installed when a receipt
/// lists it, else none; the recipe's own version and steps when its recipe
/// is found.
fn state_json(
    cli: &Cli,
    recipe: &Path,
    installed: Option<&str>,
    receipt: &Receipt,
    place: &str,
    root: &Path,
) -> serde_json::Value {
    let declaration = resolve_for(cli, recipe, "install", receipt, place, root)
        .ok()
        .and_then(|path| {
            levitate_recipe::needs::declaration(&path, search_folder(&path, root).as_deref()).ok()
        });
    let state = if installed.is_some() {
        levitate_recipe::state::State::Installed
    } else {
        levitate_recipe::state::State::None
    };
    serde_json::json!({
        "schema_version": levitate_recipe::catalog::SCHEMA_VERSION,
        "name": stem(recipe),
        "version": declaration.as_ref().and_then(|d| d.version()),
        "state": state.as_str(),
        "installed_version": installed,
        "keep": false,
        "steps": declaration.as_ref().map(|d| d.declared.steps()).unwrap_or_default(),
        "on_disk": levitate_recipe::state::OnDisk::default(),
    })
}

/// `recipe --system` as a person runs it for the root this command writes
/// (with `--root DIR` when one was given), for the commands messages name.
fn command_prefix(cli: &Cli) -> String {
    match &cli.root {
        Some(dir) => format!("recipe --system --root {}", dir.display()),
        None => "recipe --system".into(),
    }
}

/// The change this command makes, as its command line names it
/// (`install firefox`): the journal records it.
fn operation_of(cli: &Cli) -> String {
    let names = |first: &Path, more: &[PathBuf]| {
        std::iter::once(first)
            .chain(more.iter().map(PathBuf::as_path))
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(" ")
    };
    match &cli.command {
        Commands::Install { recipe, more, .. } => format!("install {}", names(recipe, more)),
        Commands::Update { recipe, more, .. } => format!("update {}", names(recipe, more)),
        Commands::Remove { recipe, .. } => format!("remove {}", recipe.display()),
        Commands::ApplyRelease { folder, .. } => format!("apply-release {}", folder.display()),
        Commands::Replay { .. } => "combine".into(),
        Commands::RecordBase { release } => format!("record-base --release {}", release.display()),
        // A report writes the other root of an A/B system again after a
        // copy wiped what Recipe had written there.
        Commands::Installed => "installed".into(),
        Commands::State { recipe } => format!("state {}", recipe.display()),
        _ => "system change".into(),
    }
}

/// Before a change writes the root of `site` (the change lock is held): undo
/// or finish a change that was interrupted there, and say what was done. A
/// change that is now written in full is recorded, and its effects run with
/// those of the change that follows. True when there was such a one.
pub(super) fn recover_first(cli: &Cli, site: &Site<'_>) -> Result<bool> {
    if system::pending_change(site.root).is_none() {
        return Ok(false);
    }
    super::recab_lock::before_write()?;
    let done = recover(cli, site, false)?;
    if let Some(message) = done.message() {
        eprintln!("{message}");
    }
    if let Some(lacks) = lacks_records(cli, site, &done) {
        eprintln!("{lacks}");
    }
    Ok(done.record().is_some())
}

/// What a recovered change lacks that Recipe up to 0.2.0 began: its journal
/// says nothing of what is to be recorded or made under `/var`. With the
/// commands that make up for it, where there are such.
fn lacks_records(cli: &Cli, site: &Site<'_>, done: &system::Recovered) -> Option<String> {
    if !done.record()?.value.is_null() {
        return None;
    }
    let operation = done.operation().unwrap_or_default();
    let (action, names) = operation.split_once(' ').unwrap_or((operation, ""));
    let prefix = command_prefix(cli);
    let copy = if site.booted.is_some() {
        "; `recab copy` undoes it and Recipe does not make it again"
    } else {
        ""
    };
    let begun = format!(
        "Recipe up to 0.2.0 began this change ({operation}) and noted too little of it: the history has no entry for it{copy}"
    );
    Some(match action {
        "install" | "update" if !names.contains(' ') => format!(
            "{begun}; folders and files {names} keeps under /var were not made if they were missing. To make up for all of this, run '{prefix} remove {names}' and then '{prefix} install {names}'."
        ),
        "install" | "update" => format!(
            "{begun}; folders and files its programs keep under /var were not made if they were missing. To make up for all of this, run '{prefix} remove NAME' and then '{prefix} install NAME' for each program the change wrote."
        ),
        "remove" => format!("{begun}. Nothing else is missing."),
        _ => format!(
            "{begun}; folders and files its programs keep under /var were not made if they were missing."
        ),
    })
}

/// Undo or finish what was interrupted in the root of `site`. A change that is
/// now in the root is recorded as its own command would have.
fn recover(cli: &Cli, site: &Site<'_>, abandon: bool) -> Result<system::Recovered> {
    let done = system::recover(site.root, site.state_root, abandon)?;
    if let Some(recovered) = done.record() {
        // Recipe up to 0.2.0 noted none ([`lacks_records`]).
        let records = serde_json::from_value(recovered.value.clone()).unwrap_or_default();
        let after = system::read_receipt(site.root)?;
        repair_modes(site.root, &after)?;
        let recorded = record(cli, site, records, Some(recovered.started_at), &after);
        system::written(
            site.root,
            recovered.beyond_profile,
            recovered.affects_library_cache,
        )?;
        recorded?;
    }
    Ok(done)
}

/// The journal line of the report being made, and its `--json` field.
static NOTE: std::sync::Mutex<Option<(String, serde_json::Value)>> = std::sync::Mutex::new(None);

/// For a report (which never recovers): whether `root` holds the journal of
/// a system change, remembered for [`noted`]. `held`: this process holds the
/// change lock, so the change is not running.
fn pending_report(cli: &Cli, root: &Path, held: bool) -> bool {
    let Some(operation) = system::pending_change(root) else {
        return false;
    };
    let running = if held {
        Some(false)
    } else {
        change_running(cli)
    };
    let line = system::pending_change_line(&operation, running);
    let field = serde_json::json!({
        "operation": operation,
        "state": match running {
            Some(true) => "running",
            Some(false) => "interrupted",
            None => "unknown",
        },
        "root": root,
        "message": line,
    });
    *NOTE.lock().unwrap_or_else(|e| e.into_inner()) = Some((line, field));
    true
}

/// Add the journal line [`pending_report`] found to a report's text and its
/// `system_change` field to its JSON.
fn noted(value: &mut serde_json::Value, text: &mut String) {
    if let Some((line, field)) = NOTE.lock().unwrap_or_else(|e| e.into_inner()).take() {
        text.push('\n');
        text.push_str(&line);
        value["system_change"] = field;
    }
}

/// `recipe --system recover [--abandon]`: under recab's lock (A/B) and the
/// change lock, undo or finish the interrupted change in the root changes
/// go to: `--root DIR`, the other root of an A/B system, or the running root.
fn recover_command(cli: &Cli, abandon: bool) -> Result<()> {
    let ab = cli.root.is_none() && immutable();
    if ab {
        super::recab_lock::recab_lock(true)?;
    }
    let _change = change_lock(cli, true)?;
    let _marks = ab.then(super::recab_lock::WriteMarks::new);
    let roots = ab.then(roots).transpose()?;
    let root = match &cli.root {
        Some(dir) => std::fs::canonicalize(dir)
            .with_context(|| format!("the root {} does not exist", dir.display()))?,
        None => match &roots {
            Some(roots) => roots.other.clone(),
            None => {
                std::env::var_os("RECIPE_BOOTED_ROOT").map_or_else(|| "/".into(), PathBuf::from)
            }
        },
    };
    let site = match &roots {
        Some(roots) => Site::other(roots),
        None => Site::single(&root, "this root".into()),
    };
    if system::pending_change(&root).is_some() {
        super::recab_lock::before_write()?;
    }
    let done = recover(cli, &site, abandon)?;
    let effects =
        if done.record().is_some() || system::effects_due(&root) || system::ldconfig_due(&root) {
            effects(cli, &root, &site.place, &system::read_receipt(&root)?)
        } else {
            Effects::unchanged()
        };
    let text = done.message().unwrap_or_else(|| match done.operation() {
        Some(operation) => format!(
            "The system change ({operation}) had been written in {}; what it left behind was deleted.",
            root.display()
        ),
        None => format!(
            "No system change was interrupted in {}; there is nothing to recover.",
            root.display()
        ),
    });
    let text = match lacks_records(cli, &site, &done) {
        Some(lacks) => format!("{text} {lacks}"),
        None => text,
    };
    finish(
        cli,
        serde_json::json!({"root": root, "recovered": done.word(),
            "operation": done.operation(), "message": text, "effects": effects.json()}),
        text,
    )?;
    effects.result()
}
