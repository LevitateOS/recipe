//! Journalled system changes (root-safety design, section 4).
//!
//! A change is written in two phases, with a journal
//! (`usr/lib/recipe/change.json`, beside the receipt and on the same
//! filesystem) that names the plan and the phase:
//!
//! 1. **Staging.** Every wanted file, symlink and account file is put at its
//!    temp name `.recipe-write-NAME` beside its final path (a payload file is
//!    moved there when it shares the filesystem, else copied), with its digest
//!    checked and its mode, owner and attributes set; missing directories are
//!    made; a path that becomes a directory is staged as one temp tree; the
//!    new receipt is staged as `system.json.new`. One `syncfs`. Nothing in
//!    place has changed.
//! 2. **Commit.** The phase becomes `committing`. Every temp is renamed onto
//!    its path (a directory that becomes a file or link is first moved aside
//!    to `.recipe-old-NAME`), hardlinks are made through a temp name and a
//!    rename, and only then are the removals, the old directories, the stale
//!    `.recipe-new` files and the empty directories removed. The receipt is
//!    renamed, the filesystem flushed, the journal deleted.
//!
//! Every temp name follows from the plan, so recovery needs no list of its
//! own: before the commit point it undoes the change, after it it finishes
//! it ([`recover`]). Recovery runs only under the change lock; reports only
//! say that a journal is there ([`pending`]).
use super::{
    ACCOUNT_FILES, Entry, Payload, Plan, RECEIPT, Receipt, confined, move_payload, own,
    stage_receipt, sync_root, write_running_accounts,
};
use crate::target;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The journal of the change being written into a root.
pub const JOURNAL: &str = "usr/lib/recipe/change.json";
const SCHEMA: u32 = 1;
const KIND: crate::schema::Kind<'static> = crate::schema::Kind {
    what: "journal of a system change",
    field: "schema_version",
    current: SCHEMA,
    newest: SCHEMA,
    oldest: SCHEMA,
    migrations: &[],
    newer: "Recover the change with the Recipe that wrote it, or run 'recipe --system recover --abandon' to delete the journal and keep the root as it is.",
    older: "Run 'recipe --system recover --abandon' to delete the journal and keep the root as it is.",
};

const TO_DIR: &str = "to-dir";
const FROM_DIR: &str = "from-dir";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    schema_version: u32,
    operation: String,
    started_at: u64,
    phase: String,
    receipt_before_sha256: Option<String>,
    receipt_after_sha256: String,
    /// [`Plan`] without its `receipt` (the staged receipt is
    /// `system.json.new`; only its digest is here).
    plan: serde_json::Value,
}

impl Journal {
    fn plan(&self) -> Result<Plan> {
        let mut value = self.plan.clone();
        let map = value
            .as_object_mut()
            .context("the journal's plan is not an object")?;
        map.insert("receipt".into(), serde_json::to_value(Receipt::default())?);
        serde_json::from_value(value).context("the journal's plan is not usable")
    }
}

/// How the command that writes a root is named in messages, and what it is
/// doing. Set once per run by [`describe`].
struct Described {
    command: String,
    operation: String,
}

static DESCRIBED: std::sync::Mutex<Option<Described>> = std::sync::Mutex::new(None);
static SPACE_CHECK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Name the command a person runs for this root (`recipe --system`, or
/// `recipe --system --root /mnt`) and the change this run makes
/// (`install firefox`): the journal records the change, and recovery
/// messages give both.
pub fn describe(command: &str, operation: &str) {
    *DESCRIBED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Described {
        command: command.to_owned(),
        operation: operation.to_owned(),
    });
}

/// Turn off the free-space check before staging (`--no-space-check`).
pub fn skip_space_check() {
    SPACE_CHECK.store(false, std::sync::atomic::Ordering::Relaxed);
}

fn command() -> String {
    DESCRIBED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map_or_else(|| "recipe --system".into(), |d| d.command.clone())
}

fn operation() -> String {
    DESCRIBED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map_or_else(|| "system change".into(), |d| d.operation.clone())
}

/// The test hook (`RECIPE_TEST_ABORT_AT=staging:N` or `committing:N`): the
/// process ends at once, without unwinding, after the Nth step of that phase.
/// Compiled only with the `test-hooks` feature, which the e2e build turns on.
#[cfg(feature = "test-hooks")]
fn step(phase: &str) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static STAGING: AtomicU64 = AtomicU64::new(0);
    static COMMITTING: AtomicU64 = AtomicU64::new(0);
    let counter = if phase == "staging" {
        &STAGING
    } else {
        &COMMITTING
    };
    let n = counter.fetch_add(1, Ordering::Relaxed) + 1;
    let Ok(at) = std::env::var("RECIPE_TEST_ABORT_AT") else {
        return;
    };
    if at.split_once(':') == Some((phase, &n.to_string())) {
        eprintln!("recipe: test hook: stopping after {phase} step {n}");
        unsafe { libc::_exit(86) };
    }
}

#[cfg(not(feature = "test-hooks"))]
#[inline(always)]
fn step(_phase: &str) {}

/// The free bytes and the size of the filesystem holding `root`. With the
/// `test-hooks` feature, `RECIPE_TEST_FREE_BYTES=N` gives N for both.
fn space(root: &Path) -> Result<(u64, u64)> {
    #[cfg(feature = "test-hooks")]
    if let Some(n) = std::env::var("RECIPE_TEST_FREE_BYTES")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        return Ok((n, n));
    }
    let c = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(root.as_os_str()))?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    ensure!(
        unsafe { libc::statvfs(c.as_ptr(), &mut st) } == 0,
        "cannot read the free space of {}: {}",
        root.display(),
        std::io::Error::last_os_error()
    );
    let unit = st.f_frsize as u64;
    Ok((st.f_bavail as u64 * unit, st.f_blocks as u64 * unit))
}

