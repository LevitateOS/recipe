//! Recipe's own records of system changes, beside the roots' receipts.
//!
//! The receipt cannot hold them: `system.json` is strict, and an older Recipe
//! refuses a field it does not know, so what each installed recipe asked for
//! (`system-recipes.json`, by recipe digest) and a log of the changes a root
//! holds (`system-history.jsonl`) live beside Recipe's other records under
//! `/var/lib/recipe`. That `/var` is the computer's shared one, so both roots
//! read it; a root that is not running (`--root DIR`, an installer's target)
//! keeps its own under `DIR/var/lib/recipe`. Both are readable by everyone.
//! On an A/B system the recipes themselves are kept there too, by digest.
use anyhow::{Context, Result, ensure};
use levitate_recipe::fsx::{append_log, shared_dir, shared_file};
use levitate_recipe::needs::{self, Declaration, Needs};
use levitate_recipe::packages::HistoryEntry;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::cli::Cli;

/// What a system-installed recipe asked for when it was installed, by the
/// recipe digest the root's receipt records.
const RECIPES_FILE: &str = "system-recipes.json";
/// One JSON line per package a system change wrote or removed.
const HISTORY_FILE: &str = "system-history.jsonl";
/// The recipes of the system changes in a root of an A/B system, a folder for
/// each by recipe digest: the recipe with every file it and what it needs are
/// compiled from. `recipe replay` installs exactly these again.
const KEPT_RECIPES: &str = "system-kept";
/// Beside a kept recipe: the options its producer ran with.
const KEPT_ARGS: &str = "producer-args.json";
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
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Change {
    /// `install`, `update` or `remove`.
    pub(crate) what: String,
    pub(crate) package: String,
    pub(crate) from: Option<String>,
    pub(crate) to: Option<String>,
    /// The source its recipe came from, where that is known.
    pub(crate) source: Option<String>,
}

/// A recipe as the root took it: the digest of the recipe file it was read
/// from, and its NEEDS.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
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

