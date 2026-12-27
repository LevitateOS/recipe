//! Activate published package trees without changing the recipe execution engine.
//!
//! A profile generation contains its receipt and all active package files. One
//! symlink replacement commits installation, update or removal; removal needs
//! neither the source recipe nor a Ginux instance. The store keeps exactly one
//! generation: the one it replaced is deleted once the new one is durably
//! active, and any generation an interrupted change left behind is deleted by
//! the next change (`sweep`).

use anyhow::{Context, Result, bail, ensure};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

const GENERATIONS: &str = "package-generations";
const PACKAGES: &str = ".packages";
const RECEIPT: &str = ".installed.json";
const MAX_RECEIPT: u64 = 8 * 1024 * 1024;

/// The schema this Recipe writes into a new store's receipt. It reads
/// schema 2 as well and writes a store back in the schema it found it in
/// (the two-release rule, REQUIREMENTS.md "Record schemas"): a store found
/// at schema 2 stays schema 2 and may hold package symlinks; a store at
/// schema 1, or a new one, stays schema 1 and refuses them.
const STORE_SCHEMA: u32 = 1;
/// The first store schema whose receipt records links.
const LINK_SCHEMA: u32 = 2;

/// The user store receipt (`.installed.json`) as [`crate::schema::read`]
/// knows it. The in-memory model is schema 2's (a file is a
/// [`PackageFile`]); a schema 1 record is lifted into it by [`lift_v1`] after
/// the read, because `current` (what a new store gets) is still 1. The next
/// release sets `current` to 2 and moves [`lift_v1`] into `migrations`.
pub const RECEIPT_KIND: crate::schema::Kind<'static> = crate::schema::Kind {
    what: "installed package receipt",
    field: "schema_version",
    current: STORE_SCHEMA,
    newest: LINK_SCHEMA,
    oldest: 1,
    migrations: &[],
    newer: "On an A/B system, boot the root whose Recipe wrote it, or run 'recab copy' to make the other root a copy of this one; on any other system, install the Recipe release that wrote it (or a newer one) again.",
    older: "No Recipe release writes such a receipt. Move the package folder aside and install the packages again with 'recipe install NAME'.",
};

/// The PATH folders a package's command can hide a system one in, in the
/// order `PATH` has them on LevitateOS, AcornOS and the hosts Recipe supports
/// (`data/profile.sh` puts the profiles before them).
pub const SYSTEM_BIN: [&str; 6] = [
    "usr/local/sbin",
    "usr/local/bin",
    "usr/sbin",
    "usr/bin",
    "sbin",
    "bin",
];

mod agents;
mod desktop;
mod history;
pub use agents::{declared_agents, wrap_agents_in_output};
pub use desktop::{NotConnected, full_paths_in_output};
pub use history::HistoryEntry;

/// An active package, recorded alongside the profile that exposes its files.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstalledPackage {
    pub name: String,
    pub version: String,
    pub recipe: PathBuf,
    pub files: Vec<PackageFile>,
    /// For a recipe fetched from a remote source: the source's name and the
    /// commit the recipe file was fetched at. `sha256` is the recipe file's
    /// SHA-256, for every recipe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// What the recipe was allowed to use when this was installed, so that a
    /// later recipe can be compared with it. Absent in older receipts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs: Option<crate::needs::Needs>,
    /// When this version was activated, in seconds since 1970.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_on: Option<u64>,
    /// The length of its files together.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// The state key it was built with (`crate::state::key`: the recipe,
    /// its base, pins, modules, defines, `PREFIX`, `HOST_LIBC`, the engine's
    /// behaviour and the same of its dependencies). `recipe install` finds
    /// nothing missing only when the key is the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_key: Option<String>,
}

/// One file of an installed package: its path in the package and, for a
/// symbolic link (receipt schema 2), the link's relative target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackageFile {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

/// A package's command that comes before a system command of the same name
/// on `PATH` (`hidden` is that command's full path). Nothing is refused for
/// it; Recipe tells the user once, when it activates the package.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Hidden {
    pub package: String,
    pub command: String,
    pub hidden: String,
}

impl Hidden {
    /// The line told to the user. `remove` is the command that removes the
    /// package (`recipe remove`, `recipe --system remove`).
    pub fn notice(&self, remove: &str) -> String {
        format!(
            "{}'s '{}' now comes before {} on your PATH. Run {} for the system one, or '{remove} {}'.",
            self.package, self.command, self.hidden, self.hidden, self.package
        )
    }

    /// The machine event for a front end.
    pub fn event(&self) -> serde_json::Value {
        serde_json::json!({"event": "shadows", "package": self.package,
            "command": self.command, "hidden": self.hidden})
    }
}

/// What the store holds on disk.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Storage {
    /// The active generation: what is installed now.
    pub active_bytes: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    schema_version: u32,
    packages: BTreeMap<String, InstalledPackage>,
}

struct Active {
    target: Option<PathBuf>,
    /// The receipt schema the store was found in (a new store: [`STORE_SCHEMA`]);
    /// the next generation is written in it.
    schema: u32,
    packages: BTreeMap<String, InstalledPackage>,
}

/// Coordinator-owned software storage. The public command directory is
/// `profile_path()/bin`; root and ordinary users choose different roots.
pub struct PackageStore {
    root: PathBuf,
    /// Names the source a recipe file lies in, for the history.
    source_of: Option<Box<SourceOf>>,
}

type SourceOf = dyn Fn(&Path) -> Option<String>;

