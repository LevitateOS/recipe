//! `recipe --system check-libraries`: the installed programs that need a library the root no
//! longer has.
//!
//! An OS release replaces the root's base as a whole (`apply-release`). A program installed on
//! top of it was linked against the libraries of the base it was built on; after a base move
//! (AcornOS from one Alpine branch to the next) some of them may be gone. This check reads the
//! files of every installed package of the system receipt other than the reserved ones (`base`,
//! `system-effects`, `previous-kernel`), and for every 64-bit ELF file lists the `DT_NEEDED`
//! libraries that resolve nowhere in the root. A name resolves when a file of that name is in
//! the file's own `DT_RUNPATH` (or `DT_RPATH`, with `$ORIGIN`), in the file's own folder, in any
//! folder of the same package that holds a file of that name (a program that loads its own
//! libraries from where it sits, as Firefox does), in the root's loader paths (`etc/ld.so.conf`
//! and what it includes on glibc, `etc/ld-musl-<arch>.path` on musl) or in the default folders.
//! Of each file it reads only the ELF header, the program headers, the dynamic section and its
//! string table; it runs nothing. 32-bit files are not read. Every path, links included, is
//! followed inside the root.
//!
//! `recupdate after-update` runs it once per release at boot and writes its findings into
//! [`AFTER_UPDATE_REPORT`]; `recipe --system installed` shows that file ([`recorded`]) and does
//! not run the check. The way forward of a catalog program is removing it and installing it
//! again, which builds it against the root's current libraries; a release group (its recipe is
//! in the base's release recipes) is fixed by the next release instead, or by finishing the
//! installed one while the group is still an earlier release's.

use crate::system::{BASE_PACKAGE, EFFECTS_PACKAGE, PREVIOUS_KERNEL_PACKAGE, Receipt};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

/// The JSON form's version.
pub const SCHEMA_VERSION: u32 = 1;
/// Where `recupdate after-update` writes the findings for the installed release, in the root.
pub const AFTER_UPDATE_REPORT: &str = "var/lib/recupdate/after-update.json";
/// The folders every loader looks in, after its configured ones.
const DEFAULT_FOLDERS: &[&str] = &["lib64", "usr/lib64", "lib", "usr/lib", "usr/local/lib"];
/// The most program headers, dynamic section and string table this check reads of one file.
const MAX_PART: u64 = 16 * 1024 * 1024;
/// The way forward of a release group.
const RELEASE_GROUP_WAY: &str =
    "the next release fixes this; reinstalling the same pins changes nothing";
/// The way forward of a release group the root still holds from an earlier release.
const UNFINISHED_WAY: &str =
    "this system's release is only partly installed; updating the system again finishes it";

/// One installed file that needs libraries the root does not have.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Broken {
    pub package: String,
    /// The file, relative to the root.
    pub file: String,
    /// The `DT_NEEDED` names that resolve nowhere, sorted.
    pub missing: Vec<String>,
    /// What repairs it.
    pub way_forward: String,
}

impl Broken {
    /// The line a person reads.
    pub fn message(&self) -> String {
        format!(
            "'{}' needs {} for /{}, which the system no longer has. Way forward: {}",
            self.package,
            self.missing.join(", "),
            self.file,
            self.way_forward
        )
    }
}

/// The report `--json` prints.
#[derive(Debug, Serialize)]
pub struct Report {
    pub schema_version: u32,
    pub broken: Vec<Broken>,
}

/// The way forward for a catalog `package`.
pub fn way_forward(package: &str) -> String {
    format!("recipe --system remove {package} && recipe --system install {package}")
}

