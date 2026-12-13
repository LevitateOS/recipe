//! System scope: software that belongs to the computer's root, not to one user.
//!
//! On an A/B system the booted root is locked and the other root is unlocked,
//! mounted read-write where `recab status --json` says (`other_mount`). A system
//! change is written there and nowhere else; it becomes active when that root
//! is booted. Recipe keeps a record of what it wrote (`other-root.json` in the
//! package root, on the shared `/var`) so that, when `recab copy` overwrites the
//! other root, only that system part is applied again.
//!
//! A system without `recab.immutable` on its kernel command line has one root,
//! the running one, and no recab: a system change is written into it with its
//! receipt (`usr/lib/recipe/system.json`), as into any root. `--root DIR` writes
//! into a root that is not running (an installer's target, an image tree) the
//! same way. Neither calls recab or keeps the A/B record.
use anyhow::{Context, Result};
use levitate_recipe::needs::Needs;
use levitate_recipe::system::{self, Receipt};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use super::cli::{Cli, Commands};
use super::commands::{Lookup, history_line, require_sha256, resolve_recipe_path};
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
    recipe: Option<PathBuf>,
    /// The options the producer ran with, to run it the same way again.
    producer_args: Vec<String>,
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
}

#[derive(PartialEq)]
enum State {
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

fn record_path() -> Result<PathBuf> {
    Ok(super::metadata::default_package_root()?.join("other-root.json"))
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

pub(super) fn load_record() -> Result<Record> {
    let path = record_path()?;
    match std::fs::read_to_string(&path) {
        Ok(text) => levitate_recipe::schema::read::<Record>(&text, &RECORD_KIND)
            .map(|read| read.value)
            .with_context(|| format!("{} is not a usable record", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Record::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

pub(super) fn save_record(record: &Record) -> Result<()> {
    let path = record_path()?;
    std::fs::create_dir_all(path.parent().unwrap())?;
    let temp = path.with_extension("json.new");
    let mut out = std::fs::File::create(&temp)?;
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

/// The root a system change targets, found when it is first needed: DIR of
/// `--root`, the other root of an A/B system (the booted root when recab
/// cannot say where the other one is), or the running root. Its release
/// source is the one recipe uses.
pub(super) fn target_root(dir: Option<PathBuf>) -> impl Fn() -> Option<PathBuf> + 'static {
    move || {
        if let Some(dir) = &dir {
            return std::fs::canonicalize(dir).ok();
        }
        if immutable()
            && let Ok(roots) = roots()
        {
            return Some(roots.other);
        }
        Some(std::env::var_os("RECIPE_BOOTED_ROOT").map_or_else(|| "/".into(), PathBuf::from))
    }
}

/// Which root is booted and where the other one is mounted.
pub(super) fn roots() -> Result<Roots> {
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
    anyhow::ensure!(
        out.status.success(),
        "recab status failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let status: serde_json::Value =
        serde_json::from_slice(&out.stdout).context("recab status did not print JSON")?;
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
    })
}

fn state(change: &Change, booted: &Receipt, other: &Receipt) -> State {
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

/// Compare Recipe's record with both roots' receipts. A change the booted root
/// now holds is done and forgotten. A change neither root holds was wiped from
/// the other root: write that part again (only that part). Returns the changes
/// that are still not in the other root, with why.
pub(super) fn settle(
    cli: &Cli,
    roots: &Roots,
    skip: Option<&str>,
) -> Result<Vec<(String, String)>> {
    let mut record = load_record()?;
    if record.changes.is_empty() {
        return Ok(vec![]);
    }
    let booted = system::read_receipt(&roots.booted)?;
    let mut failed = Vec::new();
    let mut kept = Vec::new();
    let mut rewrote = false;
    let mut pending = std::mem::take(&mut record.changes).into_iter();
    while let Some(change) = pending.next() {
        let other = system::read_receipt(&roots.other)?;
        if Some(change.package.as_str()) == skip {
            kept.push(change);
            continue;
        }
        match state(&change, &booted, &other) {
            State::Booted => {}
            State::InOther => kept.push(change),
            State::Wiped => {
                eprintln!(
                    "{} is no longer in the other root ({}): a copy of the running system replaced it. Applying that system part again.",
                    change.package, roots.other_name
                );
                let again = if change.action == "remove" {
                    remove_package(cli, roots, other, &change.package, &change.producer_args)
                        .map(|_| change.clone())
                } else {
                    let recipe = change.recipe.clone().context("the record has no recipe")?;
                    install_package(
                        cli,
                        roots,
                        &other,
                        &recipe,
                        &change.producer_args,
                        &change.action,
                    )
                    .map(|(done, _)| done)
                };
                match again {
                    Ok(done) => {
                        rewrote = true;
                        kept.push(done);
                    }
                    // recab refuses every write into the other root while
                    // the booted root is unproven: stop, keep every change
                    // for a later settle, and let the caller decide.
                    Err(e) if super::recab_lock::refused(&e) => {
                        kept.push(change);
                        kept.extend(pending);
                        record.changes = kept;
                        save_record(&record)?;
                        return Err(e);
                    }
                    Err(e) => {
                        failed.push((change.package.clone(), format!("{e:#}")));
                        kept.push(change);
                    }
                }
            }
        }
    }
    record.changes = kept;
    save_record(&record)?;
    // The copy brought the running root's caches: the root the parts were
    // written into again ends as every system change does, once, after all
    // of them (the effects recipe unless --no-effects, then the library
    // cache). A failure leaves the parts written; the command goes on.
    if rewrote
        && let Err(error) = system::read_receipt(&roots.other)
            .and_then(|held| effects(cli, &roots.other, &held).result())
    {
        eprintln!("recipe: warning: {error:#}");
    }
    Ok(failed)
}

fn remember(change: Change) -> Result<()> {
    let mut record = load_record()?;
    record.changes.retain(|c| c.package != change.package);
    record.changes.push(change);
    save_record(&record)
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
    let (base, state, build) = producer_dirs(cli)?;
    std::fs::create_dir_all(&base)?;
    // The producer's outputs are this process's to write and delete: a
    // `recipe cleanup` of the producer's state leaves them meanwhile.
    std::fs::create_dir_all(&state)?;
    levitate_recipe::state::hold_publications(Some(&std::path::absolute(&state)?))?;
    let result = base.join("result.json");
    let _ = std::fs::remove_file(&result);
    // What the root holds, so the producer skips a recipe (or dependency) it
    // already holds at the same recipe digest and version.
    let present = base.join("present.json");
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
    let status = Command::new(levitate_recipe::runtime::own_program())
        .arg("install")
        .arg(recipe)
        .args(args)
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
        .env(
            super::commands::SYSTEM_PREFIX_ENV,
            match &cli.root {
                Some(dir) => format!("--system --root {}", dir.display()),
                None => "--system".into(),
            },
        )
        .stdout(std::process::Stdio::null())
        .status()
        .context("starting the recipe")?;
    anyhow::ensure!(
        status.success(),
        "{}",
        match context {
            "effects" => "the effects recipe failed (its error is above)",
            "other-root" => "the recipe failed; nothing was written to the other root",
            _ => "the recipe failed; nothing was written to the target root",
        }
    );
    let file = std::fs::File::open(&result)?;
    anyhow::ensure!(
        file.metadata()?.len() <= 8 * 1024 * 1024,
        "the recipe result exceeds 8 MiB"
    );
    Ok(serde_json::from_reader(file)?)
}

/// The producer's directory, state directory and build directory.
pub(super) fn producer_dirs(cli: &Cli) -> Result<(PathBuf, PathBuf, PathBuf)> {
    let base = super::metadata::default_package_root()?.join("system-producer");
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
fn discard_outputs(cli: &Cli, produced: &serde_json::Value) -> Result<u64> {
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
    /// The change as `recipe --system history` records it: one entry for each
    /// package written.
    pub(super) history: Vec<Recorded>,
    /// What each written package's recipe asked for, by recipe digest, as
    /// `recipe --system updates` compares it with the newer recipe.
    pub(super) recipes: Vec<(String, Option<String>, Needs)>,
}

impl Written {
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
            history: Vec::new(),
            recipes: Vec::new(),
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
            merged.history.extend(w.history);
            merged.recipes.extend(w.recipes);
            for p in w.present {
                if !merged.present.contains(&p) && !merged.expects.contains_key(&p) {
                    merged.present.push(p);
                }
            }
        }
        merged
    }

    /// Write this change into Recipe's own records: the history entry of each
    /// package, with the root it went into (`root`: a slot's name on an A/B
    /// system, the root's path otherwise), and what its recipe asked for. A
    /// record that cannot be written is a warning: the change is made.
    pub(super) fn note(&self, cli: &Cli, root: &str) {
        system_records::note(cli, root, &self.history, &self.recipes);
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
/// the root at `root`.
/// `held` is the root's receipt, read once for the whole change.
pub(super) fn write_into(
    cli: &Cli,
    root: &Path,
    held: &Receipt,
    state_root: &Path,
    recipe: &Path,
    args: &[String],
    context: &str,
) -> Result<Written> {
    let produced = timed("produce", || {
        produce(cli, root, held, recipe, args, context)
    })?;
    let written = write_produced(cli, root, held, state_root, &produced, context);
    if written.is_err() {
        // Nothing takes the producer's outputs any more: they go, and the
        // next attempt produces them again.
        if let Err(error) = discard_outputs(cli, &produced) {
            eprintln!("recipe: warning: {error:#}");
        }
    }
    written
}

/// Write what `produced` (a producer run's result) holds into the root.
fn write_produced(
    cli: &Cli,
    root: &Path,
    old: &Receipt,
    state_root: &Path,
    produced: &serde_json::Value,
    context: &str,
) -> Result<Written> {
    let producer_freed = produced["freed_bytes"].as_u64().unwrap_or(0);
    let present: Vec<String> = produced["system_present"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n["name"].as_str().map(str::to_owned))
        .collect();
    if produced["system_producers"]
        .as_array()
        .is_some_and(|p| p.is_empty())
    {
        // Everything it would write is in the root already.
        return Ok(Written {
            name: produced["name"]
                .as_str()
                .or(present.last().map(String::as_str))
                .unwrap_or_default()
                .to_owned(),
            expects: BTreeMap::new(),
            kept: Vec::new(),
            beside: Vec::new(),
            created: Vec::new(),
            seeded: Vec::new(),
            present,
            freed: producer_freed,
            receipt: None,
            history: Vec::new(),
            recipes: Vec::new(),
        });
    }
    let mut payloads = system::payloads(produced, context)?;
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
    super::recab_lock::before_write()?;
    timed("apply", || system::apply(root, &payloads, &plan))?;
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
    let seeded = timed("seeds", || system::seed(state_root, &payloads))?;
    if !seeded.is_empty() {
        eprintln!(
            "Made {} missing state path(s) under {}/var (seeds; never overwritten or removed).",
            seeded.len(),
            state_root.display()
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
    let discarded = timed("discard producer output", || discard_outputs(cli, produced))?;
    let name = produced["name"]
        .as_str()
        .or_else(|| payloads.last().map(|p| p.package.name.as_str()))
        .unwrap()
        .to_owned();
    let history = payloads
        .iter()
        .map(|p| {
            let from = old
                .packages
                .get(&p.package.name)
                .map(|package| package.version.clone());
            Recorded {
                what: if from.is_some() { "update" } else { "install" }.into(),
                package: p.package.name.clone(),
                from,
                to: Some(p.package.version.clone()),
            }
        })
        .collect();
    let recipes = produced["system_producers"]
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
        .collect();
    Ok(Written {
        name,
        expects: payloads
            .iter()
            .map(|p| (p.package.name.clone(), p.package.recipe_digest.clone()))
            .collect(),
        kept: plan.kept.clone(),
        beside: plan.beside.iter().cloned().collect(),
        created,
        seeded,
        present,
        freed: producer_freed + discarded,
        receipt: Some(std::mem::take(&mut plan.receipt)),
        history,
        recipes,
    })
}

/// Remove the package `name` from the root at `root`, whose receipt is `old`.
fn remove_from(root: &Path, name: &str, old: Receipt) -> Result<Written> {
    let (name, version) = {
        let package = old.find(Path::new(name))?;
        (package.name.clone(), package.version.clone())
    };
    let removed = name.clone();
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
    let mut plan = system::plan(root, &old, &mut [], Some(&name))?;
    let had_session = has_session(root);
    super::recab_lock::before_write()?;
    system::apply(root, &[], &plan)?;
    tell(&plan, &[]);
    if had_session && !has_session(root) {
        eprintln!(
            "{name} was the last desktop in this root: it now starts to a text login. Install a desktop with Recipe to get a graphical session back."
        );
    }
    Ok(Written {
        name,
        expects: BTreeMap::new(),
        kept: plan.kept.clone(),
        beside: Vec::new(),
        created: Vec::new(),
        seeded: Vec::new(),
        present: Vec::new(),
        freed: 0,
        receipt: Some(std::mem::take(&mut plan.receipt)),
        history: vec![Recorded {
            what: "remove".into(),
            package: removed.clone(),
            from: Some(version),
            to: None,
        }],
        recipes: Vec::new(),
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

/// Produce `recipe` and write it, with the runtime dependencies it brings, into
/// the other root. Returns the change to remember.
fn install_package(
    cli: &Cli,
    roots: &Roots,
    held: &Receipt,
    recipe: &Path,
    args: &[String],
    action: &str,
) -> Result<(Change, Written)> {
    // The shared /var is the running system's: seeds go there, once.
    let written = write_into(
        cli,
        &roots.other,
        held,
        &roots.booted,
        recipe,
        args,
        "other-root",
    )?;
    if written.expects.is_empty() {
        eprintln!(
            "{} is in the other root ({}) already, from the same recipe; nothing was written.",
            written.name, roots.other_name
        );
    }
    let change = Change {
        package: written.name.clone(),
        action: action.into(),
        recipe: Some(recipe.to_path_buf()),
        producer_args: args.to_vec(),
        expects: written.expects.clone(),
        written_at: now(),
    };
    remember(change.clone())?;
    written.note(cli, &roots.other_name);
    Ok((change, written))
}

fn remove_package(
    cli: &Cli,
    roots: &Roots,
    held: Receipt,
    name: &str,
    args: &[String],
) -> Result<(Change, Written)> {
    let written = remove_from(&roots.other, name, held)?;
    written.note(cli, &roots.other_name);
    let change = Change {
        package: written.name.clone(),
        action: "remove".into(),
        recipe: None,
        producer_args: args.to_vec(),
        expects: BTreeMap::new(),
        written_at: now(),
    };
    remember(change.clone())?;
    Ok((change, written))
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

pub(super) fn finish(cli: &Cli, value: serde_json::Value, text: String) -> Result<()> {
    let json = cli.json || !std::io::stdout().is_terminal() || cli.json_output.is_some();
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

/// Software the running system holds that the other root's receipt lacks.
fn missing_in_other(booted: &Receipt, other: &Receipt) -> Vec<String> {
    booted
        .packages
        .keys()
        .filter(|n| !other.packages.contains_key(*n))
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
/// carries, a folder of the recipe collection, the one source that holds the
/// name, or the recipe the package was installed from.
fn update_entry(package: &system::Package, lookup: &Lookup<'_>) -> Result<Option<Candidate>> {
    let local = |file: &Path, search: &Path| -> Result<Candidate> {
        let declaration = levitate_recipe::needs::declaration(file, Some(search))?;
        Ok(Candidate {
            entry: levitate_recipe::catalog::entry_of(&declaration),
            digest: Some(declaration.producer_digest()?),
        })
    };
    if let Some(all) = lookup.sources
        && let Some(release) = all.release()
        && let Some(file) = release.carries(&package.name)
    {
        let mut candidate = local(&file, &release.path)?;
        candidate.entry["source"] = sources::RELEASE.into();
        return Ok(Some(candidate));
    }
    for folder in lookup.folders {
        let file = folder.join(format!("{}.rhai", package.name));
        if file.is_file() {
            let mut candidate = local(&file, folder)?;
            candidate.entry["source"] = sources::LOCAL.into();
            return Ok(Some(candidate));
        }
    }
    if let Some(all) = lookup.sources {
        let found = all.find(&package.name);
        let listed = |source: &str| -> Result<Option<serde_json::Value>> {
            let listing = all.listing(&all.get(source)?);
            Ok(listing
                .recipes
                .iter()
                .find(|recipe| recipe["name"] == package.name.as_str())
                .cloned())
        };
        match found.as_slice() {
            [only] => {
                if let Some(entry) = listed(&only.source)? {
                    return Ok(Some(Candidate {
                        entry,
                        digest: None,
                    }));
                }
            }
            [] => {}
            _ => {
                let names: Vec<&str> = found.iter().map(|found| found.source.as_str()).collect();
                anyhow::bail!(
                    "several sources hold a recipe named {}: {}; the one it was installed from is not recorded here, so use a recipe folder of your own (recipe source add --path FOLDER) with that recipe in it",
                    package.name,
                    names.join(", ")
                );
            }
        }
    }
    if package.recipe.is_file() {
        let search = package.recipe.parent().unwrap_or(Path::new("/"));
        return local(&package.recipe, search).map(Some);
    }
    Ok(None)
}

/// `recipe --system updates --json`: what `recipe --system update` would
/// change in `root`, the root system changes go to (`label` names it, None
/// for a single root), from the recipes as last fetched. Nothing is fetched
/// or run. What the newer recipe newly asks for is known only for a package
/// whose installed recipe's NEEDS Recipe recorded when it installed it.
fn updates_for_root(
    cli: &Cli,
    root: &Path,
    label: Option<&str>,
) -> Result<(serde_json::Value, String)> {
    let receipt = system::read_receipt(root)?;
    let release = sources::Release::of(root);
    let recorded = system_records::recipes(cli).unwrap_or_else(|error| {
        eprintln!("recipe: warning: {error:#}; what the installed recipes asked for is not known");
        BTreeMap::new()
    });
    let release_root = root.to_path_buf();
    let all = Sources::new(&super::metadata::default_package_root()?)
        .with_release(move || Some(release_root.clone()))
        .for_system_change();
    let paths = super::metadata::recipe_paths(cli.recipes_path.clone());
    let lookup = Lookup {
        folders: &paths,
        sources: (!explicit(cli)).then_some(&all),
        purpose: sources::Purpose::Look,
        system: true,
    };
    let place = match label {
        Some(name) => format!("the other root ({name}, {})", root.display()),
        None => format!("the root {}", root.display()),
    };
    let mut updates = Vec::new();
    let mut problems = Vec::new();
    let mut unknown = Vec::new();
    for package in receipt.packages.values() {
        if hidden(&package.name) {
            continue;
        }
        // The release carries it: it is at the release's version, and only a
        // newer release changes it.
        if not_in_release(cli, Path::new(&package.name), &receipt, root).is_some()
            || sources::installed_from_release(package, release.as_ref())
        {
            continue;
        }
        let candidate = match update_entry(package, &lookup) {
            Ok(Some(candidate)) => candidate,
            Ok(None) => {
                problems.push(serde_json::json!({"name": package.name,
                    "problem": "no recipe for it is in the collection or the sources any more"}));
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
        // A source publishes the SHA-256 of each recipe file; a folder or the
        // release only has the file itself. Either tells whether the recipe
        // changed although its version did not.
        let published = entry["files"][0]["sha256"].as_str();
        let reason = if !to.is_empty() && to != package.version {
            Some("version")
        } else if candidate
            .digest
            .as_deref()
            .is_some_and(|digest| digest != package.recipe_digest)
        {
            Some("recipe")
        } else if published.is_some_and(|published| {
            recorded
                .get(&package.recipe_digest)
                .and_then(|record| record.file_sha256.as_deref())
                .is_some_and(|was| was != published)
        }) {
            Some("recipe")
        } else {
            None
        };
        let Some(reason) = reason else {
            continue;
        };
        let before = recorded
            .get(&package.recipe_digest)
            .map(|record| &record.needs);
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
            unknown.push(serde_json::json!(package.name));
        }
        updates.push(serde_json::json!({"name": package.name,
            "source": entry["source"],
            "from": package.version,
            "to": if to.is_empty() { package.version.as_str() } else { to },
            "reason": reason,
            "changes": changes,
            "changes_known": known}));
    }
    let mut text = format!("System updates in {place}:");
    if updates.is_empty() {
        text.push_str("\n  Every installed program is at its recipe's version.");
    }
    for update in &updates {
        text.push_str(&format!(
            "\n  {} {} -> {} ({})",
            update["name"].as_str().unwrap_or("?"),
            update["from"].as_str().unwrap_or("?"),
            update["to"].as_str().unwrap_or("?"),
            if update["reason"] == "version" {
                "a newer version"
            } else {
                "another recipe file, the same version"
            }
        ));
        if update["changes_known"] != true {
            text.push_str("; what it newly asks for is not known");
        }
    }
    for (name, problem) in problems
        .iter()
        .map(|problem| (problem["name"].as_str().unwrap_or("?"), &problem["problem"]))
    {
        text.push_str(&format!(
            "\n  {name}: {}",
            problem.as_str().unwrap_or_default()
        ));
    }
    if !unknown.is_empty() {
        text.push_str(&format!(
            "\nFor {}, what the newer recipe asks for is not known: Recipe did not record it when the installed one was installed, and that is not the same as nothing.",
            unknown
                .iter()
                .map(|name| name.as_str().unwrap_or("?"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let value = serde_json::json!({
        "schema_version": levitate_recipe::catalog::SCHEMA_VERSION,
        "root": root,
        "root_name": label,
        "upstream_checked": false,
        "updates": updates,
        "problems": problems,
        "unknown_changes": unknown,
    });
    Ok((value, text))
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
    // What a journalled change records, and how its messages name the
    // command to run.
    system::describe_change(&command_prefix(cli), &operation_of(cli));
    if cli.no_space_check {
        system::skip_space_check();
    }
    if cli.system {
        match &cli.command {
            // The catalog as a system change on the target root sees it.
            Commands::List => return Ok(false),
            Commands::Recover { abandon } => {
                recover_command(cli, *abandon)?;
                return Ok(true);
            }
            Commands::ApplyRelease { folder, reinstall } => {
                let folder = folder.clone();
                let reinstall = *reinstall;
                // Into the other root of an A/B system: recab's lock first,
                // then the change lock, and the marks around the writes.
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
            Commands::Updates { upstream, .. } => {
                anyhow::ensure!(
                    !upstream,
                    "asking upstream applies to software installed for one user; --system updates says what 'recipe --system update' would change in the root system changes go to"
                );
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
        Commands::Updates { .. } if cli.system => Some(None),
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
        return Ok(false);
    }
    let recipe = command.context(
        "--system supports install, update, remove, installed, state, updates and history",
    )?;
    // A change waits for the one running; a report (installed, state,
    // updates) never waits: it takes the lock only to settle the other root
    // below, and skips that while a change runs. On the A/B route recab's
    // lock comes first, always (`recab_lock`): a change waits for a copy or
    // update.
    let reporting = matches!(
        cli.command,
        Commands::Installed | Commands::State { .. } | Commands::Updates { .. }
    );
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
    let roots = roots()?;
    // Settling writes the other root and the record: only under the locks,
    // and a report skips it while recab (copy or update) or a change holds
    // one; recab's lock is tried first. A caller that cannot open a lock (it
    // lies beside its own record, under its own package root; recab's under
    // /run/lock) settles as it always did: its record is that caller's, and
    // without one there is nothing to settle.
    let (_report_lock, busy) = if reporting {
        if !super::recab_lock::recab_lock(false).unwrap_or(true) {
            (None, true)
        } else {
            match change_lock(cli, false) {
                Ok(Some(lock)) => (Some(lock), false),
                Ok(None) => {
                    super::recab_lock::release();
                    (None, true)
                }
                Err(_) => (None, false),
            }
        }
    } else {
        (None, false)
    };
    // Accounts go into this computer's settings and the other root's own
    // files; recab hears of the writes into the other root.
    system::share_accounts(&roots.booted, &roots.other_name);
    let _marks = super::recab_lock::WriteMarks::new();
    // A change first undoes or finishes an interrupted one in the other
    // root; a report only tells of it and writes nothing there.
    let journal = if reporting {
        pending_report(cli, &roots.other, _report_lock.is_some())
    } else {
        recover_first(cli, &roots.other)?;
        false
    };
    let failed = if busy {
        eprintln!(
            "A system change is running; this reports the roots as they are now, without first writing again what a copy wiped from the other root."
        );
        Vec::new()
    } else if journal {
        Vec::new()
    } else {
        match settle(cli, &roots, skipped(&cli.command).as_deref()) {
            Ok(failed) => failed,
            // A report still prints when recab refuses the write (the booted
            // root is not the boot default yet); a change stops with exit 21.
            Err(error) if reporting && super::recab_lock::refused(&error) => {
                eprintln!(
                    "The running root is not the boot default yet, so this reports the roots as they are now, without first writing again what a copy wiped from the other root."
                );
                Vec::new()
            }
            Err(error) => return Err(error),
        }
    };
    let booted = system::read_receipt(&roots.booted)?;
    match &cli.command {
        Commands::Installed => report(cli, &roots, &booted, &failed)?,
        Commands::State { .. } => program_state(cli, &roots, &booted, &recipe.unwrap(), &failed)?,
        Commands::Updates { .. } => {
            let (value, text) = updates_for_root(cli, &roots.other, Some(&roots.other_name))?;
            finish(cli, value, text)?;
        }
        _ => {
            if let Some((package, why)) = failed.first() {
                anyhow::bail!(
                    "{package} was in the other root and is gone, and writing it again failed: {why}\nThe system change you asked for was not made."
                );
            }
            change(cli, &roots, &booted, &recipe.unwrap())?
        }
    }
    Ok(true)
}

/// The lock that lets one command write system state at a time: a root's
/// receipt (a change reads it once and writes it back as it changed it; a
/// second writer in between would be lost from it), Recipe's A/B record and
/// the system producer's state. Taken once per process, in [`route`], and
/// held until the command ends. With `wait`, waits for the command holding
/// it; without, returns None while one does.
fn change_lock(cli: &Cli, wait: bool) -> Result<Option<std::fs::File>> {
    use fs2::FileExt;
    let (base, _, _) = producer_dirs(cli)?;
    std::fs::create_dir_all(&base)?;
    let lock = levitate_recipe::fsx::open_lease(&base.join("change.lock"), true)?;
    if lock.try_lock_exclusive().is_ok() {
        return Ok(Some(lock));
    }
    if !wait {
        return Ok(None);
    }
    eprintln!("Waiting for another system change to finish...");
    match lock.lock_exclusive() {
        Ok(()) => Ok(Some(lock)),
        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
            anyhow::bail!(
                "interrupted while waiting for another system change to finish; nothing was changed"
            )
        }
        Err(error) => Err(error).context("cannot lock the system change"),
    }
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

/// What one recipe of an install or update did.
enum Attempt {
    /// Resolved: this is the recipe to run.
    Run(PathBuf),
    Done(Box<Change>, Box<Written>),
    /// An update of a package the root's release no longer carries: it
    /// changes only with a system release.
    NotInRelease(String, String),
    Failed(anyhow::Error),
}

fn change(cli: &Cli, roots: &Roots, booted: &Receipt, recipe: &Path) -> Result<()> {
    // The other root's receipt is read once: each write hands on the receipt
    // it wrote.
    let mut other = system::read_receipt(&roots.other)?;
    let lacking = missing_in_other(booted, &other);
    if !lacking.is_empty() {
        eprintln!(
            "The running system has {}, which the other root ({}) does not; `recab copy` makes the other root a copy of the running system.",
            lacking.join(", "),
            roots.other_name
        );
    }
    let action = match &cli.command {
        Commands::Install { .. } => "install",
        Commands::Update { .. } => "update",
        _ => "remove",
    };
    if action == "update"
        && more_recipes(cli).is_empty()
        && let Some((name, why)) = not_in_release(cli, recipe, &other, &roots.other)
    {
        return finish(
            cli,
            serde_json::json!({"action": "update", "package": name, "changed": false,
                "not_in_release": true, "reason": why, "other_root": roots.other_name,
                "other_mount": roots.other, "running_root": roots.booted_name,
                "effects": Effects::unchanged().json(), "present": [], "kept_config": [],
                "new_config_beside": [], "accounts_created": [], "var_seeded": []}),
            why,
        );
    }
    let args = producer_args(cli)?;
    let mut all_names = std::collections::BTreeSet::new();
    let mut all_written = Vec::new();
    // An update of several names changes what it can: one failure neither
    // undoes nor stops the others. Each recipe's outcome is in the result.
    let mut outcomes: Vec<serde_json::Value> = Vec::new();
    let mut not_made: Vec<(String, String)> = Vec::new();
    let mut first: Option<Change> = None;
    if action == "remove" {
        if other.find(recipe).is_err() && other.find(Path::new(&stem(recipe))).is_err() {
            // Recorded but never in place: forget it.
            let mut record = load_record()?;
            let before = record.changes.len();
            record.changes.retain(|c| c.package != stem(recipe));
            if record.changes.len() != before {
                save_record(&record)?;
                return finish(
                    cli,
                    serde_json::json!({"action":"remove","package":stem(recipe),"other_root":roots.other_name,"changed":false}),
                    format!(
                        "{} was not in the other root; it is no longer waiting to be written.",
                        stem(recipe)
                    ),
                );
            }
        }
        let name = other
            .find(recipe)
            .or_else(|_| other.find(Path::new(&stem(recipe))))
            .map(|p| p.name.clone())
            .unwrap_or_else(|_| stem(recipe));
        let (done, mut written) =
            remove_package(cli, roots, std::mem::take(&mut other), &name, &args)?;
        if let Some(wrote) = written.receipt.take() {
            other = wrote;
        }
        all_written.push(written);
        first = Some(done);
    } else {
        // Every name resolved before anything runs: the plan event lists all
        // of them, and a name with no recipe is that recipe's own failure.
        let names: Vec<PathBuf> = std::iter::once(recipe.to_path_buf())
            .chain(more_recipes(cli))
            .collect();
        let mut prepared = Vec::new();
        for named in &names {
            let outcome = if action == "update"
                && let Some((package, why)) = not_in_release(cli, named, &other, &roots.other)
            {
                Attempt::NotInRelease(package, why)
            } else {
                match resolve_for(cli, named, action, &other, "the other root", &roots.other) {
                    Ok(path) => Attempt::Run(path),
                    Err(error) => Attempt::Failed(error),
                }
            };
            prepared.push((stem(named), outcome));
        }
        if cli.machine_events && names.len() > 1 {
            let plan: Vec<serde_json::Value> = prepared
                .iter()
                .map(|(named, outcome)| {
                    let steps = match outcome {
                        Attempt::Run(path) => {
                            let parent = path.parent().unwrap_or(Path::new("/"));
                            levitate_recipe::needs::declaration(path, Some(parent))
                                .map(|declaration| declaration.declared.steps())
                                .unwrap_or_default()
                        }
                        _ => Vec::new(),
                    };
                    serde_json::json!({"name": named, "steps": steps})
                })
                .collect();
            eprintln!("{}", serde_json::json!({"event": "plan", "recipes": plan}));
        }
        for (named, outcome) in prepared {
            let attempt = match outcome {
                Attempt::Run(path) => {
                    match install_package(cli, roots, &other, &path, &args, action) {
                        Ok((change, written)) => Attempt::Done(Box::new(change), Box::new(written)),
                        Err(error) => Attempt::Failed(error),
                    }
                }
                other => other,
            };
            match attempt {
                Attempt::Done(change, mut written) => {
                    if let Some(wrote) = written.receipt.take() {
                        other = wrote;
                    }
                    all_names.extend(change.expects.keys().cloned());
                    if action == "update" {
                        outcomes.push(serde_json::json!({"recipe": named,
                            "name": change.package,
                            "ok": true,
                            "changed": !change.expects.is_empty(),
                            "version": other.packages.get(&change.package).map(|p| &p.version)}));
                    }
                    all_written.push(*written);
                    first.get_or_insert(*change);
                }
                Attempt::NotInRelease(package, why) => {
                    eprintln!("{why}");
                    outcomes.push(serde_json::json!({"recipe": named, "name": package,
                        "ok": true, "changed": false, "not_in_release": true, "reason": why}));
                }
                Attempt::Failed(error) if action == "update" => {
                    let reason = format!("{error:#}");
                    // The last word on this recipe's failure, for a front end:
                    // the step that failed, named as `recipe`'s own events do.
                    if cli.machine_events {
                        eprintln!(
                            "{}",
                            serde_json::json!({"event": "step", "recipe": named,
                                "step": "install", "status": "failed", "msg": reason})
                        );
                    }
                    eprintln!("{named} was not updated: {reason}");
                    outcomes.push(serde_json::json!({"recipe": named, "name": named,
                        "ok": false, "error": reason}));
                    not_made.push((named, reason));
                }
                Attempt::Failed(error) => return Err(error),
                Attempt::Run(_) => unreachable!("a run is installed above"),
            }
        }
    }
    if let Some(done) = &first
        && action == "remove"
    {
        all_names.extend(done.expects.keys().cloned());
    }
    let changed = action == "remove" || !all_names.is_empty();
    let mut effects = if changed {
        effects(cli, &roots.other, &other)
    } else {
        Effects::unchanged()
    };
    let after = effects.receipt.take().unwrap_or(other);
    let package = first
        .as_ref()
        .map(|change| change.package.clone())
        .unwrap_or_else(|| stem(recipe));
    let mut value = serde_json::json!({"action": action, "package": package, "packages": all_names,
        "other_root": roots.other_name, "other_mount": roots.other,
        "running_root": roots.booted_name, "active_now": false,
        "in_other_root": after.packages.contains_key(&package),
        // Section 8.6: the program's state in the root written.
        "state": if after.packages.contains_key(&package) { "installed" } else { "none" }});
    // The same report of what the change left alone as a change to one root:
    // present, kept_config, new_config_beside, accounts_created, var_seeded.
    if let (Some(map), serde_json::Value::Object(more)) =
        (value.as_object_mut(), Written::merge(all_written).json())
    {
        map.extend(more);
    }
    let outcome_count = outcomes.len();
    if action == "update" {
        value["outcomes"] = serde_json::Value::Array(outcomes);
        value["failed"] = serde_json::Value::Array(
            not_made
                .iter()
                .map(|(package, error)| serde_json::json!({"package": package, "error": error}))
                .collect(),
        );
    }
    value["effects"] = effects.json();
    let written: Vec<String> = all_names.iter().cloned().collect();
    let text = if action == "remove" {
        format!(
            "Removed {package} from the other root ({}, {}). It stays in the running system until root {} is booted.",
            roots.other_name,
            roots.other.display(),
            roots.other_name
        )
    } else if action == "update" {
        let mut text = if written.is_empty() {
            format!(
                "Nothing was updated in the other root ({}, {}); it stays as it is until root {} is booted.",
                roots.other_name,
                roots.other.display(),
                roots.other_name
            )
        } else {
            format!(
                "Updated {} in the other root ({}, {}), not into the running system. It becomes active when root {} is booted.",
                written.join(", "),
                roots.other_name,
                roots.other.display(),
                roots.other_name
            )
        };
        for (name, why) in &not_made {
            text.push_str(&format!("\n{name} was not updated: {why}"));
        }
        text
    } else {
        let names = if written.is_empty() {
            package.clone()
        } else {
            written.join(", ")
        };
        format!(
            "Installed {names} into the other root ({}, {}), not into the running system. It becomes active when root {} is booted.",
            roots.other_name,
            roots.other.display(),
            roots.other_name
        )
    };
    finish(cli, value, text)?;
    let mut problems = Vec::new();
    if !not_made.is_empty() {
        problems.push(format!(
            "{} of {} recipes were not updated: {}",
            not_made.len(),
            outcome_count,
            not_made
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if let Err(error) = effects.result() {
        problems.push(format!("{error:#}"));
    }
    anyhow::ensure!(problems.is_empty(), "{}", problems.join("\n"));
    Ok(())
}

/// Whether the collection is explicit (`--recipes-path`, `$RECIPE_PATH`):
/// it stays isolated, with no sources and no release source.
fn explicit(cli: &Cli) -> bool {
    cli.recipes_path.is_some() || std::env::var_os("RECIPE_PATH").is_some()
}

/// For an update by name of a package the root holds from its release's
/// recipes that the root's release source no longer carries: the package and
/// why it is not updated. Such a package changes only with a system release,
/// so no other source updates it. None for anything else, and with an
/// explicit collection or a recipe given as a file.
fn not_in_release(
    cli: &Cli,
    recipe: &Path,
    installed: &Receipt,
    root: &Path,
) -> Option<(String, String)> {
    if explicit(cli) || recipe.is_file() || recipe.components().count() != 1 {
        return None;
    }
    let release = sources::Release::of(root)?;
    let package = installed
        .find(recipe)
        .or_else(|_| installed.find(Path::new(&stem(recipe))))
        .ok()?;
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
    let paths = super::metadata::recipe_paths(cli.recipes_path.clone());
    let root = root.to_path_buf();
    let sources = Sources::new(&super::metadata::default_package_root()?)
        .with_release(move || Some(root.clone()))
        .for_system_change();
    let explicit = explicit(cli);
    let lookup = Lookup {
        folders: &paths,
        sources: (!explicit).then_some(&sources),
        purpose: sources::Purpose::Install,
        system: true,
    };
    Ok(match resolve_recipe_path(recipe, &lookup) {
        Ok(path) => {
            if let Commands::Install { sha256, .. } = &cli.command {
                require_sha256(&path, sha256.as_deref())?;
            }
            std::fs::canonicalize(path)?
        }
        Err(e) if action == "install" || explicit => return Err(e),
        // An update with no catalog entry uses the recipe the package came
        // from. The receipt's path is a note of where that copy lay (on an
        // install medium, it is gone once the system runs): it is used only
        // while the file is still there.
        Err(_) => {
            let package = installed
                .find(recipe)
                .or_else(|_| installed.find(Path::new(&stem(recipe))))
                .with_context(|| format!("{} is not installed in {place}", recipe.display()))?;
            anyhow::ensure!(
                package.recipe.is_file(),
                "{} {} was installed from {}, which is no longer there, and no recipe source here has a recipe named {}; add a source that has it (recipe source add), or give the recipe with --recipes-path FOLDER or as a file",
                package.name,
                package.version,
                package.recipe.display(),
                package.name
            );
            package.recipe.clone()
        }
    })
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
    let action = match &cli.command {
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
        Commands::Updates { .. } => {
            let (mut value, mut text) = updates_for_root(cli, &root, None)?;
            pending_report(cli, &root, false);
            noted(&mut value, &mut text);
            return finish(cli, value, text);
        }
        Commands::Install { .. } => "install",
        Commands::Update { .. } => "update",
        _ => "remove",
    };
    // An interrupted change is undone or finished first (the change lock is
    // held); the receipt is read again after it.
    let receipt = if recover_first(cli, &root)? {
        system::read_receipt(&root)?
    } else {
        receipt
    };
    let recipe = recipe.unwrap();
    let first_named = stem(&recipe);
    if action == "update"
        && let Some((name, why)) = not_in_release(cli, &recipe, &receipt, &root)
    {
        return finish(
            cli,
            serde_json::json!({"action": "update", "package": name, "changed": false,
                "not_in_release": true, "reason": why, "packages": [], "root": root,
                "receipt": root.join(system::RECEIPT), "effects": Effects::unchanged().json(), "present": [], "kept_config": [],
                "new_config_beside": [], "accounts_created": [], "var_seeded": []}),
            why,
        );
    }
    // The receipt read above is the only read: each write hands on the
    // receipt it wrote.
    let mut receipt = receipt;
    let mut all = Vec::new();
    let mut outcomes: Vec<serde_json::Value> = Vec::new();
    let mut not_made: Vec<(String, String)> = Vec::new();
    let mut first_name: Option<String> = None;
    let names: Vec<PathBuf> = std::iter::once(recipe).chain(more_recipes(cli)).collect();
    // Every name resolved before anything runs: the plan event lists all of
    // them, and a name with no recipe is that recipe's own failure.
    let mut prepared = Vec::new();
    for named in &names {
        let outcome = if action == "update"
            && let Some((package, why)) = not_in_release(cli, named, &receipt, &root)
        {
            Attempt::NotInRelease(package, why)
        } else if action == "remove" {
            Attempt::Run(named.clone())
        } else {
            match resolve_for(cli, named, action, &receipt, &place, &root) {
                Ok(path) => Attempt::Run(path),
                Err(error) => Attempt::Failed(error),
            }
        };
        prepared.push((stem(named), outcome));
    }
    if cli.machine_events && names.len() > 1 {
        let plan: Vec<serde_json::Value> = prepared
            .iter()
            .map(|(named, outcome)| {
                let steps = match outcome {
                    Attempt::Run(path) if action != "remove" => {
                        let parent = path.parent().unwrap_or(Path::new("/"));
                        levitate_recipe::needs::declaration(path, Some(parent))
                            .map(|declaration| declaration.declared.steps())
                            .unwrap_or_default()
                    }
                    _ => Vec::new(),
                };
                serde_json::json!({"name": named, "steps": steps})
            })
            .collect();
        eprintln!("{}", serde_json::json!({"event": "plan", "recipes": plan}));
    }
    for (named, outcome) in prepared {
        let attempt = match outcome {
            Attempt::Run(path) if action == "remove" => {
                let found = receipt
                    .find(&path)
                    .or_else(|_| receipt.find(Path::new(&named)))
                    .map(|p| p.name.clone())
                    .with_context(|| format!("{named} is not installed in {place}"));
                match found {
                    Ok(name) => match remove_from(&root, &name, std::mem::take(&mut receipt)) {
                        Ok(written) => Attempt::Done(
                            Box::new(Change {
                                package: written.name.clone(),
                                action: "remove".into(),
                                recipe: None,
                                producer_args: Vec::new(),
                                expects: BTreeMap::new(),
                                written_at: now(),
                            }),
                            Box::new(written),
                        ),
                        Err(error) => Attempt::Failed(error),
                    },
                    Err(error) => Attempt::Failed(error),
                }
            }
            Attempt::Run(path) => {
                match write_into(
                    cli,
                    &root,
                    &receipt,
                    &root,
                    &path,
                    &producer_args(cli)?,
                    "root",
                ) {
                    Ok(written) => Attempt::Done(
                        Box::new(Change {
                            package: written.name.clone(),
                            action: action.into(),
                            recipe: Some(path),
                            producer_args: Vec::new(),
                            expects: written.expects.clone(),
                            written_at: now(),
                        }),
                        Box::new(written),
                    ),
                    Err(error) => Attempt::Failed(error),
                }
            }
            other => other,
        };
        match attempt {
            Attempt::Done(change, mut written) => {
                if let Some(wrote) = written.receipt.take() {
                    receipt = wrote;
                }
                written.note(cli, &root.display().to_string());
                if action == "update" {
                    outcomes.push(serde_json::json!({"recipe": named, "name": change.package,
                        "ok": true, "changed": !change.expects.is_empty(),
                        "version": receipt.packages.get(&change.package).map(|p| &p.version)}));
                }
                first_name.get_or_insert(change.package.clone());
                all.push(*written);
            }
            Attempt::NotInRelease(package, why) => {
                eprintln!("{why}");
                outcomes.push(serde_json::json!({"recipe": named, "name": package,
                    "ok": true, "changed": false, "not_in_release": true, "reason": why}));
            }
            Attempt::Failed(error) if action == "update" => {
                let reason = format!("{error:#}");
                if cli.machine_events {
                    eprintln!(
                        "{}",
                        serde_json::json!({"event": "step", "recipe": named,
                            "step": "install", "status": "failed", "msg": reason})
                    );
                }
                eprintln!("{named} was not updated: {reason}");
                outcomes.push(serde_json::json!({"recipe": named, "name": named,
                    "ok": false, "error": reason}));
                not_made.push((named, reason));
            }
            Attempt::Failed(error) => return Err(error),
            Attempt::Run(_) => unreachable!("a run is installed above"),
        }
    }
    let changed = action == "remove" || all.iter().any(|w| !w.expects.is_empty());
    let mut effects = if changed {
        effects(cli, &root, &receipt)
    } else {
        Effects::unchanged()
    };
    let first = first_name.unwrap_or(first_named);
    let after = effects.receipt.take().unwrap_or(receipt);
    let mut value = serde_json::json!({"action": action, "package": first,
        "packages": all.iter().flat_map(|w| w.expects.keys()).collect::<Vec<_>>(),
        "root": root, "receipt": root.join(system::RECEIPT),
        // Section 8.6: the program's state in the root written.
        "state": if after.packages.contains_key(&first) { "installed" } else { "none" }});
    let merged = Written::merge(all);
    if let (Some(map), serde_json::Value::Object(more)) = (value.as_object_mut(), merged.json()) {
        map.extend(more);
    }
    let outcome_count = outcomes.len();
    if action == "update" {
        value["outcomes"] = serde_json::Value::Array(outcomes);
        value["failed"] = serde_json::Value::Array(
            not_made
                .iter()
                .map(|(package, error)| serde_json::json!({"package": package, "error": error}))
                .collect(),
        );
    }
    value["effects"] = effects.json();
    let verb = match action {
        "install" => "Installed",
        "update" => "Updated",
        _ => "Removed",
    };
    let preposition = if action == "remove" { "from" } else { "in" };
    let names = merged.expects.keys().cloned().collect::<Vec<_>>();
    let mut text = if action == "remove" {
        format!("{verb} {first} {preposition} {place}.")
    } else if names.is_empty() {
        format!(
            "Nothing to write: {place} already holds {}.",
            merged.present.join(", ")
        )
    } else {
        format!("{verb} {} {preposition} {place}.", names.join(", "))
    };
    if action != "remove" && !names.is_empty() && !merged.present.is_empty() {
        text.push_str(&format!(" Already there: {}.", merged.present.join(", ")));
    }
    for (name, why) in &not_made {
        text.push_str(&format!("\n{name} was not updated: {why}"));
    }
    finish(cli, value, text)?;
    let mut problems = Vec::new();
    if !not_made.is_empty() {
        problems.push(format!(
            "{} of {} recipes were not updated: {}",
            not_made.len(),
            outcome_count,
            not_made
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if let Err(error) = effects.result() {
        problems.push(format!("{error:#}"));
    }
    anyhow::ensure!(problems.is_empty(), "{}", problems.join("\n"));
    Ok(())
}

/// More recipes named on an install or update command line.
fn more_recipes(cli: &Cli) -> Vec<PathBuf> {
    match &cli.command {
        Commands::Install { more, .. } | Commands::Update { more, .. } => more.clone(),
        _ => Vec::new(),
    }
}

/// Where a root keeps the recipe that rebuilds its whole-root caches.
const EFFECTS_RECIPE: &str = "usr/lib/recipe/effects.rhai";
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
}

/// What running the root's effects recipe did.
enum Run {
    /// Nothing changed, so nothing ran.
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
        }
    }

    pub(super) fn failed(&self) -> bool {
        matches!(self.recipe, Run::Failed(_)) || matches!(self.cache, Cache::Failed(_))
    }

    pub(super) fn json(&self) -> serde_json::Value {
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

/// After a system change to `root`: run the root's effects recipe (unless
/// `--no-effects`), then rebuild the root's glibc library cache. The cache is
/// rebuilt with or without `--no-effects`: that option defers the effects
/// recipe to a caller's last change, and the cache is not part of that
/// recipe; it takes a moment, and every change leaves the root's libraries
/// findable.
/// `held` is the root's receipt as the change left it.
pub(super) fn effects(cli: &Cli, root: &Path, held: &Receipt) -> Effects {
    let (recipe, receipt) = effects_recipe(cli, root, held);
    Effects {
        recipe,
        cache: Cache::of(root),
        receipt,
    }
}

/// Run the root's effects recipe (`usr/lib/recipe/effects.rhai`), if it has
/// one, with the root as its read-only input `root`, and write its `system`
/// output into the root as the reserved package `system-effects`, replacing
/// that package's previous files.
fn effects_recipe(cli: &Cli, root: &Path, held: &Receipt) -> (Run, Option<Receipt>) {
    if cli.no_effects {
        return (Run::Skipped, None);
    }
    let recipe = root.join(EFFECTS_RECIPE);
    if !std::fs::symlink_metadata(&recipe).is_ok_and(|m| m.is_file()) {
        return (Run::None, None);
    }
    eprintln!("Rebuilding the root's caches with /{EFFECTS_RECIPE}...");
    let mut wrote = None;
    let mut run = || -> Result<usize> {
        let mut args = producer_args(cli)?;
        // Staged into the run as a copy (README, "Root effects").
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
    super::recab_lock::before_write()?;
    system::apply(root, &payloads, &plan)?;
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
        .and_then(|path| levitate_recipe::needs::declaration(&path, path.parent()).ok());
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
        Commands::RecordBase { release } => format!("record-base --release {}", release.display()),
        // A report writes the other root of an A/B system again after a
        // copy wiped what Recipe had written there.
        Commands::Installed => "installed".into(),
        Commands::State { recipe } => format!("state {}", recipe.display()),
        _ => "system change".into(),
    }
}

/// Before a change writes `root` (the change lock is held): undo or finish
/// a change that was interrupted there, and say what was done. A change
/// that is now written in full gets what a change gets after it: the
/// effects recipe and the library cache ([`after_recovery`]). True when a
/// journal was found.
pub(super) fn recover_first(cli: &Cli, root: &Path) -> Result<bool> {
    if system::pending_change(root).is_none() {
        return Ok(false);
    }
    super::recab_lock::before_write()?;
    let done = system::recover(root, false)?;
    if let Some(message) = done.message() {
        eprintln!("{message}");
    }
    if let Err(error) = after_recovery(cli, root, done.word()).result() {
        eprintln!("recipe: warning: {error:#}");
    }
    Ok(true)
}

/// After a recovery that left a change written in full (`done` or
/// `finished`): the root's effects recipe and its library cache, as after
/// any change (the interrupted command never got to them). Nothing for an
/// undone or abandoned change.
fn after_recovery(cli: &Cli, root: &Path, word: &str) -> Effects {
    if !matches!(word, "done" | "finished") {
        return Effects::unchanged();
    }
    match system::read_receipt(root) {
        Ok(receipt) => effects(cli, root, &receipt),
        Err(error) => {
            eprintln!(
                "recipe: warning: the receipt of {} cannot be read after the recovery ({error:#}), so its effects recipe and library cache did not run. The next system change that writes this root runs them.",
                root.display()
            );
            Effects::unchanged()
        }
    }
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
    let running = !held && matches!(change_lock(cli, false), Ok(None));
    let line = system::pending_change_line(&operation, running);
    let field = serde_json::json!({
        "operation": operation,
        "state": if running { "running" } else { "interrupted" },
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
    let root = match &cli.root {
        Some(dir) => std::fs::canonicalize(dir)
            .with_context(|| format!("the root {} does not exist", dir.display()))?,
        None if ab => roots()?.other,
        None => std::env::var_os("RECIPE_BOOTED_ROOT").map_or_else(|| "/".into(), PathBuf::from),
    };
    if system::pending_change(&root).is_some() {
        super::recab_lock::before_write()?;
    }
    let done = system::recover(&root, abandon)?;
    let effects = after_recovery(cli, &root, done.word());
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
    finish(
        cli,
        serde_json::json!({"root": root, "recovered": done.word(),
            "operation": done.operation(), "message": text, "effects": effects.json()}),
        text,
    )?;
    effects.result()
}
