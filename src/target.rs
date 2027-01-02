//! Intended target metadata is data, never a request for build-host privileges.
//!
//! Package producers keep writable/readable staging inodes and carry this manifest
//! through publication and product composition. The image writer consumes the
//! manifest rather than the coordinator's UID/GID, umask or xattrs.
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

pub const MANIFEST: &str = ".recipe-target-metadata.json";
const MAX_MANIFEST: u64 = 64 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub kind: String,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Raw xattr bytes, hex encoded (including security.capability).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub xattrs: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub version: u32,
    pub entries: BTreeMap<String, Entry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removals: Vec<String>,
    /// Owner names stay in the entries and are resolved where the tree is
    /// written (a system change), not against the tree's own account files.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub owners_at_apply: bool,
    /// sysusers.d `u`/`g` lines for accounts the tree needs where it is
    /// written, beyond its own `usr/lib/sysusers.d` files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<String>,
    /// The tree's `var/` is state seeds: created in the root's `/var` when
    /// missing, never overwritten, owned or removed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub var_seed: bool,
}

impl Default for Manifest {
    fn default() -> Self {
        Self {
            version: 1,
            entries: BTreeMap::new(),
            removals: Vec::new(),
            owners_at_apply: false,
            accounts: Vec::new(),
            var_seed: false,
        }
    }
}

pub fn relative(path: &Path) -> Result<PathBuf> {
    let mut result = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => (),
            Component::Normal(name) => result.push(name),
            _ => bail!("unsafe target member: {}", path.display()),
        }
    }
    ensure!(result.as_os_str().len() <= 4096, "target member too long");
    Ok(result)
}

/// Resolve target directory links inside the target root. Absolute links reset
/// to this root, never to the compiler/coordinator filesystem. The final inode
/// is not followed, so its own symlink metadata can be represented.
pub fn resolve_member(root: &Path, member: &Path) -> Result<PathBuf> {
    Resolver::new(root).resolve(member)
}

/// `resolve_member` with a memory of root-relative paths already confirmed to
/// be real directories, so bulk extraction does not re-lstat every ancestor of
/// every entry. Callers must never replace a remembered directory with another
/// kind of inode while the resolver is alive.
pub struct Resolver<'a> {
    root: &'a Path,
    dirs: HashSet<PathBuf>,
    /// The staging mode `ensure_dir` gives a directory it creates; `None`
    /// leaves it to the process umask.
    create_mode: Option<u32>,
}

impl<'a> Resolver<'a> {
    pub fn new(root: &'a Path) -> Self {
        Self {
            root,
            dirs: HashSet::new(),
            create_mode: None,
        }
    }

    /// Same semantics as `resolve_member`.
    pub fn resolve(&mut self, member: &Path) -> Result<PathBuf> {
        // Normalize a link lexically first. Repeated links are rejected by a
        // bounded explicit resolver below, avoiding recursive unbounded traversal.
        let mut path = member.to_path_buf();
        for _ in 0..40 {
            let mut relative = PathBuf::new();
            let parts = path.components().collect::<Vec<_>>();
            let mut replaced = false;
            for (i, part) in parts.iter().enumerate() {
                match part {
                    Component::RootDir => relative.clear(),
                    Component::CurDir => (),
                    Component::ParentDir => ensure!(relative.pop(), "target link escapes root"),
                    Component::Normal(name) => relative.push(name),
                    _ => bail!("invalid target path"),
                }
                if i + 1 < parts.len() && !self.dirs.contains(&relative) {
                    let full = self.root.join(&relative);
                    match fs::symlink_metadata(&full) {
                        Ok(m) if m.file_type().is_symlink() => {
                            let link = fs::read_link(&full)?;
                            relative.pop();
                            path = relative
                                .join(link)
                                .join(parts[i + 1..].iter().collect::<PathBuf>());
                            replaced = true;
                            break;
                        }
                        Ok(m) if m.is_dir() => {
                            self.dirs.insert(relative.clone());
                        }
                        _ => (),
                    }
                }
            }
            if !replaced {
                return Ok(self.root.join(relative));
            }
        }
        bail!("target symlink loop")
    }

    /// Where a directory member lands: `resolve`, except that a final
    /// component which is a symlink to a directory inside the root is
    /// followed too. apk, rpm and tar (`--keep-directory-symlink`) all keep
    /// such a symlink (Alpine's `var/run -> ../run`, which avahi ships as a
    /// directory) and give the directory's metadata to its target. Any other
    /// final component is left as `resolve` returns it.
    pub fn resolve_directory(&mut self, member: &Path) -> Result<PathBuf> {
        let resolved = self.resolve(member)?;
        if !fs::symlink_metadata(&resolved).is_ok_and(|m| m.file_type().is_symlink()) {
            return Ok(resolved);
        }
        // Every non-final component is followed, so resolving a child of
        // `member` follows `member` itself, within the root. A link that
        // escapes the root or loops keeps `resolve`'s answer.
        let Ok(child) = self.resolve(&member.join("child")) else {
            return Ok(resolved);
        };
        match child.parent() {
            Some(target) if fs::symlink_metadata(target).is_ok_and(|m| m.is_dir()) => {
                Ok(target.to_path_buf())
            }
            _ => Ok(resolved),
        }
    }

    /// Make `dir` (a resolved path under the root) and its ancestors real
    /// directories, creating missing ones. Returns false when the final
    /// component exists as something other than a directory; an intermediate
    /// non-directory is an error.
    pub fn ensure_dir(&mut self, dir: &Path) -> Result<bool> {
        let rel = dir.strip_prefix(self.root)?.to_path_buf();
        let mut cur = PathBuf::new();
        let count = rel.components().count();
        for (i, part) in rel.components().enumerate() {
            cur.push(part);
            if self.dirs.contains(&cur) {
                continue;
            }
            let full = self.root.join(&cur);
            match fs::symlink_metadata(&full) {
                Ok(m) if m.is_dir() => {}
                Ok(_) if i + 1 == count => return Ok(false),
                Ok(_) => bail!(
                    "target path component is not a directory: {}",
                    cur.display()
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => match fs::create_dir(&full) {
                    Ok(()) => {
                        if let Some(mode) = self.create_mode {
                            fs::set_permissions(&full, fs::Permissions::from_mode(mode))?;
                        }
                    }
                    Err(e) => ensure!(
                        e.kind() == std::io::ErrorKind::AlreadyExists
                            && fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir()),
                        "cannot create {}: {e}",
                        full.display()
                    ),
                },
                Err(e) => return Err(e.into()),
            }
            self.dirs.insert(cur.clone());
        }
        Ok(true)
    }
}

/// A manifest a package helper changed and has not written yet: extracting
/// hundreds of packages into one tree would otherwise parse and write a
/// growing manifest once per package. It is written before anything else
/// reads it (`load`), when a different tree is extracted into, and by the
/// worker before its result (`flush_pending`).
static PENDING: std::sync::Mutex<Option<(PathBuf, Manifest)>> = std::sync::Mutex::new(None);