fn size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} bytes");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

fn sha256_bytes(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

fn sha256_file(path: &Path) -> Result<Option<String>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(sha256_bytes(&bytes))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn beside(path: &Path, prefix: &str) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!("{prefix}{name}"))
}

/// `.recipe-write-NAME` beside `path`.
fn temp_of(path: &Path) -> PathBuf {
    beside(path, ".recipe-write-")
}

/// `.recipe-old-NAME` beside `path`.
fn old_of(path: &Path) -> PathBuf {
    beside(path, ".recipe-old-")
}

fn lstat(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(md) => Ok(Some(md)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn exists(path: &Path) -> Result<bool> {
    Ok(lstat(path)?.is_some())
}

/// `relative` inside `root` when every directory above it is a real
/// directory; None when one is missing or is something else (nothing can be
/// there then).
pub(super) fn lookup(root: &Path, relative: &str) -> Result<Option<PathBuf>> {
    let mut path = root.to_path_buf();
    let parts: Vec<&str> = relative.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        ensure!(
            !part.is_empty() && *part != "." && *part != "..",
            "invalid system path"
        );
        path.push(part);
        if i + 1 == parts.len() {
            break;
        }
        match lstat(&path)? {
            Some(md) if md.is_dir() => {}
            _ => return Ok(None),
        }
    }
    Ok(Some(path))
}

fn plain_dir() -> Entry {
    Entry {
        kind: "dir".into(),
        mode: 0o755,
        uid: 0,
        gid: 0,
        user: None,
        group: None,
        xattrs: BTreeMap::new(),
        link: None,
        sha256: None,
    }
}

/// The relative path the plan writes `name` at: `NAME.recipe-new` beside a
/// kept configuration file.
fn written_name(plan: &Plan, name: &str) -> String {
    if plan.beside.contains(name) {
        format!("{name}.recipe-new")
    } else {
        name.to_owned()
    }
}

/// The outermost path of the plan's type changes to a directory that holds
/// `name` (or is it).
fn tree_of<'a>(trees: &'a [String], name: &str) -> Option<&'a String> {
    trees.iter().find(|t| {
        name == t.as_str()
            || name
                .strip_prefix(t.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

fn outermost_trees(plan: &Plan) -> Vec<String> {
    let all: Vec<&String> = plan
        .type_changes
        .iter()
        .filter(|(_, kind)| kind.as_str() == TO_DIR)
        .map(|(path, _)| path)
        .collect();
    all.iter()
        .filter(|path| {
            !all.iter().any(|other| {
                path.strip_prefix(other.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
            })
        })
        .map(|p| (*p).clone())
        .collect()
}

/// A path that becomes a directory: its new subtree is staged as one temp
/// directory beside the old entry.
struct Tree {
    dest: PathBuf,
    temp: PathBuf,
    entry: Entry,
}

/// A file or symlink staged at a temp name.
struct Item {
    name: String,
    dest: PathBuf,
    temp: PathBuf,
    entry: Entry,
    /// Inside a [`Tree`]: renamed with it, never by itself.
    tree: Option<usize>,
    /// The path is a directory that becomes this file or link.
    from_dir: bool,
}

struct Link {
    name: String,
    dest: PathBuf,
    target: String,
    from_dir: bool,
}

struct Account {
    dest: PathBuf,
    text: String,
    mode: u32,
}

/// Every path the plan writes and the temp name of each: derived from the
/// plan alone, so recovery derives the same names.
struct Layout {
    trees: Vec<Tree>,
    items: Vec<Item>,
    /// Wanted directories outside the trees, and whether the change made
    /// them (else their mode and owner are set in the commit).
    dirs: Vec<(PathBuf, Entry, bool)>,
    links: Vec<Link>,
    accounts: Vec<Account>,
    /// Directories that become a file or link: the path and where it is
    /// moved aside.
    old_dirs: Vec<(PathBuf, PathBuf)>,
    staged_receipt: PathBuf,
}

fn layout(root: &Path, plan: &Plan) -> Result<Layout> {
    let tree_names = outermost_trees(plan);
    let mut trees = Vec::new();
    for name in &tree_names {
        let dest = confined(root, name, false)?;
        trees.push(Tree {
            temp: temp_of(&dest),
            dest,
            entry: plan.wanted.get(name).cloned().unwrap_or_else(plain_dir),
        });
    }
    let mut items = Vec::new();
    let mut dirs = Vec::new();
    let mut links = Vec::new();
    let mut old_dirs = Vec::new();
    for (name, entry) in &plan.wanted {
        if plan.untouched.contains(name) {
            continue;
        }
        let from_dir = !plan.beside.contains(name)
            && plan.type_changes.get(name).map(String::as_str) == Some(FROM_DIR);
        if let Some(tree) = tree_of(&tree_names, name) {
            if name == tree {
                continue;
            }
            let index = tree_names.iter().position(|t| t == tree).unwrap();
            let rest = &name[tree.len() + 1..];
            let dest = trees[index].dest.join(rest);
            match entry.kind.as_str() {
                "hardlink" => links.push(Link {
                    name: name.clone(),
                    dest,
                    target: entry.link.clone().context("missing hardlink")?,
                    from_dir: false,
                }),
                "dir" | "file" | "symlink" => items.push(Item {
                    name: name.clone(),
                    temp: trees[index].temp.join(rest),
                    dest,
                    entry: entry.clone(),
                    tree: Some(index),
                    from_dir: false,
                }),
                other => bail!("unsupported kind {other} for {name}"),
            }
            continue;
        }
        let dest = confined(root, &written_name(plan, name), false)?;
        if from_dir {
            old_dirs.push((dest.clone(), old_of(&dest)));
        }
        match entry.kind.as_str() {
            "dir" => dirs.push((dest, entry.clone(), plan.new_dirs.contains(name))),
            "hardlink" => links.push(Link {
                name: name.clone(),
                dest,
                target: entry.link.clone().context("missing hardlink")?,
                from_dir,
            }),
            "file" | "symlink" => items.push(Item {
                name: name.clone(),
                temp: temp_of(&dest),
                dest,
                entry: entry.clone(),
                tree: None,
                from_dir,
            }),
            other => bail!("unsupported kind {other} for {name}"),
        }
    }
    let mut accounts = Vec::new();
    if let Some(files) = &plan.accounts {
        // Group files first: a user line names its group.
        for (name, text, mode) in [
            (ACCOUNT_FILES[1], &files.group, 0o644),
            (ACCOUNT_FILES[3], &files.gshadow, 0o600),
            (ACCOUNT_FILES[0], &files.passwd, 0o644),
            (ACCOUNT_FILES[2], &files.shadow, 0o600),
        ] {
            accounts.push(Account {
                dest: confined(root, name, false)?,
                text: text.clone(),
                mode,
            });
        }
    }
    Ok(Layout {
        trees,
        items,
        dirs,
        links,
        accounts,
        old_dirs,
        staged_receipt: confined(root, RECEIPT, false)?.with_extension("json.new"),
    })
}

/// Find the paths whose kind changes between a directory and anything else,
/// and the directories the change will make. Refuses a directory that
/// becomes a file or link while it holds a path the plan does not remove.
fn prepare(root: &Path, plan: &Plan) -> Result<Plan> {
    let mut plan = plan.clone();
    let mut changes = BTreeMap::new();
    let under = |changes: &BTreeMap<String, String>, name: &str| {
        changes.iter().any(|(path, kind)| {
            kind == TO_DIR
                && name
                    .strip_prefix(path.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        })
    };
    for (name, entry) in &plan.wanted {
        if plan.untouched.contains(name) || plan.beside.contains(name) {
            continue;
        }
        let parts: Vec<&str> = name.split('/').collect();
        let mut path = root.to_path_buf();
        let mut inside = false;
        for i in 0..parts.len().saturating_sub(1) {
            let prefix = parts[..=i].join("/");
            if changes.get(&prefix).map(String::as_str) == Some(TO_DIR) {
                inside = true;
                break;
            }
            path.push(parts[i]);
            match lstat(&path)? {
                Some(md) if md.is_dir() => {}
                Some(_) => {
                    let wanted_dir = plan.wanted.get(&prefix).is_some_and(|e| e.kind == "dir");
                    ensure!(
                        wanted_dir || plan.removals.contains(&prefix),
                        "{} in the target root is not a plain directory, so {name} cannot be written there",
                        path.display()
                    );
                    changes.insert(prefix, TO_DIR.to_owned());
                    inside = true;
                    break;
                }
                None => break,
            }
        }
        if inside || under(&changes, name) {
            continue;
        }
        let Some(dest) = lookup(root, name)? else {
            continue;
        };
        if let Some(md) = lstat(&dest)? {
            let wants_dir = entry.kind == "dir";
            if md.is_dir() != wants_dir {
                changes.insert(
                    name.clone(),
                    if wants_dir { TO_DIR } else { FROM_DIR }.to_owned(),
                );
            }
        }
    }
    let removals: BTreeSet<&String> = plan.removals.iter().collect();
    for (name, kind) in &changes {
        if kind != FROM_DIR {
            continue;
        }
        let dir = confined(root, name, false)?;
        for found in walkdir::WalkDir::new(&dir).min_depth(1).follow_links(false) {
            let found = found.with_context(|| format!("reading {}", dir.display()))?;
            if found.file_type().is_dir() {
                continue;
            }
            let relative = found
                .path()
                .strip_prefix(root)
                .unwrap_or(found.path())
                .to_string_lossy()
                .into_owned();
            if removals.contains(&relative) {
                continue;
            }
            let needs = match plan.wanted.get(name).map(|e| e.kind.as_str()) {
                Some("symlink") => "a symbolic link",
                _ => "a file",
            };
            let owner = plan
                .receipt
                .packages
                .values()
                .find(|p| p.files.contains_key(&relative))
                .map_or_else(
                    || "which no package owns".to_owned(),
                    |p| format!("which {} still owns", p.name),
                );
            bail!(
                "/{name} is a folder in this root and the new version needs {needs} there, but the folder holds /{relative}, {owner}. Move that file away and run the change again."
            );
        }
    }
    plan.type_changes = changes;
    // The directories this change makes (removed again when it is undone).
    let mut new_dirs = BTreeSet::new();
    let mut note = |relative: &str, with_self: bool| -> Result<()> {
        let parts: Vec<&str> = relative.split('/').collect();
        let count = if with_self {
            parts.len()
        } else {
            parts.len() - 1
        };
        let mut path = root.to_path_buf();
        for i in 0..count {
            let prefix = parts[..=i].join("/");
            if plan.type_changes.contains_key(&prefix) {
                return Ok(());
            }
            path.push(parts[i]);
            match lstat(&path)? {
                Some(md) if md.is_dir() => {}
                Some(_) => return Ok(()),
                None => {
                    new_dirs.insert(prefix);
                }
            }
        }
        Ok(())
    };
    let trees = outermost_trees(&plan);
    for (name, entry) in &plan.wanted {
        if plan.untouched.contains(name) || tree_of(&trees, name).is_some() {
            continue;
        }
        let written = written_name(&plan, name);
        note(&written, entry.kind == "dir" && !plan.beside.contains(name))?;
    }
    if plan.accounts.is_some() {
        note(ACCOUNT_FILES[0], false)?;
    }
    note(JOURNAL, false)?;
    note(RECEIPT, false)?;
    plan.new_dirs = new_dirs.into_iter().collect();
    Ok(plan)
}

/// The device of the nearest existing directory at or above `path`.
fn device_of(path: &Path) -> Option<u64> {
    let mut at = Some(path);
    while let Some(p) = at {
        if let Ok(md) = fs::symlink_metadata(p)
            && md.is_dir()
        {
            return Some(md.dev());
        }
        at = p.parent();
    }
    None
}

/// Refuse a change whose staged copies do not fit: the files that are
/// copied (a payload file on the root's filesystem is moved and needs no
/// room), the account files and the receipt, against the free space less a
/// 5% reserve.
fn check_space(root: &Path, payloads: &[Payload], plan: &Plan, layout: &Layout) -> Result<()> {
    if !SPACE_CHECK.load(std::sync::atomic::Ordering::Relaxed) {
        return Ok(());
    }
    let sources = sources(payloads);
    let mut needed: u64 = 0;
    for item in &layout.items {
        if item.entry.kind != "file" {
            continue;
        }
        let Some((payload, from)) = sources.get(item.name.as_str()) else {
            continue;
        };
        let source = payload.root.join(from);
        let Ok(md) = fs::symlink_metadata(&source) else {
            continue;
        };
        let moved = md.nlink() == 1 && device_of(&item.dest) == Some(md.dev());
        if !moved {
            needed += md.len();
        }
    }
    needed += layout
        .accounts
        .iter()
        .map(|a| a.text.len() as u64)
        .sum::<u64>();
    needed += serde_json::to_vec(&plan.receipt)?.len() as u64;
    let (free, total) = space(root)?;
    let reserve = total / 20;
    if needed.saturating_add(reserve) > free {
        bail!(
            "This change needs {} free on {}, and {} is free. Free some space, or run again with --no-space-check.",
            size(needed.saturating_add(reserve)),
            root.display(),
            size(free)
        );
    }
    Ok(())
}

fn sources(payloads: &[Payload]) -> BTreeMap<&str, (&Payload, &str)> {
    payloads
        .iter()
        .flat_map(|p| {
            p.paths
                .iter()
                .map(move |(to, from)| (to.as_str(), (p, from.as_str())))
        })
        .collect()
}

fn sync_dir(path: &Path) -> Result<()> {
    fs::File::open(path)
        .and_then(|d| d.sync_all())
        .with_context(|| format!("flushing {}", path.display()))
}

/// Write the journal, durably: a temp file, flushed, renamed, its folder
/// flushed.
fn write_journal(path: &Path, journal: &Journal) -> Result<()> {
    let temp = temp_of(path);
    let _ = fs::remove_file(&temp);
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .with_context(|| format!("writing {}", temp.display()))?;
    out.write_all(&serde_json::to_vec(journal)?)?;
    out.sync_all()?;
    drop(out);
    fs::set_permissions(&temp, fs::Permissions::from_mode(0o644))?;
    fs::rename(&temp, path)?;
    sync_dir(path.parent().context("the journal has no folder")?)
}

fn remove_journal(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("removing {}", path.display())),
    }
    let _ = fs::remove_file(temp_of(path));
    if let Some(parent) = path.parent()
        && parent.is_dir()
    {
        sync_dir(parent)?;
    }
    Ok(())
}

fn read_journal(path: &Path) -> Result<Option<Journal>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    Ok(Some(crate::schema::read::<Journal>(&text, &KIND)?.value))
}

/// Put the payload file `source` at `temp` as `entry` says: moved when it
/// shares the filesystem and no other name uses it, else copied; its digest
/// checked, its mode, owner and attributes set.
fn put_file(source: &Path, temp: &Path, entry: &Entry, name: &str) -> Result<()> {
    use sha2::{Digest, Sha256};
    ensure!(
        fs::symlink_metadata(source)?.is_file(),
        "payload {} is not a regular file",
        source.display()
    );
    let digest = target::hash_all(&[source])?.pop();
    if move_payload(source, temp, entry, name, digest.as_ref())? {
        return Ok(());
    }
    let _ = fs::remove_file(temp);
    let mut hash = Sha256::new();
    {
        let mut input = fs::File::open(source)?;
        let mut output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(temp)
            .with_context(|| format!("writing {}", temp.display()))?;
        let mut buffer = vec![0; 1 << 16];
        loop {
            let n = std::io::Read::read(&mut input, &mut buffer)?;
            if n == 0 {
                break;
            }
            hash.update(&buffer[..n]);
            output.write_all(&buffer[..n])?;
        }
    }
    ensure!(
        Some(hex::encode(hash.finalize())) == entry.sha256,
        "{name} changed after the recipe published it"
    );
    fs::set_permissions(temp, fs::Permissions::from_mode(entry.mode))?;
    own(temp, entry)
}

fn put_symlink(temp: &Path, entry: &Entry) -> Result<()> {
    if exists(temp)? {
        fs::remove_file(temp)?;
    }
    std::os::unix::fs::symlink(entry.link.as_ref().context("missing symlink")?, temp)
        .with_context(|| format!("writing {}", temp.display()))?;
    own(temp, entry)
}

fn put_dir(path: &Path, entry: &Entry) -> Result<()> {
    if !exists(path)? {
        fs::create_dir(path).with_context(|| format!("making {}", path.display()))?;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(entry.mode))?;
    own(path, entry)
}

/// Write an account file's new text at its temp name, with the mode and
/// owner the file has (`mode` for a new one).
fn put_account(account: &Account) -> Result<()> {
    let (mode, owner) = match lstat(&account.dest)? {
        Some(md) => {
            ensure!(
                md.is_file(),
                "{} is not a regular file, so accounts cannot be added to it",
                account.dest.display()
            );
            (md.mode() & 0o7777, Some((md.uid(), md.gid())))
        }
        None => (account.mode, None),
    };
    let temp = temp_of(&account.dest);
    let _ = fs::remove_file(&temp);
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .with_context(|| format!("writing {}", temp.display()))?;
    out.write_all(account.text.as_bytes())?;
    drop(out);
    fs::set_permissions(&temp, fs::Permissions::from_mode(mode))?;
    if let Some((uid, gid)) = owner
        && unsafe { libc::geteuid() } == 0
    {
        std::os::unix::fs::lchown(&temp, Some(uid), Some(gid))?;
    }
    Ok(())
}

/// Write `plan` into the root at `root` in two phases (see the module).
pub(super) fn apply(root: &Path, payloads: &[Payload], plan: &Plan) -> Result<()> {
    let journal_path = confined(root, JOURNAL, false)?;
    if let Some(found) = pending(root) {
        bail!(
            "A system change ({found}) was interrupted in {} and is not recovered yet. Run '{} recover' to undo or finish it, then run this change again.",
            root.display(),
            command()
        );
    }
    let plan = prepare(root, plan)?;
    let layout = layout(root, &plan)?;
    check_space(root, payloads, &plan, &layout)?;
    let before = sha256_file(&confined(root, RECEIPT, false)?)?;
    let mut journal_value = serde_json::to_value(&plan)?;
    if let Some(map) = journal_value.as_object_mut() {
        map.remove("receipt");
    }
    let mut journal = Journal {
        schema_version: SCHEMA,
        operation: operation(),
        started_at: now(),
        phase: "staging".into(),
        receipt_before_sha256: before,
        // Known once the receipt is staged; staging is undone whatever it is.
        receipt_after_sha256: String::new(),
        plan: journal_value,
    };
    confined(root, JOURNAL, true)?;
    write_journal(&journal_path, &journal)?;
    step("staging");
    let staged = stage(root, payloads, &plan, &layout);
    let staged = match staged {
        Ok(after) => after,
        Err(error) => {
            // Nothing in place changed: the staged files go.
            if let Err(undo) = undo(root, &plan, &layout, &journal_path) {
                eprintln!("recipe: warning: undoing the staged change: {undo:#}");
            }
            return Err(error);
        }
    };
    journal.receipt_after_sha256 = staged;
    journal.phase = "committing".into();
    write_journal(&journal_path, &journal)?;
    step("committing");
    commit(root, &plan, &layout, &journal_path)
}

/// The staging phase. Returns the SHA-256 of the staged receipt.
fn stage(root: &Path, payloads: &[Payload], plan: &Plan, layout: &Layout) -> Result<String> {
    // This computer's account files first (in shared mode): the owners
    // below are their ids.
    if let Some(running) = &plan.running_accounts {
        write_running_accounts(running)?;
        step("staging");
    }
    let sources = sources(payloads);
    for tree in &layout.trees {
        if exists(&tree.temp)? {
            fs::remove_dir_all(&tree.temp)
                .with_context(|| format!("removing {}", tree.temp.display()))?;
        }
        put_dir(&tree.temp, &tree.entry)?;
        step("staging");
    }
    for (dest, entry, new) in &layout.dirs {
        if *new {
            let relative = dest
                .strip_prefix(root)
                .unwrap_or(dest)
                .to_string_lossy()
                .into_owned();
            confined(root, &relative, true)?;
            put_dir(dest, entry)?;
            step("staging");
        }
    }
    for item in &layout.items {
        if item.tree.is_none() {
            let relative = item
                .dest
                .strip_prefix(root)
                .unwrap_or(&item.dest)
                .to_string_lossy()
                .into_owned();
            confined(root, &relative, true)?;
        }
        match item.entry.kind.as_str() {
            "dir" => put_dir(&item.temp, &item.entry)?,
            "symlink" => put_symlink(&item.temp, &item.entry)?,
            _ => {
                let (payload, from) = sources
                    .get(item.name.as_str())
                    .context("payload file is missing")?;
                put_file(
                    &payload.root.join(from),
                    &item.temp,
                    &item.entry,
                    &item.name,
                )?;
            }
        }
        step("staging");
    }
    for account in &layout.accounts {
        confined(
            root,
            &account
                .dest
                .strip_prefix(root)
                .unwrap_or(&account.dest)
                .to_string_lossy(),
            true,
        )?;
        put_account(account)?;
        step("staging");
    }
    let staged = stage_receipt(root, &plan.receipt)?;
    drop(staged);
    let after = sha256_file(&layout.staged_receipt)?.context("the staged receipt is missing")?;
    step("staging");
    let flushing = std::time::Instant::now();
    sync_filesystems(root, layout)?;
    if std::env::var_os("RECIPE_TIMING").is_some() {
        eprintln!(
            "recipe: timing: apply: flushing what it staged took {:.1} s",
            flushing.elapsed().as_secs_f64()
        );
    }
    Ok(after)
}

/// Flush the root's filesystem and every other one that holds a path the
/// change stages or renames (a filesystem mounted below the root), each once,
/// so nothing the journal's next phase relies on is still only in memory.
fn sync_filesystems(root: &Path, layout: &Layout) -> Result<()> {
    use std::os::fd::AsRawFd;
    sync_root(root)?;
    let mut done = BTreeSet::new();
    if let Some(md) = lstat(root)? {
        done.insert(md.dev());
    }
    let paths = layout
        .trees
        .iter()
        .map(|t| &t.dest)
        .chain(
            layout
                .items
                .iter()
                .filter(|i| i.tree.is_none())
                .map(|i| &i.dest),
        )
        .chain(layout.dirs.iter().map(|(dest, _, _)| dest))
        .chain(layout.accounts.iter().map(|a| &a.dest))
        .chain(layout.links.iter().map(|l| &l.dest))
        .chain(std::iter::once(&layout.staged_receipt));
    for path in paths {
        let Some(parent) = path.parent() else {
            continue;
        };
        let Some(md) = lstat(parent)? else {
            continue;
        };
        if !md.is_dir() || !done.insert(md.dev()) {
            continue;
        }
        let dir = fs::File::open(parent)
            .with_context(|| format!("opening {} to flush it", parent.display()))?;
        ensure!(
            unsafe { libc::syncfs(dir.as_raw_fd()) } == 0,
            "cannot flush the filesystem of {}: {}",
            parent.display(),
            std::io::Error::last_os_error()
        );
    }
    Ok(())
}

/// Whether the root holds `entry` at `path` now (its kind, digest or link
/// and mode; owners too when Recipe runs as root).
fn holds(path: &Path, entry: &Entry) -> Result<bool> {
    let Some(md) = lstat(path)? else {
        return Ok(false);
    };
    let same = match entry.kind.as_str() {
        "dir" => md.is_dir(),
        "symlink" => {
            md.file_type().is_symlink()
                && fs::read_link(path)?.to_string_lossy() == entry.link.as_deref().unwrap_or("")
        }
        _ => {
            md.is_file()
                && md.mode() & 0o7777 == entry.mode & 0o7777
                && target::hash_all(&[path])?.pop() == entry.sha256
        }
    };
    let owners =
        unsafe { libc::geteuid() } != 0 || (md.uid() == entry.uid && md.gid() == entry.gid);
    Ok(same && owners)
}

/// The commit phase, also what finishes an interrupted one: whatever is
/// still at its temp name is put in place, and what is not must already be
/// the new version.
fn commit(root: &Path, plan: &Plan, layout: &Layout, journal_path: &Path) -> Result<()> {
    let cannot = |path: &Path| {
        let shown = path.strip_prefix(root).map_or_else(
            |_| path.display().to_string(),
            |p| format!("/{}", p.display()),
        );
        let op = read_journal(journal_path)
            .ok()
            .flatten()
            .map_or_else(operation, |j| j.operation);
        anyhow::anyhow!(
            "The interrupted system change ({op}) cannot be finished: {shown} is neither the old nor the new version. Run '{cmd} recover --abandon' to keep the root as it is and record what is there, then '{cmd} {op}' again.",
            cmd = command()
        )
    };
    // First check everything that is no longer at its temp name, so a root
    // that cannot be finished is not changed further.
    for tree in &layout.trees {
        let staged = exists(&tree.temp)?;
        let dir = lstat(&tree.dest)?.is_some_and(|m| m.is_dir());
        if staged == dir {
            return Err(cannot(&tree.dest));
        }
    }
    for item in &layout.items {
        let staged = match item.tree {
            Some(index) => exists(&layout.trees[index].temp)?,
            None => exists(&item.temp)?,
        };
        if !staged && !holds(&item.dest, &item.entry)? {
            return Err(cannot(&item.dest));
        }
    }
    for account in &layout.accounts {
        if !exists(&temp_of(&account.dest))?
            && sha256_file(&account.dest)? != Some(sha256_bytes(account.text.as_bytes()))
        {
            return Err(cannot(&account.dest));
        }
    }
    if exists(&layout.staged_receipt)? {
        let journal = read_journal(journal_path)?.context("the journal is gone")?;
        if sha256_file(&layout.staged_receipt)?.as_deref()
            != Some(journal.receipt_after_sha256.as_str())
        {
            return Err(cannot(&layout.staged_receipt));
        }
    }
    // Then put everything in place.
    for tree in &layout.trees {
        if !exists(&tree.temp)? {
            continue;
        }
        if exists(&tree.dest)? {
            fs::remove_file(&tree.dest)
                .with_context(|| format!("removing {}", tree.dest.display()))?;
            step("committing");
        }
        fs::rename(&tree.temp, &tree.dest)
            .with_context(|| format!("putting {} in place", tree.dest.display()))?;
        step("committing");
    }
    for item in layout.items.iter().filter(|i| i.tree.is_none()) {
        if !exists(&item.temp)? {
            continue;
        }
        if item.from_dir && lstat(&item.dest)?.is_some_and(|m| m.is_dir()) {
            fs::rename(&item.dest, old_of(&item.dest))
                .with_context(|| format!("moving {} aside", item.dest.display()))?;
            step("committing");
        }
        fs::rename(&item.temp, &item.dest)
            .with_context(|| format!("putting {} in place", item.dest.display()))?;
        step("committing");
    }
    for account in &layout.accounts {
        let temp = temp_of(&account.dest);
        if exists(&temp)? {
            fs::rename(&temp, &account.dest)
                .with_context(|| format!("putting {} in place", account.dest.display()))?;
            step("committing");
        }
    }
    for (dest, entry, new) in &layout.dirs {
        if !*new && lstat(dest)?.is_some_and(|m| m.is_dir()) {
            fs::set_permissions(dest, fs::Permissions::from_mode(entry.mode))?;
            own(dest, entry)?;
        }
    }
    for link in &layout.links {
        let target = confined(root, &link.target, false)?;
        if link.from_dir && lstat(&link.dest)?.is_some_and(|m| m.is_dir()) {
            fs::rename(&link.dest, old_of(&link.dest))
                .with_context(|| format!("moving {} aside", link.dest.display()))?;
            step("committing");
        }
        let target_md = fs::symlink_metadata(&target)
            .with_context(|| format!("{} links to {}, which is missing", link.name, link.target))?;
        if lstat(&link.dest)?
            .is_some_and(|m| m.ino() == target_md.ino() && m.dev() == target_md.dev())
        {
            continue;
        }
        let temp = temp_of(&link.dest);
        let _ = fs::remove_file(&temp);
        fs::hard_link(&target, &temp)
            .with_context(|| format!("linking {}", link.dest.display()))?;
        fs::rename(&temp, &link.dest)
            .with_context(|| format!("putting {} in place", link.dest.display()))?;
        step("committing");
    }
    // Old files go only now that the new ones are in place.
    for name in &plan.removals {
        let Some(path) = lookup(root, name)? else {
            continue;
        };
        if lstat(&path)?.is_some_and(|m| !m.is_dir()) {
            fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            step("committing");
        }
    }
    for (_, old) in &layout.old_dirs {
        if exists(old)? {
            fs::remove_dir_all(old).with_context(|| format!("removing {}", old.display()))?;
            step("committing");
        }
    }
    for (name, sha) in &plan.stale_new {
        let Some(path) = lookup(root, name)? else {
            continue;
        };
        if !lstat(&path)?.is_some_and(|m| m.is_file()) {
            continue;
        }
        if sha256_file(&path)?.as_deref() == Some(sha.as_str()) {
            fs::remove_file(&path)?;
            step("committing");
        }
    }
    // Deepest first, so a parent left empty by its children goes too.
    let mut dirs: Vec<&String> = plan.dirs.iter().collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.matches('/').count()));
    for name in dirs {
        let Some(path) = lookup(root, name)? else {
            continue;
        };
        if lstat(&path)?.is_some_and(|m| m.is_dir()) && fs::remove_dir(&path).is_ok() {
            // Not empty (someone else's files) or already gone: left alone.
            step("committing");
        }
    }
    let receipt = confined(root, RECEIPT, false)?;
    if exists(&layout.staged_receipt)? {
        fs::rename(&layout.staged_receipt, &receipt)?;
        step("committing");
    }
    let flushing = std::time::Instant::now();
    sync_filesystems(root, layout)?;
    if std::env::var_os("RECIPE_TIMING").is_some() {
        eprintln!(
            "recipe: timing: apply: flushing the commit took {:.1} s",
            flushing.elapsed().as_secs_f64()
        );
    }
    remove_journal(journal_path)
}