/// Check every installed package of `receipt` in `root`.
pub fn check(root: &Path, receipt: &Receipt) -> Report {
    let folders = loader_folders(root);
    let release = crate::sources::Release::of(root);
    let unfinished = crate::sources::unfinished(root, receipt);
    let mut broken = Vec::new();
    for package in receipt.packages.values() {
        if [BASE_PACKAGE, EFFECTS_PACKAGE, PREVIOUS_KERNEL_PACKAGE].contains(&package.name.as_str())
        {
            continue;
        }
        // The package's folders, per file name it has in them.
        let mut own_names: BTreeMap<&str, BTreeSet<PathBuf>> = BTreeMap::new();
        for path in package.files.keys() {
            let path = Path::new(path);
            if let (Some(name), Some(folder)) =
                (path.file_name().and_then(|n| n.to_str()), path.parent())
            {
                own_names
                    .entry(name)
                    .or_default()
                    .insert(folder.to_path_buf());
            }
        }
        let release_group = release
            .as_ref()
            .is_some_and(|release| release.carries(&package.name).is_some());
        for (path, entry) in &package.files {
            if entry.kind != "file" && entry.kind != "hardlink" {
                continue;
            }
            let Some(missing) = missing_for(root, path, &folders, &own_names) else {
                continue;
            };
            if !missing.is_empty() {
                broken.push(Broken {
                    package: package.name.clone(),
                    file: path.clone(),
                    missing,
                    way_forward: if unfinished.contains(&package.name) {
                        UNFINISHED_WAY.to_owned()
                    } else if release_group {
                        RELEASE_GROUP_WAY.to_owned()
                    } else {
                        way_forward(&package.name)
                    },
                });
            }
        }
    }
    Report {
        schema_version: SCHEMA_VERSION,
        broken,
    }
}

/// One package of [`AFTER_UPDATE_REPORT`], as `recupdate after-update` writes it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Recorded {
    pub package: String,
    pub libraries: Vec<String>,
    pub files: Vec<String>,
    pub way_forward: String,
}

impl Recorded {
    /// The line a person reads.
    pub fn message(&self) -> String {
        format!(
            "'{}' needs {}, which the system no longer has. Way forward: {}",
            self.package,
            self.libraries.join(", "),
            self.way_forward
        )
    }
}

/// The findings `recupdate after-update` recorded in `root` for the release the root runs; `None`
/// when there is no such file, it is for another serial, or the check could not run.
pub fn recorded(root: &Path) -> Option<Vec<Recorded>> {
    #[derive(Deserialize)]
    struct File {
        serial: u64,
        entries: Vec<Recorded>,
        error: Option<String>,
    }
    let path = resolve_in(root, Path::new(AFTER_UPDATE_REPORT))?;
    let file: File = serde_json::from_slice(&fs::read(root.join(path)).ok()?).ok()?;
    let installed = crate::release::installed(root).ok()??;
    (file.serial == installed.serial && file.error.is_none()).then_some(file.entries)
}

/// The `DT_NEEDED` names of the file `rel` in `root` that resolve nowhere; `None` when it is
/// not a dynamically linked 64-bit ELF file (or cannot be read).
fn missing_for(
    root: &Path,
    rel: &str,
    folders: &[PathBuf],
    own_names: &BTreeMap<&str, BTreeSet<PathBuf>>,
) -> Option<Vec<String>> {
    let resolved = resolve_in(root, Path::new(rel))?;
    let dynamic = read_dynamic(&root.join(resolved))?;
    if dynamic.needed.is_empty() {
        return None;
    }
    let origin = Path::new(rel).parent().unwrap_or(Path::new(""));
    let own = if dynamic.runpath.is_empty() {
        &dynamic.rpath
    } else {
        &dynamic.runpath
    };
    let own: Vec<PathBuf> = own
        .iter()
        .flat_map(|list| list.split(':'))
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| {
            let expanded = entry.replace("${ORIGIN}", "$ORIGIN");
            match expanded.strip_prefix("$ORIGIN") {
                Some(rest) => normalized(&origin.join(rest.trim_start_matches('/'))),
                None => normalized(Path::new(expanded.trim_start_matches('/'))),
            }
        })
        .collect();
    let mut missing = BTreeSet::new();
    for name in &dynamic.needed {
        let found = if name.contains('/') {
            let wanted = if name.starts_with('/') {
                normalized(Path::new(name.trim_start_matches('/')))
            } else {
                normalized(&origin.join(name))
            };
            wanted.is_some_and(|wanted| exists_in(root, &wanted))
        } else {
            let package_folders = own_names.get(name.as_str()).into_iter().flatten();
            own.iter()
                .chain(std::iter::once(&origin.to_path_buf()))
                .chain(package_folders)
                .chain(folders)
                .any(|folder| exists_in(root, &folder.join(name)))
        };
        if !found {
            missing.insert(name.clone());
        }
    }
    Some(missing.into_iter().collect())
}