fn pending() -> std::sync::MutexGuard<'static, Option<(PathBuf, Manifest)>> {
    PENDING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Write the manifest a package helper deferred, if any.
pub fn flush_pending() -> Result<()> {
    // The guard must be gone before `save`, which locks `PENDING` itself: a
    // guard taken in an `if let` scrutinee lives through the body, and the
    // second lock on this thread never returns.
    let taken = pending().take();
    if let Some((root, manifest)) = taken {
        save(&root, &manifest)?;
    }
    Ok(())
}

/// `load`, taking the deferred manifest of `root` when there is one
/// (package extraction, which then hands it back with `defer_save`).
pub(crate) fn load_deferred(root: &Path) -> Result<Manifest> {
    let taken = {
        let mut guard = pending();
        match guard.take() {
            Some((pending_root, manifest)) if pending_root == root => Some(manifest),
            other => {
                *guard = other;
                None
            }
        }
    };
    match taken {
        Some(manifest) => Ok(manifest),
        None => load(root),
    }
}

/// Keep `manifest` as `root`'s to be written later (see [`PENDING`]).
pub(crate) fn defer_save(root: &Path, manifest: Manifest) -> Result<()> {
    let previous = pending().replace((root.to_path_buf(), manifest));
    if let Some((other, manifest)) = previous
        && other != root
    {
        save(&other, &manifest)?;
    }
    Ok(())
}

pub fn load(root: &Path) -> Result<Manifest> {
    let deferred = {
        let mut guard = pending();
        match guard.take() {
            Some((pending_root, manifest)) if pending_root == root => Some(manifest),
            other => {
                *guard = other;
                None
            }
        }
    };
    if let Some(manifest) = deferred {
        save(root, &manifest)?;
        return Ok(manifest);
    }
    let path = root.join(MANIFEST);
    if !path.try_exists()? {
        return Ok(Manifest::default());
    }
    ensure!(
        fs::symlink_metadata(&path)?.is_file(),
        "target manifest must be a regular file"
    );
    let mut bytes = Vec::new();
    File::open(&path)?
        .take(MAX_MANIFEST + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_MANIFEST,
        "target metadata exceeds bound"
    );
    let manifest: Manifest = serde_json::from_slice(&bytes)?;
    ensure!(
        matches!(manifest.version, 1 | 2),
        "unsupported target metadata version"
    );
    for name in &manifest.removals {
        ensure!(
            !name.is_empty()
                && relative(Path::new(name))? == Path::new(name)
                && !manifest.entries.contains_key(name),
            "invalid target removal"
        );
    }
    for (name, entry) in &manifest.entries {
        ensure!(
            relative(Path::new(name))? == Path::new(name),
            "noncanonical target member"
        );
        ensure!(entry.mode <= 0o7777, "invalid target mode: {name}");
        ensure!(
            ["file", "dir", "symlink", "hardlink"].contains(&entry.kind.as_str()),
            "unsupported target kind: {name}"
        );
        for (name, value) in &entry.xattrs {
            ensure!(
                !name.contains(['\0', '\n', '=']) && !name.is_empty(),
                "invalid target xattr name"
            );
            ensure!(hex::decode(value)?.len() <= 65536, "target xattr too large");
        }
        if entry.kind == "hardlink" {
            relative(Path::new(
                entry.link.as_deref().context("missing hardlink target")?,
            ))?;
        }
    }
    Ok(manifest)
}

pub fn save(root: &Path, manifest: &Manifest) -> Result<()> {
    // A later save of the same tree replaces what was deferred.
    {
        let mut guard = pending();
        if guard.as_ref().is_some_and(|(r, _)| r == root) {
            *guard = None;
        }
    }
    let bytes = serde_json::to_vec(manifest)?;
    ensure!(
        bytes.len() as u64 <= MAX_MANIFEST,
        "target metadata exceeds bound"
    );
    // This file is ordinary data and survives Ginux's export rules.
    let path = root.join(MANIFEST);
    ensure!(
        !fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()),
        "target manifest is a symlink"
    );
    fs::write(path, bytes)?;
    Ok(())
}

/// A file's SHA-256, read in 1 MiB pieces: inside Ginux each `read` is one
/// supervised round trip, so `io::copy`'s 8 KiB buffer cost 128 of them per
/// MiB of a 3.3 GB tree.
fn hash(path: &Path) -> Result<String> {
    let mut digest = Sha256::new();
    let mut file = File::open(path)?;
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => digest.update(&buffer[..n]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(hex::encode(digest.finalize()))
}

/// The SHA-256 of each file, hashed on as many threads as the machine has
/// CPUs (at most 16), in the order given.
pub fn hash_all(paths: &[&Path]) -> Result<Vec<String>> {
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, 16)
        .min(paths.len().max(1));
    if threads == 1 {
        return paths.iter().map(|path| hash(path)).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: Vec<std::sync::Mutex<Option<Result<String>>>> =
        paths.iter().map(|_| std::sync::Mutex::new(None)).collect();
    let work = || {
        loop {
            let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some(path) = paths.get(index) else { break };
            let result = hash(path);
            *results[index].lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
        }
    };
    std::thread::scope(|scope| {
        // Where threads cannot be made (a task limit), this thread does the
        // work alone.
        for _ in 1..threads {
            if std::thread::Builder::new()
                .spawn_scoped(scope, work)
                .is_err()
            {
                break;
            }
        }
        work();
    });
    results
        .into_iter()
        .map(|slot| {
            slot.into_inner()
                .unwrap_or_else(|e| e.into_inner())
                .unwrap_or_else(|| Err(anyhow::anyhow!("a file was not hashed")))
        })
        .collect()
}

fn current(path: &Path) -> Result<Entry> {
    observed(path, &fs::symlink_metadata(path)?)
}

/// The entry `path` has now, from its `lstat` metadata `md`.
fn observed(path: &Path, md: &fs::Metadata) -> Result<Entry> {
    let (kind, link) = if md.is_dir() {
        ("dir", None)
    } else if md.file_type().is_symlink() {
        (
            "symlink",
            Some(
                fs::read_link(path)?
                    .into_os_string()
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("non-UTF8 target link"))?,
            ),
        )
    } else if md.is_file() {
        ("file", None)
    } else {
        bail!("unsupported target inode: {}", path.display())
    };
    Ok(Entry {
        kind: kind.into(),
        mode: md.mode() & 0o777,
        uid: 0,
        gid: 0,
        user: None,
        group: None,
        xattrs: BTreeMap::new(),
        link,
        sha256: None,
    })
}

/// Finish a producer after its explicit policy changes. Missing package paths
/// (e.g. RPM ghosts) are omitted; generated paths default to root ownership.
pub fn finalize(root: &Path) -> Result<()> {
    save(root, &snapshot(root, true)?)
}