impl PackageStore {
    /// Select storage without creating files (listing an unused store is empty).
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            source_of: None,
        }
    }

    /// With the source a recipe file lies in named by `source_of`, as `updates`
    /// names it. The history keeps it; the receipt only names the remote source
    /// a recipe was fetched from.
    pub fn naming(mut self, source_of: impl Fn(&Path) -> Option<String> + 'static) -> Self {
        self.source_of = Some(Box::new(source_of));
        self
    }

    /// The source the recipe of `package` came from, as `updates` names it.
    pub fn source_name(&self, package: &InstalledPackage) -> Option<String> {
        package
            .source
            .clone()
            .or_else(|| self.source_of.as_ref()?(&package.recipe))
    }

    pub fn profile_path(&self) -> PathBuf {
        self.root.join("profile")
    }

    /// The folder package `name` lives in once activated, through the profile
    /// symlink, so it is the same in every generation. A recipe sees it as
    /// `PREFIX`.
    pub fn package_prefix(&self, name: &str) -> Result<PathBuf> {
        valid_name(name)?;
        Ok(self.profile_path().join(PACKAGES).join(name))
    }

    /// Read the active receipt. No recipe evaluation or runtime is needed.
    /// Reading changes nothing, so an ordinary user may also read a store
    /// root owns (the system's software, shown by a desktop front end).
    pub fn list(&self) -> Result<Vec<InstalledPackage>> {
        if !self.root.try_exists()? {
            return Ok(Vec::new());
        }
        readable_directory(&self.root)?;
        let active = read_unlocked(&self.root, || {
            read_active_checked(&self.root, readable_directory)
        })?;
        Ok(active.packages.into_values().collect())
    }

    /// Check the active filesystem view as well as the receipt. Keep this
    /// separate from removal so a damaged package can still be deactivated.
    pub fn verify(&self, name: &str) -> Result<InstalledPackage> {
        valid_name(name)?;
        real_owned_directory(&self.root)?;
        let active = read_active(&self.root)?;
        let package = active
            .packages
            .get(name)
            .with_context(|| format!("package {name} is not installed"))?;
        let generation = self.root.join(
            active
                .target
                .as_ref()
                .context("missing active generation")?,
        );
        let payload = generation.join(PACKAGES).join(name);
        real_owned_directory(&payload)
            .with_context(|| format!("the folder of installed package {name} is damaged"))?;
        let all = commands(active.packages.values());
        let own = commands([package]);
        let root = self.root.canonicalize()?;
        let bin = root.join("profile/bin");
        let real = root.join(
            active
                .target
                .as_ref()
                .context("missing active generation")?,
        );
        let agents = profile_agents(&generation, &active.packages)?;
        let commands = desktop::Commands {
            bin: &bin,
            own: &own,
            all: &all,
            agents: &agents,
        };
        for entry in &package.files {
            let file = entry.path.as_str();
            let relative = Path::new(file);
            let bases: &[&PathBuf] = if private(file) || desktop::database(file) {
                &[&payload]
            } else {
                &[&generation, &payload]
            };
            for base in bases {
                let mut parent = base.to_path_buf();
                for part in relative
                    .parent()
                    .context("package file has no parent")?
                    .components()
                {
                    parent.push(part);
                    real_owned_directory(&parent)?;
                }
            }
            let metadata = fs::symlink_metadata(payload.join(relative))
                .with_context(|| format!("installed package file is missing: {file}"))?;
            if let Some(link) = &entry.link {
                ensure!(
                    metadata.file_type().is_symlink()
                        && fs::read_link(payload.join(relative))? == Path::new(link),
                    "installed package link was changed: {file} (the receipt records {file} -> {link})"
                );
                check_link(&payload, file, Path::new(link))?;
            } else {
                ensure!(
                    metadata.is_file() && metadata.mode() & 0o6000 == 0,
                    "installed package file is not a regular unprivileged file: {file}"
                );
            }
            if entry.link.is_none() && file.starts_with("bin/") {
                ensure!(
                    metadata.mode() & 0o111 != 0,
                    "installed command is not executable: {file}"
                );
            }
            if private(file) || desktop::database(file) {
                continue;
            }
            // An entry with its full path is a file of the profile; a profile
            // from before 0.4.2 has a link to every entry, and is made again.
            let shown = generation.join(relative);
            if let Some(command) = agent_command(&agents, file) {
                let program = real.join(PACKAGES).join(name).join(file);
                let metadata = fs::symlink_metadata(&shown)?;
                ensure!(
                    metadata.is_file()
                        && metadata.mode() & 0o111 != 0
                        && fs::read(&shown)? == agents::script(command, &program),
                    "active package command was changed: {file}"
                );
                continue;
            }
            let intact = match desktop::entry(&payload, file, &commands)? {
                Some(text) => {
                    fs::symlink_metadata(&shown)?.is_file() && fs::read(&shown)? == text.as_bytes()
                }
                None => fs::read_link(&shown)? == profile_link_target(name, file),
            };
            ensure!(intact, "active package link was changed: {file}");
        }
        Ok(package.clone())
    }

    /// Move the validated publication into a new generation (copied only
    /// where the publication is on another filesystem than the store), then
    /// activate the complete new profile. The publication's files are
    /// therefore gone from `package_output` afterwards. `update_only`
    /// refuses an absent package instead of implicitly installing it.
    #[allow(clippy::too_many_arguments)]
    pub fn install(
        &self,
        name: &str,
        version: &str,
        source_recipe: &Path,
        needs: Option<&crate::needs::Needs>,
        state_key: Option<&str>,
        agents: &[String],
        package_output: &Path,
        update_only: bool,
    ) -> Result<InstalledPackage> {
        let origin = crate::sources::origin(source_recipe);
        valid_name(name)?;
        ensure!(
            !version.is_empty() && version.len() <= 256 && !version.chars().any(char::is_control),
            "package version must be a nonempty printable string of at most 256 bytes"
        );
        let recipe = source_recipe
            .canonicalize()
            .with_context(|| format!("cannot locate recipe {}", source_recipe.display()))?;
        agents::check(package_output, agents)?;
        let (root, _lock) = self.lock()?;
        let active = read_active(&root)?;
        sweep(&root, &active);
        ensure!(
            !update_only || active.packages.contains_key(name),
            "package {name} is not installed; use recipe install first"
        );
        let pending = new_generation(&root)?;
        let mut packages = active.packages.clone();
        copy_existing(&root, &active, pending.path(), Some(name))?;
        let destination = pending.path().join(PACKAGES).join(name);
        let mut files = copy_package(
            package_output,
            &destination,
            Placing::Move,
            active.schema >= LINK_SCHEMA,
        )?;
        ensure!(!files.is_empty(), "package {name} has no installable files");
        record_agents(&destination, &mut files, agents)?;
        let mut size_bytes = 0;
        for file in &files {
            size_bytes += fs::symlink_metadata(destination.join(&file.path))?.len();
        }
        let installed_recipe = recipe.clone();
        let installed = InstalledPackage {
            name: name.to_owned(),
            version: version.to_owned(),
            recipe,
            files,
            source: origin.as_ref().map(|origin| origin.source.clone()),
            commit: origin.as_ref().map(|origin| origin.commit.clone()),
            // Which recipe file installed it (docs/recipe-format.md, 8.2):
            // `recipe install` of the same file finds nothing missing.
            sha256: Some(match origin {
                Some(origin) => origin.sha256,
                None => crate::retained::file_digest(&installed_recipe)?,
            }),
            needs: needs.cloned(),
            installed_on: Some(now_seconds()),
            size_bytes: Some(size_bytes),
            state_key: state_key.map(str::to_owned),
        };
        let before = active
            .packages
            .get(name)
            .map(|before| before.version.clone());
        packages.insert(name.to_owned(), installed.clone());
        finish_generation(
            &root,
            pending,
            packages,
            active.schema,
            active.target.as_deref(),
        )?;
        desktop::tell_desktop(
            &self.profile_path(),
            installed.files.iter().map(|file| file.path.as_str()),
        );
        history::record(
            &root,
            HistoryEntry::new(
                if update_only { "update" } else { "install" },
                Some(name),
                before.as_deref(),
                Some(version),
                self.source_name(&installed).as_deref(),
            ),
        );
        Ok(installed)
    }

    /// Deactivate only this package, using the installed receipt rather than
    /// whatever a changed or missing recipe would remove today.
    pub fn remove(&self, name: &str) -> Result<InstalledPackage> {
        valid_name(name)?;
        let (root, _lock) = self.lock()?;
        let active = read_active(&root)?;
        sweep(&root, &active);
        let mut packages = active.packages.clone();
        let removed = packages
            .remove(name)
            .with_context(|| format!("package {name} is not installed"))?;
        let pending = new_generation(&root)?;
        copy_existing(&root, &active, pending.path(), Some(name))?;
        finish_generation(
            &root,
            pending,
            packages,
            active.schema,
            active.target.as_deref(),
        )?;
        desktop::tell_desktop(
            &self.profile_path(),
            removed.files.iter().map(|file| file.path.as_str()),
        );
        history::record(
            &root,
            HistoryEntry::new(
                "remove",
                Some(name),
                Some(&removed.version),
                None,
                self.source_name(&removed).as_deref(),
            ),
        );
        Ok(removed)
    }

    /// What the store holds on disk. Reading changes nothing. A generation
    /// other than the active one is not counted; a later install, update or
    /// remove deletes it.
    pub fn storage(&self) -> Result<Storage> {
        let mut storage = Storage::default();
        if !self.root.try_exists()? {
            return Ok(storage);
        }
        readable_directory(&self.root)?;
        storage.active_bytes = read_unlocked(&self.root, || {
            let active = read_active_checked(&self.root, readable_directory)?;
            match &active.target {
                Some(target) => generation_bytes(&self.root.join(target)),
                None => Ok(0),
            }
        })?;
        Ok(storage)
    }

    /// The commands of `package` that come before a system command of the
    /// same name on this computer's `PATH` (section 7 of the root-safety
    /// design): the names in its `bin/` against [`SYSTEM_BIN`] of `/`.
    pub fn hidden(&self, package: &InstalledPackage) -> Vec<Hidden> {
        let commands: Vec<(String, String)> = package
            .files
            .iter()
            .filter_map(|file| file.path.strip_prefix("bin/"))
            .map(|command| (package.name.clone(), command.to_owned()))
            .collect();
        hidden_commands(Path::new("/"), &commands)
    }

    /// The files of `package` that have no effect in a profile.
    pub fn not_connected(&self, package: &InstalledPackage) -> Vec<NotConnected> {
        desktop::not_connected(
            &package.name,
            package.files.iter().map(|file| file.path.as_str()),
        )
    }

    fn lock(&self) -> Result<(PathBuf, File)> {
        crate::fsx::shared_dir(&self.root)?;
        // A group-writable umask (002, Ubuntu's default) leaves the store
        // group-writable when Recipe or a source fetch created it. The store
        // is Recipe's own: tighten a real directory this user owns.
        let metadata = fs::symlink_metadata(&self.root)?;
        if metadata.is_dir()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.mode() & 0o022 != 0
        {
            fs::set_permissions(
                &self.root,
                fs::Permissions::from_mode(metadata.mode() & 0o7755),
            )?;
        }
        real_owned_directory(&self.root)?;
        let root = self.root.canonicalize()?;
        let lock = crate::fsx::open_lease(&root.join(".packages.lock"), true)?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            crate::cancellation::check()?;
            match lock.try_lock_exclusive() {
                Ok(()) => break,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    ensure!(
                        Instant::now() < deadline,
                        "package profile is busy: {}",
                        root.display()
                    );
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(error) => return Err(error).context("cannot lock package profile"),
            }
        }
        create_directory(&root.join(GENERATIONS))?;
        Ok((root, lock))
    }
}