/// What the dynamic section of an ELF file names.
struct Dynamic {
    needed: Vec<String>,
    rpath: Vec<String>,
    runpath: Vec<String>,
}

/// The dynamic section of the 64-bit little-endian ELF file at `path`, read part by part with
/// seeks; `None` for any other file, a static one or a damaged one.
fn read_dynamic(path: &Path) -> Option<Dynamic> {
    let mut file = fs::File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    let mut read_at = |offset: u64, size: u64| -> Option<Vec<u8>> {
        if size > MAX_PART || offset.checked_add(size)? > length {
            return None;
        }
        file.seek(SeekFrom::Start(offset)).ok()?;
        let mut bytes = vec![0u8; usize::try_from(size).ok()?];
        file.read_exact(&mut bytes).ok()?;
        Some(bytes)
    };
    let u16_of =
        |b: &[u8], at: usize| Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?));
    let u32_of =
        |b: &[u8], at: usize| Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?));
    let u64_of =
        |b: &[u8], at: usize| Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?));
    let header = read_at(0, 64)?;
    if header.get(..6)? != [0x7f, b'E', b'L', b'F', 2, 1] {
        return None;
    }
    let (table, size, count) = (
        u64_of(&header, 32)?,
        u16_of(&header, 54)?,
        u16_of(&header, 56)?,
    );
    if size < 56 {
        return None;
    }
    let headers = read_at(table, u64::from(size).checked_mul(u64::from(count))?)?;
    let mut loads = Vec::new();
    let mut dynamic = None;
    for index in 0..usize::from(count) {
        let at = index.checked_mul(usize::from(size))?;
        let field = |delta: usize| u64_of(&headers, at.checked_add(delta)?);
        let (offset, address, file_size) = (field(8)?, field(16)?, field(32)?);
        match u32_of(&headers, at)? {
            1 => loads.push((address, file_size, offset)),
            2 => dynamic = Some((offset, file_size)),
            _ => {}
        }
    }
    let (offset, size) = dynamic?;
    let section = read_at(offset, size)?;
    let mut entries = Vec::new();
    for at in (0..section.len().saturating_sub(15)).step_by(16) {
        let (tag, value) = (u64_of(&section, at)?, u64_of(&section, at + 8)?);
        if tag == 0 {
            break;
        }
        entries.push((tag, value));
    }
    let value_of = |wanted: u64| {
        entries
            .iter()
            .find(|(tag, _)| *tag == wanted)
            .map(|(_, v)| *v)
    };
    let strings_address = value_of(5)?;
    let (start, _, file_offset) = loads.iter().find(|(start, size, _)| {
        strings_address >= *start
            && start
                .checked_add(*size)
                .is_some_and(|end| strings_address < end)
    })?;
    let strings_offset = (strings_address - start).checked_add(*file_offset)?;
    let strings_size = value_of(10)?.min(length.saturating_sub(strings_offset));
    let strings = read_at(strings_offset, strings_size)?;
    let text_at = |offset: u64| -> Option<String> {
        let rest = strings.get(usize::try_from(offset).ok()?..)?;
        let end = rest.iter().position(|byte| *byte == 0)?;
        String::from_utf8(rest[..end].to_vec()).ok()
    };
    let mut out = Dynamic {
        needed: Vec::new(),
        rpath: Vec::new(),
        runpath: Vec::new(),
    };
    for (tag, value) in &entries {
        match tag {
            1 => out.needed.extend(text_at(*value)),
            15 => out.rpath.extend(text_at(*value)),
            29 => out.runpath.extend(text_at(*value)),
            _ => {}
        }
    }
    Some(out)
}

/// The root's loader folders, relative to the root: the configured ones, then the defaults.
fn loader_folders(root: &Path) -> Vec<PathBuf> {
    let mut folders = Vec::new();
    let mut seen = BTreeSet::new();
    read_ld_so_conf(
        root,
        Path::new("etc/ld.so.conf"),
        &mut folders,
        &mut seen,
        0,
    );
    if let Some(etc) = resolve_in(root, Path::new("etc"))
        && let Ok(entries) = fs::read_dir(root.join(&etc))
    {
        let mut musl: Vec<PathBuf> = entries
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(str::to_owned))
            .filter(|n| n.starts_with("ld-musl-") && n.ends_with(".path"))
            .map(|n| etc.join(n))
            .collect();
        musl.sort();
        for path in musl {
            if let Some(text) = read_in(root, &path) {
                for entry in text
                    .split(|c: char| c == ':' || c.is_whitespace())
                    .filter(|e| e.starts_with('/'))
                {
                    folders.extend(normalized(Path::new(entry.trim_start_matches('/'))));
                }
            }
        }
    }
    folders.extend(DEFAULT_FOLDERS.iter().map(PathBuf::from));
    let mut unique = BTreeSet::new();
    folders.retain(|f| unique.insert(f.clone()));
    folders
}

