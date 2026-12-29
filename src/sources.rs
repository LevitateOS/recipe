//! Where recipes come from beyond the folders on this computer.
//!
//! A source is a Git repository of recipes. Recipe holds one in either of two
//! ways, named by a small file per source:
//!
//! - a remote source (`files`, `branch`): only its published index is kept,
//!   fetched over HTTPS by `refresh`; a recipe's own files are downloaded when
//!   it is installed;
//! - a folder (`path`): a checkout Recipe reads as it is.
//!
//! The files live in `/usr/share/recipe/sources` (what the image ships) and in
//! `sources` under the package root (what its owner added; the same name
//! replaces a shipped one). Git is the author's tool: nothing here speaks it.
//!
//! An image also ships a copy of its sources, `NAME/` beside `NAME.toml`: the
//! published index and the files it lists. It stands in for the index until
//! one is fetched, and spares downloading a file it already holds, so the
//! shipped recipes install without a network.
//!
//! One more source is built in: [`RELEASE`], the group recipes of the system
//! release the root a system change targets runs, which that root carries as
//! base files in [`RELEASE_RECIPES`]. It is read from disk as it is, needs no
//! index and no refresh, and cannot be removed: a newer release replaces it.
//! System groups change only with a release (`docs/release-engineering.md`
//! in LevitateOS, section 8 item 7), so on such a root a name it carries is
//! its recipe, and a system group of a remote source is not installed. The
//! programs of the signed list also change between releases
//! ([`crate::program_updates`]).

use crate::catalog::{self, Published};
use crate::needs::ReadOnce;
use crate::program_updates::{KeptList, Offer};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

/// The sources an image ships when no install prefix holds them. `$RECIPE_SHIPPED_SOURCES` names another
/// folder, for trying an image's sources without being that image.
pub const SHIPPED: &str = "/usr/share/recipe/sources";
/// The name of the recipe folder: `--recipes-path` or the default.
pub const LOCAL: &str = "local";
/// The name of the release source: the group recipes of the system release
/// the target root runs.
pub const RELEASE: &str = "system";
/// Where a root carries its release's group recipes, relative to the root.
/// They are base files: the builder puts them there and each applied release
/// replaces them with its own.
pub const RELEASE_RECIPES: &str = "usr/lib/recipe/system-recipes";
/// Where release 1.0 carries them, and where its Recipe looks for those of
/// the release it applies. That Recipe takes the set-user-ID bits it lost
/// itself for an administrator's edit and stops at a group that has them, so
/// every release ships this folder empty: 1.0's Recipe then leaves all groups
/// as they are, and the new release's Recipe installs them
/// ([`unfinished`]). Read only in a root without [`RELEASE_RECIPES`].
pub const RELEASE_RECIPES_1_0: &str = "usr/lib/recipe/release-recipes";
/// Where an install medium and the system installed from it keep the recipes
/// of the programs the installer put in, the same recipes as the release's.
const MEDIUM_RECIPES: &str = "usr/lib/recsetup/default-set/recipes";

/// Where recupdate keeps the app updates whose signature it checked, one
/// folder per release serial, relative to the root whose `/var` it is.
pub const APP_UPDATES: &str = "var/lib/recupdate/app-updates";
/// The record recupdate writes beside the recipe files of an app update.
const APP_UPDATE_RECORD: &str = "update.json";
/// The only programs an app update may change between two releases (the owner,
/// 2026-12-21, 2026-12-22 and 2026-12-26): Firefox, the [`TOOLS`], and the
/// groups that are programs of our own: recfirewall, reclogin, the Recipe and
/// Recdirstat apps, and recweb. A group's update is its whole recipe, as
/// Firefox's is: the package keeps its name and owns the files before and
/// after. recupdate has the same list.
pub const APP_UPDATE_NAMES: [&str; 13] = [
    "firefox",
    "firewall",
    "login-screen",
    "rec-apps",
    "recab",
    "recab-gui",
    "recagent",
    "recboot",
    "recipe",
    "recmcp",
    "recupdate",
    "updater-gui",
    "web-console",
];
/// One of the system's own tools: files of the root's base, not of a package.
pub struct Tool {
    pub name: &'static str,
    /// Its programs. Every update brings all of them.
    pub programs: &'static [&'static str],
    /// Its other files of the base that nobody edits (`/usr`). An update brings
    /// the ones that changed.
    pub own: &'static [&'static str],
    /// Files of its own that the installer put into this kind of installation
    /// alone, so that no package owns them. An update brings them, and they are
    /// replaced only where they are there.
    pub placed: &'static [&'static str],
}

impl Tool {
    /// Whether an update of this tool may bring the file `path`.
    pub fn brings(&self, path: &str) -> bool {
        [self.programs, self.own, self.placed]
            .iter()
            .any(|files| files.contains(&path))
    }
}

/// The system's own tools and the files of each. They are files of the root's
/// base: a signed update of one takes exactly these over from the base
/// ([`crate::system::plan`]), and the next release's base takes them back
/// ([`crate::system::plan_base`]). `cargo xtask release app-update` has the
/// same names and paths.
const TOOLS: [Tool; 8] = [
    Tool {
        name: "recab",
        programs: &["usr/bin/recab"],
        own: &[],
        placed: &[],
    },
    Tool {
        name: "recab-gui",
        programs: &[
            "usr/bin/recab-gui",
            "usr/share/polkit-1/actions/org.levitateos.recab.policy",
        ],
        own: &[],
        placed: &[
            "usr/share/applications/org.levitateos.recab.desktop",
            "usr/share/icons/hicolor/scalable/apps/org.levitateos.recab.svg",
        ],
    },
    Tool {
        name: "recagent",
        programs: &[
            "usr/bin/recagent",
            "usr/libexec/recagent/recagent-check",
            "usr/libexec/recagent/recagent-launcher",
            "usr/libexec/recagent/recagent-start",
        ],
        own: &[
            "usr/lib/systemd/system/recagent.socket",
            "usr/lib/systemd/system/recagent@.service",
            "usr/lib/systemd/system/recagent-stop.socket",
            "usr/lib/systemd/system/recagent-stop@.service",
            "usr/lib/systemd/system/recagent-rules.socket",
            "usr/lib/systemd/system/recagent-watch.path",
            "usr/lib/systemd/system/recagent-watch.service",
            "usr/lib/tmpfiles.d/recagent.conf",
            "usr/share/polkit-1/actions/org.levitateos.recagent.policy",
        ],
        placed: &[],
    },
    Tool {
        name: "recboot",
        programs: &["usr/bin/recboot"],
        // rec-power is in AcornOS's base alone.
        own: &[
            "usr/bin/rec-power",
            "usr/lib/systemd/system/recboot-refresh.service",
        ],
        placed: &[],
    },
    Tool {
        name: "recipe",
        programs: &["usr/bin/recipe", "usr/libexec/recipe/recipe-ginux-guard"],
        own: &["usr/lib/environment.d/50-recipe.conf"],
        placed: &[],
    },
    Tool {
        name: "recmcp",
        programs: &["usr/bin/recmcp"],
        own: &[
            "usr/lib/systemd/user/recmcp-connect.path",
            "usr/lib/systemd/user/recmcp-connect.service",
        ],
        placed: &[],
    },
    Tool {
        name: "recupdate",
        programs: &["usr/bin/recupdate"],
        own: &[
            "usr/lib/systemd/system/recupdate-after-update.service",
            "usr/lib/systemd/system/recupdate-notice.service",
            "usr/lib/systemd/system/recupdate-notice.timer",
        ],
        placed: &[],
    },
    Tool {
        name: "updater-gui",
        programs: &[
            "usr/bin/updater-gui",
            "usr/share/polkit-1/actions/org.levitateos.updater.policy",
        ],
        own: &[],
        placed: &[
            "usr/share/applications/org.levitateos.updater.desktop",
            "usr/share/icons/hicolor/scalable/apps/org.levitateos.updater.svg",
        ],
    },
];

/// The system tool `name`; None for any other name.
pub fn tool(name: &str) -> Option<&'static Tool> {
    TOOLS.iter().find(|tool| tool.name == name)
}

/// The system tools the base in `receipt` holds as the release brought them.
/// None where the root has a list of its own programs: there they are packages
/// ([`crate::own_programs`]).
pub fn base_tools(receipt: &crate::system::Receipt) -> impl Iterator<Item = &'static str> {
    let base = receipt
        .packages
        .get(crate::system::BASE_PACKAGE)
        .filter(|_| receipt.own.is_none());
    TOOLS
        .iter()
        .filter(move |tool| {
            base.is_some_and(|base| {
                tool.programs
                    .iter()
                    .all(|path| base.files.contains_key(*path))
            })
        })
        .map(|tool| tool.name)
}

/// The signed app updates recupdate kept for one release: read no more, as
/// [`crate::program_updates`] took their place.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct AppUpdates {
    path: PathBuf,
    /// Recipe name to the program's own version ("162.0.2").
    apps: BTreeMap<String, String>,
}