/// `finalize` for a tree written into a root later (a system output): file
/// owner names are kept and resolved there, and `accounts` (sysusers.d `u`/`g`
/// lines) are created there when missing, together with the tree's own
/// `usr/lib/sysusers.d` accounts.
pub fn finalize_at_apply(root: &Path, accounts: Vec<String>, var_seed: bool) -> Result<()> {
    for line in &accounts {
        crate::accounts::check_declared(line)?;
    }
    let mut manifest = load(root)?;
    manifest.owners_at_apply = true;
    manifest.accounts = accounts;
    manifest.var_seed = var_seed;
    save(root, &snapshot_with(root, manifest, true)?)
}

/// Inspect published ordinary package metadata without modifying its cache.
pub fn inspect(root: &Path) -> Result<Manifest> {
    snapshot(root, false)
}

/// The target's own account file, or None. In a host run it is resolved and
/// opened like any helper path, so a link there cannot reach outside the
/// run's directories.
fn read_account_file(path: &Path) -> Option<String> {
    use crate::helpers::confine;
    if !confine::active() {
        return fs::read_to_string(path).ok();
    }
    let path = confine::derived(path, confine::Access::Read).ok()?;
    let mut text = String::new();
    std::io::Read::read_to_string(&mut confine::open_read(&path).ok()?, &mut text).ok()?;
    Some(text)
}

fn snapshot(root: &Path, grant_staging: bool) -> Result<Manifest> {
    snapshot_with(root, load(root)?, grant_staging)
}

fn snapshot_with(root: &Path, mut manifest: Manifest, grant_staging: bool) -> Result<Manifest> {
    let accounts = |file: &str| -> Result<BTreeMap<String, u32>> {
        let mut ids = BTreeMap::from([("root".into(), 0)]);
        if let Some(text) = read_account_file(&root.join(file)) {
            for line in text.lines() {
                let fields = line.split(':').collect::<Vec<_>>();
                if fields.len() >= 3 {
                    ids.insert(fields[0].into(), fields[2].parse()?);
                }
            }
        }
        Ok(ids)
    };
    let users = accounts("etc/passwd")?;
    let groups = accounts("etc/group")?;
    let mut entries = BTreeMap::new();
    let mut inodes = HashMap::<(u64, u64), (String, String)>::new();
    let mut to_hash: Vec<(String, PathBuf)> = Vec::new();
    // Names the loaded manifest recorded as hardlinks whose file here has an
    // inode of its own (a copied tree), with the target they were recorded to.
    let mut recorded: Vec<(String, String)> = Vec::new();
    for item in walkdir::WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
    {
        let item = item?;
        let rel = item
            .path()
            .strip_prefix(root)?
            .to_str()
            .context("non-UTF8 target path")?
            .to_owned();
        if rel == MANIFEST {
            continue;
        }
        // One `lstat` per entry: inside Ginux every call is a supervised
        // round trip, and a desktop tree has some 136,000 entries.
        let md = item.metadata()?;
        let observed = observed(item.path(), &md)?;
        // Installation clients may leave unreadable or non-writable inodes.
        // Grant access only to staging, after observing the authored metadata.
        // Target permissions remain the independent package/recipe entry.
        // Most entries already allow it; only the others are changed.
        if grant_staging && observed.kind != "symlink" {
            let grant = if observed.kind == "dir" { 0o700 } else { 0o600 };
            let staged = md.mode() & 0o777;
            if staged & grant != grant {
                fs::set_permissions(item.path(), fs::Permissions::from_mode(staged | grant))?;
            }
        }

        let mut entry = manifest
            .entries
            .remove(&rel)
            .unwrap_or_else(|| observed.clone());
        if manifest.owners_at_apply {
            // Resolved where the tree is written; the id is meaningless here.
            if entry.user.is_some() {
                entry.uid = 0;
            }
            if entry.group.is_some() {
                entry.gid = 0;
            }
        } else {
            if let Some(user) = entry.user.take() {
                entry.uid = *users
                    .get(&user)
                    .with_context(|| format!("target user {user} for {rel} is missing"))?;
            }
            if let Some(group) = entry.group.take() {
                entry.gid = *groups
                    .get(&group)
                    .with_context(|| format!("target group {group} for {rel} is missing"))?;
            }
        }
        ensure!(
            entry.kind == observed.kind || (entry.kind == "hardlink" && observed.kind == "file"),
            "target type changed without metadata update: {rel}"
        );
        if observed.kind == "symlink" {
            entry.link = observed.link;
        }
        if observed.kind == "file" {
            // A further name of an inode already seen is a hardlink to the
            // first name, with its digest: its bytes are not read again.
            if let Some((first, _)) = inodes.get(&(md.dev(), md.ino())) {
                entry.sha256 = None;
                entry.kind = "hardlink".into();
                entry.link = Some(first.clone());
            } else {
                // Hashed below, all files at once across the CPUs.
                if entry.kind == "hardlink"
                    && let Some(link) = entry.link.clone()
                {
                    recorded.push((rel.clone(), link));
                }
                entry.sha256 = None;
                entry.kind = "file".into();
                entry.link = None;
                inodes.insert((md.dev(), md.ino()), (rel.clone(), String::new()));
                to_hash.push((rel.clone(), item.path().to_path_buf()));
            }
        }
        entries.insert(rel, entry);
    }
    let paths: Vec<&Path> = to_hash.iter().map(|(_, path)| path.as_path()).collect();
    let digests: HashMap<&str, String> = to_hash
        .iter()
        .map(|(rel, _)| rel.as_str())
        .zip(hash_all(&paths)?)
        .collect();
    let names: Vec<String> = entries.keys().cloned().collect();
    for rel in names {
        let entry = entries.get_mut(&rel).unwrap();
        if entry.sha256.is_some() {
            continue;
        }
        let key = match entry.kind.as_str() {
            "file" => rel.as_str(),
            "hardlink" => entry.link.as_deref().unwrap_or_default(),
            _ => continue,
        };
        if let Some(digest) = digests.get(key) {
            entry.sha256 = Some(digest.clone());
        }
    }
    restore_links(&mut entries, recorded);
    Ok(Manifest {
        version: if manifest.removals.is_empty() { 1 } else { 2 },
        entries,
        removals: manifest.removals,
        owners_at_apply: manifest.owners_at_apply,
        accounts: manifest.accounts,
        var_seed: manifest.var_seed,
    })
}