/// Delete every temp the plan names that exists, and the staged receipt.
fn remove_temps(layout: &Layout) -> Result<()> {
    for tree in &layout.trees {
        if exists(&tree.temp)? {
            fs::remove_dir_all(&tree.temp)
                .with_context(|| format!("removing {}", tree.temp.display()))?;
        }
    }
    let temps = layout
        .items
        .iter()
        .filter(|i| i.tree.is_none())
        .map(|i| i.temp.clone())
        .chain(layout.links.iter().map(|l| temp_of(&l.dest)))
        .chain(layout.accounts.iter().map(|a| temp_of(&a.dest)))
        .chain(std::iter::once(layout.staged_receipt.clone()));
    for temp in temps {
        if lstat(&temp)?.is_some_and(|m| !m.is_dir()) {
            fs::remove_file(&temp).with_context(|| format!("removing {}", temp.display()))?;
        }
    }
    Ok(())
}

/// Undo a change that was still staging: the temps go, then the
/// directories it made (when empty), then the journal.
fn undo(root: &Path, plan: &Plan, layout: &Layout, journal_path: &Path) -> Result<()> {
    remove_temps(layout)?;
    let mut dirs: Vec<&String> = plan.new_dirs.iter().collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.matches('/').count()));
    let remove_dirs = |dirs: &[&String]| -> Result<()> {
        for name in dirs {
            if let Some(path) = lookup(root, name)?
                && lstat(&path)?.is_some_and(|m| m.is_dir())
            {
                let _ = fs::remove_dir(&path);
            }
        }
        Ok(())
    };
    // The journal's own folder empties only once the journal is gone.
    remove_dirs(&dirs)?;
    match fs::remove_file(journal_path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("removing {}", journal_path.display())),
    }
    let _ = fs::remove_file(temp_of(journal_path));
    remove_dirs(&dirs)?;
    sync_filesystems(root, layout)
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// What [`recover`] did.
pub enum Recovered {
    /// No journal.
    Nothing,
    /// The change had been written; leftovers and the journal were deleted.
    Done {
        operation: String,
    },
    Undone {
        operation: String,
    },
    Finished {
        operation: String,
    },
    Abandoned {
        operation: String,
    },
}