/// The release source of one root: its folder of group recipes, and the
/// release it belongs to.
#[derive(Debug, Clone)]
pub struct Release {
    pub path: PathBuf,
    /// "<OS name> <release version>", as a person reads it.
    pub title: String,
    /// The release's `os` and `version`, from the root's
    /// `usr/lib/levitate/release.json`; None when the root records none.
    pub os: Option<String>,
    pub version: Option<String>,
    pub serial: Option<u64>,
    /// The root's own programs, when it has a list of them.
    own: Option<crate::own_programs::List>,
    /// The signed list of program updates that counts for this root
    /// ([`Release::with_updates`]).
    updates: Option<Box<KeptList>>,
}

/// The os-release `NAME` of the root at `root`.
fn os_name(root: &Path) -> Option<String> {
    ["etc/os-release", "usr/lib/os-release"]
        .iter()
        .find_map(|file| {
            let text = std::fs::read_to_string(root.join(file)).ok()?;
            text.lines().find_map(|line| {
                let value = line.trim().strip_prefix("NAME=")?;
                let value = value.trim().trim_matches(['"', '\'']).trim();
                (!value.is_empty()).then(|| value.to_owned())
            })
        })
}

impl Release {
    /// The release source of the root at `root`, when it carries one.
    pub fn of(root: &Path) -> Option<Release> {
        let path = [RELEASE_RECIPES, RELEASE_RECIPES_1_0]
            .iter()
            .map(|folder| root.join(folder))
            .find(|path| path.is_dir())?;
        let installed = crate::release::installed(root).ok().flatten();
        let name = os_name(root)
            .or_else(|| installed.as_ref().map(|release| release.os.clone()))
            .unwrap_or_else(|| "This system".to_owned());
        let title = match &installed {
            Some(release) => format!("{name} {}", release.version),
            None => name,
        };
        Some(Release {
            path,
            title,
            os: installed.as_ref().map(|release| release.os.clone()),
            serial: installed.as_ref().map(|release| release.serial),
            version: installed.map(|release| release.version),
            own: std::fs::read_to_string(root.join(crate::own_programs::LIST))
                .ok()
                .and_then(|text| crate::own_programs::List::parse(&text).ok()),
            updates: None,
        })
    }

    /// With the signed program updates `state_root`'s `/var` holds that count
    /// for this release, the one of the root at `root`. A list that does not
    /// pass the checks is not used, and said once.
    pub fn with_updates(mut self, root: &Path, state_root: &Path) -> Release {
        static TOLD: std::sync::Once = std::sync::Once::new();
        let kept = crate::program_updates::kept(root, state_root).unwrap_or_else(|error| {
            TOLD.call_once(|| {
                crate::core::output::warning(&format!(
                    "the program updates kept on this computer are not used: {error:#}"
                ));
            });
            None
        });
        self.updates = kept.map(Box::new);
        self
    }

    /// The signed list of program updates that counts here.
    pub fn updates(&self) -> Option<&KeptList> {
        self.updates.as_deref()
    }

    /// Whether the root says which programs are its own. One of the release
    /// before has them in its base and takes no update of those.
    pub fn lists_own_programs(&self) -> bool {
        self.own.is_some()
    }

    /// What the signed list says of `name`, whether or not this root can have
    /// it.
    pub fn listed(&self, name: &str) -> Option<&Offer> {
        self.updates.as_ref()?.programs.get(name)
    }

    /// The signed update of a program this release carries, when it is newer
    /// than the release's own. It can need a newer release than this one.
    pub fn offer(&self, name: &str) -> Option<&Offer> {
        let offer = self.listed(name)?;
        let file = self.own(name)?;
        let own = match &self.own {
            None if tool(name).is_some() => return None,
            list => list.as_ref().and_then(|list| list.program(name)),
        };
        let version = match own {
            Some(program) => program.version.clone(),
            None => crate::needs::declaration(&file, Some(&self.path))
                .ok()?
                .version()?
                .to_owned(),
        };
        crate::updates::is_newer(&offer.version, &version).then_some(offer)
    }

    /// The programs of `receipt` a newer signed version waits for: name,
    /// installed version and what the list says. A version that needs a newer
    /// release than this one is among them ([`Release::takes`]).
    pub fn waiting<'a>(
        &'a self,
        receipt: &'a crate::system::Receipt,
    ) -> Vec<(&'a str, &'a str, &'a Offer)> {
        self.updates
            .iter()
            .flat_map(|kept| kept.programs.keys())
            .filter_map(|name| {
                let package = receipt.packages.get(name)?;
                let offer = self.offer(name)?;
                crate::updates::is_newer(&offer.version, &package.version).then_some((
                    name.as_str(),
                    package.version.as_str(),
                    offer,
                ))
            })
            .collect()
    }

    /// Whether `file` is a recipe of the signed list that counts here.
    pub fn signs(&self, file: &Path) -> bool {
        self.updates.as_ref().is_some_and(|kept| {
            file.file_name().is_some_and(|name| {
                kept.path.join(name).canonicalize().ok() == file.canonicalize().ok()
                    && file.is_file()
            })
        })
    }

    /// Whether this release is new enough for `offer`.
    pub fn takes(&self, offer: &Offer) -> bool {
        self.serial.is_some_and(|serial| serial >= offer.min_serial)
    }

    /// Whether the release's recipe of this name is the recipe a package
    /// with this `recipe_digest` was produced from: the same content,
    /// wherever that package's copy lay (the install medium, an earlier
    /// root's release recipes).
    pub fn carries_same(&self, name: &str, recipe_digest: &str) -> bool {
        self.own(name)
            .and_then(|file| crate::needs::declaration(&file, Some(&self.path)).ok())
            .and_then(|declaration| declaration.producer_digest().ok())
            .is_some_and(|digest| digest == recipe_digest)
    }

    /// The recipe a system change takes for this name: a newer signed
    /// update's, else the release's own.
    pub fn carries(&self, name: &str) -> Option<PathBuf> {
        self.update(name)
            .map(|(file, _)| file)
            .or_else(|| self.own(name))
    }

    /// The signed update of a program this release carries, when its recipe is
    /// here, it is newer than the release's own and works on this release: the
    /// recipe and the program's version.
    pub fn update(&self, name: &str) -> Option<(PathBuf, &str)> {
        let offer = self
            .offer(name)
            .filter(|offer| offer.here && self.takes(offer))?;
        let folder = &self.updates.as_ref()?.path;
        Some((folder.join(format!("{name}.rhai")), &offer.version))
    }

    /// Where the recipe `file` finds what it needs and imports when that is not
    /// beside it: beside a signed update lie only other updates, and the rest is
    /// the release's.
    pub fn search(&self, file: &Path) -> PathBuf {
        match file.parent() {
            Some(folder) if !is_signed_update(file) => folder.to_owned(),
            _ => self.path.clone(),
        }
    }

    /// Whether `package` came with a signed update and stays when this release
    /// is installed again: one of the root's own programs while it is newer
    /// than the release's, any other while its update is not from before the
    /// release.
    pub fn updated(&self, package: &crate::system::Package) -> bool {
        if self.serial.is_some() && app_update_serial(&package.recipe) == self.serial {
            return true;
        }
        if crate::program_updates::number(&package.recipe).is_none() {
            return false;
        }
        match self.own.as_ref().and_then(|own| own.program(&package.name)) {
            Some(own) => crate::updates::is_newer(&package.version, &own.version),
            None => {
                self.serial.is_some()
                    && crate::program_updates::serial(&package.recipe) >= self.serial
            }
        }
    }

    /// The release's own recipe of this name, if it carries one.
    pub fn own(&self, name: &str) -> Option<PathBuf> {
        if !catalog::is_file_name(name) {
            return None;
        }
        let file = self.path.join(format!("{name}.rhai"));
        file.is_file().then_some(file)
    }

    /// The packages of `receipt` this release has a changed recipe for. One
    /// that came with a signed update and stays ([`Release::updated`]) never
    /// counts: it is no part of the release.
    pub fn changes(&self, receipt: &crate::system::Receipt) -> Vec<String> {
        self.changes_but(receipt, |package| self.updated(package))
    }

    /// [`Release::changes`], where `stays` says what stays.
    pub fn changes_but(
        &self,
        receipt: &crate::system::Receipt,
        stays: impl Fn(&crate::system::Package) -> bool,
    ) -> Vec<String> {
        crate::release::groups(receipt)
            .into_iter()
            .filter(|name| {
                let package = &receipt.packages[name];
                self.own(name).is_some()
                    && !stays(package)
                    && !self.carries_same(name, &package.recipe_digest)
            })
            .collect()
    }
}

/// The packages the root at `root` still holds from an earlier release than
/// the one its base is of: installed from a release's recipe, and the root's
/// release has a changed recipe of that name. Empty once the release is
/// installed as a whole. A package of a recipe of the person's own is not
/// one, whatever its name.
pub fn unfinished(root: &Path, receipt: &crate::system::Receipt) -> Vec<String> {
    let Some(release) = Release::of(root) else {
        return Vec::new();
    };
    let mut names = release.changes(receipt);
    names.retain(|name| from_release(&receipt.packages[name].recipe));
    names
}