fn valid_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 128
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b)),
        "invalid package name {name:?}"
    );
    Ok(())
}

/// `lib/` is what a package carries for its own programs: kept in the package,
/// linked nowhere, so two packages never meet over it.
fn private(file: &str) -> bool {
    file.starts_with("lib/")
}

/// Keep the `agents` of the package now in `destination` with its files.
fn record_agents(
    destination: &Path,
    files: &mut Vec<PackageFile>,
    agents: &[String],
) -> Result<()> {
    if agents.is_empty() {
        return Ok(());
    }
    let path = destination.join(agents::RECORD);
    create_directory(path.parent().context("the record has a folder")?)?;
    if files.iter().any(|file| file.path == agents::RECORD) {
        fs::remove_file(&path)?;
        files.retain(|file| file.path != agents::RECORD);
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o444)
        .open(&path)?;
    for name in agents {
        writeln!(file, "{name}")?;
    }
    file.sync_all()?;
    files.push(PackageFile {
        path: agents::RECORD.to_owned(),
        link: None,
    });
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(())
}

/// The agents of every package of the generation in `generation`.
fn profile_agents(
    generation: &Path,
    packages: &BTreeMap<String, InstalledPackage>,
) -> Result<BTreeSet<String>> {
    let mut found = BTreeSet::new();
    for (name, package) in packages {
        found.extend(agents::of(
            &generation.join(PACKAGES).join(name),
            package.files.iter().map(|file| file.path.as_str()),
        )?);
    }
    Ok(found)
}

/// The name of the agent whose command `file` is.
fn agent_command<'a>(agents: &BTreeSet<String>, file: &'a str) -> Option<&'a str> {
    file.strip_prefix("bin/")
        .filter(|name| agents.contains(*name))
}

/// The commands `packages` put into the profile's `bin`.
fn commands<'a>(packages: impl IntoIterator<Item = &'a InstalledPackage>) -> BTreeSet<&'a str> {
    packages
        .into_iter()
        .flat_map(|package| &package.files)
        .filter_map(|file| file.path.strip_prefix("bin/"))
        .collect()
}