/// Hard links a tree lost by being copied: a tree crosses a build's border as
/// plain copies, so a name the loaded manifest recorded as a hardlink (with
/// the target `link`) can have an inode of its own. Names recorded to the same
/// file form a group with that file, if it is still a file. Within a group,
/// those that agree in digest, mode, owner and attributes are one file again:
/// the first (L if it is among them, else the first by name) stays a file and
/// the others become hardlinks to it; a name changed on purpose stays alone. Only recorded names are linked, never files
/// of equal content. Entries linked to a name that becomes a hardlink are
/// pointed at the final file, so no hardlink points at a hardlink.
fn restore_links(entries: &mut BTreeMap<String, Entry>, recorded: Vec<(String, String)>) {
    if recorded.is_empty() {
        return;
    }
    let mut groups = BTreeMap::<String, Vec<String>>::new();
    for (rel, link) in recorded {
        // A target that is a hardlink through a shared inode: its file.
        let file = match entries.get(&link) {
            Some(e) if e.kind == "hardlink" => e.link.clone().unwrap_or(link),
            _ => link,
        };
        groups.entry(file).or_default().push(rel);
    }
    let mut converted = HashMap::<String, String>::new();
    let mut heads = HashSet::<String>::new();
    for (file, mut names) in groups {
        names.sort();
        // The file itself, if it is still one, comes first.
        if entries.get(&file).is_some_and(|e| e.kind == "file") {
            names.insert(0, file);
        }
        // Names that agree in content and metadata are one file.
        let mut parts = HashMap::<_, Vec<String>>::new();
        for name in names {
            let Some(e) = entries.get(&name).filter(|e| e.kind == "file") else {
                continue;
            };
            let key = (
                e.sha256.clone(),
                e.mode,
                e.uid,
                e.gid,
                e.xattrs.clone(),
                e.user.clone(),
                e.group.clone(),
            );
            parts.entry(key).or_default().push(name);
        }
        for (_, part) in parts {
            let mut head = part[0].clone();
            // A head that is a member of an earlier group is linked there.
            if let Some(first) = converted.get(&head) {
                head = first.clone();
            }
            heads.insert(head.clone());
            for name in part {
                if name == head || heads.contains(&name) {
                    continue;
                }
                let entry = entries.get_mut(&name).unwrap();
                entry.kind = "hardlink".into();
                entry.link = Some(head.clone());
                converted.insert(name, head.clone());
            }
        }
    }
    if converted.is_empty() {
        return;
    }
    for entry in entries.values_mut() {
        if entry.kind == "hardlink"
            && let Some(first) = entry.link.as_ref().and_then(|l| converted.get(l))
        {
            entry.link = Some(first.clone());
        }
    }
}

/// Record a deliberate recipe mode change, independently of staging grants.
pub fn set_mode(root: &Path, path: &Path, mode: u32) -> Result<PathBuf> {
    ensure!(mode <= 0o7777, "invalid target mode");
    set_entry(root, path, |entry| entry.mode = mode)
}

/// Record intended owner and group names for a path, resolved against the
/// root's account files at finalization (or at apply for a system output).
pub fn set_owner(
    root: &Path,
    path: &Path,
    user: Option<&str>,
    group: Option<&str>,
) -> Result<PathBuf> {
    set_entry(root, path, |entry| {
        if let Some(user) = user {
            entry.user = Some(user.to_owned());
        }
        if let Some(group) = group {
            entry.group = Some(group.to_owned());
        }
    })
}

fn set_entry(root: &Path, path: &Path, change: impl FnOnce(&mut Entry)) -> Result<PathBuf> {
    let path = relative(path)?;
    let resolved = resolve_member(root, &path)?;
    let rel = resolved.strip_prefix(root)?;
    let mut manifest = load(root)?;
    let name = rel.to_str().context("non-UTF8 target path")?.to_owned();
    let mut entry = manifest
        .entries
        .remove(&name)
        .unwrap_or(current(&root.join(rel))?);
    change(&mut entry);
    manifest.entries.insert(name, entry);
    save(root, &manifest)?;
    Ok(resolved)
}

/// Drop what the manifest records of a member that something new took the
/// place of, and of everything that was below it, so the new one is recorded
/// as it is. An entry of one of the kinds `stays` still describes it and is
/// kept. Names recorded as hardlinks to it stay one file: [`restore_links`]
/// chooses another first name.
pub fn forget(root: &Path, path: &Path, stays: &[&str]) -> Result<()> {
    let resolved = resolve_member(root, &relative(path)?)?;
    let name = resolved
        .strip_prefix(root)?
        .to_str()
        .context("non-UTF8 target path")?;
    let below = format!("{name}/");
    let mut manifest = load(root)?;
    let before = manifest.entries.len();
    manifest.entries.retain(|member, entry| {
        !member.starts_with(&below) && (member != name || stays.contains(&entry.kind.as_str()))
    });
    if manifest.entries.len() != before {
        save(root, &manifest)?;
    }
    Ok(())
}

/// Copy a published package/product without adopting host ownership or following
/// directory symlinks. Metadata for replaced files is replaced too.
pub fn merge_tree(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir_all(destination)?;
    let incoming = load(source)?;
    let mut result = load(destination)?;
    let mut inodes = HashMap::new();
    for item in walkdir::WalkDir::new(source)
        .follow_links(false)
        .min_depth(1)
        .sort_by_file_name()
    {
        let item = item?;
        let rel = item.path().strip_prefix(source)?;
        if rel == Path::new(MANIFEST) {
            continue;
        }
        // A destination ancestor must be a real directory, never a host link.
        for ancestor in rel
            .parent()
            .into_iter()
            .flat_map(Path::ancestors)
            .filter(|p| !p.as_os_str().is_empty())
        {
            ensure!(
                !fs::symlink_metadata(destination.join(ancestor))
                    .is_ok_and(|m| m.file_type().is_symlink()),
                "target merge traverses symlink: {}",
                ancestor.display()
            );
        }
        let dest = destination.join(rel);
        let md = fs::symlink_metadata(item.path())?;
        if md.is_dir() {
            ensure!(
                !fs::symlink_metadata(&dest).is_ok_and(|m| !m.is_dir()),
                "target directory replaces another inode: {}",
                rel.display()
            );
            fs::create_dir_all(&dest)?;
        } else {
            if fs::symlink_metadata(&dest).is_ok() {
                fs::remove_file(&dest)?;
            }
            if md.file_type().is_symlink() {
                std::os::unix::fs::symlink(fs::read_link(item.path())?, &dest)?;
            } else if md.is_file() {
                if let Some(first) = inodes.get(&(md.dev(), md.ino())) {
                    fs::hard_link(first, &dest)?;
                } else {
                    crate::fsx::copy_reflink(item.path(), &dest)?;
                    inodes.insert((md.dev(), md.ino()), dest.clone());
                }
                fs::set_permissions(
                    &dest,
                    fs::Permissions::from_mode((md.mode() & 0o777) | 0o600),
                )?;
            } else {
                bail!("unsupported package inode: {}", rel.display());
            }
        }
        let name = rel.to_str().context("non-UTF8 target path")?.to_owned();
        let entry = incoming
            .entries
            .get(&name)
            .cloned()
            .unwrap_or(current(item.path())?);
        result.entries.insert(name, entry);
    }
    save(destination, &result)
}

/// Metadata of a regular file deferred into frame 2 of a split `base.tar.zst`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TarTail {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
}

/// Write a root-owned-by-policy tar stream for EROFS. Staging metadata is never
/// installed. A published producer's content hash prevents stale capabilities
/// or setid modes from being attached to a replaced binary.
pub fn write_tar(root: &Path, output: impl Write) -> Result<()> {
    let mut no_tail: Option<std::io::Sink> = None;
    write_tar_split(root, None, output, &mut no_tail)?;
    Ok(())
}