/// A recipe file recorded earlier, as a root whose release is `release` has it
/// now: a release's copy is the root's current release's of that name when the
/// recorded one is gone (each release replaces the folder of them). An app
/// update is taken only as it is kept for that release now, else the release's
/// own recipe is.
pub fn recorded(recipe: &Path, release: Option<&Release>) -> PathBuf {
    let update = app_update_serial(recipe).is_some();
    if (update || !recipe.is_file())
        && from_release(recipe)
        && let Some(name) = recipe.file_stem().and_then(|name| name.to_str())
        && let Some(release) = release
        && let Some(current) = if update {
            release.carries(name)
        } else {
            release.own(name)
        }
    {
        return current;
    }
    recipe.to_owned()
}

/// Whether a file the published `entry` lists after its recipe is not as it
/// lies beside `recipe`, a copy fetched from the same source, for itself or for
/// a recipe that needs it: a source can correct the pins alone. A name the release source holds is not compared: its
/// file can have taken the place of the source's.
pub fn other_beside(entry: &serde_json::Value, recipe: &Path, release: Option<&Release>) -> bool {
    recipe.is_file()
        && folder_origin(recipe).is_some_and(|origin| entry["source"] == origin.source.as_str())
        && entry["files"]
            .as_array()
            .into_iter()
            .flatten()
            .skip(1)
            .filter_map(|file| Some((file["path"].as_str()?, &file["sha256"])))
            .filter(|(path, _)| !release.is_some_and(|release| release.path.join(path).is_file()))
            .any(|(path, sha256)| {
                !std::fs::read(recipe.with_file_name(path))
                    .is_ok_and(|bytes| *sha256 == hex::encode(Sha256::digest(bytes)).as_str())
            })
}

/// The serial of the release the recipe file `recipe` is an app update of,
/// when it lies where recupdate keeps those.
pub fn app_update_serial(recipe: &Path) -> Option<u64> {
    let folder = recipe.parent()?;
    let name = recipe.file_stem()?.to_str()?;
    (APP_UPDATE_NAMES.contains(&name) && folder.parent()?.ends_with("recupdate/app-updates"))
        .then(|| folder.file_name()?.to_str()?.parse().ok())
        .flatten()
}

/// Whether the recipe file `recipe` lies where a signed update of a program
/// is kept, or where an earlier recupdate kept one. Its signature is checked
/// where it is used ([`crate::program_updates`]).
pub fn is_signed_update(recipe: &Path) -> bool {
    crate::program_updates::number(recipe).is_some() || app_update_serial(recipe).is_some()
}

/// Read the app updates kept for `release` in `state_root`'s `/var`. recupdate
/// checked their signature; here they count only when nobody but root can have
/// written them since, and the files are the ones its record names.
#[allow(dead_code)]
fn app_updates(state_root: &Path, release: &Release) -> Result<Option<AppUpdates>> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    #[derive(Deserialize)]
    struct Record {
        schema: u32,
        os: String,
        serial: u64,
        apps: Vec<App>,
    }
    #[derive(Deserialize)]
    struct App {
        name: String,
        app_version: String,
        /// File name to SHA-256.
        files: BTreeMap<String, String>,
    }
    let Some(serial) = release.serial else {
        return Ok(None);
    };
    let path = state_root.join(APP_UPDATES).join(serial.to_string());
    if std::fs::symlink_metadata(&path).is_err() {
        return Ok(None);
    }
    let only_root = |path: &Path, metadata: &std::fs::Metadata| {
        ensure!(
            metadata.uid() == 0 && metadata.mode() & 0o022 == 0,
            "{} can be changed by others than root",
            path.display()
        );
        Ok(())
    };
    for folder in path
        .ancestors()
        .take_while(|folder| folder.starts_with(state_root))
    {
        let metadata = std::fs::symlink_metadata(folder)
            .with_context(|| format!("cannot read {}", folder.display()))?;
        ensure!(metadata.is_dir(), "{} is not a folder", folder.display());
        only_root(folder, &metadata)?;
    }
    let read = |name: &str| -> Result<Vec<u8>> {
        let file = path.join(name);
        let mut open = std::fs::File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&file)
            .with_context(|| format!("cannot read {}", file.display()))?;
        let metadata = open.metadata()?;
        ensure!(metadata.is_file(), "{} is not a file", file.display());
        only_root(&file, &metadata)?;
        let mut bytes = Vec::new();
        open.read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let record: Record = serde_json::from_slice(&read(APP_UPDATE_RECORD)?)
        .with_context(|| format!("{} is not a record of app updates", path.display()))?;
    ensure!(
        record.schema == 1 && record.serial == serial && Some(&record.os) == release.os.as_ref(),
        "{} is not for this release",
        path.display()
    );
    let mut known = vec![APP_UPDATE_RECORD.to_owned()];
    let mut apps = BTreeMap::new();
    for app in record.apps {
        // recupdate can be the newer of the two and know a name this Recipe
        // does not: that one is not used, and the others still are.
        if !APP_UPDATE_NAMES.contains(&app.name.as_str()) {
            known.extend(app.files.into_keys());
            continue;
        }
        // Only a recipe that names packages has a pins file.
        let pins = format!("{}.pins", app.name);
        let pins = app.files.contains_key(&pins).then_some(pins);
        for file in std::iter::once(format!("{}.rhai", app.name)).chain(pins) {
            ensure!(
                app.files.get(&file) == Some(&hex::encode(Sha256::digest(read(&file)?))),
                "{} is not the file recupdate checked",
                path.join(&file).display()
            );
            known.push(file);
        }
        apps.insert(app.name, app.app_version);
    }
    // A file beside a recipe is found before the release's of that name.
    for item in std::fs::read_dir(&path)? {
        let name = item?.file_name();
        ensure!(
            known.iter().any(|known| name == known.as_str()),
            "{} holds {name:?}, which no app update brought",
            path.display()
        );
    }
    Ok(Some(AppUpdates { path, apps }))
}

/// Whether a catalog entry (`list --json`, or a published index) is a system
/// group: `ABOUT.kind` `system`, or `library` with a `system` output.
pub fn is_system_group(entry: &serde_json::Value) -> bool {
    let kind = entry["about"]["kind"].as_str();
    let system_output = entry["needs"]["outputs"].get("system").is_some();
    kind == Some("system") || (kind == Some("library") && system_output)
}

/// Why a remote source's recipe is not installed on a root with a release
/// source, in one sentence; None when nothing stops it: an entry the release
/// carries by name, or a system group the release does not carry.
pub fn release_refusal(entry: &serde_json::Value, release: &Release) -> Option<String> {
    let name = entry["name"].as_str().unwrap_or_default();
    if release.own(name).is_some() {
        return Some(format!(
            "{name} comes with this system's release, {}, as {RELEASE}:{name}, which is the copy installed here; a newer system release{} brings a newer one.",
            release.title,
            if APP_UPDATE_NAMES.contains(&name) {
                " or a signed update of it (`recipe refresh system` looks for one)"
            } else {
                ""
            }
        ));
    }
    is_system_group(entry).then(|| format!(
        "{name} is a system group, which comes only with a system release ({} here) and is not installed from a catalog; a newer system release brings newer groups, and a recipe folder of your own (recipe source add --path FOLDER) can hold your own recipe for it.",
        release.title
    ))
}

/// Whether a recipe file is a release's copy: in a root's release recipes,
/// among those an installer put in, or unpacked from a release's
/// `recipes.tar.zst` by an `apply-release` (`/var/lib/recipe/release/SERIAL/`),
/// or a signed update of one ([`is_signed_update`]).
/// A package installed from another copy of the same recipe is the release's
/// too: [`installed_from_release`].
pub fn from_release(recipe: &Path) -> bool {
    let Some(folder) = recipe.parent() else {
        return false;
    };
    [RELEASE_RECIPES, RELEASE_RECIPES_1_0, MEDIUM_RECIPES]
        .iter()
        .any(|copies| folder.ends_with(copies))
        || folder
            .parent()
            .is_some_and(|parent| parent.ends_with("recipe/release"))
        || is_signed_update(recipe)
}

/// Whether an installed package came from a release's recipes: its recipe
/// file was a release's copy ([`from_release`]), or the root's release
/// carries a recipe of its name with the content it was produced from
/// ([`Release::carries_same`]), wherever the copy it was installed from lay.
pub fn installed_from_release(package: &crate::system::Package, release: Option<&Release>) -> bool {
    from_release(&package.recipe)
        || release
            .is_some_and(|release| release.carries_same(&package.name, &package.recipe_digest))
}

const INDEX_LIMIT: u64 = 32 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Declared {
    #[serde(skip_serializing_if = "Option::is_none")]
    files: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<PathBuf>,
    #[serde(default = "yes", skip_serializing_if = "Clone::clone")]
    enabled: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone)]