fn valid_file(path: &str) -> Result<()> {
    let components: Vec<_> = Path::new(path).components().collect();
    ensure!(
        components.len() >= 2
            && components
                .iter()
                .all(|part| matches!(part, Component::Normal(_)))
            && !path.contains('\0')
            && !path.chars().any(char::is_control),
        "invalid package file path {path:?}"
    );
    ensure!(
        (components[0].as_os_str() == "bin" && components.len() == 2)
            || components[0].as_os_str() == "share"
            || components[0].as_os_str() == "lib",
        "package files must be bin/COMMAND or share/PATH: {path}"
    );
    // Components normalizes repeated slashes and trailing separators; receipts
    // contain one canonical relative spelling, never aliases of the same file.
    ensure!(
        components
            .iter()
            .map(|c| c.as_os_str().to_str().unwrap_or_default())
            .collect::<Vec<_>>()
            .join("/")
            == path,
        "non-canonical package file path {path:?}"
    );
    Ok(())
}

fn readable_directory(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir()
            && (metadata.uid() == unsafe { libc::geteuid() } || metadata.uid() == 0)
            && metadata.mode() & 0o022 == 0,
        "package directory must be real, owned by the current user or root and not writable by others: {}",
        path.display()
    );
    Ok(())
}

fn real_owned_directory(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.mode() & 0o022 == 0,
        "package directory must be real, owned by the current user and not writable by others: {}",
        path.display()
    );
    Ok(())
}

fn create_directory(path: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o755).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    real_owned_directory(path)
}

fn profile_target(root: &Path) -> Result<Option<PathBuf>> {
    let profile = root.join("profile");
    match fs::symlink_metadata(&profile) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
        Ok(metadata) => {
            ensure!(
                metadata.file_type().is_symlink(),
                "refusing to replace unmanaged profile {}",
                profile.display()
            );
            let target = fs::read_link(&profile)?;
            let parts: Vec<_> = target.components().collect();
            ensure!(
                parts.len() == 2
                    && parts[0].as_os_str() == GENERATIONS
                    && matches!(parts[1], Component::Normal(_))
                    && parts[1].as_os_str().to_str().is_some_and(|name| {
                        name.starts_with("g-")
                            && name.len() <= 64
                            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    }),
                "profile does not point to a managed package generation: {}",
                profile.display()
            );
            Ok(Some(target))
        }
    }
}

fn read_active(root: &Path) -> Result<Active> {
    read_active_checked(root, real_owned_directory)
}

/// `directory` is the ownership rule for the store's directories: the caller's
/// own for anything that changes the store, the caller's or root's for a read.
fn read_active_checked(root: &Path, directory: fn(&Path) -> Result<()>) -> Result<Active> {
    let Some(target) = profile_target(root)? else {
        return Ok(Active {
            target: None,
            schema: STORE_SCHEMA,
            packages: BTreeMap::new(),
        });
    };
    directory(&root.join(GENERATIONS))?;
    let receipt = read_receipt(&root.join(&target), directory)?;
    Ok(Active {
        target: Some(target),
        schema: receipt.schema_version,
        packages: receipt.packages,
    })
}

/// `read` the store without its lock. A change deletes the generation it
/// replaced right after it switched the profile: when the profile changed
/// under a read that failed, read once more.
fn read_unlocked<T>(root: &Path, read: impl Fn() -> Result<T>) -> Result<T> {
    let before = profile_target(root).ok();
    read().or_else(|error| {
        if profile_target(root).ok() == before {
            return Err(error);
        }
        read()
    })
}

/// The checked receipt of one generation.
fn read_receipt(generation: &Path, directory: fn(&Path) -> Result<()>) -> Result<Receipt> {
    directory(generation)?;
    directory(&generation.join(PACKAGES))?;
    let mut bytes = Vec::new();
    crate::fsx::open_regular(&generation.join(RECEIPT))?
        .take(MAX_RECEIPT + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_RECEIPT,
        "installed package receipt is too large"
    );
    let text = std::str::from_utf8(&bytes).context("invalid installed package receipt")?;
    let read = crate::schema::read::<serde_json::Value>(text, &RECEIPT_KIND)
        .context("invalid installed package receipt")?;
    let value = if read.found < LINK_SCHEMA {
        lift_v1(read.value)?
    } else {
        read.value
    };
    let receipt: Receipt = serde_json::from_value(value)
        .with_context(|| format!("invalid installed package receipt (schema {})", read.found))?;
    for (name, package) in &receipt.packages {
        valid_name(name)?;
        ensure!(&package.name == name, "installed package name mismatch");
        let mut seen = BTreeSet::new();
        for file in &package.files {
            let path = &file.path;
            valid_file(path)?;
            ensure!(seen.insert(path), "duplicate installed package path {path}");
            if let Some(link) = &file.link {
                valid_link_text(path, link)?;
            }
        }
        // A folder that is gone or replaced is damage to this package alone:
        // [`copy_package`] and [`PackageStore::verify`] deal with it.
        let folder = generation.join(PACKAGES).join(name);
        if fs::symlink_metadata(&folder).is_ok_and(|metadata| metadata.is_dir()) {
            directory(&folder)?;
        }
    }
    Ok(receipt)
}

/// Receipt schema 1 to the schema 2 model: every file, a string, becomes
/// `{"path": s}`. The number stays 1, so the store is written back as
/// schema 1 ([`lower_v1`]).
fn lift_v1(mut value: serde_json::Value) -> Result<serde_json::Value> {
    if let Some(packages) = value
        .get_mut("packages")
        .and_then(serde_json::Value::as_object_mut)
    {
        for package in packages.values_mut() {
            if let Some(files) = package
                .get_mut("files")
                .and_then(serde_json::Value::as_array_mut)
            {
                for file in files.iter_mut() {
                    let path = file
                        .as_str()
                        .context(
                            "a file of an installed package receipt of schema 1 is not a string",
                        )?
                        .to_owned();
                    *file = serde_json::json!({ "path": path });
                }
            }
        }
    }
    Ok(value)
}