/// Write a root tar stream split across two concatenated tar streams:
/// - `prefix_out` receives all entries except `tail_rel`, with NO trailing tar EOF zero-blocks
///   (so concatenating the two decompressed streams yields a single valid tar archive).
/// - When `tail_rel` matches a regular file (with no xattrs), `tail_out` receives that member
///   plus the tar EOF zero-blocks, and its metadata is returned.
///
/// When `tail_rel` is `None` or not found, `prefix_out` is finished normally and `Ok(None)` is
/// returned.
pub fn write_tar_split<W1: Write, W2: Write>(
    root: &Path,
    tail_rel: Option<&str>,
    prefix_out: W1,
    tail_out: &mut Option<W2>,
) -> Result<Option<TarTail>> {
    let manifest = load(root)?;
    let mut writer = tar::Builder::new(prefix_out);
    let mut files = Vec::new();
    let mut links = Vec::new();
    let mut to_hash: Vec<(String, PathBuf, String)> = Vec::new();
    for item in walkdir::WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
    {
        let item = item?;
        let rel = item
            .path()
            .strip_prefix(root)?
            .to_str()
            .context("non-UTF8 target path")?
            .to_owned();
        let observed = observed(item.path(), &item.metadata()?)?;
        let entry = manifest
            .entries
            .get(&rel)
            .cloned()
            .unwrap_or(observed.clone());
        ensure!(
            entry.kind == observed.kind || (entry.kind == "hardlink" && observed.kind == "file"),
            "stale target type: {rel}"
        );
        if let Some(expected) = &entry.sha256 {
            to_hash.push((rel.clone(), item.path().to_path_buf(), expected.clone()));
        }
        if entry.kind == "symlink" {
            ensure!(entry.link == observed.link, "stale target symlink: {rel}");
        }
        if entry.kind == "hardlink" {
            links.push((rel, entry));
        } else {
            files.push((rel, entry));
        }
    }
    if !to_hash.is_empty() {
        let paths: Vec<&Path> = to_hash.iter().map(|(_, p, _)| p.as_path()).collect();
        for ((rel, _, expected), actual) in to_hash.iter().zip(hash_all(&paths)?) {
            ensure!(
                actual == *expected,
                "stale target metadata for changed content: {rel}"
            );
        }
    }
    let tail_target = tail_rel.map(|p| p.trim_start_matches('/'));
    let mut deferred_tail: Option<(String, Entry)> = None;
    let mut emitted = BTreeMap::new();
    for (name, entry) in files.into_iter().chain(links) {
        if tail_out.is_some()
            && tail_target == Some(name.as_str())
            && entry.kind == "file"
            && entry.xattrs.is_empty()
        {
            deferred_tail = Some((name, entry));
            continue;
        }
        let path = if name.is_empty() { "." } else { &name };
        let mut header = tar::Header::new_gnu();
        header.set_mode(entry.mode);
        header.set_uid(entry.uid.into());
        header.set_gid(entry.gid.into());
        header.set_mtime(0);
        let xattrs = entry
            .xattrs
            .iter()
            .map(|(name, data)| Ok((format!("SCHILY.xattr.{name}"), hex::decode(data)?)))
            .collect::<Result<Vec<_>>>()?;
        if !xattrs.is_empty() {
            writer.append_pax_extensions(xattrs.iter().map(|(k, v)| (k.as_str(), v.as_slice())))?;
        }
        match entry.kind.as_str() {
            "file" => {
                let mut file = File::open(root.join(&name))?;
                header.set_entry_type(tar::EntryType::Regular);
                header.set_size(file.metadata()?.len());
                writer.append_data(&mut header, path, &mut file)?;
            }
            "dir" => {
                header.set_entry_type(tar::EntryType::Directory);
                header.set_size(0);
                writer.append_data(&mut header, path, std::io::empty())?;
            }
            "symlink" => {
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_size(0);
                writer.append_link(
                    &mut header,
                    path,
                    entry.link.as_ref().context("missing symlink target")?,
                )?;
            }
            "hardlink" => {
                let target = entry.link.as_ref().context("missing hardlink target")?;
                let prior: &Entry = emitted
                    .get(target)
                    .context("hardlink must refer to an earlier regular target")?;
                ensure!(
                    prior.mode == entry.mode
                        && prior.uid == entry.uid
                        && prior.gid == entry.gid
                        && prior.xattrs == entry.xattrs
                        && prior.sha256 == entry.sha256,
                    "hardlink metadata disagrees: {name}"
                );
                header.set_entry_type(tar::EntryType::Link);
                header.set_size(0);
                writer.append_link(&mut header, path, target)?;
            }
            _ => bail!("unsupported target kind"),
        }
        emitted.insert(name, entry);
    }
    if let (Some((name, entry)), Some(out2)) = (deferred_tail, tail_out.as_mut()) {
        // Leave prefix_out WITHOUT tar EOF zero-blocks so frame 1 + frame 2 concatenate cleanly.
        let mut prefix_writer = writer.into_inner()?;
        prefix_writer.flush()?;
        drop(prefix_writer);
        let full_path = root.join(&name);
        let mut file = File::open(&full_path)?;
        let size = file.metadata()?.len();
        let sha256 = match &entry.sha256 {
            Some(digest) => digest.clone(),
            None => hash_all(&[full_path.as_path()])?
                .into_iter()
                .next()
                .context("hashing tail file")?,
        };
        let mut tail_writer = tar::Builder::new(out2);
        let mut header = tar::Header::new_gnu();
        header.set_mode(entry.mode);
        header.set_uid(entry.uid.into());
        header.set_gid(entry.gid.into());
        header.set_mtime(0);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(size);
        tail_writer.append_data(&mut header, &name, &mut file)?;
        tail_writer.finish()?;
        return Ok(Some(TarTail {
            path: name,
            size,
            sha256,
            mode: entry.mode,
            uid: entry.uid,
            gid: entry.gid,
        }));
    }
    writer.finish()?;
    Ok(None)
}

/// Declare an owned path absent in the next system selection.
pub fn remove(root: &Path, path: &Path) -> Result<()> {
    let path = relative(path)?;
    ensure!(!path.as_os_str().is_empty(), "cannot remove target root");
    let name = path.to_str().context("non-UTF8 removal")?.to_owned();
    let mut manifest = load(root)?;
    let resolved = resolve_member(root, &path)?;
    if let Ok(meta) = fs::symlink_metadata(&resolved) {
        if meta.is_dir() {
            fs::remove_dir(&resolved)?;
        } else {
            fs::remove_file(&resolved)?;
        }
    }
    manifest.entries.remove(&name);
    if !manifest.removals.contains(&name) {
        manifest.removals.push(name);
    }
    manifest.version = 2;
    save(root, &manifest)
}

