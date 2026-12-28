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
//!    renamed and the filesystem flushed.
//!
//! The payloads' state seeds (below the system's `/var`) are staged and
//! renamed with the rest, so a change that is undone leaves none. The journal
//! then stays until the caller has recorded the change ([`written`]): it
//! carries what there is to record, so a change that was cut off is recorded
//! as any other. Account files are in it as digests only: everyone may read it.
//!
//! Every temp name follows from the plan, so recovery needs no list of its
//! own: before the commit point it undoes the change, after it it finishes
//! it ([`recover`]). Recovery runs only under the change lock; reports only
//! say that a journal is there ([`pending`]).
use super::{
    ACCOUNT_FILES, Entry, Payload, Plan, RECEIPT, Receipt, confined, dress, dress_open,
    lacks_set_id, move_payload, stage_receipt, sync_root, write_running_accounts,
};
use crate::target;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The journal of the change being written into a root.
pub const JOURNAL: &str = "usr/lib/recipe/change.json";
/// In a root whose caches do not have its last change in them yet: made
/// before the journal goes, deleted once the effects ran ([`effects_ran`]).
pub const EFFECTS_DUE: &str = "usr/lib/recipe/effects-due";
/// In a root whose glibc library cache does not have its last library-affecting
/// change in it yet: made before the journal goes, deleted once [`ldconfig_ran`].
pub const LDCONFIG_DUE: &str = "usr/lib/recipe/ldconfig-due";
/// In a root whose files were looked through once for the set-user-ID and
/// set-group-ID bits Recipe up to 0.2.0 left out ([`modes_checked`]).
pub const MODES_CHECKED: &str = "usr/lib/recipe/modes-checked";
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
    /// `system.json.new`; only its digest is here) and its account files.
    plan: serde_json::Value,
    /// The SHA-256 of each account file the change writes, by its path.
    #[serde(default)]
    accounts: BTreeMap<String, String>,
    /// The paths below the system's `/var` the seeds make, outermost only.
    #[serde(default)]
    seeds: Vec<String>,
    /// What the caller records once the change is written.
    #[serde(default)]
    record: serde_json::Value,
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

