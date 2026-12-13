//! Recipe's own records of system changes, beside the roots' receipts.
//!
//! The receipt cannot hold them: `system.json` is strict, and an older Recipe
//! refuses a field it does not know, so what each installed recipe asked for
//! (`system-recipes.json`, by recipe digest) and a log of the changes that
//! succeeded (`system-history.jsonl`) live beside Recipe's other records under
//! `/var/lib/recipe`. That `/var` is the computer's shared one, so both roots
//! read it; a root that is not running (`--root DIR`, an installer's target)
//! keeps its own under `DIR/var/lib/recipe`. Both are readable by everyone.
use anyhow::{Context, Result, ensure};
use levitate_recipe::needs::Needs;
use levitate_recipe::packages::HistoryEntry;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::cli::Cli;

/// What a system-installed recipe asked for when it was installed, by the
/// recipe digest the root's receipt records.
const RECIPES_FILE: &str = "system-recipes.json";
/// One JSON line per system change that succeeded.
const HISTORY_FILE: &str = "system-history.jsonl";
/// When the log grows past this, its oldest lines are dropped.
const MAX_LOG: u64 = 512 * 1024;
/// What a trim keeps: the newest lines that fit in this many bytes.
const KEEP_LOG: u64 = 256 * 1024;
const SCHEMA: u32 = 1;

/// What each system-installed recipe asked for, kept by recipe digest.
const RECIPES_KIND: levitate_recipe::schema::Kind<'static> = levitate_recipe::schema::Kind {
    what: "record of what system recipes asked for",
    field: "schema_version",
    current: SCHEMA,
    newest: SCHEMA,
    oldest: SCHEMA,
    migrations: &[],
    newer: "A newer Recipe wrote it; this one reads its own records only up to this schema.",
    older: "It is older than any Recipe this one reads; update Recipe.",
};

/// One package a system change wrote, as the history tells it.
#[derive(Clone, Debug)]
pub(crate) struct Change {
    /// `install`, `update` or `remove`.
    pub(crate) what: String,
    pub(crate) package: String,
    pub(crate) from: Option<String>,
    pub(crate) to: Option<String>,
}

/// A recipe as the root took it: the digest of the recipe file it was read
/// from, and its NEEDS.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Record {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) file_sha256: Option<String>,
    pub(crate) needs: Needs,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Recipes {
    schema_version: u32,
    #[serde(default)]
    recipes: BTreeMap<String, Record>,
}

/// Where the records of a change go: the root a `--root` names, else the
/// package root (`/var/lib/recipe` for root, on the `/var` both roots share).
pub(crate) fn dir(cli: &Cli) -> Result<PathBuf> {
    match &cli.root {
        Some(dir) => Ok(std::path::absolute(dir)?.join("var/lib/recipe")),
        None => super::metadata::default_package_root(),
    }
}

/// What each installed recipe asked for, by recipe digest. A system installed
/// before Recipe kept this has no entry: what its update newly asks for is
/// not known, which is not the same as nothing.
pub(crate) fn recipes(cli: &Cli) -> Result<BTreeMap<String, Record>> {
    let path = dir(cli)?.join(RECIPES_FILE);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    levitate_recipe::schema::read::<Recipes>(&text, &RECIPES_KIND)
        .map(|read| read.value.recipes)
        .with_context(|| format!("{} is not a usable record", path.display()))
}

/// Every system change recorded, newest first. A missing log is empty; a line
/// that cannot be read (a partly written last one) is left out.
pub(crate) fn history(cli: &Cli) -> Result<Vec<HistoryEntry>> {
    let path = dir(cli)?.join(HISTORY_FILE);
    let file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let metadata = file.metadata()?;
    ensure!(
        (metadata.uid() == unsafe { libc::geteuid() } || metadata.uid() == 0)
            && metadata.mode() & 0o022 == 0,
        "{} must be owned by root (or this user) and not writable by others",
        path.display()
    );
    let mut bytes = Vec::new();
    file.take(MAX_LOG * 2).read_to_end(&mut bytes)?;
    let mut entries: Vec<HistoryEntry> = bytes
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect();
    entries.reverse();
    Ok(entries)
}

/// Record a system change that succeeded: the packages it wrote into `root`
/// (its slot's name, or its path) and what their recipes asked for. A record
/// that cannot be written never undoes or fails the change; it is reported on
/// the diagnostic stream.
pub(crate) fn note(
    cli: &Cli,
    root: &str,
    changes: &[Change],
    records: &[(String, Option<String>, Needs)],
) {
    let mut warnings = Vec::new();
    if !records.is_empty()
        && let Err(error) = remember_recipes(cli, records)
    {
        warnings.push(format!("what its recipes asked for: {error:#}"));
    }
    if !changes.is_empty()
        && let Err(error) = append_history(cli, root, changes)
    {
        warnings.push(format!("its history: {error:#}"));
    }
    for warning in warnings {
        eprintln!(
            "recipe: warning: the system change is made, but Recipe cannot write its own record of {warning}"
        );
    }
}

fn remember_recipes(cli: &Cli, records: &[(String, Option<String>, Needs)]) -> Result<()> {
    let mut all = recipes(cli)?;
    for (digest, file_sha256, needs) in records {
        all.insert(
            digest.clone(),
            Record {
                file_sha256: file_sha256.clone(),
                needs: needs.clone(),
            },
        );
    }
    let path = dir(cli)?.join(RECIPES_FILE);
    write_record(
        &path,
        &Recipes {
            schema_version: SCHEMA,
            recipes: all,
        },
    )
}

fn write_record(path: &Path, recipes: &Recipes) -> Result<()> {
    let Some(parent) = path.parent() else {
        anyhow::bail!("{} has no folder", path.display());
    };
    create_records_dir(parent)?;
    let temp = path.with_extension("json.new");
    let mut out = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temp)
        .with_context(|| format!("writing {}", temp.display()))?;
    out.write_all(&serde_json::to_vec_pretty(recipes)?)?;
    out.sync_all()?;
    fs::rename(&temp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

/// The folder of the records, readable by everyone: `/var/lib/recipe`, or the
/// one a `--root` names.
fn create_records_dir(path: &Path) -> Result<()> {
    if !path.is_dir() {
        fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

fn append_history(cli: &Cli, root: &str, changes: &[Change]) -> Result<()> {
    let path = dir(cli)?.join(HISTORY_FILE);
    if let Some(parent) = path.parent() {
        create_records_dir(parent)?;
    }
    let mut bytes = Vec::new();
    for change in changes {
        let entry = HistoryEntry::system(
            root,
            &change.what,
            &change.package,
            change.from.as_deref(),
            change.to.as_deref(),
        );
        bytes.extend(serde_json::to_vec(&entry)?);
        bytes.push(b'\n');
    }
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .with_context(|| format!("writing {}", path.display()))?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    let length = file.metadata()?.len();
    if length > MAX_LOG {
        trim(&path)?;
    }
    Ok(())
}

/// Replace the log by its newest lines.
fn trim(path: &Path) -> Result<()> {
    let text = fs::read(path)?;
    let mut start = text.len().saturating_sub(KEEP_LOG as usize);
    // Begin at a line of its own.
    if start > 0 {
        match text[start - 1..].iter().position(|byte| *byte == b'\n') {
            Some(offset) => start = start - 1 + offset + 1,
            None => start = text.len(),
        }
    }
    let temp = path.with_extension("jsonl.new");
    let mut staged = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temp)
        .with_context(|| format!("writing {}", temp.display()))?;
    staged.write_all(&text[start..])?;
    staged.sync_all()?;
    fs::rename(&temp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}