pub enum Kind {
    /// `files` is an address with `{rev}` and `{path}` in it.
    Remote {
        files: String,
        branch: String,
    },
    Folder {
        path: PathBuf,
    },
    /// The built-in [`RELEASE`] source: read from disk, never fetched.
    Release(Release),
}

#[derive(Debug, Clone)]
pub struct Source {
    pub name: String,
    pub kind: Kind,
}

/// A file that could not be used, for the person to repair.
pub struct Problem {
    pub path: PathBuf,
    pub problem: String,
}

/// What is kept of a remote source between refreshes.
pub struct Kept {
    pub index: Option<Published>,
    /// When the index was fetched, in seconds since 1970.
    pub checked: Option<u64>,
    /// Why the last refresh failed, or why the kept index cannot be used.
    pub problem: Option<String>,
}

/// One source as `list --json` shows it.
pub struct Listing {
    pub about: serde_json::Value,
    pub recipes: Vec<serde_json::Value>,
    pub problems: Vec<Problem>,
}

/// A recipe found by its bare name. A remote source has no path for it.
pub struct Found {
    pub source: String,
    pub path: Option<PathBuf>,
}

/// Where a fetched recipe came from; kept beside it and in the receipt.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    pub recipe: String,
    pub source: String,
    /// The commit of the source the recipe file was fetched at.
    pub commit: String,
    /// Of the recipe file.
    pub sha256: String,
}

const ORIGIN_FILE: &str = ".origin.json";

/// What a recipe of a remote source is fetched for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// To run and keep: the index is fetched first, and the copy is kept
    /// under the package root for as long as the package is installed.
    Install,
    /// To read: the kept index will do, and the copy goes into the cache.
    Look,
}

pub enum Removed {
    Gone,
    /// A shipped source cannot be deleted; this file switches it off.
    SwitchedOff(PathBuf),
}

pub struct Sources {
    store: PathBuf,
    shipped: PathBuf,
    fetched: PathBuf,
    /// Where indexes are kept for everyone who uses this package root: in
    /// itself. None for a person's own store.
    shared: Option<PathBuf>,
    /// This person's own cache; root has none. Beside a shared place it takes
    /// what this person may not write there.
    own: Option<PathBuf>,
    /// Finds the release source to use, when it is first needed (finding the
    /// other root of an A/B system asks recab).
    find_release: Option<Box<dyn Fn() -> Option<Release>>>,
    release: std::cell::OnceCell<Option<Release>>,
    /// For a system change: only the shared indexes count, and a needed recipe
    /// the release source carries comes from the release, not from the remote
    /// source (see [`Sources::fetch`]).
    system: bool,
}

/// One file of a fetched recipe: where it is downloaded from and what it
/// must be.
struct Wanted {
    address: String,
    sha256: String,
    bytes: u64,
}

/// Whether this process may write in `folder`, or make it where it is not.
fn may_write(folder: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Some(there) = folder.ancestors().find(|folder| folder.exists()) else {
        return false;
    };
    std::ffi::CString::new(there.as_os_str().as_bytes()).is_ok_and(|path| unsafe {
        libc::faccessat(
            libc::AT_FDCWD,
            path.as_ptr(),
            libc::W_OK | libc::X_OK,
            libc::AT_EACCESS,
        ) == 0
    })
}

fn reserved(name: &str) -> bool {
    name == LOCAL || name == RELEASE
}

fn is_rev(rev: &str) -> bool {
    !rev.is_empty()
        && !rev.contains("..")
        && rev
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._/-".contains(&byte))
}

/// HTTPS, or plain HTTP to this computer for trying a source out.
fn check_address(address: &str) -> Result<()> {
    if address.starts_with("https://") {
        return Ok(());
    }
    let loopback = address.strip_prefix("http://").is_some_and(|rest| {
        let authority = rest.split('/').next().unwrap_or_default();
        let host = match authority.strip_prefix('[') {
            Some(bracketed) => bracketed.split(']').next().unwrap_or_default(),
            None => authority.split(':').next().unwrap_or_default(),
        };
        !authority.contains('@') && matches!(host, "127.0.0.1" | "localhost" | "::1")
    });
    ensure!(
        loopback,
        "a source is fetched over https:// (http:// only from this computer), got {address}"
    );
    Ok(())
}

fn check_pattern(files: &str) -> Result<()> {
    check_address(files)?;
    ensure!(
        files.matches("{rev}").count() == 1
            && files.matches("{path}").count() == 1
            && files.matches(['{', '}']).count() == 4,
        "a source's address holds {{rev}} and {{path}} once each, as in https://example.org/recipes/raw/{{rev}}/{{path}}; got {files}"
    );
    Ok(())
}

/// The address pattern for what `source add` was given: a pattern as it is,
/// or the address of a repository on a forge whose file addresses are known.
fn pattern(address: &str) -> Result<String> {
    if address.contains("{rev}") || address.contains("{path}") {
        check_pattern(address)?;
        return Ok(address.to_owned());
    }
    let repository = address.trim_end_matches('/');
    let repository = repository.strip_suffix(".git").unwrap_or(repository);
    let files = if let Some(rest) = repository.strip_prefix("https://github.com/") {
        ensure!(
            rest.split('/').count() == 2,
            "a GitHub repository is https://github.com/OWNER/NAME, got {address}"
        );
        format!("https://raw.githubusercontent.com/{rest}/{{rev}}/{{path}}")
    } else if repository.starts_with("https://gitlab.com/") {
        format!("{repository}/-/raw/{{rev}}/{{path}}")
    } else {
        bail!(
            "recipe knows where files are on github.com and gitlab.com only\nNext: give the address files are fetched from, with {{rev}} and {{path}} in it, such as https://example.org/OWNER/NAME/raw/{{rev}}/{{path}}"
        );
    };
    check_pattern(&files)?;
    Ok(files)
}

/// A name beside `path` that only this process writes.
fn temporary(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{}.new", std::process::id()));
    name.into()
}

/// At most `limit` bytes of what is at an address, and one more when there
/// is more, so the caller can tell.
fn fetch(address: &str, limit: u64) -> Result<Vec<u8>> {
    check_address(address)?;
    let response = ureq::AgentBuilder::new()
        .https_only(address.starts_with("https://"))
        .redirects(5)
        .timeout_connect(crate::helpers::acquire::net::CONNECT_TIMEOUT)
        .timeout(Duration::from_secs(120))
        .build()
        .get(address)
        .set("User-Agent", "recipe")
        .call()
        .map_err(|error| match error {
            ureq::Error::Status(404, _) => anyhow::anyhow!("{address} does not exist"),
            // ureq's message starts with the address.
            error => anyhow::anyhow!("cannot fetch {error}"),
        })?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("cannot read {address}"))?;
    Ok(bytes)
}

fn fetch_index(files: &str, branch: &str) -> Result<(String, Published)> {
    let address = files
        .replace("{rev}", branch)
        .replace("{path}", catalog::INDEX_FILE);
    let bytes = fetch(&address, INDEX_LIMIT)?;
    ensure!(
        bytes.len() as u64 <= INDEX_LIMIT,
        "{address} is larger than {INDEX_LIMIT} bytes"
    );
    let text = String::from_utf8(bytes).with_context(|| format!("{address} is not text"))?;
    let published = catalog::published(&text).with_context(|| {
        format!("{address} is not a usable index; a source publishes one with 'recipe index'")
    })?;
    Ok((text, published))
}

fn read(path: &Path) -> Result<Declared> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("{} does not name a source", path.display()))
}

fn kind(declared: Declared) -> Result<Option<Kind>> {
    if !declared.enabled {
        return Ok(None);
    }
    match (declared.files, declared.path) {
        (Some(files), None) => {
            check_pattern(&files)?;
            let branch = declared.branch.unwrap_or_else(|| "main".to_owned());
            ensure!(
                is_rev(&branch),
                "branch {branch:?} cannot go into an address"
            );
            Ok(Some(Kind::Remote { files, branch }))
        }
        (None, Some(path)) => {
            ensure!(declared.branch.is_none(), "a folder has no branch");
            ensure!(
                path.is_absolute(),
                "path must be absolute, got {}",
                path.display()
            );
            Ok(Some(Kind::Folder { path }))
        }
        _ => bail!("a source has either `files` (a remote source) or `path` (a folder)"),
    }
}