impl Recovered {
    /// The line a person is told, if any.
    pub fn message(&self) -> Option<String> {
        match self {
            Self::Nothing | Self::Done { .. } => None,
            Self::Undone { operation } => Some(format!(
                "An interrupted system change ({operation}) was undone. Nothing of it had been put in place."
            )),
            Self::Finished { operation } => Some(format!(
                "An interrupted system change ({operation}) was finished."
            )),
            Self::Abandoned { operation } => Some(format!(
                "The interrupted system change ({operation}) was abandoned: its staged files are deleted and the receipt records what it recorded before the change. Run '{cmd} {operation}' again; files the change already put in place as the new version are taken as done.",
                cmd = command()
            )),
        }
    }

    /// The word for `--json`: none, done, undone, finished or abandoned.
    pub fn word(&self) -> &'static str {
        match self {
            Self::Nothing => "none",
            Self::Done { .. } => "done",
            Self::Undone { .. } => "undone",
            Self::Finished { .. } => "finished",
            Self::Abandoned { .. } => "abandoned",
        }
    }

    pub fn operation(&self) -> Option<&str> {
        match self {
            Self::Nothing => None,
            Self::Done { operation }
            | Self::Undone { operation }
            | Self::Finished { operation }
            | Self::Abandoned { operation } => Some(operation),
        }
    }
}

