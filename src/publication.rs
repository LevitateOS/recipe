//! Validate a completed domain archive and publish only its named outputs.
use std::collections::{BTreeMap, HashSet};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// Set by a system change for the producer it starts: its published outputs
/// are consumed and deleted at once, so publication does not flush them.
pub const EPHEMERAL_ENV: &str = "RECIPE_EPHEMERAL_OUTPUTS";

struct Staging(tempfile::TempDir);
impl Drop for Staging {
    fn drop(&mut self) {
        crate::fsx::make_removable(self.0.path());
    }
}

/// The outputs a worker named (each declared name to its engine-placed
/// domain path), as relative export paths, checked.
fn selected_outputs(
    outputs: &BTreeMap<String, String>,
) -> Result<Option<BTreeMap<String, String>>> {
    if outputs.is_empty() {
        return Ok(None);
    }
    if outputs.len() > 64 {
        bail!("too many named outputs");
    }
    let mut selected = BTreeMap::new();
    for (name, path) in outputs {
        if !crate::domain::valid_name(name) {
            bail!("invalid output name {name:?}");
        }
        let relative = path
            .strip_prefix('/')
            .context("output path must be absolute")?;
        crate::domain::validate_export_path(relative)?;
        selected.insert(name.clone(), relative.to_owned());
    }
    Ok(Some(selected))
}

/// Whether [`prepare_tree`] can publish `outputs` from the run directory
/// `run_root`: one filesystem with the exports, none inside another.
pub(crate) fn can_move(
    run_root: &Path,
    outputs: &BTreeMap<String, String>,
    state_dir: Option<&Path>,
) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(Some(selected)) = selected_outputs(outputs) else {
        return false;
    };
    let Ok(state) = crate::retained::state_root(state_dir) else {
        return false;
    };
    if fs::create_dir_all(&state).is_err() {
        return false;
    }
    let (Ok(run), Ok(exports)) = (fs::metadata(run_root), fs::metadata(&state)) else {
        return false;
    };
    run.dev() == exports.dev() && movable(&selected)
}

fn movable(selected: &BTreeMap<String, String>) -> bool {
    selected.iter().all(|(a, ra)| {
        selected
            .iter()
            .all(|(b, rb)| a == b || !(ra == rb || rb.starts_with(&format!("{ra}/"))))
    })
}