impl Sources {
    /// `package_root` is whose software this is: root's store or a person's.
    /// A person's own store keeps the fetched indexes in their cache. Any
    /// other (the system's `/var/lib/recipe`, a chosen package root) keeps
    /// them in itself, readable by everyone; a person who may not write there
    /// keeps what they fetch in their cache, and uses the newer of the two.
    /// Root never reads a person's cache, whatever its HOME is.
    pub fn new(package_root: &Path) -> Self {
        let person = unsafe { libc::geteuid() } != 0;
        let theirs =
            person && dirs::data_dir().is_some_and(|data| data.join("recipe") == package_root);
        Self {
            store: package_root.join("sources"),
            fetched: package_root.join("fetched"),
            shared: (!theirs).then(|| package_root.join("indexes")),
            own: person
                .then(dirs::cache_dir)
                .flatten()
                .map(|cache| cache.join("recipe/sources")),
            shipped: std::env::var_os("RECIPE_SHIPPED_SOURCES")
                .map_or_else(crate::runtime::shipped_sources, PathBuf::from),
            find_release: None,
            release: std::cell::OnceCell::new(),
            system: false,
        }
    }

    /// For a system change, and for telling what one would do: the shared
    /// indexes are the only ones, since root reads no person's cache, and a
    /// recipe fetched from a remote source takes every
    /// recipe it needs that the release source carries from the release, so a
    /// catalog's copy of a system group is never written over the release's.
    pub fn for_system_change(mut self) -> Self {
        self.system = true;
        self
    }

    /// With the release source `find` gives: that of the root a system change
    /// targets. Without this there is no release source.
    pub fn with_release(mut self, find: impl Fn() -> Option<Release> + 'static) -> Self {
        self.find_release = Some(Box::new(find));
        self.release = std::cell::OnceCell::new();
        self
    }

    /// The release source, when the target root carries one.
    pub fn release(&self) -> Option<&Release> {
        self.release
            .get_or_init(|| self.find_release.as_ref().and_then(|find| find()))
            .as_ref()
    }

    /// Every source that is switched on, by name, and the files that could
    /// not be read. One bad file does not hide the others.
    pub fn all(&self) -> (Vec<Source>, Vec<Problem>) {
        let mut files = BTreeMap::new();
        for folder in [&self.shipped, &self.store] {
            for item in std::fs::read_dir(folder).into_iter().flatten().flatten() {
                let path = item.path();
                if path
                    .extension()
                    .is_some_and(|extension| extension == "toml")
                    && let Some(name) = path.file_stem().and_then(|stem| stem.to_str())
                {
                    files.insert(name.to_owned(), path);
                }
            }
        }
        let mut sources = Vec::new();
        let mut problems = Vec::new();
        if let Some(release) = self.release() {
            sources.push(Source {
                name: RELEASE.to_owned(),
                kind: Kind::Release(release.clone()),
            });
        }
        for (name, path) in files {
            let read = || -> Result<Option<Kind>> {
                ensure!(
                    catalog::is_source_name(&name) && !reserved(&name),
                    "{name:?} cannot name a source"
                );
                kind(read(&path)?)
            };
            match read() {
                Ok(Some(kind)) => sources.push(Source { name, kind }),
                Ok(None) => {}
                Err(error) => problems.push(Problem {
                    path,
                    problem: format!("{error:#}"),
                }),
            }
        }
        (sources, problems)
    }

    pub fn get(&self, name: &str) -> Result<Source> {
        let (sources, problems) = self.all();
        if let Some(source) = sources.into_iter().find(|source| source.name == name) {
            return Ok(source);
        }
        if let Some(problem) = problems
            .iter()
            .find(|problem| problem.path.file_stem().is_some_and(|stem| stem == name))
        {
            bail!("{}: {}", problem.path.display(), problem.problem);
        }
        bail!("no source named {name}\nNext: 'recipe source list' shows the sources.");
    }

    /// The copy the image ships of this source, when the image's own file
    /// names the same address: a replaced source is another source.
    fn shipped_copy(&self, source: &Source) -> Option<PathBuf> {
        let Kind::Remote { files, branch } = &source.kind else {
            return None;
        };
        let named = read(&self.shipped.join(format!("{}.toml", source.name))).ok()?;
        let same = matches!(
            kind(named),
            Ok(Some(Kind::Remote { files: shipped, branch: shipped_branch }))
                if shipped == *files && shipped_branch == *branch
        );
        let folder = self.shipped.join(&source.name);
        (same && folder.join(catalog::INDEX_FILE).is_file()).then_some(folder)
    }

    /// Where indexes are read from.
    fn places(&self) -> Vec<&Path> {
        let own = self
            .own
            .as_deref()
            .filter(|_| self.shared.is_none() || !self.system);
        self.shared.as_deref().into_iter().chain(own).collect()
    }

    /// Where a remote source's index is kept in `place`. The address is part
    /// of it, so two stores naming different sources alike do not mix.
    fn kept_folder(place: &Path, source: &Source) -> Result<PathBuf> {
        let Kind::Remote { files, branch } = &source.kind else {
            bail!("{} is a folder; recipe reads it as it is", source.name);
        };
        let key = hex::encode(Sha256::digest(format!("{files}\n{branch}")));
        Ok(place.join(format!("{}-{}", source.name, &key[..12])))
    }

    /// Where this process keeps what it fetches of a source: the shared
    /// place, else the person's own cache.
    fn writes_to(&self, source: &Source) -> Result<PathBuf> {
        let shared = self
            .shared
            .as_deref()
            .map(|place| Self::kept_folder(place, source))
            .transpose()?;
        match (shared, &self.own) {
            (Some(shared), Some(_)) if may_write(&shared) => Ok(shared),
            (_, Some(own)) => Self::kept_folder(own, source),
            (Some(shared), None) => Ok(shared),
            (None, None) => bail!("cannot locate a cache folder to keep the index in"),
        }
    }

    /// Everyone may read what is written outside a person's own cache,
    /// whatever the umask.
    fn for_everyone(&self, path: &Path) -> bool {
        self.shared.is_some() && !self.own.as_ref().is_some_and(|own| path.starts_with(own))
    }

    fn make_folder(&self, folder: &Path) -> Result<()> {
        if self.for_everyone(folder) {
            return crate::fsx::shared_dir(folder);
        }
        Ok(std::fs::create_dir_all(folder)?)
    }

    fn write_file(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        if self.for_everyone(path) {
            return Ok(crate::fsx::shared_file(path)?.write_all(bytes)?);
        }
        Ok(std::fs::write(path, bytes)?)
    }

    /// Writes `path` whole, through a file of this process's own beside it, so
    /// two runs at once do not take each other's.
    fn replace_file(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        let fresh = temporary(path);
        self.write_file(&fresh, bytes)?;
        Ok(std::fs::rename(fresh, path)?)
    }