/// Where the records of a change are: in the root a `--root` names, else in
/// the system's store (`/var/lib/recipe`, on the `/var` both roots share).
pub(crate) fn dir(cli: &Cli) -> Result<PathBuf> {
    match &cli.root {
        Some(dir) => Ok(std::path::absolute(dir)?.join("var/lib/recipe")),
        None => super::system_route::store(cli),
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

/// Keep the recipe file `recipe`, whose producer digest is `digest`, as it is
/// now, with the `args` its producer ran with. `search` is where it found what
/// is not beside it.
pub(crate) fn keep_recipe(
    cli: &Cli,
    recipe: &Path,
    digest: &str,
    search: Option<&Path>,
    args: &[String],
) -> Result<()> {
    let kept = dir(cli)?.join(KEPT_RECIPES);
    if kept
        .canonicalize()
        .is_ok_and(|kept| recipe.starts_with(kept))
    {
        // `recipe replay` ran a kept one.
        return Ok(());
    }
    let folder = kept.join(digest);
    if !folder.is_dir() {
        let digests = |graph: &[Declaration]| -> Result<BTreeSet<(String, String)>> {
            graph
                .iter()
                .map(|node| Ok((node.name().to_owned(), node.producer_digest()?)))
                .collect()
        };
        let graph = needs::declarations(recipe, search)?;
        let main = graph.last().context("the recipe declares nothing")?;
        ensure!(
            main.producer_digest()? == digest,
            "{} changed while it ran",
            recipe.display()
        );
        let beside = main.recipe.parent().map(Path::to_owned);
        let search = search.and_then(|search| search.canonicalize().ok());
        shared_dir(&kept)?;
        let staged = tempfile::Builder::new().prefix(".new-").tempdir_in(&kept)?;
        for (path, sha256) in graph.iter().flat_map(|node| &node.source_digests) {
            // Where the recipe finds it again: as it lay beside the recipe or
            // in the search folder.
            let name = beside
                .iter()
                .chain(&search)
                .find_map(|folder| path.strip_prefix(folder).ok())
                .or_else(|| path.file_name().map(Path::new))
                .context("a recipe file without a name")?;
            let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
            ensure!(
                hex::encode(Sha256::digest(&bytes)) == *sha256,
                "{} changed while it was read",
                path.display()
            );
            let target = staged.path().join(name);
            if let Ok(there) = fs::read(&target) {
                ensure!(
                    there == bytes,
                    "two different files are named {}",
                    name.display()
                );
                continue;
            }
            shared_dir(target.parent().context("no folder")?)?;
            let mut out = shared_file(&target)?;
            out.write_all(&bytes)?;
            out.sync_all()?;
        }
        let file = staged
            .path()
            .join(recipe.file_name().context("no recipe name")?);
        ensure!(
            digests(&needs::declarations(&file, Some(staged.path()))?)? == digests(&graph)?,
            "its files cannot be kept in one folder"
        );
        fs::set_permissions(staged.path(), fs::Permissions::from_mode(0o755))?;
        fs::rename(staged.keep(), &folder)?;
        fs::File::open(&kept)?.sync_all()?;
    }
    let path = folder.join(KEPT_ARGS);
    let args = serde_json::to_vec(args)?;
    if fs::read(&path).is_ok_and(|there| there == args) {
        return Ok(());
    }
    let temp = path.with_extension("json.new");
    let mut out = shared_file(&temp)?;
    out.write_all(&args)?;
    out.sync_all()?;
    fs::rename(&temp, &path)?;
    Ok(())
}

/// The kept recipe `name` with this producer digest, and the options its
/// producer ran with. None when it is not here, or is not that recipe.
pub(crate) fn kept_recipe(
    cli: &Cli,
    name: &str,
    digest: &str,
) -> Result<Option<(PathBuf, Vec<String>)>> {
    let folder = dir(cli)?.join(KEPT_RECIPES).join(digest);
    let file = folder.join(format!("{name}.rhai"));
    let same = needs::declaration(&file, Some(&folder))
        .and_then(|declaration| declaration.producer_digest())
        .is_ok_and(|found| found == digest);
    if !same {
        return Ok(None);
    }
    let path = folder.join(KEPT_ARGS);
    let args = fs::read(&path)
        .map_err(anyhow::Error::from)
        .and_then(|bytes| Ok(serde_json::from_slice(&bytes)?))
        .with_context(|| format!("reading {}", path.display()))?;
    Ok(Some((file, args)))
}

/// Drop the kept recipes whose digest is not in `live`, and what a run that
/// was cut off left there.
fn drop_kept(cli: &Cli, live: &BTreeSet<String>) -> Result<()> {
    let folder = dir(cli)?.join(KEPT_RECIPES);
    let entries = match fs::read_dir(&folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", folder.display())),
    };
    for entry in entries {
        let entry = entry?;
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|digest| live.contains(digest))
        {
            fs::remove_dir_all(entry.path())
                .with_context(|| format!("removing {}", entry.path().display()))?;
        }
    }
    Ok(())
}

/// Record a system change that is in `root` (its slot's name, or its path):
/// the packages it wrote or removed, and what their recipes asked for. `live`
/// is every recipe digest a root's receipt or a waiting change still names;
/// what is kept of any other recipe goes. What the log has of `changes` from
/// `since` on is not written twice. A record that cannot be written
/// never undoes or fails the change; it is reported on the diagnostic stream.
pub(crate) fn note(
    cli: &Cli,
    root: &str,
    changes: &[Change],
    records: &[(String, Option<String>, Needs)],
    live: Option<&BTreeSet<String>>,
    since: Option<u64>,
) {
    let mut warnings = Vec::new();
    if let Err(error) = remember_recipes(cli, records, live) {
        warnings.push(format!("what its recipes asked for: {error:#}"));
    }
    if let Some(live) = live
        && let Err(error) = drop_kept(cli, live)
    {
        warnings.push(format!("the recipes it no longer needs: {error:#}"));
    }
    if !changes.is_empty()
        && let Err(error) = append_history(cli, root, changes, since)
    {
        warnings.push(format!("its history: {error:#}"));
    }
    for warning in warnings {
        eprintln!(
            "recipe: warning: the system change is made, but Recipe cannot write its own record of {warning}"
        );
    }
}

fn remember_recipes(
    cli: &Cli,
    records: &[(String, Option<String>, Needs)],
    live: Option<&BTreeSet<String>>,
) -> Result<()> {
    let path = dir(cli)?.join(RECIPES_FILE);
    let before = match recipes(cli) {
        Ok(before) => before,
        // It cannot be read at all: leave it as it is.
        Err(error) if fs::read(&path).is_err() => return Err(error),
        // It can be read and is no usable record (cut off, edited, or a newer
        // Recipe's): it is set aside, and a new one begins.
        Err(error) => {
            let aside = path.with_extension(format!("json.damaged-{}", super::system_route::now()));
            fs::rename(&path, &aside)
                .with_context(|| format!("setting {} aside", path.display()))?;
            eprintln!(
                "recipe: warning: {error:#}; it is kept as {} and a new one begins. What recipes installed before now asked for is not known until they are installed again.",
                aside.display()
            );
            BTreeMap::new()
        }
    };
    let mut all = before.clone();
    for (digest, file_sha256, needs) in records {
        all.insert(
            digest.clone(),
            Record {
                file_sha256: file_sha256.clone(),
                needs: needs.clone(),
            },
        );
    }
    if let Some(live) = live {
        all.retain(|digest, _| live.contains(digest));
    }
    if all == before && (path.exists() || records.is_empty()) {
        return Ok(());
    }
    if let Some(folder) = path.parent() {
        shared_dir(folder)?;
    }
    let temp = path.with_extension("json.new");
    let mut out = shared_file(&temp)?;
    out.write_all(&serde_json::to_vec_pretty(&Recipes {
        schema_version: SCHEMA,
        recipes: all,
    })?)?;
    out.sync_all()?;
    fs::rename(&temp, &path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

fn append_history(cli: &Cli, root: &str, changes: &[Change], since: Option<u64>) -> Result<()> {
    let logged: Vec<HistoryEntry> = match since {
        Some(since) => history(cli)?
            .into_iter()
            .filter(|entry| entry.at >= since)
            .collect(),
        None => Vec::new(),
    };
    let path = dir(cli)?.join(HISTORY_FILE);
    if let Some(parent) = path.parent() {
        shared_dir(parent)?;
    }
    let mut lines = Vec::new();
    for change in changes {
        let entry = HistoryEntry::system(
            root,
            &change.what,
            &change.package,
            change.from.as_deref(),
            change.to.as_deref(),
            change.source.as_deref(),
        );
        if logged.iter().any(|old| {
            HistoryEntry {
                at: old.at,
                ..entry.clone()
            } == *old
        }) {
            continue;
        }
        lines.extend(serde_json::to_vec(&entry)?);
        lines.push(b'\n');
    }
    if lines.is_empty() {
        return Ok(());
    }
    if append_log(&path, &lines)? > MAX_LOG {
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
    let mut staged = shared_file(&temp)?;
    staged.write_all(&text[start..])?;
    staged.sync_all()?;
    fs::rename(&temp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}