/// Move the file at `from` to the free path `to`, with its recorded metadata
/// (mode, owner, extended attributes). `to`'s directory must exist.
pub fn move_file(root: &Path, from: &Path, to: &Path) -> Result<()> {
    let source = resolve_member(root, &relative(from)?)?;
    let dest = resolve_member(root, &relative(to)?)?;
    let name = |path: &Path| -> Result<String> {
        Ok(path
            .strip_prefix(root)?
            .to_str()
            .context("non-UTF8 target path")?
            .to_owned())
    };
    let observed = current(&source).with_context(|| format!("cannot move {}", source.display()))?;
    ensure!(
        observed.kind == "file",
        "{} is a {}; only a file can be moved",
        from.display(),
        observed.kind
    );
    ensure!(
        fs::symlink_metadata(&dest).is_err(),
        "cannot move {} to {}, which exists",
        from.display(),
        to.display()
    );
    let mut manifest = load(root)?;
    fs::rename(&source, &dest)
        .with_context(|| format!("moving {} to {}", source.display(), dest.display()))?;
    let entry = manifest.entries.remove(&name(&source)?).unwrap_or(observed);
    manifest.entries.insert(name(&dest)?, entry);
    save(root, &manifest)
}

/// Archive extraction into a target root, one member at a time: the one place
/// that decides where a member lands (through the root's links, as
/// [`Resolver`] resolves them at that moment), what it replaces (a
/// non-directory is replaced, a directory is merged and takes the member's
/// staging mode), and what the manifest records for it (the member's metadata
/// under its canonical path, a hardlink's target canonical too). Hardlinks
/// are made at [`finish`](Extraction::finish), once every member is in place.
///
/// The package helpers feed it archive entries (`target_extract_rpm`,
/// `target_extract_tar`, `target_capture_apks`); [`replay`] feeds it a
/// package's recorded members, so a tree composed from per-package trees is
/// the tree sequential extraction makes.
pub struct Extraction<'a> {
    root: &'a Path,
    resolver: Resolver<'a>,
    hardlinks: Vec<(PathBuf, String)>,
}

impl<'a> Extraction<'a> {
    pub fn new(root: &'a Path) -> Self {
        Self {
            root,
            resolver: Resolver::new(root),
            hardlinks: Vec::new(),
        }
    }

    /// Parent directories this extraction creates get the staging mode `mode`
    /// rather than the process umask's.
    pub fn with_dir_mode(mut self, mode: u32) -> Self {
        self.resolver.create_mode = Some(mode);
        self
    }

    /// A hardlink member's target as a plain relative archive path, as
    /// extraction records it before resolving it. Idempotent.
    pub fn normalize(entry: &mut Entry) -> Result<()> {
        if entry.kind == "hardlink" {
            entry.link = Some(
                relative(Path::new(
                    entry.link.as_deref().context("missing hardlink target")?,
                ))?
                .to_str()
                .context("non-UTF8 hardlink")?
                .into(),
            );
        }
        Ok(())
    }

    /// Apply the member `rel` with the (normalized) metadata `entry`. With
    /// `extract` the root changes too, and `write(dest, mode)` creates a file
    /// member's bytes at `dest`, with the staging mode `mode`. Records
    /// `entry` in `manifest` and returns the member's canonical path and
    /// whether it replaced a non-directory there.
    pub fn member(
        &mut self,
        manifest: &mut Manifest,
        rel: &Path,
        mut entry: Entry,
        extract: bool,
        write: impl FnOnce(&Path, u32) -> Result<()>,
    ) -> Result<(String, bool)> {
        let name = rel.display();
        let resolved = if entry.kind == "dir" {
            self.resolver.resolve_directory(rel)?
        } else {
            self.resolver.resolve(rel)?
        };
        let mut replaced = false;
        if extract {
            let dest = resolved.clone();
            if let Some(parent) = dest.parent() {
                ensure!(
                    self.resolver.ensure_dir(parent)?,
                    "package parent is not a directory: {name}"
                );
            }
            if entry.kind == "dir" {
                ensure!(
                    self.resolver.ensure_dir(&dest)?,
                    "package directory conflict: {name}"
                );
                fs::set_permissions(
                    &dest,
                    fs::Permissions::from_mode((entry.mode & 0o777) | 0o700),
                )?;
            } else {
                if fs::symlink_metadata(&dest).is_ok() {
                    fs::remove_file(&dest)?;
                    replaced = true;
                }
                match entry.kind.as_str() {
                    "file" => write(&dest, (entry.mode & 0o777) | 0o600)?,
                    "symlink" => {
                        std::os::unix::fs::symlink(
                            entry.link.as_ref().context("missing symlink target")?,
                            &dest,
                        )?;
                    }
                    "hardlink" => self
                        .hardlinks
                        .push((dest, entry.link.clone().context("missing hardlink target")?)),
                    _ => bail!("unsupported package inode"),
                }
            }
        }
        let canonical = resolved
            .strip_prefix(self.root)?
            .to_str()
            .context("non-UTF8 package path")?
            .to_owned();
        if entry.kind == "hardlink" {
            let resolved = self.resolver.resolve(Path::new(
                entry.link.as_deref().context("missing hardlink target")?,
            ))?;
            entry.link = Some(
                resolved
                    .strip_prefix(self.root)?
                    .to_str()
                    .context("non-UTF8 hardlink")?
                    .into(),
            );
        }
        manifest.entries.insert(canonical.clone(), entry);
        Ok((canonical, replaced))
    }

    /// Make the hardlink members, each to what its target resolves to now.
    pub fn finish(mut self) -> Result<()> {
        for (dest, link) in std::mem::take(&mut self.hardlinks) {
            let source = self.resolver.resolve(Path::new(&link))?;
            ensure!(
                fs::symlink_metadata(&source)?.is_file(),
                "hardlink target is not a regular file"
            );
            fs::hard_link(source, dest)?;
        }
        Ok(())
    }
}

/// A file capability of an RPM payload path: the path as the package names it
/// (without its leading `/`) and the raw `security.capability` bytes, hex.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Capability {
    pub path: String,
    pub xattr: String,
}

/// Add `capabilities` to the manifest entries of the payload paths they name,
/// as those resolve in `root` now. A capability without a payload entry is an
/// error.
pub fn apply_capabilities(
    root: &Path,
    manifest: &mut Manifest,
    capabilities: &[Capability],
) -> Result<()> {
    for capability in capabilities {
        let path = relative(Path::new(&capability.path))?;
        let resolved = resolve_member(root, &path)?;
        let name = resolved
            .strip_prefix(root)?
            .to_str()
            .context("non-UTF8 RPM path")?;
        if let Some(entry) = manifest.entries.get_mut(name) {
            entry
                .xattrs
                .insert("security.capability".into(), capability.xattr.clone());
        } else {
            bail!("RPM capability has no payload: {name}");
        }
    }
    Ok(())
}

/// The version of the [`Members`] format.
pub const MEMBERS_VERSION: u32 = 1;
const MAX_MEMBERS: u64 = 256 * 1024 * 1024;