    fn keep(&self, source: &Source, text: &str) -> Result<()> {
        let folder = self.writes_to(source)?;
        let write = || -> Result<()> {
            self.make_folder(&folder)?;
            self.replace_file(&folder.join(catalog::INDEX_FILE), text.as_bytes())?;
            match std::fs::remove_file(folder.join("problem")) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
                _ => Ok(()),
            }
        };
        write().with_context(|| format!("cannot keep the index in {}", folder.display()))
    }

    /// Fetches a remote source's index again. A failure is kept beside the
    /// last good index, which stays in use.
    pub fn refresh(&self, source: &Source) -> Result<Published> {
        let Kind::Remote { files, branch } = &source.kind else {
            bail!("{} is a folder; recipe reads it as it is", source.name);
        };
        let fetched = fetch_index(files, branch).and_then(|(text, published)| {
            ensure!(
                published.source.name == source.name,
                "the source at {files} calls itself {}, not {}",
                published.source.name,
                source.name
            );
            Ok((text, published))
        });
        match fetched {
            Ok((text, published)) => {
                self.keep(source, &text)?;
                Ok(published)
            }
            Err(error) => {
                let _ = self.keep_problem(source, &format!("{error:#}"));
                Err(error)
            }
        }
    }

    /// Keeps why a refresh failed, beside the index that stays in use: when
    /// that is the shared one and this person may not write there, beside a
    /// copy of it as old as it is, until either is fetched again.
    fn keep_problem(&self, source: &Source, problem: &str) -> Result<()> {
        let folder = self.writes_to(source)?;
        self.make_folder(&folder)?;
        let mine = folder.join(catalog::INDEX_FILE);
        let age = |file: &Path| std::fs::metadata(file)?.modified();
        if let Some(shared) = self
            .shared
            .as_deref()
            .filter(|_| !self.for_everyone(&folder))
        {
            let theirs = Self::kept_folder(shared, source)?.join(catalog::INDEX_FILE);
            if let (Ok(fetched), Ok(text)) = (age(&theirs), std::fs::read(&theirs))
                && age(&mine).map_or(true, |mine| mine < fetched)
            {
                let fresh = temporary(&mine);
                self.write_file(&fresh, &text)?;
                std::fs::File::options()
                    .write(true)
                    .open(&fresh)?
                    .set_modified(fetched)?;
                std::fs::rename(fresh, mine)?;
            }
        }
        self.write_file(&folder.join("problem"), problem.as_bytes())
    }

    /// What is kept of a remote source: of the places it can be kept in, all
    /// of it from the one with the newest usable index.
    pub fn kept(&self, source: &Source) -> Kept {
        let modified = |file: &Path| {
            std::fs::metadata(file)
                .and_then(|metadata| metadata.modified())
                .ok()
        };
        self.places()
            .into_iter()
            .filter_map(|place| Self::kept_folder(place, source).ok())
            .map(|folder| {
                let kept = self.kept_in(source, &folder);
                let fetched = kept
                    .checked
                    .and_then(|_| modified(&folder.join(catalog::INDEX_FILE)));
                ((fetched, modified(&folder.join("problem"))), kept)
            })
            .max_by_key(|(age, _)| *age)
            .map_or(
                Kept {
                    index: None,
                    checked: None,
                    problem: None,
                },
                |(_, kept)| kept,
            )
    }

    fn kept_in(&self, source: &Source, folder: &Path) -> Kept {
        let mut kept = Kept {
            index: None,
            checked: None,
            problem: None,
        };
        let file = folder.join(catalog::INDEX_FILE);
        match std::fs::read_to_string(&file) {
            Ok(text) => match catalog::published(&text) {
                Ok(published) => {
                    kept.checked = std::fs::metadata(&file)
                        .and_then(|metadata| metadata.modified())
                        .ok()
                        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                        .map(|since| since.as_secs());
                    kept.index = Some(published);
                }
                Err(error) => kept.problem = Some(format!("{}: {error:#}", file.display())),
            },
            // Nothing fetched yet: the copy the image ships, if there is one.
            Err(_) => {
                let shipped = self.shipped_copy(source).and_then(|folder| {
                    let text = std::fs::read_to_string(folder.join(catalog::INDEX_FILE)).ok()?;
                    catalog::published(&text).ok()
                });
                match shipped {
                    Some(index) => kept.index = Some(index),
                    None => {
                        kept.problem = Some(format!(
                            "no index fetched yet; run 'recipe refresh {}'{}",
                            source.name,
                            if self.system
                                && self.shared.is_some()
                                && self.store.starts_with("/var/lib/recipe")
                            {
                                " as root"
                            } else {
                                ""
                            }
                        ));
                    }
                }
            }
        }
        if let Ok(problem) = std::fs::read_to_string(folder.join("problem")) {
            kept.problem = Some(problem);
        }
        kept
    }

    /// A source and its recipes for a front end. Nothing is fetched: a remote
    /// source is listed from the index kept by the last refresh. `read` is the
    /// answer's, shared by the sources it lists.
    pub fn listing(&self, source: &Source, read: &ReadOnce) -> Listing {
        let mut recipes = Vec::new();
        let mut problems = Vec::new();
        let about = match &source.kind {
            Kind::Remote { files, branch } => {
                let kept = self.kept(source);
                let published = kept.index.as_ref().map(|index| &index.source);
                recipes = kept
                    .index
                    .as_ref()
                    .map(|index| index.recipes.clone())
                    .unwrap_or_default();
                serde_json::json!({
                    "name": source.name,
                    "kind": "remote",
                    "title": published.map(|source| &source.title),
                    "about": published.map(|source| &source.about),
                    "address": published.map(|source| &source.address),
                    "keeper": published.map(|source| &source.keeper),
                    "files": files,
                    "branch": branch,
                    "commit": kept.index.as_ref().map(|index| &index.commit),
                    "checked": kept.checked,
                    "problem": kept.problem,
                })
            }
            Kind::Release(release) => {
                read_folder(&release.path, read, &mut recipes, &mut problems);
                for recipe in &mut recipes {
                    let name = recipe["name"].as_str().unwrap_or_default();
                    if let Some((file, _)) = release.update(name)
                        && let Ok(newer) = catalog::entry(&file, Some(&release.path))
                    {
                        *recipe = newer;
                    }
                }
                serde_json::json!({
                    "name": source.name,
                    "kind": "release",
                    "title": release.title,
                    "about": "The group recipes of the system release this root runs. System groups change only with a system release; Firefox and the system's own programs also with a signed update.",
                    "address": null,
                    "keeper": null,
                    "path": release.path,
                    "os": release.os,
                    "version": release.version,
                    "checked": null,
                    "problem": null,
                })
            }
            Kind::Folder { path } => {
                let described = path
                    .join(catalog::SOURCE_FILE)
                    .is_file()
                    .then(|| catalog::source(path));
                read_folder(path, read, &mut recipes, &mut problems);
                let described = match described {
                    Some(Err(error)) => {
                        problems.push(Problem {
                            path: path.join(catalog::SOURCE_FILE),
                            problem: format!("{error:#}"),
                        });
                        None
                    }
                    Some(Ok(described)) => Some(described),
                    None => None,
                };
                serde_json::json!({
                    "name": source.name,
                    "kind": "folder",
                    "title": described.as_ref().map(|source| &source.title),
                    "about": described.as_ref().map(|source| &source.about),
                    "address": described.as_ref().map(|source| &source.address),
                    "keeper": described.as_ref().map(|source| &source.keeper),
                    "path": path,
                    "checked": null,
                    "problem": (!path.is_dir()).then(|| format!("{} is not a folder", path.display())),
                })
            }
        };
        for recipe in &mut recipes {
            recipe["source"] = source.name.clone().into();
        }
        Listing {
            about,
            recipes,
            problems,
        }
    }

    /// A remote source's index: fetched now when `fresh` or when none is kept,
    /// and the kept one when the source cannot be reached.
    fn index(&self, source: &Source, fresh: bool) -> Result<Published> {
        let Kept {
            index: kept,
            problem,
            ..
        } = self.kept(source);
        if !fresh && let Some(kept) = kept {
            return Ok(kept);
        }
        // What this process fetches would go into a person's cache, where a
        // system change does not look.
        if self.system && !self.for_everyone(&self.writes_to(source)?) && self.shared.is_some() {
            return kept
                .with_context(|| format!("{}: {}", source.name, problem.unwrap_or_default()));
        }
        match (self.refresh(source), kept) {
            (Ok(index), _) => Ok(index),
            (Err(error), Some(kept)) => {
                crate::core::output::warning(&format!(
                    "{}: {error:#}; using the index already here",
                    source.name
                ));
                Ok(kept)
            }
            (Err(error), None) => Err(error),
        }
    }

    /// Downloads a recipe of a remote source and every recipe it needs into
    /// one folder, each file checked against the index, and returns the
    /// recipe's file there. A needed recipe comes from the recipe's own
    /// source, or from a source that one names under `uses`; for a system
    /// change ([`Sources::for_system_change`]) one the release source carries
    /// comes from the release, whose files are then copied in beside it (its
    /// own needed recipes resolve beside it, within the release).
    pub fn fetch(&self, source: &Source, recipe: &str, purpose: Purpose) -> Result<PathBuf> {
        let Kind::Remote { files, .. } = &source.kind else {
            bail!("{} is a folder; recipe reads it as it is", source.name);
        };
        let fresh = purpose == Purpose::Install;
        let index = self.index(source, fresh)?;
        let own = index.recipe(recipe).with_context(|| {
            format!(
                "{} has no recipe named {recipe}\nNext: 'recipe list' shows what it holds.",
                source.name
            )
        })?;
        let origin = Origin {
            recipe: recipe.to_owned(),
            source: source.name.clone(),
            commit: index.commit.clone(),
            sha256: own["files"][0]["sha256"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        };

        // Every recipe needed, by name: the folder is flat, as a source is.
        let mut wanted = BTreeMap::<String, Wanted>::new();
        let mut seen = std::collections::BTreeSet::new();
        let mut used = BTreeMap::<String, (String, Published)>::new();
        let mut pending = vec![(recipe.to_owned(), source.name.clone())];
        used.insert(source.name.clone(), (files.clone(), index));
        let release = self.release().filter(|_| self.system);
        let mut from_release = false;
        while let Some((name, from)) = pending.pop() {
            if !seen.insert(name.clone()) {
                continue;
            }
            let (pattern, index) = &used[&from];
            let entry = index.recipe(&name).expect("looked up before it was queued");
            for file in entry["files"].as_array().into_iter().flatten() {
                let path = file["path"].as_str().unwrap_or_default();
                let fresh = Wanted {
                    address: pattern
                        .replace("{rev}", &index.commit)
                        .replace("{path}", path),
                    sha256: file["sha256"].as_str().unwrap_or_default().to_owned(),
                    bytes: file["bytes"].as_u64().unwrap_or_default(),
                };
                if let Some(other) = wanted.get(path) {
                    ensure!(
                        other.sha256 == fresh.sha256,
                        "{path} is needed from two sources with different contents"
                    );
                }
                wanted.insert(path.to_owned(), fresh);
            }
            let uses = index.source.uses.clone();
            let needs: Vec<String> = ["deps", "build_deps"]
                .iter()
                .flat_map(|field| entry[*field].as_array().into_iter().flatten())
                .filter_map(|name| name.as_str().map(str::to_owned))
                .collect();
            'needed: for needed in needs {
                if seen.contains(&needed) {
                    continue;
                }
                if release.is_some_and(|release| release.carries(&needed).is_some()) {
                    from_release = true;
                    continue;
                }
                if used[&from].1.recipe(&needed).is_some() {
                    pending.push((needed, from.clone()));
                    continue;
                }
                for other in &uses {
                    if !used.contains_key(other) {
                        let other_source = self.get(other).with_context(|| {
                            format!("{from} uses the source {other}, which is not added here")
                        })?;
                        let Kind::Remote { files, .. } = &other_source.kind else {
                            bail!(
                                "{from} uses the source {other}, which is a folder here; recipe fetches needed recipes from remote sources only"
                            );
                        };
                        let index = self.index(&other_source, fresh)?;
                        used.insert(other.clone(), (files.clone(), index));
                    }
                    if used[other].1.recipe(&needed).is_some() {
                        pending.push((needed, other.clone()));
                        continue 'needed;
                    }
                }
                bail!(
                    "{name} needs {needed}, which {from} does not have{}",
                    if uses.is_empty() {
                        String::new()
                    } else {
                        format!(", nor the sources it uses ({})", uses.join(", "))
                    }
                );
            }
        }

        // Also a recipe the source lists among its files without naming it as
        // needed. A module of the same name alone does not count.
        from_release |= release.is_some_and(|release| {
            wanted
                .keys()
                .filter_map(|path| path.strip_suffix(".rhai"))
                .any(|name| {
                    name != recipe
                        && release
                            .own(name)
                            .is_some_and(|file| !catalog::is_module(&file))
                })
        });

        // The release's files, when a needed recipe is the release's; they
        // take the place of a fetched file of the same name.
        let mut local = BTreeMap::<String, Vec<u8>>::new();
        if let Some(release) = release.filter(|_| from_release) {
            for item in std::fs::read_dir(&release.path)
                .with_context(|| format!("cannot read {}", release.path.display()))?
            {
                let item = item?;
                let Some(name) = item.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if name.starts_with('.') || !item.file_type()?.is_file() {
                    continue;
                }
                let bytes = std::fs::read(item.path())
                    .with_context(|| format!("cannot read {}", item.path().display()))?;
                wanted.remove(&name);
                local.insert(name, bytes);
            }
        }

        // The folder is named by everything in it, so a change to any needed
        // recipe gives a new folder and an installed one is never rewritten.
        let mut contents = Sha256::new();
        for (path, file) in &wanted {
            contents.update(format!("{path} {}\n", file.sha256));
        }
        for (path, bytes) in &local {
            contents.update(format!("{path} {}\n", hex::encode(Sha256::digest(bytes))));
        }
        let key = hex::encode(contents.finalize());
        let base = match purpose {
            // A person who may not write the store can still build from it.
            Purpose::Install
                if self.own.is_none() || may_write(&self.fetched.join(&source.name)) =>
            {
                self.fetched.join(&source.name)
            }
            _ => self.writes_to(source)?.join("look"),
        };
        let copy = format!("{recipe}-{}", &key[..12]);
        let folder = base.join(&copy);
        // Copies of the same folder that are here already; each file of them
        // is checked like a fetched one.
        let mut here: Vec<PathBuf> = self
            .shared
            .iter()
            .chain(&self.own)
            .filter_map(|place| {
                Some(
                    Self::kept_folder(place, source)
                        .ok()?
                        .join("look")
                        .join(&copy),
                )
            })
            .collect();
        here.push(self.fetched.join(&source.name).join(&copy));
        here.extend(self.shipped_copy(source));
        self.make_folder(&folder)
            .with_context(|| format!("cannot create {}", folder.display()))?;
        for (path, file) in &wanted {
            let target = folder.join(path);
            if std::fs::read(&target)
                .is_ok_and(|kept| hex::encode(Sha256::digest(&kept)) == file.sha256)
            {
                continue;
            }
            let right = |bytes: &[u8]| {
                bytes.len() as u64 == file.bytes
                    && hex::encode(Sha256::digest(bytes)) == file.sha256
            };
            let found = here
                .iter()
                .filter_map(|copy| std::fs::read(copy.join(path)).ok())
                .find(|bytes| right(bytes));
            let bytes = match found {
                Some(bytes) => bytes,
                None => fetch(&file.address, file.bytes)?,
            };
            ensure!(
                right(&bytes),
                "{} is not the file the index of {} lists (SHA-256 or size differs); nothing was run\nNext: 'recipe refresh {}' and try again; if it stays, the source's index is out of date.",
                file.address,
                source.name,
                source.name
            );
            self.replace_file(&target, &bytes)
                .with_context(|| format!("cannot write {}", target.display()))?;
        }
        for (path, bytes) in &local {
            let target = folder.join(path);
            if std::fs::read(&target).is_ok_and(|kept| kept == *bytes) {
                continue;
            }
            self.replace_file(&target, bytes)
                .with_context(|| format!("cannot write {}", target.display()))?;
        }
        self.replace_file(
            &folder.join(ORIGIN_FILE),
            serde_json::to_string(&origin)?.as_bytes(),
        )
        .with_context(|| format!("cannot write in {}", folder.display()))?;
        Ok(folder.join(format!("{recipe}.rhai")))
    }

    /// Removes the copies kept of a source's recipe, except `keep`: all of
    /// them once the package is removed, the older ones once it is updated.
    /// A copy left by a run that failed goes the same way.
    pub fn forget(&self, source: &str, recipe: &str, keep: Option<&Path>) {
        let prefix = format!("{recipe}-");
        for item in std::fs::read_dir(self.fetched.join(source))
            .into_iter()
            .flatten()
            .flatten()
        {
            let folder = item.path();
            let is_copy = item.file_name().to_str().is_some_and(|name| {
                name.strip_prefix(&prefix).is_some_and(|key| {
                    key.len() == 12 && key.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
            });
            if is_copy && keep.and_then(Path::parent) != Some(folder.as_path()) {
                let _ = std::fs::remove_dir_all(folder);
            }
        }
    }

    /// A remote source's index entry for a recipe, from the kept index (or the
    /// copy the image ships, or one fetch when there is neither).
    pub fn published_entry(&self, source: &Source, recipe: &str) -> Option<serde_json::Value> {
        if !matches!(source.kind, Kind::Remote { .. }) {
            return None;
        }
        self.index(source, false).ok()?.recipe(recipe).cloned()
    }

    /// Whether the index kept of the remote source `source` is readable and
    /// has no such recipe (any more).
    pub fn dropped(&self, source: &Source, recipe: &str) -> bool {
        matches!(source.kind, Kind::Remote { .. })
            && self
                .kept(source)
                .index
                .is_some_and(|index| index.recipe(recipe).is_none())
    }

    /// Every source that has a recipe of this name. A remote source whose
    /// index was never fetched is fetched once, so a first use finds it.
    pub fn find(&self, recipe: &str) -> Vec<Found> {
        let mut found = Vec::new();
        for source in self.all().0 {
            match &source.kind {
                Kind::Folder { path } | Kind::Release(Release { path, .. }) => {
                    let file = path.join(format!("{recipe}.rhai"));
                    if file.is_file() {
                        found.push(Found {
                            source: source.name,
                            path: Some(file),
                        });
                    }
                }
                Kind::Remote { .. } => {
                    if self
                        .index(&source, false)
                        .is_ok_and(|index| index.recipe(recipe).is_some())
                    {
                        found.push(Found {
                            source: source.name,
                            path: None,
                        });
                    }
                }
            }
        }
        found
    }

    /// The source a recipe file belongs to, as far as that can be read off
    /// it: where a fetched copy came from, the release's recipes, or the
    /// folder source it lies in.
    pub fn source_of(&self, recipe: &Path) -> Option<String> {
        if let Some(origin) = origin(recipe) {
            return Some(origin.source);
        }
        if from_release(recipe) {
            return Some(RELEASE.to_owned());
        }
        let folder = recipe.parent()?;
        self.all()
            .0
            .into_iter()
            .find(|source| match &source.kind {
                Kind::Folder { path } => {
                    path.as_path() == folder || path.canonicalize().is_ok_and(|real| real == folder)
                }
                _ => false,
            })
            .map(|source| source.name)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.store.join(format!("{name}.toml"))
    }

    fn write(&self, name: &str, declared: &Declared) -> Result<PathBuf> {
        ensure!(
            catalog::is_source_name(name),
            "a source's name is lower-case letters, digits and '-', got {name:?}"
        );
        ensure!(
            name != RELEASE,
            "{RELEASE} names the recipes of the system release, which recipe reads from the root itself"
        );
        ensure!(
            !reserved(name),
            "{name} names a folder recipe already reads"
        );
        let file = self.file(name);
        for taken in [&file, &self.shipped.join(format!("{name}.toml"))] {
            ensure!(
                !taken.exists(),
                "a source named {name} exists already ({})",
                taken.display()
            );
        }
        let write = || -> Result<()> {
            self.make_folder(&self.store)?;
            self.write_file(&file, toml::to_string(declared)?.as_bytes())
        };
        write().with_context(|| format!("cannot write {}", file.display()))?;
        Ok(file)
    }

    /// Adds a remote source: fetches its index, which names it, and keeps it.
    pub fn add_remote(&self, address: &str, branch: &str) -> Result<(Source, Published)> {
        let files = pattern(address)?;
        ensure!(
            is_rev(branch),
            "branch {branch:?} cannot go into an address"
        );
        let (text, published) = fetch_index(&files, branch)?;
        let source = Source {
            name: published.source.name.clone(),
            kind: Kind::Remote {
                files: files.clone(),
                branch: branch.to_owned(),
            },
        };
        self.write(
            &source.name,
            &Declared {
                files: Some(files),
                branch: Some(branch.to_owned()),
                path: None,
                enabled: true,
            },
        )?;
        self.keep(&source, &text)?;
        Ok((source, published))
    }

    /// Adds a checkout. Its name is the one its `repo.toml` gives; a folder
    /// without one takes `name`, or the folder's own name.
    pub fn add_folder(&self, folder: &Path, name: Option<&str>) -> Result<Source> {
        let folder = std::path::absolute(folder)?;
        ensure!(folder.is_dir(), "{} is not a folder", folder.display());
        let name = if folder.join(catalog::SOURCE_FILE).is_file() {
            let described = catalog::source(&folder)?.name;
            ensure!(
                name.is_none_or(|name| name == described),
                "{} calls itself {described}",
                folder.join(catalog::SOURCE_FILE).display()
            );
            described
        } else {
            name.or_else(|| folder.file_name().and_then(|name| name.to_str()))
                .context("give the source a name with --name")?
                .to_owned()
        };
        self.write(
            &name,
            &Declared {
                files: None,
                branch: None,
                path: Some(folder.clone()),
                enabled: true,
            },
        )?;
        Ok(Source {
            name,
            kind: Kind::Folder { path: folder },
        })
    }

    /// Removes a source this store added, or switches a shipped one off.
    pub fn remove(&self, name: &str) -> Result<Removed> {
        if name == RELEASE {
            let place = self
                .release()
                .map(|release| {
                    format!(" ({}, read from {})", release.title, release.path.display())
                })
                .unwrap_or_default();
            bail!(
                "{RELEASE} is the recipes of the system release this root runs{place}: they are part of the release and are not removed; a newer system release replaces them."
            );
        }
        let file = self.file(name);
        let shipped = self.shipped.join(format!("{name}.toml")).is_file();
        let own = file.is_file();
        ensure!(
            own || shipped,
            "no source named {name}\nNext: 'recipe source list' shows the sources."
        );
        if own && shipped && !read(&file)?.enabled {
            bail!(
                "{name} is switched off already\nNext: delete {} to bring it back.",
                file.display()
            );
        }
        if let Ok(source) = self.get(name) {
            for place in self.shared.iter().chain(&self.own) {
                if let Ok(kept) = Self::kept_folder(place, &source) {
                    let _ = std::fs::remove_dir_all(kept);
                }
            }
        }
        if own {
            std::fs::remove_file(&file)
                .with_context(|| format!("cannot remove {}", file.display()))?;
        }
        if !shipped {
            return Ok(Removed::Gone);
        }
        let off = Declared {
            files: None,
            branch: None,
            path: None,
            enabled: false,
        };
        std::fs::create_dir_all(&self.store)
            .and_then(|()| std::fs::write(&file, toml::to_string(&off).unwrap_or_default()))
            .with_context(|| format!("cannot write {}", file.display()))?;
        Ok(Removed::SwitchedOff(file))
    }
}

/// The recipes of a folder, each read without running anything; one that
/// cannot be read is a problem and does not hide the others.
fn read_folder(
    path: &Path,
    read: &ReadOnce,
    recipes: &mut Vec<serde_json::Value>,
    problems: &mut Vec<Problem>,
) {
    let mut names: Vec<_> = std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .map(|item| item.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "rhai")
        })
        .collect();
    names.sort();
    let results = catalog::read_non_module_entries(&names, Some(path), read);
    for (recipe, outcome) in names.into_iter().zip(results) {
        let Some(outcome) = outcome else {
            continue;
        };
        match outcome {
            Ok(entry) => recipes.push(entry),
            Err(error) => problems.push(Problem {
                path: recipe,
                problem: format!("{error:#}"),
            }),
        }
    }
}