/// The schema 2 model back to schema 1, for a store found at schema 1: every
/// file is its path. Such a store never holds a link (they are refused).
fn lower_v1(mut value: serde_json::Value) -> Result<serde_json::Value> {
    if let Some(packages) = value
        .get_mut("packages")
        .and_then(serde_json::Value::as_object_mut)
    {
        for package in packages.values_mut() {
            if let Some(files) = package
                .get_mut("files")
                .and_then(serde_json::Value::as_array_mut)
            {
                for file in files.iter_mut() {
                    ensure!(
                        file.get("link").is_none(),
                        "a package link reached a store of receipt schema 1, which records no links: {file}"
                    );
                    let path = file["path"].clone();
                    *file = path;
                }
            }
        }
    }
    Ok(value)
}

fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// The length of the files of one generation.
fn generation_bytes(generation: &Path) -> Result<u64> {
    let mut seen = BTreeSet::new();
    let mut bytes = 0;
    for entry in walkdir::WalkDir::new(generation).follow_links(false) {
        let metadata = entry?.metadata()?;
        if metadata.is_file() && seen.insert((metadata.dev(), metadata.ino())) {
            bytes += metadata.len();
        }
    }
    Ok(bytes)
}

/// Delete what earlier changes left behind: every generation directory
/// but the active one that no running process uses (one being made, a finished
/// one never activated, or a replaced one not deleted yet) and a profile
/// symlink staged but never renamed into place. The caller holds the store's
/// lock and has read `active` under it, so no other change is in progress.
/// Leftovers are not installed software: failing to delete one is reported
/// and never fails the change.
fn sweep(root: &Path, active: &Active) {
    let keep = active.target.as_ref().and_then(|target| target.file_name());
    let mut stale = Vec::new();
    match fs::read_dir(root.join(GENERATIONS)) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if Some(name.as_os_str()) != keep
                    && name.to_str().is_some_and(|name| name.starts_with("g-"))
                {
                    stale.push(entry.path());
                }
            }
        }
        Err(error) => crate::diagnostics::diag!(
            "recipe: warning: cannot look for leftover package generations: {error}"
        ),
    }
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(".profile-"))
                && entry.file_type().is_ok_and(|kind| kind.is_symlink())
            {
                stale.push(entry.path());
            }
        }
    }
    for path in stale {
        delete_generation(root, &path);
    }
}

/// Whether a running process has its program, a mapped file, an open file (a
/// script being read) or its folder below `generation`. /proc shows this
/// process's user its own processes, and root all of them.
fn in_use(generation: &Path) -> bool {
    let inside = |link: PathBuf| fs::read_link(link).is_ok_and(|at| at.starts_with(generation));
    let Ok(processes) = fs::read_dir("/proc") else {
        return false;
    };
    processes.flatten().any(|process| {
        if !process
            .file_name()
            .as_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            return false;
        }
        let process = process.path();
        inside(process.join("exe"))
            || inside(process.join("cwd"))
            || fs::read_dir(process.join("fd"))
                .is_ok_and(|open| open.flatten().any(|file| inside(file.path())))
            || fs::read(process.join("maps")).is_ok_and(|maps| {
                maps.split(|byte| *byte == b'\n').any(|line| {
                    line.iter()
                        .position(|byte| *byte == b'/')
                        .is_some_and(|at| {
                            Path::new(OsStr::from_bytes(&line[at..])).starts_with(generation)
                        })
                })
            })
    })
}

/// Delete one generation directory (or a stray staged profile symlink) that
/// is not the active one, and make the deletion durable. A generation a
/// running process still uses stays, for a later change to delete.
fn delete_generation(root: &Path, path: &Path) {
    // `remove_dir_all` removes a symlink itself, never what it points to.
    // Package files are read-only; their directories are not.
    let removed = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && in_use(path) => return,
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    };
    let synced = removed.and_then(|()| File::open(path.parent().unwrap_or(root))?.sync_all());
    if let Err(error) = synced {
        crate::diagnostics::diag!(
            "recipe: warning: cannot delete {}; the next install, update or remove tries again: {error}",
            path.display()
        );
    }
}

fn new_generation(root: &Path) -> Result<tempfile::TempDir> {
    let generation = tempfile::Builder::new()
        .prefix("g-")
        .tempdir_in(root.join(GENERATIONS))?;
    create_directory(&generation.path().join(PACKAGES))?;
    Ok(generation)
}

fn copy_existing(root: &Path, active: &Active, pending: &Path, omit: Option<&str>) -> Result<()> {
    for (name, package) in &active.packages {
        if omit == Some(name.as_str()) {
            continue;
        }
        let source = root
            .join(
                active
                    .target
                    .as_ref()
                    .context("missing installed generation")?,
            )
            .join(PACKAGES)
            .join(name);
        let destination = pending.join(PACKAGES).join(name);
        let files = copy_package(
            &source,
            &destination,
            Placing::Link(&package.files),
            active.schema >= LINK_SCHEMA,
        )?;
        // Damage to one package does not stop a change of another: its record
        // stays, and what is no longer as recorded is left out.
        let damaged: Vec<&str> = package
            .files
            .iter()
            .filter(|file| {
                files
                    .binary_search_by(|kept| kept.path.cmp(&file.path))
                    .is_err()
            })
            .map(|file| file.path.as_str())
            .collect();
        if let Some(first) = damaged.first() {
            crate::diagnostics::diag!(
                "recipe: warning: {name} is damaged: {} of its files are missing or changed ({first:?} is one) and are left out. 'recipe install {name}' repairs it.",
                damaged.len()
            );
        }
    }
    Ok(())
}

/// How [`copy_package`] places each file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Placing<'a> {
    /// From the active generation: hard links to its immutable files, and
    /// its symlinks made again (`symlinkat`). Only the files its receipt
    /// records (these) are the package: a program may have written others
    /// next to itself (a cache, a stamp), which are left out and reported.
    Link(&'a [PackageFile]),
    /// From a publication: moved (renamed) into the generation, read-only;
    /// copied (a link made again) where the two are on different filesystems.
    Move,
}

/// The way forward told with every refused package symlink.
const LINK_WAY: &str = "Make the recipe write a relative link whose target is inside the package (bin/, share/ or lib/; a program and its files go under lib/NAME/), or copy the target in place of the link.";

/// The text of a link target a receipt may record: relative, printable, at
/// most 4096 bytes.
fn valid_link_text(relative: &str, target: &str) -> Result<()> {
    ensure!(
        !target.is_empty()
            && target.len() <= 4096
            && !target.contains('\0')
            && !target.chars().any(char::is_control),
        "package symlink {relative} has an empty or unprintable target. {LINK_WAY}"
    );
    ensure!(
        !Path::new(target).is_absolute(),
        "package symlink {relative} -> {target} is absolute; a link in a package is relative and stays inside it. {LINK_WAY}"
    );
    Ok(())
}