pub fn size(bytes: u64) -> String {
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
/// Memoized ancestor-directory verification under a root, avoiding repeated
/// `lstat` syscalls across shared directory trees.
#[derive(Default)]
pub(super) struct DirCache {
    verified: HashSet<String>,
    non_dir: HashSet<String>,
}

impl DirCache {
    pub(super) fn lookup(&mut self, root: &Path, relative: &str) -> Result<Option<PathBuf>> {
        let mut path = root.to_path_buf();
        let mut sofar = String::new();
        let mut parts = relative.split('/').peekable();
        while let Some(part) = parts.next() {
            ensure!(
                !part.is_empty() && part != "." && part != "..",
                "invalid system path"
            );
            path.push(part);
            if parts.peek().is_none() {
                break;
            }
            if !sofar.is_empty() {
                sofar.push('/');
            }
            sofar.push_str(part);
            if self.verified.contains(&sofar) {
                continue;
            }
            if self.non_dir.contains(&sofar) {
                return Ok(None);
            }
            match lstat(&path)? {
                Some(md) if md.is_dir() => {
                    self.verified.insert(sofar.clone());
                }
                _ => {
                    self.non_dir.insert(sofar);
                    return Ok(None);
                }
            }
        }
        Ok(Some(path))
    }

    fn confined(&mut self, root: &Path, relative: &str, create: bool) -> Result<PathBuf> {
        let mut path = root.to_path_buf();
        let mut sofar = String::new();
        let mut parts = relative.split('/').peekable();
        while let Some(part) = parts.next() {
            ensure!(
                !part.is_empty() && part != "." && part != "..",
                "invalid system path"
            );
            path.push(part);
            if parts.peek().is_none() {
                break;
            }
            if !sofar.is_empty() {
                sofar.push('/');
            }
            sofar.push_str(part);
            if self.verified.contains(&sofar) {
                continue;
            }
            match fs::symlink_metadata(&path) {
                Ok(m) if m.is_dir() => {
                    self.verified.insert(sofar.clone());
                }
                Ok(_) => bail!(
                    "{} in the target root is not a plain directory, so {relative} cannot be written there",
                    path.display()
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {
                    fs::create_dir(&path)?;
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
                    self.verified.insert(sofar.clone());
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    for rest in parts {
                        ensure!(
                            !rest.is_empty() && rest != "." && rest != "..",
                            "invalid system path"
                        );
                        path.push(rest);
                    }
                    break;
                }
                Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
            }
        }
        Ok(path)
    }
}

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
    /// Its new text; empty when the journal gave only the digest.
    text: String,
    sha256: String,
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
    /// The outermost state seeds, as paths below `state_root`.
    seeds: Vec<String>,
    state_root: PathBuf,
    /// Directories that become a file or link: the path and where it is
    /// moved aside.
    old_dirs: Vec<(PathBuf, PathBuf)>,
    staged_receipt: PathBuf,
}

fn layout(root: &Path, plan: &Plan) -> Result<Layout> {
    let mut dirs_cache = DirCache::default();
    let tree_names = outermost_trees(plan);
    let mut trees = Vec::new();
    for name in &tree_names {
        let dest = dirs_cache.confined(root, name, false)?;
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
        let dest = dirs_cache.confined(root, &written_name(plan, name), false)?;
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
                sha256: sha256_bytes(text.as_bytes()),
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
        seeds: Vec::new(),
        state_root: root.to_path_buf(),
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
    let mut verified_dirs: HashSet<String> = HashSet::new();
    for (name, entry) in &plan.wanted {
        if plan.untouched.contains(name) || plan.beside.contains(name) {
            continue;
        }
        let parts: Vec<&str> = name.split('/').collect();
        let mut path = root.to_path_buf();
        let mut inside = false;
        let mut missing_ancestor = false;
        let mut prefix = String::new();
        for part in &parts[..parts.len().saturating_sub(1)] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            if changes.get(&prefix).map(String::as_str) == Some(TO_DIR) {
                inside = true;
                break;
            }
            path.push(part);
            if verified_dirs.contains(&prefix) {
                continue;
            }
            match lstat(&path)? {
                Some(md) if md.is_dir() => {
                    verified_dirs.insert(prefix.clone());
                }
                Some(_) => {
                    let wanted_dir = plan.wanted.get(&prefix).is_some_and(|e| e.kind == "dir");
                    ensure!(
                        wanted_dir || plan.removals.contains(&prefix),
                        "{} in the target root is not a plain directory, so {name} cannot be written there",
                        path.display()
                    );
                    changes.insert(prefix.clone(), TO_DIR.to_owned());
                    inside = true;
                    break;
                }
                None => {
                    missing_ancestor = true;
                    break;
                }
            }
        }
        if inside || missing_ancestor || under(&changes, name) {
            continue;
        }
        let dest = path.join(parts[parts.len() - 1]);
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
        let mut prefix = String::new();
        for part in &parts[..count] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            if plan.type_changes.contains_key(&prefix) {
                return Ok(());
            }
            path.push(part);
            if verified_dirs.contains(&prefix) {
                continue;
            }
            match lstat(&path)? {
                Some(md) if md.is_dir() => {
                    verified_dirs.insert(prefix.clone());
                }
                Some(_) => return Ok(()),
                None => {
                    new_dirs.insert(prefix.clone());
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
    let mut dev_cache: HashMap<&Path, Option<u64>> = HashMap::new();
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
        let dest_dev = if item.from_dir {
            device_of(&item.dest)
        } else {
            let parent = item.dest.parent().unwrap_or(&item.dest);
            *dev_cache.entry(parent).or_insert_with(|| device_of(parent))
        };
        let moved = md.nlink() == 1 && dest_dev == Some(md.dev());
        if !moved {
            needed += md.len();
        }
    }
    needed += layout
        .accounts
        .iter()
        .map(|a| a.text.len() as u64)
        .sum::<u64>();
    struct ByteCount(u64);
    impl Write for ByteCount {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len() as u64;
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut receipt_bytes = ByteCount(0);
    serde_json::to_writer(&mut receipt_bytes, &plan.receipt)?;
    needed += receipt_bytes.0;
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
    let movable = fs::symlink_metadata(source).is_ok_and(|md| {
        md.is_file()
            && md.nlink() == 1
            && temp
                .parent()
                .and_then(|p| fs::metadata(p).ok())
                .is_some_and(|p| p.dev() == md.dev())
    });
    let digest = if movable {
        target::hash_all(&[source])?.pop()
    } else {
        None
    };
    put_file_with_digest(source, temp, entry, name, digest.as_deref())
}

fn put_file_with_digest(
    source: &Path,
    temp: &Path,
    entry: &Entry,
    name: &str,
    precomputed_digest: Option<&str>,
) -> Result<()> {
    use sha2::{Digest, Sha256};
    ensure!(
        fs::symlink_metadata(source)?.is_file(),
        "payload {} is not a regular file",
        source.display()
    );
    if let Some(digest) = precomputed_digest
        && move_payload(source, temp, entry, name, Some(&digest.to_owned()))?
    {
        return Ok(());
    }
    let _ = fs::remove_file(temp);
    let mut hash = Sha256::new();
    let mut input = fs::File::open(source)?;
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp)
        .with_context(|| format!("writing {}", temp.display()))?;
    let mut buffer = vec![0; 256 * 1024];
    loop {
        let n = std::io::Read::read(&mut input, &mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
        output.write_all(&buffer[..n])?;
    }
    ensure!(
        Some(hex::encode(hash.finalize())) == entry.sha256,
        "{name} changed after the recipe published it"
    );
    output.set_modified(input.metadata()?.modified()?)?;
    dress_open(std::os::fd::AsFd::as_fd(&output), temp, entry)
}

fn put_symlink(temp: &Path, entry: &Entry) -> Result<()> {
    if exists(temp)? {
        fs::remove_file(temp)?;
    }
    std::os::unix::fs::symlink(entry.link.as_ref().context("missing symlink")?, temp)
        .with_context(|| format!("writing {}", temp.display()))?;
    dress(temp, entry)
}

fn put_dir(path: &Path, entry: &Entry) -> Result<()> {
    if !exists(path)? {
        fs::create_dir(path).with_context(|| format!("making {}", path.display()))?;
    }
    dress(path, entry)
}

/// Write an account file's new text at its temp name, with the mode and
/// owner the file has (`mode` for a new one). Until then only root can read it:
/// the text may be that of `shadow`.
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
        .mode(0o600)
        .open(&temp)
        .with_context(|| format!("writing {}", temp.display()))?;
    out.write_all(account.text.as_bytes())?;
    drop(out);
    if let Some((uid, gid)) = owner
        && unsafe { libc::geteuid() } == 0
    {
        std::os::unix::fs::lchown(&temp, Some(uid), Some(gid))?;
    }
    fs::set_permissions(&temp, fs::Permissions::from_mode(mode))?;
    Ok(())
}

/// The seeds of `payloads` that nothing exists for yet, and the outermost
/// path each needs made. A seed below a link or a non-directory
/// (`var/run -> ../run`) is left out.
fn missing_seeds<'a>(
    state_root: &Path,
    payloads: &'a [Payload],
) -> Result<BTreeMap<&'a str, (String, &'a Payload, &'a Entry)>> {
    let mut missing = BTreeMap::new();
    for (payload, (name, entry)) in payloads
        .iter()
        .flat_map(|p| p.seeds.iter().map(move |seed| (p, seed)))
    {
        let parts: Vec<&str> = name.split('/').collect();
        ensure!(
            parts
                .iter()
                .all(|part| !part.is_empty() && *part != "." && *part != ".."),
            "invalid seed path {name}"
        );
        let mut path = state_root.to_path_buf();
        for (i, part) in parts.iter().enumerate() {
            path.push(part);
            match lstat(&path)? {
                Some(md) if md.is_dir() => {}
                Some(_) => break,
                None => {
                    missing.insert(name.as_str(), (parts[..=i].join("/"), payload, entry));
                    break;
                }
            }
        }
    }
    Ok(missing)
}

/// The path `relative` below `state_root`, named through the open folder that
/// holds it: below `/var` a folder may belong to a service's user, who could
/// put a link in its place at any moment. No link on the way is followed; None
/// when there is one, or no such folder. The path holds while the descriptor
/// lives.
fn pinned(state_root: &Path, relative: &str) -> Result<Option<(std::os::fd::OwnedFd, PathBuf)>> {
    use std::os::fd::AsRawFd;
    let (parent, name) = relative.rsplit_once('/').unwrap_or((".", relative));
    let flags = libc::O_PATH | libc::O_DIRECTORY;
    match crate::fsx::open_without_links(state_root, parent, flags) {
        Ok(folder) => {
            let path = format!("/proc/self/fd/{}/{name}", folder.as_raw_fd()).into();
            Ok(Some((folder, path)))
        }
        Err(e)
            if matches!(
                e.raw_os_error(),
                Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e).with_context(|| format!("opening {}", state_root.join(parent).display())),
    }
}

/// Make the missing seeds below the temp names of their outermost paths, with
/// their owners. Returns the seeds made.
fn stage_seeds(
    layout: &Layout,
    missing: &BTreeMap<&str, (String, &Payload, &Entry)>,
) -> Result<Vec<String>> {
    remove_staged_seeds(layout)?;
    let mut made = Vec::new();
    // Parents sort before their children.
    'seeds: for (name, (outer, payload, entry)) in missing {
        let mut place = temp_of(Path::new(outer)).to_string_lossy().into_owned();
        if let Some(rest) = name.strip_prefix(&format!("{outer}/")) {
            for part in rest.split('/') {
                let Some((_folder, path)) = pinned(&layout.state_root, &place)? else {
                    continue 'seeds;
                };
                match lstat(&path)? {
                    Some(md) if md.is_dir() => {}
                    // Below a link another seed makes.
                    Some(_) => continue 'seeds,
                    None => put_dir(&path, &plain_dir())?,
                }
                place = format!("{place}/{part}");
            }
        }
        let Some((_folder, path)) = pinned(&layout.state_root, &place)? else {
            continue;
        };
        match entry.kind.as_str() {
            "dir" => put_dir(&path, entry),
            "symlink" => put_symlink(&path, entry),
            "file" => {
                let source = payload
                    .root
                    .join(payload.paths.get(*name).context("seed source is missing")?);
                put_file(&source, &path, entry, name)
            }
            other => bail!("unsupported seed kind {other} for {name}"),
        }
        .with_context(|| format!("making /{name}"))?;
        step("staging");
        made.push((*name).to_owned());
    }
    Ok(made)
}