/// One archive member as extraction applied it.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Member {
    /// The archive path, relative, as [`relative`] makes it.
    pub path: String,
    /// The metadata from the archive header ([`Extraction::normalize`]d).
    pub entry: Entry,
    /// A file member: where its bytes are in the package's own root (its
    /// canonical path there).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
}

/// One package's extraction into an empty root of its own, recorded so that
/// [`replay`] can apply the same extraction to another root without the
/// archive: every member in archive order and the file capabilities applied
/// after them. `target_extract_rpm(archive, root, members)` writes it beside
/// the package's root.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Members {
    pub version: u32,
    /// The staging mode a directory got when extraction created it as a
    /// parent (the extracting process's umask applied to 0777).
    pub dir_mode: u32,
    pub members: Vec<Member>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<Capability>,
}

pub fn save_members(path: &Path, members: &Members) -> Result<()> {
    let bytes = serde_json::to_vec(members)?;
    ensure!(
        bytes.len() as u64 <= MAX_MEMBERS,
        "member record exceeds bound"
    );
    fs::write(path, bytes)?;
    Ok(())
}

pub fn load_members(path: &Path) -> Result<Members> {
    ensure!(
        fs::symlink_metadata(path)?.is_file(),
        "member record must be a regular file"
    );
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_MEMBERS + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_MEMBERS,
        "member record exceeds bound"
    );
    let members: Members = serde_json::from_slice(&bytes)?;
    ensure!(
        members.version == MEMBERS_VERSION,
        "unsupported member record version"
    );
    ensure!(members.dir_mode <= 0o7777, "invalid member directory mode");
    Ok(members)
}

/// Where [`replay`] put one non-directory member.
#[derive(Clone, Debug)]
pub struct Placed {
    /// Its canonical path in the root.
    pub path: String,
    /// Its metadata as the manifest records it (before capabilities).
    pub entry: Entry,
    /// A file: the package-root file its bytes came from.
    pub source: Option<PathBuf>,
    /// Whether it replaced a non-directory already there.
    pub replaced: bool,
}

/// Apply a package to `root` as extracting its archive into `root` would: the
/// recorded members in archive order through [`Extraction`] (with the
/// package's own directory mode for created parents), its hardlinks, then its
/// file capabilities, all resolved against `root` as it is at that point.
/// Each file's bytes come from `package_root` (its record's `data`): a
/// hardlink to that file when `link` is set and its staging mode is the one
/// extraction gives it, else a copy with that mode. `manifest` is `root`'s,
/// updated in memory; the caller saves it. Returns the non-directory members
/// in order.
pub fn replay(
    package_root: &Path,
    members: &Members,
    root: &Path,
    manifest: &mut Manifest,
    link: bool,
) -> Result<Vec<Placed>> {
    let mut extraction = Extraction::new(root).with_dir_mode(members.dir_mode);
    let mut placed = Vec::new();
    for member in &members.members {
        let rel = relative(Path::new(&member.path))?;
        ensure!(
            rel == Path::new(&member.path) && !member.path.is_empty(),
            "noncanonical package member: {}",
            member.path
        );
        ensure!(
            member.path != MANIFEST,
            "package uses reserved metadata path"
        );
        let mut entry = member.entry.clone();
        Extraction::normalize(&mut entry)?;
        let source = match entry.kind.as_str() {
            "file" => {
                let data = member
                    .data
                    .as_deref()
                    .with_context(|| format!("file member without data: {}", member.path))?;
                let source = package_root.join(relative(Path::new(data))?);
                ensure!(
                    fs::symlink_metadata(&source).is_ok_and(|m| m.is_file()),
                    "package tree lacks the file {data}"
                );
                Some(source)
            }
            _ => None,
        };
        let recorded = entry.clone();
        let (path, replaced) = extraction.member(manifest, &rel, entry, true, |dest, mode| {
            place_file(source.as_deref().expect("file source"), dest, mode, link)
        })?;
        if recorded.kind != "dir" {
            placed.push(Placed {
                entry: manifest.entries.get(&path).cloned().unwrap_or(recorded),
                path,
                source,
                replaced,
            });
        }
    }
    extraction.finish()?;
    apply_capabilities(root, manifest, &members.capabilities)?;
    Ok(placed)
}

/// `source`'s bytes at `dest` with the staging mode `mode`: a hardlink when
/// allowed and the modes agree (never across filesystems), else a copy.
fn place_file(source: &Path, dest: &Path, mode: u32, link: bool) -> Result<()> {
    if link && fs::symlink_metadata(source)?.mode() & 0o7777 == mode {
        match fs::hard_link(source, dest) {
            Ok(()) => return Ok(()),
            Err(e) if matches!(e.raw_os_error(), Some(libc::EXDEV | libc::EMLINK)) => {}
            Err(e) => return Err(e).with_context(|| format!("linking {}", dest.display())),
        }
    }
    fs::copy(source, dest).with_context(|| format!("copying {}", source.display()))?;
    fs::set_permissions(dest, fs::Permissions::from_mode(mode))?;
    Ok(())
}

/// Write the staging tree under `root` as a tar stream [`unpack_tree`] turns
/// back into the same tree: every entry below `root` in name order with its
/// kind, staging mode (all 12 bits), modification time and link target; a
/// file whose inode an earlier entry has, as a hardlink to that entry; the
/// target metadata manifest as the plain file it is. `root` itself and
/// ownership are not recorded. With `consume`, each entry is removed once it
/// is written, and `root` at the end, so the tree and its archive never take
/// the room of two trees.
pub fn write_tree(root: &Path, output: impl Write, consume: bool) -> Result<()> {
    let mut writer = tar::Builder::new(output);
    writer.follow_symlinks(false);
    let mut inodes = HashMap::<(u64, u64), String>::new();
    let mut dirs = Vec::new();
    for item in walkdir::WalkDir::new(root)
        .follow_links(false)
        .min_depth(1)
        .sort_by_file_name()
    {
        let item = item?;
        let name = item
            .path()
            .strip_prefix(root)?
            .to_str()
            .context("non-UTF8 tree path")?
            .to_owned();
        let md = fs::symlink_metadata(item.path())?;
        let mut header = tar::Header::new_gnu();
        header.set_mode(md.mode() & 0o7777);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(md.mtime().max(0) as u64);
        if md.is_dir() {
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            writer.append_data(&mut header, &name, std::io::empty())?;
            if consume {
                // Its entries are removed next; its mode is in the archive.
                if md.mode() & 0o700 != 0o700 {
                    fs::set_permissions(
                        item.path(),
                        fs::Permissions::from_mode(md.mode() | 0o700),
                    )?;
                }
                dirs.push(item.path().to_path_buf());
            }
            continue;
        } else if md.file_type().is_symlink() {
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            writer.append_link(&mut header, &name, fs::read_link(item.path())?)?;
        } else if md.is_file() {
            if let Some(first) = inodes.get(&(md.dev(), md.ino())) {
                header.set_entry_type(tar::EntryType::Link);
                header.set_size(0);
                writer.append_link(&mut header, &name, first)?;
            } else {
                // A file its owner cannot read (a setuid helper with mode 4111,
                // say) is readable once its mode is in the header; only a tree
                // that is consumed is changed so.
                if consume && md.mode() & 0o400 == 0 {
                    fs::set_permissions(
                        item.path(),
                        fs::Permissions::from_mode(md.mode() | 0o400),
                    )?;
                }
                let mut file = File::open(item.path())
                    .with_context(|| format!("reading {}", item.path().display()))?;
                header.set_entry_type(tar::EntryType::Regular);
                header.set_size(file.metadata()?.len());
                writer.append_data(&mut header, &name, &mut file)?;
                inodes.insert((md.dev(), md.ino()), name);
            }
        } else {
            bail!("unsupported tree inode: {}", item.path().display());
        }
        if consume {
            fs::remove_file(item.path())?;
        }
    }
    writer.into_inner()?.flush()?;
    if consume {
        for dir in dirs.iter().rev() {
            fs::remove_dir(dir)?;
        }
        fs::remove_dir(root)?;
    }
    Ok(())
}