/// Check the link `relative` (a path in the package folder `package`) to
/// `target` by the rules of docs/recipe-format.md ("Package symlinks"): the
/// target is relative, and the kernel, following every link on the way,
/// resolves it inside the package (`openat2` with `RESOLVE_BENEATH`, so
/// `lib/up -> ..` cannot be climbed through) to a regular file or a folder;
/// a command's link leads to an executable regular file. Returns the target
/// as the receipt records it.
fn check_link(package: &Path, relative: &str, target: &Path) -> Result<String> {
    let text = target.to_str().with_context(|| {
        format!("package symlink {relative} has a target that is not UTF-8. {LINK_WAY}")
    })?;
    valid_link_text(relative, text)?;
    let resolved = crate::fsx::open_beneath(package, relative, libc::O_PATH).map_err(|error| {
        let what = match error.raw_os_error() {
            Some(libc::EXDEV) => "leads out of the package".to_owned(),
            Some(libc::ENOENT) | Some(libc::ENOTDIR) => {
                "is dangling: its target is not in the package".to_owned()
            }
            Some(libc::ELOOP) => "loops: it leads back to itself through links".to_owned(),
            _ => format!("cannot be followed inside the package: {error}"),
        };
        anyhow::anyhow!("package symlink {relative} -> {text} {what}. {LINK_WAY}")
    })?;
    let metadata = File::from(resolved).metadata()?;
    ensure!(
        metadata.is_file() || metadata.is_dir(),
        "package symlink {relative} -> {text} leads to something that is neither a regular file nor a folder. {LINK_WAY}"
    );
    if relative.starts_with("bin/") {
        ensure!(
            metadata.is_file() && metadata.mode() & 0o111 != 0,
            "package command {relative} -> {text} does not lead to an executable regular file. Point it at the program (it may be under lib/), or make that program executable."
        );
    }
    Ok(text.to_owned())
}

/// Whether the entry at `file`'s path in the installed package folder
/// `package` is still what the receipt records: the same link, leading where a
/// package link may, or a plain file without special permissions (a command:
/// executable).
fn as_recorded(package: &Path, file: &PackageFile) -> Result<bool> {
    let path = package.join(&file.path);
    let metadata = fs::symlink_metadata(&path)?;
    Ok(match &file.link {
        Some(target) => {
            metadata.file_type().is_symlink()
                && fs::read_link(&path)? == Path::new(target)
                && check_link(package, &file.path, Path::new(target)).is_ok()
        }
        None => {
            metadata.is_file()
                && metadata.mode() & 0o6000 == 0
                && (!file.path.starts_with("bin/") || metadata.mode() & 0o111 != 0)
        }
    })
}