/// Publish a finished host run's named outputs by moving them out of the
/// run's directory (`run_root`, which is discarded after the run) instead of
/// archiving and unpacking them: the same checks as [`prepare`] (output kinds,
/// path names, entry kinds, link targets, storage bounds), with no copy.
/// None when there are no outputs; the caller checks [`can_move`] first.
pub(crate) fn prepare_tree(
    run_root: &Path,
    outputs: &BTreeMap<String, String>,
    options: &crate::ExecutionOptions,
    state_dir: Option<&Path>,
    needs: &crate::needs::Needs,
    complete: bool,
) -> Result<Option<Publication>> {
    use std::os::unix::fs::MetadataExt;
    needs.validate_output_names(outputs, complete)?;
    let Some(selected) = selected_outputs(outputs)? else {
        return Ok(None);
    };
    anyhow::ensure!(
        movable(&selected),
        "outputs inside one another cannot be moved; archive them"
    );
    let state = crate::retained::state_root(state_dir)?;
    fs::create_dir_all(&state).context("cannot create recipe state directory")?;
    let base = state.join("exports");
    crate::fsx::private_dir(&base, false)?;
    let base = base.canonicalize()?;
    hold(&base)?;
    let device = fs::metadata(&base)?.dev();
    let max_bytes = options.storage_byte_bound();
    let max_entries = options.storage_max_objects as usize;
    let mut bytes = 0u64;
    let mut entries = 0usize;
    let root_user = unsafe { libc::geteuid() } == 0;
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    for (name, relative) in &selected {
        // The walk below goes by path: no directory on the way to an output
        // may be a link, or the output would be read from where it points.
        let mut source = run_root.to_path_buf();
        let mut parts = Path::new(relative).components().peekable();
        while let Some(part) = parts.next() {
            source.push(part);
            if parts.peek().is_some() {
                anyhow::ensure!(
                    fs::symlink_metadata(&source).is_ok_and(|m| m.file_type().is_dir()),
                    "a declared output is not under a plain directory: {relative}"
                );
            }
        }
        let metadata = fs::symlink_metadata(&source)
            .with_context(|| format!("a declared output is absent: {relative}"))?;
        anyhow::ensure!(
            metadata.dev() == device,
            "{relative} is on another filesystem than the published outputs"
        );
        let expected = needs.outputs[name];
        anyhow::ensure!(
            match expected {
                crate::needs::PathKind::File => metadata.is_file(),
                crate::needs::PathKind::Directory => metadata.is_dir(),
            },
            "NEEDS.outputs.{name} requires {} in completed export",
            expected.as_str()
        );
        for item in walkdir::WalkDir::new(&source).follow_links(false) {
            let item = item?;
            entries += 1;
            if entries > max_entries {
                bail!(
                    "the outputs hold more than NEEDS.storage_max_objects = {max_entries} entries"
                );
            }
            let member = item
                .path()
                .strip_prefix(run_root)?
                .to_str()
                .context("export path is not UTF-8")?;
            crate::domain::validate_export_path(member)?;
            let kind = item.file_type();
            let md = item.metadata()?;
            if kind.is_symlink() {
                let target = fs::read_link(item.path())?;
                let bytes = target.as_os_str().as_bytes();
                if bytes.is_empty() || bytes.len() > 255 || bytes.contains(&0) {
                    bail!("invalid export link target");
                }
            } else if kind.is_file() {
                bytes = bytes
                    .checked_add(md.len())
                    .context("export size overflow")?;
                if bytes > max_bytes {
                    bail!("invalid export size");
                }
            } else if !kind.is_dir() {
                bail!("unsupported export entry kind at {member}");
            }
            anyhow::ensure!(
                md.dev() == device,
                "{member} is on another filesystem than the published outputs"
            );
            // A root run's files belong to its transient uid: published
            // files belong to the coordinator, as unpacked ones do.
            if root_user {
                std::os::unix::fs::lchown(item.path(), Some(uid), Some(gid))?;
            }
            // Published permissions are the permission bits only.
            if !kind.is_symlink() && md.mode() & 0o7000 != 0 {
                fs::set_permissions(item.path(), fs::Permissions::from_mode(md.mode() & 0o777))?;
            }
        }
    }
    let staging = Staging(
        tempfile::Builder::new()
            .prefix(".pending-")
            .tempdir_in(&base)?,
    );
    for (name, relative) in &selected {
        fs::rename(run_root.join(relative), staging.0.path().join(name))
            .with_context(|| format!("cannot move the output {relative} into publication"))?;
    }
    // As for an unpacked archive, everything staged reaches the disk before
    // `publish` renames it into place, except for a system change's producer
    // (`EPHEMERAL_ENV`), whose root write is flushed instead.
    if std::env::var_os(EPHEMERAL_ENV).is_none() {
        let mut files = Vec::new();
        let mut directories = Vec::new();
        for item in walkdir::WalkDir::new(staging.0.path())
            .follow_links(false)
            .contents_first(true)
        {
            let item = item?;
            if item.file_type().is_file() {
                files.push(item.into_path());
            } else if item.file_type().is_dir() {
                directories.push(item.into_path());
            }
        }
        crate::fsx::sync_files(
            &files
                .iter()
                .map(|path| (path.as_path(), None))
                .collect::<Vec<_>>(),
        )?;
        crate::fsx::sync_new_directories(
            &directories
                .iter()
                .map(|path| (path.as_path(), None))
                .collect::<Vec<_>>(),
        )?;
    }
    Ok(Some(Publication {
        base,
        staging,
        selected,
    }))
}