/// Reads through an inner reader, counting the bytes.
struct Counted<'c, R> {
    inner: R,
    count: &'c std::cell::Cell<u64>,
}

impl<R: Read> Read for Counted<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count.set(self.count.get() + n as u64);
        Ok(n)
    }
}

/// Make the tree [`write_tree`] wrote under `root`, which must be an empty
/// directory: the same paths, kinds, staging modes, modification times, link
/// targets, hardlinks and target metadata manifest. `root`'s own mode is left
/// as it is. Every member's parent must be a directory an earlier member made,
/// so nothing is written through a link, and every name appears once.
/// `progress` gets the bytes read so far.
pub fn unpack_tree(input: impl Read, root: &Path, progress: &mut dyn FnMut(u64)) -> Result<()> {
    ensure!(
        fs::symlink_metadata(root).is_ok_and(|m| m.is_dir()),
        "tree root is not a directory: {}",
        root.display()
    );
    ensure!(
        fs::read_dir(root)?.next().is_none(),
        "tree root is not empty: {}",
        root.display()
    );
    extract_tree(input, root, progress)?;
    // The manifest the tree carried must be one Recipe reads.
    load(root)?;
    Ok(())
}

fn tree_time(seconds: u64) -> std::time::SystemTime {
    std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TreeKind {
    Dir,
    File,
    Symlink,
}

/// One member of a [`write_tree`] archive, checked by [`TreeCheck`].
struct TreeMember {
    rel: PathBuf,
    kind: tar::EntryType,
    mode: u32,
    mtime: u64,
    /// A hardlink's root-relative target, or a symlink's target as written.
    link: Option<PathBuf>,
}

/// What [`unpack_tree`] requires of its members, whichever way it applies
/// them: a name below the root, once; a parent an earlier directory member
/// made; a hardlink target an earlier file member made.
struct TreeCheck {
    kinds: HashMap<PathBuf, TreeKind>,
}

impl TreeCheck {
    fn new() -> Self {
        Self {
            kinds: HashMap::from([(PathBuf::new(), TreeKind::Dir)]),
        }
    }

    fn admit<R: Read>(&mut self, entry: &tar::Entry<'_, R>) -> Result<TreeMember> {
        let rel = relative(&entry.path()?)?;
        ensure!(!rel.as_os_str().is_empty(), "tree member names the root");
        let parent = rel.parent().unwrap_or(Path::new(""));
        ensure!(
            self.kinds.get(parent) == Some(&TreeKind::Dir),
            "tree member before its directory: {}",
            rel.display()
        );
        ensure!(
            !self.kinds.contains_key(&rel),
            "tree member appears twice: {}",
            rel.display()
        );
        let header = entry.header();
        let kind = header.entry_type();
        let (tree_kind, link) = match kind {
            tar::EntryType::Directory => (TreeKind::Dir, None),
            tar::EntryType::Regular => (TreeKind::File, None),
            tar::EntryType::Link => {
                let target = relative(&entry.link_name()?.context("hardlink without target")?)?;
                ensure!(
                    self.kinds.get(&target) == Some(&TreeKind::File),
                    "tree hardlink before its file: {}",
                    rel.display()
                );
                (TreeKind::File, Some(target))
            }
            tar::EntryType::Symlink => (
                TreeKind::Symlink,
                Some(
                    entry
                        .link_name()?
                        .context("symlink without target")?
                        .into_owned(),
                ),
            ),
            other => bail!("unsupported tree member {:?}: {}", other, rel.display()),
        };
        let member = TreeMember {
            rel,
            kind,
            mode: header.mode()? & 0o7777,
            mtime: header.mtime()?,
            link,
        };
        self.kinds.insert(member.rel.clone(), tree_kind);
        Ok(member)
    }
}

/// Give the symbolic link `dest` the modification time `mtime`, not following it.
fn set_link_time(dest: &Path, mtime: u64) -> Result<()> {
    let path = std::ffi::CString::new(dest.as_os_str().as_encoded_bytes())?;
    let times = [
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
        libc::timespec {
            tv_sec: mtime.try_into().context("invalid symlink time")?,
            tv_nsec: 0,
        },
    ];
    // SAFETY: the path is NUL-terminated and `times` has two entries.
    if unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            path.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("setting the time of {}", dest.display()));
    }
    Ok(())
}

/// [`unpack_tree`] member by member.
fn extract_tree(input: impl Read, root: &Path, progress: &mut dyn FnMut(u64)) -> Result<()> {
    let count = std::cell::Cell::new(0);
    let mut archive = tar::Archive::new(Counted {
        inner: input,
        count: &count,
    });
    let mut check = TreeCheck::new();
    let mut modes = Vec::<(PathBuf, u32, u64)>::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let member = check.admit(&entry)?;
        let dest = root.join(&member.rel);
        let (mode, mtime) = (member.mode, member.mtime);
        match member.kind {
            tar::EntryType::Directory => {
                fs::create_dir(&dest)?;
                fs::set_permissions(&dest, fs::Permissions::from_mode(0o700))?;
                modes.push((dest, mode, mtime));
            }
            tar::EntryType::Regular => {
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&dest)?;
                std::io::copy(&mut entry, &mut file)?;
                file.set_permissions(fs::Permissions::from_mode(mode))?;
                file.set_modified(tree_time(mtime))?;
            }
            tar::EntryType::Link => {
                let target = member.link.as_deref().expect("checked hardlink");
                fs::hard_link(root.join(target), &dest)?;
            }
            _ => {
                let target = member.link.as_deref().expect("checked symlink");
                std::os::unix::fs::symlink(target, &dest)?;
                set_link_time(&dest, mtime)?;
            }
        }
        progress(count.get());
    }
    // Directory times and modes after every child is in place.
    for (dest, mode, mtime) in modes.iter().rev() {
        File::open(dest)?.set_modified(tree_time(*mtime))?;
        fs::set_permissions(dest, fs::Permissions::from_mode(*mode))?;
    }
    progress(count.get());
    Ok(())
}