/// Say which files in an installed package's folder are not the package's and
/// are therefore not in the new generation.
fn report_left_out(package: &Path, left_out: &[PathBuf]) {
    const NAMED: usize = 3;
    if left_out.is_empty() {
        return;
    }
    let mut names = left_out
        .iter()
        .take(NAMED)
        .map(|path| format!("{path:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    if left_out.len() > NAMED {
        names.push_str(&format!(" and {} more", left_out.len() - NAMED));
    }
    crate::diagnostics::diag!(
        "recipe: note: not kept, because {} did not install it: {names} (a program wrote it into the package's own folder)",
        package.file_name().unwrap_or_default().to_string_lossy()
    );
}

/// Package outputs deliberately expose a small install surface. No device,
/// special permission, arbitrary host path or activation script crosses this
/// boundary, and no program in the publication is executed here. A symlink
/// crosses only with `links` (a store of receipt schema 2) and only by
/// [`check_link`]'s rules. Every entry is checked before the first file is
/// placed, and every placed link again in the new generation.
fn copy_package(
    source: &Path,
    destination: &Path,
    placing: Placing<'_>,
    links: bool,
) -> Result<Vec<PackageFile>> {
    let metadata = match fs::symlink_metadata(source) {
        Ok(metadata) if metadata.is_dir() => metadata,
        // An installed package whose folder is gone: all of it is missing.
        _ if matches!(placing, Placing::Link(_)) => {
            create_directory(destination)?;
            return Ok(Vec::new());
        }
        Ok(_) => bail!("package output is not a real directory"),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        metadata.mode() & 0o6000 == 0,
        "package output directory has setuid/setgid permissions"
    );
    let recorded: Option<BTreeMap<&Path, &PackageFile>> = match placing {
        Placing::Link(files) => Some(
            files
                .iter()
                .map(|file| (Path::new(&file.path), file))
                .collect(),
        ),
        Placing::Move => None,
    };
    let mut left_out = Vec::new();
    let mut entries = Vec::new();
    let mut walk = walkdir::WalkDir::new(source)
        .follow_links(false)
        .min_depth(1)
        .sort_by_file_name()
        .into_iter();
    while let Some(entry) = walk.next() {
        crate::cancellation::check()?;
        let entry = entry?;
        let relative = entry.path().strip_prefix(source)?.to_path_buf();
        // The receipt names no folders, so one is kept (the package may have
        // shipped it empty) wherever a package may have folders at all.
        if let Some(recorded) = &recorded {
            match recorded.get(relative.as_path()) {
                Some(file) if !as_recorded(source, file)? => {
                    // A folder in the file's place goes with all it holds.
                    if entry.file_type().is_dir() {
                        walk.skip_current_dir();
                    }
                    continue;
                }
                Some(_) => {}
                None if !entry.file_type().is_dir() => {
                    left_out.push(relative);
                    continue;
                }
                None if !["bin", "share", "lib"]
                    .iter()
                    .any(|top| relative.starts_with(top)) =>
                {
                    continue;
                }
                None => {}
            }
        }
        let relative_text = relative
            .to_str()
            .context("package paths must be UTF-8")?
            .to_owned();
        let metadata = fs::symlink_metadata(entry.path())?;
        let first = relative.components().next().context("empty package path")?;
        ensure!(
            first.as_os_str() == "bin"
                || first.as_os_str() == "share"
                || first.as_os_str() == "lib",
            "unsupported package directory: {relative_text} (a package has bin/, share/ and lib/ only; a program and its files go under lib/NAME/)"
        );
        let link = if metadata.file_type().is_symlink() {
            let target = fs::read_link(entry.path())?;
            if !links {
                bail!(
                    "package symlink {relative_text} -> {}: this package folder's receipt is schema 1, which records no links, so this Recipe does not place them. Make the recipe copy the target in place of the link, or put a small launcher script in bin/ that runs it; the next Recipe release allows relative links inside packages.",
                    target.display()
                );
            }
            valid_file(&relative_text)?;
            Some(check_link(source, &relative_text, &target)?)
        } else {
            ensure!(
                metadata.mode() & 0o6000 == 0,
                "package has setuid/setgid permissions: {relative_text}"
            );
            ensure!(
                metadata.is_dir() || metadata.is_file(),
                "package special files are unsupported: {relative_text}"
            );
            None
        };
        if metadata.is_dir() {
            ensure!(
                relative
                    .components()
                    .all(|c| matches!(c, Component::Normal(_))),
                "invalid package directory"
            );
        } else if link.is_none() {
            valid_file(&relative_text)?;
            if first.as_os_str() == "bin" {
                ensure!(
                    metadata.mode() & 0o111 != 0,
                    "package command is not executable: {relative_text}"
                );
            }
        }
        entries.push((entry.into_path(), relative, relative_text, metadata, link));
    }
    report_left_out(destination, &left_out);
    create_directory(destination)?;
    let mut files = Vec::new();
    let mut placed = Vec::new();
    for (path, relative, relative_text, metadata, link) in entries {
        crate::cancellation::check()?;
        let output = destination.join(&relative);
        if let Some(target) = &link {
            match placing {
                Placing::Link(_) => symlink(target, &output)?,
                Placing::Move => match fs::rename(&path, &output) {
                    Ok(()) => {}
                    Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {
                        symlink(target, &output)?;
                    }
                    Err(error) => {
                        return Err(error).with_context(|| {
                            format!("cannot move {relative_text} into the store")
                        });
                    }
                },
            }
            ensure!(
                fs::symlink_metadata(&output)?.file_type().is_symlink()
                    && fs::read_link(&output)? == Path::new(target),
                "package link changed during activation: {relative_text}"
            );
            files.push(PackageFile {
                path: relative_text,
                link: link.clone(),
            });
            continue;
        }
        if metadata.is_dir() {
            create_directory(&output)?;
            continue;
        }
        let mode = if metadata.mode() & 0o111 != 0 {
            0o555
        } else {
            0o444
        };
        match placing {
            Placing::Link(_) => {
                fs::hard_link(&path, &output)?;
                ensure!(
                    fs::symlink_metadata(&output)?.is_file(),
                    "installed package file changed during activation"
                );
            }
            Placing::Move => match fs::rename(&path, &output) {
                Ok(()) => {
                    ensure!(
                        fs::symlink_metadata(&output)?.is_file(),
                        "package file changed during activation: {relative_text}"
                    );
                    placed.push((output, mode));
                }
                Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {
                    let mut input = crate::fsx::open_regular(&path)?;
                    let mut target = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(&output)?;
                    if !crate::fsx::reflink(&input, &target)? {
                        std::io::copy(&mut input, &mut target)?;
                    }
                    placed.push((output, mode));
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("cannot move {relative_text} into the store"));
                }
            },
        }
        files.push(PackageFile {
            path: relative_text,
            link: None,
        });
    }
    // Placed files get their read-only mode and are durable before the
    // generation's directories are synced and its profile is switched
    // (`finish_generation`): one batch instead of one fsync per file (a moved
    // file's bytes are durable already; its new mode is not). Hardlinked
    // files are a durable generation's already.
    crate::fsx::sync_files(
        &placed
            .iter()
            .map(|(path, mode)| (path.as_path(), Some(*mode)))
            .collect::<Vec<_>>(),
    )?;
    // The links again, in the generation as it now stands: what the kernel
    // resolves there is what the profile exposes. An installed package's link
    // to a file that was left out is left out with it.
    loop {
        let mut broken = None;
        for (index, file) in files.iter().enumerate() {
            if let Some(target) = &file.link
                && let Err(error) = check_link(destination, &file.path, Path::new(target))
            {
                if placing == Placing::Move {
                    return Err(error);
                }
                broken = Some(index);
                break;
            }
        }
        let Some(index) = broken else { break };
        fs::remove_file(destination.join(&files.remove(index).path))?;
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

fn finish_generation(
    root: &Path,
    pending: tempfile::TempDir,
    packages: BTreeMap<String, InstalledPackage>,
    schema: u32,
    previous: Option<&Path>,
) -> Result<()> {
    let mut owners = BTreeMap::<&str, &str>::new();
    for (name, package) in &packages {
        for file in package
            .files
            .iter()
            .filter(|file| !private(&file.path) && !desktop::database(&file.path))
        {
            if let Some(other) = owners.insert(&file.path, name) {
                bail!(
                    "package file conflict: {} is provided by both {other} and {name}",
                    file.path
                );
            }
        }
    }
    // A package link to a folder is one entry of the profile: nothing of
    // another package may be exposed below it (the profile's folders would
    // be made through the link, inside that package).
    for (file, name) in &owners {
        for ancestor in Path::new(file).ancestors().skip(1) {
            if let Some(other) = ancestor.to_str().and_then(|a| owners.get(a)) {
                bail!(
                    "package file conflict: {file} of {name} is below {}, a link of {other}",
                    ancestor.display()
                );
            }
        }
    }
    let all = commands(packages.values());
    let bin = root.join("profile/bin");
    let agents = profile_agents(pending.path(), &packages)?;
    let mut exposed = BTreeSet::new();
    for (name, package) in &packages {
        let own = commands([package]);
        let commands = desktop::Commands {
            bin: &bin,
            own: &own,
            all: &all,
            agents: &agents,
        };
        for file in package.files.iter().filter(|file| !private(&file.path)) {
            let file = file.path.as_str();
            // A damaged package's missing file has no place in the profile.
            if fs::symlink_metadata(pending.path().join(PACKAGES).join(name).join(file)).is_err() {
                continue;
            }
            // Of a database that several packages ship, the first stands
            // until the profile's own is made.
            if !exposed.insert(file) {
                continue;
            }
            let destination = pending.path().join(file);
            let parent = destination.parent().context("package file has no parent")?;
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o755)
                .create(parent)?;
            let package = pending.path().join(PACKAGES).join(name);
            if let Some(command) = agent_command(&agents, file) {
                agents::write(&destination, &agents::script(command, &package.join(file)))
                    .with_context(|| format!("cannot expose package file {file}"))?;
                continue;
            }
            if let Some(text) = desktop::entry(&package, file, &commands)? {
                desktop::write(&destination, &text)
                    .with_context(|| format!("cannot expose package file {file}"))?;
                continue;
            }
            // Everything else in the profile only links into its own immutable
            // package snapshots. Directory/file conflicts fail before profile activation.
            symlink(profile_link_target(name, file), &destination).with_context(|| {
                format!("cannot expose package file {file}; conflicting file or directory")
            })?;
        }
    }
    desktop::databases(pending.path(), &exposed)?;
    // Written back in the schema the store was found in (the two-release
    // rule): never schema 2 into a store that was schema 1.
    let mut receipt = serde_json::to_value(&Receipt {
        schema_version: schema,
        packages,
    })?;
    if schema < LINK_SCHEMA {
        receipt = lower_v1(receipt)?;
    }
    let receipt = serde_json::to_vec(&receipt)?;
    ensure!(
        receipt.len() as u64 <= MAX_RECEIPT,
        "installed package receipt is too large"
    );
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(pending.path().join(RECEIPT))?;
    file.write_all(&receipt)?;
    file.sync_all()?;
    fs::set_permissions(pending.path(), fs::Permissions::from_mode(0o755))?;
    let mut dirs = Vec::new();
    for entry in walkdir::WalkDir::new(pending.path())
        .follow_links(false)
        .contents_first(true)
    {
        let entry = entry?;
        if entry.file_type().is_dir() {
            dirs.push(entry.into_path());
        }
    }
    let dir_refs: Vec<(&Path, Option<(u32, std::time::SystemTime)>)> =
        dirs.iter().map(|p| (p.as_path(), None)).collect();
    crate::fsx::sync_new_directories(&dir_refs)?;
    let generation = pending.keep();
    File::open(root.join(GENERATIONS))?.sync_all()?;
    let target =
        PathBuf::from(GENERATIONS).join(generation.file_name().context("generation name missing")?);
    let temporary = tempfile::Builder::new()
        .prefix(".profile-")
        .tempfile_in(root)?
        .into_temp_path();
    fs::remove_file(&temporary)?;
    symlink(&target, &temporary)?;
    ensure!(
        profile_target(root)?.as_deref() == previous,
        "package profile changed during activation"
    );
    crate::cancellation::check()?;
    if previous.is_some() {
        fs::rename(&temporary, root.join("profile"))?;
    } else {
        let source = CString::new(temporary.as_os_str().as_bytes())?;
        let destination = CString::new(root.join("profile").as_os_str().as_bytes())?;
        let result = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                source.as_ptr(),
                libc::AT_FDCWD,
                destination.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if result != 0 {
            return Err(std::io::Error::last_os_error())
                .context("refusing to replace an existing unmanaged profile");
        }
    }
    File::open(root)?
        .sync_all()
        .context("profile activated, but syncing its directory failed")?;
    // Only now, with the new generation durably active, is the replaced one
    // deleted: a crash before this point leaves it whole, and a crash during
    // it leaves an inactive remnant that the next change's `sweep` deletes,
    // as it does one a running process still uses.
    if let Some(previous) = previous {
        delete_generation(root, &root.join(previous));
    }
    Ok(())
}

/// The commands of `commands` (package, command name) a system `PATH` folder
/// of the root `root` also holds (names only), each with the first such
/// folder in `PATH` order. The folders are resolved inside `root`, and one
/// folder reached by two names (`/bin -> usr/bin`) is looked at once, by its
/// own name rather than a link's. Folders that are missing or unreadable are
/// skipped: this only informs.
pub fn hidden_commands(root: &Path, commands: &[(String, String)]) -> Vec<Hidden> {
    use std::os::fd::AsRawFd;
    if commands.is_empty() {
        return Vec::new();
    }
    // (dev, ino) -> (name, whether that name is a link, descriptor)
    let mut folders: Vec<((u64, u64), &str, bool, std::os::fd::OwnedFd)> = Vec::new();
    for folder in SYSTEM_BIN {
        let Ok(fd) = crate::fsx::open_in_root(root, folder, libc::O_PATH | libc::O_DIRECTORY)
        else {
            continue;
        };
        let Ok(metadata) = fd.try_clone().map(File::from).and_then(|f| f.metadata()) else {
            continue;
        };
        let is_link = crate::fsx::open_in_root(root, folder, libc::O_PATH | libc::O_NOFOLLOW)
            .ok()
            .and_then(|fd| File::from(fd).metadata().ok())
            .is_some_and(|m| m.file_type().is_symlink());
        let key = (metadata.dev(), metadata.ino());
        match folders.iter_mut().find(|(k, ..)| *k == key) {
            Some(seen) => {
                if seen.2 && !is_link {
                    seen.1 = folder;
                    seen.2 = false;
                }
            }
            None => folders.push((key, folder, is_link, fd)),
        }
    }
    let mut found = Vec::new();
    for (package, command) in commands {
        let Ok(name) = CString::new(command.as_bytes()) else {
            continue;
        };
        for (_, folder, _, fd) in &folders {
            let mut stat: libc::stat = unsafe { std::mem::zeroed() };
            let present = unsafe {
                libc::fstatat(
                    fd.as_raw_fd(),
                    name.as_ptr(),
                    &mut stat,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } == 0;
            if present {
                found.push(Hidden {
                    package: package.clone(),
                    command: command.clone(),
                    hidden: format!("/{folder}/{command}"),
                });
                break;
            }
        }
    }
    found
}

/// The commands a system change exposes in the system profile of `root`
/// (`files`: the root-relative paths it writes, per package) that hide a
/// system command.
pub fn hidden_in_system_profile<'a>(
    root: &Path,
    files: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Vec<Hidden> {
    let bin = format!("{}/bin/", crate::system::PROFILE);
    let commands: Vec<(String, String)> = files
        .into_iter()
        .filter_map(|(package, path)| {
            let command = path.strip_prefix(&bin)?;
            (!command.contains('/')).then(|| (package.to_owned(), command.to_owned()))
        })
        .collect();
    hidden_commands(root, &commands)
}

fn profile_link_target(name: &str, file: &str) -> PathBuf {
    let mut target = PathBuf::new();
    for _ in 1..Path::new(file).components().count() {
        target.push("..");
    }
    target.push(PACKAGES);
    target.push(name);
    target.push(file);
    target
}