pub(crate) fn prepare(
    archive: &Path,
    outputs: &BTreeMap<String, String>,
    options: &crate::ExecutionOptions,
    state_dir: Option<&Path>,
    needs: &crate::needs::Needs,
    complete: bool,
) -> Result<Option<Publication>> {
    needs.validate_output_names(outputs, complete)?;
    let max_bytes = options.storage_byte_bound();
    let max_entries = options.storage_max_objects as usize;
    let Some(selected) = selected_outputs(outputs)? else {
        return Ok(None);
    };
    let file = crate::fsx::open_regular(archive).context("cannot open completed Ginux export")?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > options.archive_bound() {
        bail!("invalid or oversized Ginux export");
    }
    let state = crate::retained::state_root(state_dir)?;
    fs::create_dir_all(&state).context("cannot create recipe state directory")?;
    let base = state.join("exports");
    crate::fsx::private_dir(&base, false)?;
    let base = base.canonicalize()?;
    hold(&base)?;
    let staging = Staging(
        tempfile::Builder::new()
            .prefix(".pending-")
            .tempdir_in(&base)?,
    );
    let mut seen = BTreeMap::<String, tar::EntryType>::new();
    let mut found = HashSet::new();
    let mut directories = BTreeMap::new();
    let mut bytes = 0u64;
    let mut archive = tar::Archive::new(file);
    let mut long_name = None;
    let mut long_link = None;
    let mut links = BTreeMap::new();
    // Payloads are private snapshot inodes. Keeping all prior regular payloads
    // permits a selected alias to reference an unselected earlier name without
    // copying data or following arbitrary archive paths.
    let payloads = staging.0.path().join(".payloads");
    fs::create_dir(&payloads)?;
    let mut regulars = BTreeMap::<String, (PathBuf, u32, u64)>::new();
    // Selected payload inodes and their published modes, applied when they
    // are synced (see below).
    let mut synced_payloads = HashSet::new();
    let mut selected_payloads = Vec::new();
    for (raw_count, entry) in archive.entries()?.raw(true).enumerate() {
        if raw_count >= max_entries * 3 {
            bail!("excessive export headers");
        }
        let mut entry = entry?;
        if entry.header().entry_type().is_gnu_longname()
            || entry.header().entry_type().is_gnu_longlink()
        {
            let pending = if entry.header().entry_type().is_gnu_longname() {
                &mut long_name
            } else {
                &mut long_link
            };
            if pending.is_some() || !(2..=(crate::domain::MAX_EXPORT_PATH as u64 + 1)).contains(&entry.size()) {
                bail!("invalid long export name");
            }
            let mut name = vec![0; entry.size() as usize];
            entry.read_exact(&mut name)?;
            if name.pop() != Some(0) || name.contains(&0) {
                bail!("unterminated long export name");
            }
            *pending = Some(name);
            continue;
        }
        let path = String::from_utf8(
            long_name
                .take()
                .unwrap_or_else(|| entry.path_bytes().into_owned()),
        )
        .context("export path is not UTF-8")?;
        let path = path.strip_suffix('/').unwrap_or(&path);
        crate::domain::validate_export_path(path)?;
        let kind = entry.header().entry_type();
        if !kind.is_file() && !kind.is_dir() && !kind.is_symlink() && !kind.is_hard_link() {
            bail!("unsupported export entry kind at {path}");
        }
        if seen.len() >= max_entries {
            bail!(
                "the export holds more than NEEDS.storage_max_objects = {max_entries} entries \
                 (the whole archive taken out of the run counts, /work and /out)"
            );
        }
        if seen.contains_key(path) {
            bail!("duplicate export entry: {path}");
        }
        // Reject both orders of a non-directory parent/child conflict, including
        // unselected entries. Symlinks are never traversed during publication.
        let mut parent = Path::new(path).parent();
        while let Some(path) = parent {
            if let Some(parent_kind) = seen.get(path.to_str().context("invalid export parent")?)
                && *parent_kind != tar::EntryType::Directory
            {
                bail!("export traverses a non-directory parent");
            }
            parent = path.parent();
        }
        if !kind.is_dir()
            && seen
                .range(format!("{path}/")..)
                .next()
                .is_some_and(|(name, _)| name.starts_with(&format!("{path}/")))
        {
            bail!("export replaces a parent directory");
        }
        seen.insert(path.to_owned(), kind);
        if long_link.is_some() && !kind.is_symlink() && !kind.is_hard_link() {
            bail!("link target on non-link entry");
        }
        let target = if kind.is_symlink() || kind.is_hard_link() {
            let bytes = long_link
                .take()
                .or_else(|| entry.link_name_bytes().map(|name| name.into_owned()))
                .context("export link has no target")?;
            if bytes.is_empty() || bytes.len() > crate::domain::MAX_EXPORT_PATH || bytes.contains(&0) {
                bail!("invalid export link target");
            }
            Some(PathBuf::from(std::ffi::OsStr::from_bytes(&bytes)))
        } else {
            None
        };
        let size = entry.size();
        bytes = bytes.checked_add(size).context("export size overflow")?;
        if bytes > max_bytes || (!kind.is_file() && size != 0) {
            bail!("invalid export size");
        }
        let mode = entry.header().mode()? & 0o777;
        let mtime = entry.header().mtime()?;
        let modified = std::time::UNIX_EPOCH
            .checked_add(std::time::Duration::from_secs(mtime))
            .context("invalid export timestamp")?;
        let payload = if kind.is_file() {
            let payload = payloads.join(regulars.len().to_string());
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&payload)?;
            // Creation mode is filtered by the coordinator's umask. A later
            // selected hardlink must be able to reopen this private payload.
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            if std::io::copy(&mut entry, &mut file)? != size {
                bail!("truncated export entry");
            }
            file.set_modified(modified)?;
            regulars.insert(path.to_owned(), (payload.clone(), mode, mtime));
            Some(payload)
        } else if kind.is_hard_link() {
            let target = target
                .as_ref()
                .unwrap()
                .to_str()
                .context("hardlink target must be UTF-8")?;
            crate::domain::validate_export_path(target)?;
            let (payload, prior_mode, prior_mtime) = regulars
                .get(target)
                .context("hardlink target must be a prior regular file")?
                .clone();
            if mode != prior_mode || mtime != prior_mtime {
                bail!("hardlink metadata disagrees");
            }
            regulars.insert(path.to_owned(), (payload.clone(), mode, mtime));
            Some(payload)
        } else {
            None
        };
        for (name, root) in &selected {
            let suffix = if path == root {
                if kind.is_symlink() {
                    bail!("a named output must be a regular file or directory");
                }
                let expected = needs.outputs[name];
                anyhow::ensure!(
                    match expected {
                        crate::needs::PathKind::File => kind.is_file() || kind.is_hard_link(),
                        crate::needs::PathKind::Directory => kind.is_dir(),
                    },
                    "NEEDS.outputs.{name} requires {} in completed export",
                    expected.as_str()
                );
                found.insert(name.clone());
                Some("")
            } else {
                path.strip_prefix(root)
                    .and_then(|rest| rest.strip_prefix('/'))
            };
            let Some(suffix) = suffix else {
                continue;
            };
            let destination = staging.0.path().join(name);
            let destination = if suffix.is_empty() {
                destination
            } else {
                destination.join(suffix)
            };
            if kind.is_symlink() {
                links.insert(destination, (target.as_ref().unwrap().clone(), mtime));
            } else if kind.is_dir() {
                fs::create_dir_all(&destination)?;
                directories.insert(destination, (mode, modified));
            } else {
                fs::create_dir_all(destination.parent().context("missing output parent")?)?;
                let payload = payload.as_ref().unwrap();
                if synced_payloads.insert(payload.clone()) {
                    // Unselected payloads are discarded. Keep them private and
                    // readable until they are synced, then give each selected
                    // inode its mode once, including aliases of an earlier
                    // unselected file (an alias's mode equals its target's).
                    selected_payloads.push((payload.clone(), mode));
                }
                fs::hard_link(payload, destination)?;
            }
        }
    }
    // Only the selected bytes are made durable, in batches, while their
    // payload names still exist; unselected payloads are removed unsynced.
    // A system change's producer publishes outputs that are written into a
    // root and deleted in the same command (`EPHEMERAL_ENV`); the root write
    // is flushed before its receipt, so these need no flush of their own.
    let durable = std::env::var_os(EPHEMERAL_ENV).is_none();
    if durable {
        crate::fsx::sync_files(
            &selected_payloads
                .iter()
                .map(|(payload, mode)| (payload.as_path(), Some(*mode)))
                .collect::<Vec<_>>(),
        )?;
    } else {
        for (payload, mode) in &selected_payloads {
            fs::set_permissions(payload, fs::Permissions::from_mode(*mode))?;
        }
    }
    fs::remove_dir_all(&payloads)?;
    if long_name.is_some() || long_link.is_some() {
        bail!("long export name without an entry");
    }
    if found.len() != selected.len() {
        bail!("a declared output is absent from the completed domain export");
    }
    // Materialize links only after regular bytes. Preflight every parent before
    // creating any link, so even conflicting archive entries cannot redirect an
    // extraction, cleanup, or permission operation outside private staging.
    for destination in links.keys() {
        fs::create_dir_all(destination.parent().context("missing link parent")?)?;
        if fs::symlink_metadata(destination).is_ok() {
            bail!("export symlink conflicts with a file or parent directory");
        }
    }
    for (destination, (target, mtime)) in &links {
        std::os::unix::fs::symlink(target, destination)?;
        let path = CString::new(destination.as_os_str().as_bytes())?;
        let times = [
            libc::timespec {
                tv_sec: 0,
                tv_nsec: libc::UTIME_OMIT,
            },
            libc::timespec {
                tv_sec: (*mtime).try_into().context("invalid symlink timestamp")?,
                tv_nsec: 0,
            },
        ];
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
                .context("cannot preserve symlink timestamp");
        }
    }
    // Apply directory modes after all children and links have been created,
    // children first, and make every staged directory durable (with the
    // selected files above, everything staged reaches the disk before
    // `publish` renames it into place). Only this tree is flushed: a `syncfs`
    // also waited for every other writer's dirty data on the filesystem, and
    // an fsync per path (91,199 files and 9,707 directories in a desktop
    // tree) one journal commit each; batches commit once per chunk.
    let staged = walkdir::WalkDir::new(staging.0.path())
        .follow_links(false)
        .contents_first(true)
        .into_iter()
        .filter(|entry| {
            entry
                .as_ref()
                .map_or(true, |entry| entry.file_type().is_dir())
        })
        .map(|entry| entry.map(walkdir::DirEntry::into_path))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if durable {
        crate::fsx::sync_new_directories(
            &staged
                .iter()
                .map(|path| (path.as_path(), directories.get(path).copied()))
                .collect::<Vec<_>>(),
        )?;
    } else {
        for path in &staged {
            if let Some((mode, modified)) = directories.get(path) {
                let directory = File::open(path)?;
                directory.set_modified(*modified)?;
                directory.set_permissions(fs::Permissions::from_mode(*mode))?;
            }
        }
    }
    Ok(Some(Publication {
        base,
        staging,
        selected,
    }))
}