/// The text of `rel` in `root`, its links followed inside the root.
fn read_in(root: &Path, rel: &Path) -> Option<String> {
    fs::read_to_string(root.join(resolve_in(root, rel)?)).ok()
}

/// The folders `file` (relative to the root) names, with its `include` lines followed.
fn read_ld_so_conf(
    root: &Path,
    file: &Path,
    folders: &mut Vec<PathBuf>,
    seen: &mut BTreeSet<PathBuf>,
    depth: usize,
) {
    if depth > 8 || !seen.insert(file.to_path_buf()) {
        return;
    }
    let Some(text) = read_in(root, file) else {
        return;
    };
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if let Some(pattern) = line.strip_prefix("include").map(str::trim) {
            for included in expand_include(root, file, pattern) {
                read_ld_so_conf(root, &included, folders, seen, depth + 1);
            }
        } else if line.starts_with('/') {
            folders.extend(normalized(Path::new(line.trim_start_matches('/'))));
        }
    }
}

/// The files an `include` pattern names: a folder part and a file part with at most one `*`.
fn expand_include(root: &Path, from: &Path, pattern: &str) -> Vec<PathBuf> {
    let pattern = match pattern.strip_prefix('/') {
        Some(absolute) => PathBuf::from(absolute),
        None => from.parent().unwrap_or(Path::new("")).join(pattern),
    };
    let (Some(folder), Some(name)) = (
        pattern.parent(),
        pattern.file_name().and_then(|n| n.to_str()),
    ) else {
        return Vec::new();
    };
    let Some(folder) = normalized(folder).and_then(|f| resolve_in(root, &f)) else {
        return Vec::new();
    };
    let (prefix, suffix) = name.split_once('*').unwrap_or((name, ""));
    let whole = !name.contains('*');
    let mut found: Vec<PathBuf> = fs::read_dir(root.join(&folder))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_owned))
        .filter(|n| {
            if whole {
                n == name
            } else {
                n.starts_with(prefix) && n.ends_with(suffix)
            }
        })
        .map(|n| folder.join(n))
        .collect();
    found.sort();
    found
}

/// `path` with `.` and `..` resolved, kept inside the root; `None` when it leaves it.
fn normalized(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    Some(out)
}

/// `rel` with every link on the way followed inside the root (absolute links mean the root's
/// own paths): the path, relative to the root, of what it names, which then is no link. `None`
/// when a part is missing, a link leaves the root, or links go on too long.
fn resolve_in(root: &Path, rel: &Path) -> Option<PathBuf> {
    let mut current = normalized(rel)?;
    for _ in 0..40 {
        let mut resolved = PathBuf::new();
        let mut parts = current.components();
        let mut relinked = None;
        while let Some(part) = parts.next() {
            let Component::Normal(part) = part else {
                continue;
            };
            let next = resolved.join(part);
            let meta = fs::symlink_metadata(root.join(&next)).ok()?;
            if meta.file_type().is_symlink() {
                let target = fs::read_link(root.join(&next)).ok()?;
                let base = if target.is_absolute() {
                    PathBuf::new()
                } else {
                    resolved.clone()
                };
                let mut joined = base.join(target);
                for rest in parts.by_ref() {
                    joined.push(rest);
                }
                relinked = Some(joined);
                break;
            }
            resolved = next;
        }
        match relinked {
            Some(next) => current = normalized(&next)?,
            None => return Some(resolved),
        }
    }
    None
}

/// Whether `rel` names a file in `root`, its links followed inside the root.
fn exists_in(root: &Path, rel: &Path) -> bool {
    resolve_in(root, rel)
        .is_some_and(|found| fs::metadata(root.join(found)).is_ok_and(|m| m.is_file()))
}