/// Delete the state seeds that are still at their temp names.
fn remove_staged_seeds(layout: &Layout) -> Result<()> {
    for name in &layout.seeds {
        if let Some((_folder, dest)) = pinned(&layout.state_root, name)? {
            remove_any(&temp_of(&dest))?;
        }
    }
    Ok(())
}

/// Delete what is at `path`, whatever it is.
fn remove_any(path: &Path) -> Result<()> {
    match lstat(path)? {
        None => Ok(()),
        Some(md) if md.is_dir() => fs::remove_dir_all(path),
        Some(_) => fs::remove_file(path),
    }
    .with_context(|| format!("removing {}", path.display()))
}

/// Write `plan` into the root at `root` in two phases (see the module), with
/// the state seeds of `payloads` below `state_root`. The journal stays, with
/// `record` in it, until [`written`]. Returns the seeds made.
pub(super) fn apply(
    root: &Path,
    state_root: Option<&Path>,
    payloads: &[Payload],
    plan: &Plan,
    record: serde_json::Value,
) -> Result<Vec<String>> {
    let journal_path = confined(root, JOURNAL, false)?;
    if let Some(found) = pending(root) {
        bail!(
            "A system change ({found}) was interrupted in {} and is not recovered yet. Run '{} recover' to undo or finish it, then run this change again.",
            root.display(),
            command()
        );
    }
    let plan = prepare(root, plan)?;
    let mut layout = layout(root, &plan)?;
    let missing = match state_root {
        Some(state_root) => missing_seeds(state_root, payloads)?,
        None => BTreeMap::new(),
    };
    let outermost: BTreeSet<String> = missing.values().map(|(outer, ..)| outer.clone()).collect();
    layout.seeds = outermost.into_iter().collect();
    layout.state_root = state_root.unwrap_or(root).to_path_buf();
    check_space(root, payloads, &plan, &layout)?;
    let before = sha256_file(&confined(root, RECEIPT, false)?)?;
    let mut journal_value = serde_json::to_value(&plan)?;
    if let Some(map) = journal_value.as_object_mut() {
        map.remove("receipt");
        map.remove("accounts");
        // Untouched paths are never staged, written, or rolled back; omit them
        // from the journal's `wanted` map to keep `change.json` proportional
        // to the actual delta.
        if !plan.untouched.is_empty() {
            if let Some(wanted) = map.get_mut("wanted").and_then(|v| v.as_object_mut()) {
                for path in &plan.untouched {
                    wanted.remove(path);
                }
            }
            if let Some(untouched) = map.get_mut("untouched").and_then(|v| v.as_array_mut()) {
                untouched.clear();
            }
        }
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
        accounts: layout
            .accounts
            .iter()
            .map(|account| {
                let path = account.dest.strip_prefix(root).unwrap_or(&account.dest);
                (path.to_string_lossy().into_owned(), account.sha256.clone())
            })
            .collect(),
        seeds: layout.seeds.clone(),
        record,
    };
    confined(root, JOURNAL, true)?;
    write_journal(&journal_path, &journal)?;
    step("staging");
    let staged = stage_seeds(&layout, &missing)
        .context("making the state it keeps under var")
        .and_then(|made| Ok((made, stage(root, payloads, &plan, &layout)?)));
    let (made, staged) = match staged {
        Ok(staged) => staged,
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
    commit(root, &plan, &layout, &journal_path)?;
    date_unchanged_modules(root, payloads, &plan);
    Ok(made)
}

/// Give the Python modules that stay as they are the time their new package
/// has for them. Its compiled copy (.pyc) records that time, and Python passes
/// a copy over whose module has another one. Not journalled and no error: a
/// module with its old time works, and only starts slower.
fn date_unchanged_modules(root: &Path, payloads: &[Payload], plan: &Plan) {
    let sources = sources(payloads);
    for name in plan.untouched.iter().filter(|name| name.ends_with(".py")) {
        let Some((payload, from)) = sources.get(name.as_str()) else {
            continue;
        };
        let _ = (|| -> Result<()> {
            let wanted = fs::symlink_metadata(payload.root.join(from))?;
            let path = confined(root, name, false)?;
            let found = fs::symlink_metadata(&path)?;
            if wanted.is_file() && found.is_file() && wanted.mtime() != found.mtime() {
                fs::File::open(&path)?.set_modified(wanted.modified()?)?;
            }
            Ok(())
        })();
    }
}

/// The caller has recorded the change that is written in the root at `root`
/// (by [`apply`], or finished by [`recover`]): the journal goes. With
/// `effects_due` the root says from now on that its caches lack a change,
/// until [`effects_ran`]. The root is marked as [`modes_checked`]: the caller
/// has looked for lost bits and given them back before.
pub fn written(root: &Path, effects_due: bool, ldconfig_due: bool) -> Result<()> {
    if effects_due {
        mark_effects_due(root)?;
    }
    if ldconfig_due {
        mark_ldconfig_due(root)?;
    }
    if !modes_checked(root) {
        mark(root, MODES_CHECKED)?;
    }
    remove_journal(&confined(root, JOURNAL, false)?)
}

/// Make the empty file `relative` in the root: a mark.
fn mark(root: &Path, relative: &str) -> Result<()> {
    let path = confined(root, relative, true)?;
    fs::write(&path, "").with_context(|| format!("writing {}", path.display()))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
    Ok(())
}

/// Whether the set-user-ID and set-group-ID bits Recipe up to 0.2.0 left out
/// were looked for in the root at `root`, so that one missing since is an
/// administrator's edit.
pub fn modes_checked(root: &Path) -> bool {
    confined(root, MODES_CHECKED, false).is_ok_and(|path| path.exists())
}

/// [`modes_checked`] holds from now on: the bits given back are on the disk
/// before the mark is.
pub fn mark_modes_checked(root: &Path) -> Result<()> {
    sync_root(root)?;
    mark(root, MODES_CHECKED)
}

/// The caches of the root at `root` are to be rebuilt, until [`effects_ran`].
pub fn mark_effects_due(root: &Path) -> Result<()> {
    mark(root, EFFECTS_DUE)?;
    // GTK reads the folders of a theme whose cache is older than its folder,
    // so it finds the icons that the caches lack until then.
    if let Ok(themes) = fs::read_dir(root.join("usr/share/icons")) {
        for theme in themes.flatten() {
            let theme = Path::new("usr/share/icons").join(theme.file_name());
            date_icon_cache(root, &theme.join("icon-theme.cache"), std::time::UNIX_EPOCH);
        }
    }
    Ok(())
}

/// Give the icon cache `relative` of the root at `root` the time `when`, if
/// it is there. No error: a program finds its icons either way, or the next
/// change dates the cache again.
pub fn date_icon_cache(root: &Path, relative: &Path, when: std::time::SystemTime) {
    use std::os::unix::fs::OpenOptionsExt;
    let dated = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join(relative))
        .and_then(|file| file.set_modified(when));
    match dated {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            eprintln!(
                "recipe: warning: dating the icon cache /{}: {error}",
                relative.display()
            );
        }
        _ => {}
    }
}