pub(crate) struct Publication {
    base: PathBuf,
    staging: Staging,
    selected: BTreeMap<String, String>,
}
impl Publication {
    /// Move the staged outputs into place; returns each output's host path.
    pub(crate) fn publish(self, invocation: &str) -> Result<BTreeMap<String, String>> {
        let Self {
            base,
            staging,
            selected,
        } = self;
        let destination = base.join(invocation);
        let from = CString::new(staging.0.path().as_os_str().as_bytes())?;
        let to = CString::new(destination.as_os_str().as_bytes())?;
        // Never replace artifacts from another invocation, even under a collision.
        if unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error()).context("cannot publish output directory");
        }
        if std::env::var_os(EPHEMERAL_ENV).is_none() {
            File::open(&base)?.sync_all()?;
        }
        let mut outputs = BTreeMap::new();
        for name in selected.keys() {
            outputs.insert(
                name.clone(),
                destination
                    .join(name)
                    .to_str()
                    .context("output destination is not UTF-8")?
                    .to_owned(),
            );
        }
        Ok(outputs)
    }
}

/// The bytes of the files under `path`, each inode once (a walk that never
/// follows links). Unreadable entries count as nothing.
pub(crate) fn tree_bytes(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let mut seen = HashSet::new();
    walkdir::WalkDir::new(path)
        .follow_links(false)
        .into_iter()
        .filter_map(|entry| entry.ok()?.metadata().ok())
        .filter(|metadata| metadata.is_file() && seen.insert((metadata.dev(), metadata.ino())))
        .map(|metadata| metadata.len())
        .sum()
}