/// How long ago, for a person.
pub fn ago(checked: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(checked, |since| since.as_secs());
    let (count, unit) = match now.saturating_sub(checked) {
        seconds if seconds < 60 => return "just now".to_owned(),
        seconds if seconds < 3600 => (seconds / 60, "minute"),
        seconds if seconds < 86400 => (seconds / 3600, "hour"),
        seconds => (seconds / 86400, "day"),
    };
    format!("{count} {unit}{} ago", if count == 1 { "" } else { "s" })
}

/// What is already here of every source that a bare name can mean, for the
/// commands that tell what an update would do: nothing is fetched.
pub struct Catalog {
    sources: Vec<(String, Here)>,
    /// The remote sources whose index is not here, with what to do about it.
    pub missing: Vec<(String, String)>,
}

enum Here {
    Folder(PathBuf),
    Index(Vec<serde_json::Value>),
}

impl Catalog {
    /// Read without an explicit collection, which uses no sources: `all` is
    /// None for that.
    pub fn read(all: Option<&Sources>) -> Self {
        let mut catalog = Catalog {
            sources: Vec::new(),
            missing: Vec::new(),
        };
        let Some(all) = all else {
            return catalog;
        };
        for source in all.all().0 {
            let here = match &source.kind {
                Kind::Folder { path } | Kind::Release(Release { path, .. }) => {
                    Here::Folder(path.clone())
                }
                Kind::Remote { .. } => {
                    let kept = all.kept(&source);
                    match kept.index {
                        Some(index) => Here::Index(index.recipes),
                        None => {
                            catalog
                                .missing
                                .push((source.name, kept.problem.unwrap_or_default()));
                            continue;
                        }
                    }
                }
            };
            catalog.sources.push((source.name, here));
        }
        catalog
    }