/// Whether the caches of the root at `root` lack a change that is in it.
pub fn effects_due(root: &Path) -> bool {
    confined(root, EFFECTS_DUE, false).is_ok_and(|due| due.exists())
}

/// The caches of the root at `root` were rebuilt.
pub fn effects_ran(root: &Path) {
    // One that stays only makes the next change rebuild them again.
    if let Ok(due) = confined(root, EFFECTS_DUE, false) {
        let _ = fs::remove_file(due);
    }
}

/// The library cache of the root at `root` is to be rebuilt, until [`ldconfig_ran`].
pub fn mark_ldconfig_due(root: &Path) -> Result<()> {
    mark(root, LDCONFIG_DUE)
}

/// Whether the library cache of the root at `root` lacks a library-affecting change.
pub fn ldconfig_due(root: &Path) -> bool {
    confined(root, LDCONFIG_DUE, false).is_ok_and(|due| due.exists())
}

/// The library cache of the root at `root` was rebuilt (or not needed).
pub fn ldconfig_ran(root: &Path) {
    if let Ok(due) = confined(root, LDCONFIG_DUE, false) {
        let _ = fs::remove_file(due);
    }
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
    struct FileWork<'a> {
        item: &'a Item,
        source: PathBuf,
        movable: bool,
        digest: Option<String>,
    }
    let mut file_items: Vec<FileWork<'_>> = Vec::new();
    let mut dirs_cache = DirCache::default();
    for item in &layout.items {
        if item.tree.is_none() {
            let relative = item
                .dest
                .strip_prefix(root)
                .unwrap_or(&item.dest)
                .to_string_lossy()
                .into_owned();
            dirs_cache.confined(root, &relative, true)?;
        }
        match item.entry.kind.as_str() {
            "dir" => {
                put_dir(&item.temp, &item.entry)?;
                step("staging");
            }
            "symlink" => {
                put_symlink(&item.temp, &item.entry)?;
                step("staging");
            }
            _ => {
                let (payload, from) = sources
                    .get(item.name.as_str())
                    .context("payload file is missing")?;
                let source = payload.root.join(from);
                let movable = fs::symlink_metadata(&source).is_ok_and(|md| {
                    md.is_file()
                        && md.nlink() == 1
                        && item
                            .temp
                            .parent()
                            .and_then(|p| fs::metadata(p).ok())
                            .is_some_and(|p| p.dev() == md.dev())
                });
                file_items.push(FileWork {
                    item,
                    source,
                    movable,
                    digest: None,
                });
            }
        }
    }
    let movable_indices: Vec<usize> = file_items
        .iter()
        .enumerate()
        .filter_map(|(idx, work)| work.movable.then_some(idx))
        .collect();
    if !movable_indices.is_empty() {
        let paths: Vec<&Path> = movable_indices
            .iter()
            .map(|&idx| file_items[idx].source.as_path())
            .collect();
        for (idx, digest) in movable_indices.into_iter().zip(target::hash_all(&paths)?) {
            file_items[idx].digest = Some(digest);
        }
    }
    if cfg!(not(feature = "test-hooks")) && file_items.len() >= 16 {
        let workers = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .clamp(1, 8)
            .min(file_items.len());
        let next = std::sync::atomic::AtomicUsize::new(0);
        let failed: std::sync::Mutex<Option<anyhow::Error>> = std::sync::Mutex::new(None);
        std::thread::scope(|scope| {
            for _ in 0..workers {
                let (file_items, next, failed) = (&file_items, &next, &failed);
                scope.spawn(move || {
                    loop {
                        if failed.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
                            return;
                        }
                        let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(work) = file_items.get(index) else {
                            return;
                        };
                        if let Err(error) = put_file_with_digest(
                            &work.source,
                            &work.item.temp,
                            &work.item.entry,
                            &work.item.name,
                            work.digest.as_deref(),
                        ) {
                            failed
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get_or_insert(error);
                            return;
                        }
                    }
                });
            }
        });
        if let Some(error) = failed.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Err(error);
        }
    } else {
        for work in &file_items {
            put_file_with_digest(
                &work.source,
                &work.item.temp,
                &work.item.entry,
                &work.item.name,
                work.digest.as_deref(),
            )?;
            step("staging");
        }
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
    let seeds: Vec<PathBuf> = layout
        .seeds
        .iter()
        .map(|name| layout.state_root.join(name))
        .collect();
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
        .chain(&seeds)
        .chain(std::iter::once(&layout.staged_receipt));
    let mut seen_parents = std::collections::HashSet::new();
    for path in paths {
        let Some(parent) = path.parent() else {
            continue;
        };
        if !seen_parents.insert(parent) {
            continue;
        }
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
                && (md.mode() & 0o7777 == entry.mode & 0o7777 || lacks_set_id(md.mode(), entry))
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
            && sha256_file(&account.dest)?.as_ref() != Some(&account.sha256)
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
    // A change that Recipe 0.2 began may have staged these without the bits.
    for item in &layout.items {
        if item.entry.mode & 0o6000 != 0 && item.entry.kind == "file" {
            dress(&item.dest, &item.entry)?;
        }
    }
    for account in &layout.accounts {
        let temp = temp_of(&account.dest);
        if exists(&temp)? {
            fs::rename(&temp, &account.dest)
                .with_context(|| format!("putting {} in place", account.dest.display()))?;
            step("committing");
        }
    }
    for name in &layout.seeds {
        let Some((_folder, dest)) = pinned(&layout.state_root, name)? else {
            continue;
        };
        let temp = temp_of(&dest);
        if !exists(&temp)? {
            continue;
        }
        // Made by someone else meanwhile: theirs stays.
        if exists(&dest)? {
            remove_any(&temp)?;
        } else {
            fs::rename(&temp, &dest).with_context(|| format!("putting /{name} in place"))?;
        }
        step("committing");
    }
    for (dest, entry, new) in &layout.dirs {
        if !*new && lstat(dest)?.is_some_and(|m| m.is_dir()) {
            dress(dest, entry)?;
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
    Ok(())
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
    remove_staged_seeds(layout)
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

/// What the command that began a change would have recorded of it.
pub struct Record {
    pub value: serde_json::Value,
    /// When the change began: it may have been recorded since.
    pub started_at: u64,
    /// [`Plan::beyond_profile`] of the change.
    pub beyond_profile: bool,
    /// [`Plan::affects_library_cache`] of the change.
    pub affects_library_cache: bool,
}

/// What [`recover`] did.
pub enum Recovered {
    /// No journal.
    Nothing,
    /// The change had been written; leftovers were deleted.
    Done {
        operation: String,
        record: Record,
    },
    Undone {
        operation: String,
    },
    Finished {
        operation: String,
        record: Record,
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
            Self::Finished { operation, .. } => Some(format!(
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
            Self::Done { operation, .. }
            | Self::Undone { operation }
            | Self::Finished { operation, .. }
            | Self::Abandoned { operation } => Some(operation),
        }
    }

    /// What to record of the recovered change, when it is now written in
    /// full: the caller does, then calls [`written`].
    pub fn record(&self) -> Option<&Record> {
        match self {
            Self::Done { record, .. } | Self::Finished { record, .. } => Some(record),
            _ => None,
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

/// The report line about a journal in a root: `running` when another command
/// makes that change now, None when that cannot be told from here.
pub fn pending_line(operation: &str, running: Option<bool>) -> String {
    match running {
        Some(true) => format!("A system change ({operation}) is running."),
        Some(false) => format!(
            "A system change ({operation}) was interrupted. Run '{} recover' to undo or finish it; the next system change does this too.",
            command()
        ),
        None => format!(
            "A system change ({operation}) may be running, in a container or another place whose processes this command cannot see. If it is not, it was interrupted: '{} recover' undoes or finishes it, and waits for one that runs.",
            command()
        ),
    }
}

/// Recover the root at `root`, whose `/var` is that of `state_root`, from an
/// interrupted change; the caller holds the change lock. A change that is
/// written keeps its journal until the caller calls [`written`]. With `abandon`, the journal and the temps go and the
/// root stays as it is, with the old receipt.
pub fn recover(root: &Path, state_root: &Path, abandon: bool) -> Result<Recovered> {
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
    let mut layout = layout(root, &plan)?;
    layout.seeds = journal.seeds.clone();
    layout.state_root = state_root.to_path_buf();
    for (name, sha256) in &journal.accounts {
        layout.accounts.push(Account {
            dest: confined(root, name, false)?,
            text: String::new(),
            sha256: sha256.clone(),
            mode: 0o600,
        });
    }
    let record = Record {
        value: journal.record.clone(),
        started_at: journal.started_at,
        beyond_profile: plan.beyond_profile(),
        affects_library_cache: plan.affects_library_cache(),
    };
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
        return Ok(Recovered::Done { operation, record });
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
        // What it had put in place stays.
        if journal.phase == "committing" {
            if plan.beyond_profile() {
                mark_effects_due(root)?;
            }
            if plan.affects_library_cache() {
                mark_ldconfig_due(root)?;
            }
        }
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
            Ok(Recovered::Finished { operation, record })
        }
        other => bail!(
            "{} names the phase {other:?}, which this Recipe does not know; '{} recover --abandon' deletes the journal and keeps the root as it is",
            journal_path.display(),
            command()
        ),
    }
}