/// The lock that tells publications in use from orphans: every process that
/// publishes (or consumes publications, `crate::state::hold_publications`)
/// holds `exports.lock` (beside `exports`, which holds only publications)
/// shared until it exits; [`remove_orphans`] takes it exclusively, so it
/// never deletes what a running invocation made or still reads.
fn hold_lock(base: &Path) -> PathBuf {
    base.with_file_name("exports.lock")
}

static HELD: std::sync::Mutex<Vec<(PathBuf, File)>> = std::sync::Mutex::new(Vec::new());

/// Hold the publications under `base` (an `exports` directory) for the rest
/// of this process.
pub(crate) fn hold(base: &Path) -> Result<()> {
    let mut held = HELD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if held.iter().any(|(path, _)| path == base) {
        return Ok(());
    }
    let lock = crate::fsx::open_lease(&hold_lock(base), true)?;
    lock.lock_shared()
        .context("cannot hold the published outputs")?;
    held.push((base.to_path_buf(), lock));
    Ok(())
}

/// Whether this process holds the publications under `base` already.
pub(crate) fn held(base: &Path) -> bool {
    let held = HELD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    base.canonicalize()
        .is_ok_and(|base| held.iter().any(|(path, _)| *path == base))
}

/// The publications left in the state root `root` (`exports/<invocation>`,
/// and `.pending-…` staging a crash left behind), each with the name of the
/// recipe that made it (from the invocation's diagnostics while they are
/// kept, else the directory's name) and its bytes. Nothing removes them by
/// itself: an install moves or deletes what it publishes, a system change
/// deletes what it wrote, and a producer's caller takes its outputs; what is
/// left is an orphan of an interrupted or finished run, which `recipe
/// cleanup` deletes ([`remove_orphans`]).
pub(crate) fn published(root: &Path) -> Vec<(String, u64)> {
    let Ok(entries) = fs::read_dir(root.join("exports")) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        found.push((made_by(root, &name), tree_bytes(&entry.path())));
    }
    found
}