    /// Whether `source` is one of the sources here.
    pub fn knows(&self, source: &str) -> bool {
        self.sources.iter().any(|(name, _)| name == source) || self.unread(source).is_some()
    }

    /// For a source whose index is not here: what to do about it.
    pub fn unread(&self, source: &str) -> Option<&str> {
        self.missing
            .iter()
            .find(|(name, _)| name == source)
            .map(|(_, problem)| problem.as_str())
    }

    /// Every source that holds a recipe of this name.
    pub fn holders(&self, recipe: &str) -> Vec<String> {
        self.sources
            .iter()
            .filter(|(_, here)| match here {
                Here::Folder(path) => path.join(format!("{recipe}.rhai")).is_file(),
                Here::Index(recipes) => recipes.iter().any(|entry| entry["name"] == recipe),
            })
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// The recipe `recipe` of `source`: its catalog entry, and its file where
    /// the source is a folder.
    pub fn entry(
        &self,
        source: &str,
        recipe: &str,
    ) -> Result<Option<(serde_json::Value, Option<PathBuf>)>> {
        let Some((_, here)) = self.sources.iter().find(|(name, _)| name == source) else {
            return Ok(None);
        };
        let (mut entry, file) = match here {
            Here::Index(recipes) => match recipes.iter().find(|entry| entry["name"] == recipe) {
                Some(entry) => (entry.clone(), None),
                None => return Ok(None),
            },
            Here::Folder(path) => {
                let file = path.join(format!("{recipe}.rhai"));
                if !file.is_file() {
                    return Ok(None);
                }
                (catalog::entry(&file, Some(path))?, Some(file))
            }
        };
        entry["source"] = source.into();
        Ok(Some((entry, file)))
    }
}

/// Why a program is not updated while nothing is known of the source it came
/// from; `problem` says what to do about that.
pub fn unread_source(source: &str, problem: &str) -> String {
    format!(
        "it was installed from {source}, and no other source updates it; {source} cannot be read: {problem}"
    )
}

/// Refuse to update a program to the recipe another source than its own has
/// when that one's version is older.
pub fn not_older(name: &str, have: &str, source: &str, version: &str) -> Result<()> {
    ensure!(
        version.is_empty() || !crate::updates::is_newer(have, version),
        "{name} {have} is not in the source it was installed from any more, and {source} has the older {version}; install {source}:{name} to take that one"
    );
    Ok(())
}

/// Where a recipe file was fetched from, when it is a kept copy of a remote
/// source's recipe.
pub fn origin(recipe: &Path) -> Option<Origin> {
    let origin = folder_origin(recipe)?;
    (recipe.file_stem()? == origin.recipe.as_str()).then_some(origin)
}

/// What the folder of `recipe` was fetched for, which can be a recipe that
/// needs this one.
fn folder_origin(recipe: &Path) -> Option<Origin> {
    let text = std::fs::read_to_string(recipe.parent()?.join(ORIGIN_FILE)).ok()?;
    serde_json::from_str(&text).ok()
}