/// The change a journal in the root at `root` names, if there is one (for
/// reports, which never recover). A journal that cannot be read is named
/// as such.
pub fn pending(root: &Path) -> Option<String> {
    let path = confined(root, JOURNAL, false).ok()?;
    match read_journal(&path) {
        Ok(Some(journal)) => Some(journal.operation),
        Ok(None) => None,
        Err(_) => Some("unreadable journal".into()),
    }
}

/// The report line about a journal in a root: `running` when the change
/// lock is held by another command.
pub fn pending_line(operation: &str, running: bool) -> String {
    if running {
        format!("A system change ({operation}) is running.")
    } else {
        format!(
            "A system change ({operation}) was interrupted. Run '{} recover' to undo or finish it; the next system change does this too.",
            command()
        )
    }
}

/// Recover the root at `root` from an interrupted change; the caller holds
/// the change lock. With `abandon`, the journal and the temps go and the
/// root stays as it is, with the old receipt.
pub fn recover(root: &Path, abandon: bool) -> Result<Recovered> {
    let journal_path = confined(root, JOURNAL, false)?;
    let journal = match read_journal(&journal_path) {
        Ok(Some(journal)) => journal,
        Ok(None) => return Ok(Recovered::Nothing),
        Err(error) if abandon => {
            eprintln!("recipe: warning: {error:#}");
            remove_journal(&journal_path)?;
            return Ok(Recovered::Abandoned {
                operation: "unreadable journal".into(),
            });
        }
        Err(error) => {
            return Err(error.context(format!(
                "{} holds an interrupted system change that cannot be read; '{} recover --abandon' deletes the journal and keeps the root as it is",
                journal_path.display(),
                command()
            )));
        }
    };
    let operation = journal.operation.clone();
    let plan = journal.plan()?;
    let layout = layout(root, &plan)?;
    let now = sha256_file(&confined(root, RECEIPT, false)?)?;
    if !journal.receipt_after_sha256.is_empty()
        && now.as_deref() == Some(journal.receipt_after_sha256.as_str())
    {
        for (_, old) in &layout.old_dirs {
            if exists(old)? {
                fs::remove_dir_all(old)?;
            }
        }
        remove_temps(&layout)?;
        remove_journal(&journal_path)?;
        return Ok(Recovered::Done { operation });
    }
    if abandon {
        for (dest, old) in &layout.old_dirs {
            if exists(old)? {
                if exists(dest)? {
                    fs::remove_dir_all(old)?;
                } else {
                    fs::rename(old, dest)?;
                }
            }
        }
        remove_temps(&layout)?;
        sync_filesystems(root, &layout)?;
        remove_journal(&journal_path)?;
        return Ok(Recovered::Abandoned { operation });
    }
    // Neither the receipt the change wrote (handled above) nor the one it
    // started from: something else wrote the root since.
    if now != journal.receipt_before_sha256 {
        bail!(
            "The interrupted system change ({operation}) cannot be recovered: the receipt {} changed since the change started (it is neither the receipt from before the change nor the one the change wrote), so something else wrote the root since. Run '{cmd} recover --abandon' to delete the journal and its staged files and keep the root as it is, then '{cmd} {operation}' again.",
            confined(root, RECEIPT, false)?.display(),
            cmd = command()
        );
    }
    match journal.phase.as_str() {
        "staging" => {
            undo(root, &plan, &layout, &journal_path)?;
            Ok(Recovered::Undone { operation })
        }
        "committing" => {
            commit(root, &plan, &layout, &journal_path)?;
            Ok(Recovered::Finished { operation })
        }
        other => bail!(
            "{} names the phase {other:?}, which this Recipe does not know; '{} recover --abandon' deletes the journal and keeps the root as it is",
            journal_path.display(),
            command()
        ),
    }
}