/// The recipe of the publication `name`: what the invocation's diagnostics
/// say, else the name its invocation id (`<recipe>-<millis>-<pid>`) starts
/// with, else (staging) the directory's name.
fn made_by(root: &Path, name: &str) -> String {
    let number = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    crate::invocation_log::recipe_of(root, name).unwrap_or_else(|| {
        let mut parts = name.rsplitn(3, '-');
        match (parts.next(), parts.next(), parts.next()) {
            (Some(pid), Some(millis), Some(recipe)) if number(pid) && number(millis) => {
                recipe.to_owned()
            }
            _ => name.to_owned(),
        }
    })
}

/// `recipe cleanup`: delete every publication of the state root `root` no
/// running invocation holds, or with `only` those of that recipe. When any
/// process holds them (a run in progress), nothing is deleted and that is
/// reported. Returns the bytes freed.
pub(crate) fn remove_orphans(root: &Path, only: Option<&str>) -> u64 {
    use fs2::FileExt;
    let base = root.join("exports");
    if !base.is_dir() {
        return 0;
    }
    let lock = match crate::fsx::open_lease(&hold_lock(&base), true) {
        Ok(lock) => lock,
        Err(error) => {
            crate::diagnostics::diag!(
                "recipe: warning: cannot check the published outputs: {error:#}"
            );
            return 0;
        }
    };
    if lock.try_lock_exclusive().is_err() {
        crate::diagnostics::diag!(
            "recipe: published outputs in {} are in use by a run; left for later",
            base.display()
        );
        return 0;
    }
    let mut freed = 0;
    for entry in fs::read_dir(&base).into_iter().flatten().flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let name = entry.file_name();
        if only.is_some_and(|only| made_by(root, &name.to_string_lossy()) != only) {
            continue;
        }
        let path = entry.path();
        let bytes = tree_bytes(&path);
        crate::fsx::make_removable(&path);
        match fs::remove_dir_all(&path) {
            Ok(()) => freed += bytes,
            Err(error) => crate::diagnostics::diag!(
                "recipe: warning: cannot delete the publication {}: {error}",
                path.display()
            ),
        }
    }
    freed
}

/// [`discard`] each of `results` (runs' `outputs`), unless a process holds
/// the publications of the state root (a run in progress, or a reader that
/// holds them, [`hold`], this process included): then nothing is deleted and
/// this returns false, so the caller tries again later.
pub(crate) fn discard_unheld(
    state_dir: Option<&Path>,
    results: &[&serde_json::Value],
) -> Result<bool> {
    use fs2::FileExt;
    let base = crate::retained::state_root(state_dir)?.join("exports");
    if !base.is_dir() {
        return Ok(true);
    }
    let lock = crate::fsx::open_lease(&hold_lock(&base), true)?;
    if lock.try_lock_exclusive().is_err() {
        return Ok(false);
    }
    for outputs in results {
        discard(state_dir, outputs);
    }
    Ok(true)
}

/// Delete the publications that hold `outputs` (output name to published
/// path, as a run's result names them): each output's parent directory, when
/// it is a publication directly in the state root's `exports`. Used once
/// their consumer no longer needs them: a dependency's outputs after the run
/// they were staged for, a package's after it moved into the package store.
/// Failing to delete one is reported, never fatal.
pub(crate) fn discard(state_dir: Option<&Path>, outputs: &serde_json::Value) {
    let Ok(exports) = crate::retained::state_root(state_dir)
        .and_then(|root| Ok(root.join("exports").canonicalize()?))
    else {
        return;
    };
    let mut done = HashSet::new();
    for path in outputs
        .as_object()
        .into_iter()
        .flat_map(|outputs| outputs.values())
        .filter_map(|value| value.as_str())
    {
        let Some(publication) = Path::new(path).parent() else {
            continue;
        };
        if publication.parent() != Some(exports.as_path())
            || !done.insert(publication.to_path_buf())
            || !fs::symlink_metadata(publication).is_ok_and(|metadata| metadata.is_dir())
        {
            continue;
        }
        crate::fsx::make_removable(publication);
        if let Err(error) = fs::remove_dir_all(publication) {
            crate::diagnostics::diag!(
                "recipe: warning: cannot delete the publication {}: {error}",
                publication.display()
            );
        }
    }
}
