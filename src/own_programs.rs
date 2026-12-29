//! The system's own programs in a root's records
//! (`docs/own-programs-as-packages.md` in LevitateOS, section 4).
//!
//! The base of a release holds a file of its own, [`LIST`], that says which of
//! the base's files belong to which program. [`show`] and [`write`] are the one
//! rule that makes packages of them: [`crate::system::read_receipt`] shows each
//! program that has no package yet as one, with its files taken out of the
//! base, and what writes a receipt gives those that are still the release's
//! back to the base. So the receipt on the disk is a base, with a package for
//! each program that was updated by itself, whether or not the root has a list.

use crate::system::{self, BASE_PACKAGE, Package, Payload, Receipt};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Where a root keeps the list, a file of its base.
pub const LIST: &str = "usr/lib/recipe/own-programs.json";
pub const SCHEMA_VERSION: u32 = 1;

const KIND: crate::schema::Kind<'static> = crate::schema::Kind {
    what: "list of the system's own programs",
    field: "schema_version",
    current: SCHEMA_VERSION,
    newest: SCHEMA_VERSION,
    oldest: SCHEMA_VERSION,
    migrations: &[],
    newer: "On an A/B system, start the root that has that Recipe; on any other system, update it with 'recupdate apply'.",
    older: "That release is no longer supported: install the system again from a current image.",
};

/// The form of [`LIST`] (docs/recipe-format.md, section 2.2).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct List {
    pub schema_version: u32,
    pub programs: Vec<Program>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Program {
    /// Its recipe is `NAME.rhai` in [`crate::sources::RELEASE_RECIPES`].
    pub name: String,
    pub version: String,
    /// [`crate::needs::Declaration::producer_digest`] of that recipe.
    pub recipe_digest: String,
    /// Its files and links in the base. Folders stay the base's.
    pub files: Vec<String>,
    /// Only for a default program whose files the base holds for 1.3 alone.
    /// Every other program in the list is part of the system.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub for_1_3: Option<Placed>,
}

/// What the installer of 1.3 put on the disk of a default program, which no
/// package owns there. The program is there where its menu entry is.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Placed {
    pub menu_entry: String,
    pub icon: String,
}

impl Placed {
    fn paths(&self) -> [&String; 2] {
        [&self.menu_entry, &self.icon]
    }
}

impl Program {
    pub fn part_of_system(&self) -> bool {
        self.for_1_3.is_none()
    }

    /// Whether `package` is this program exactly as the release brought it. The
    /// list has no place for dependencies or accounts: a package with either
    /// stays one in the receipt.
    fn is(&self, package: &Package) -> bool {
        package.version == self.version
            && package.recipe_digest == self.recipe_digest
            && package.dependencies.is_empty()
            && package.accounts.is_empty()
    }
}

impl List {
    pub fn parse(text: &str) -> Result<Self> {
        let list = crate::schema::read::<Self>(text, &KIND)?.value;
        let mut names = BTreeSet::new();
        let mut owned = BTreeSet::new();
        for program in &list.programs {
            let name = &program.name;
            system::valid_name(name)?;
            ensure!(
                ![
                    BASE_PACKAGE,
                    system::EFFECTS_PACKAGE,
                    system::PREVIOUS_KERNEL_PACKAGE
                ]
                .contains(&name.as_str()),
                "{name} is a reserved package, not a program"
            );
            ensure!(names.insert(name), "{name} is in the list twice");
            ensure!(
                !program.version.is_empty() && !program.version.contains(char::is_whitespace),
                "the version of {name} is not one word"
            );
            ensure!(
                program.recipe_digest.len() == 64
                    && program
                        .recipe_digest
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "the recipe_digest of {name} is not a SHA-256"
            );
            ensure!(!program.files.is_empty(), "{name} has no files");
            let placed = program.for_1_3.iter().flat_map(Placed::paths);
            for path in program.files.iter().chain(placed) {
                system::allowed(path).with_context(|| format!("{name} lists {path:?}"))?;
                ensure!(path != LIST, "{name} lists /{LIST}, which is the base's");
                ensure!(owned.insert(path), "/{path} is in the list twice");
            }
        }
        Ok(list)
    }

    pub fn program(&self, name: &str) -> Option<&Program> {
        self.programs.iter().find(|program| program.name == name)
    }
}

/// The list of the root at `root`, whose receipt on the disk is `recorded`. It
/// counts only while the base's entry names it with the checksum the file has:
/// a change that was cut off can leave a new list beside the old receipt.
fn of(root: &Path, recorded: &Receipt) -> Result<Option<List>> {
    let Some(sha256) = recorded
        .packages
        .get(BASE_PACKAGE)
        .and_then(|base| base.files.get(LIST))
        .and_then(|entry| entry.sha256.as_ref())
    else {
        return Ok(None);
    };
    read(&system::confined(root, LIST, false)?, sha256)
}

/// The list at `path`, when that file has the checksum `sha256`.
fn read(path: &Path, sha256: &str) -> Result<Option<List>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    if hex::encode(Sha256::digest(&bytes)) != sha256 {
        return Ok(None);
    }
    std::str::from_utf8(&bytes)
        .context("not UTF-8")
        .and_then(List::parse)
        .map(Some)
        .with_context(|| {
            format!(
                "{} does not say which programs are the system's own",
                path.display()
            )
        })
}

/// The list the new base `payload` brings to the root at `root`: read, and
/// refused when it cannot be, before anything of that base is written.
pub(crate) fn brought(root: &Path, payload: &Payload) -> Result<Option<List>> {
    let Some(sha256) = payload
        .package
        .files
        .get(LIST)
        .and_then(|entry| entry.sha256.as_ref())
    else {
        return Ok(None);
    };
    // A file the root holds already as the release has it is not unpacked.
    let unpacked = payload.paths.get(LIST).map_or(LIST, String::as_str);
    for path in [
        payload.root.join(unpacked),
        system::confined(root, LIST, false)?,
    ] {
        if let Some(list) = read(&path, sha256)? {
            return Ok(Some(list));
        }
    }
    bail!("the release's /{LIST} is not the file its base names")
}

/// In `receipt`, as read from the root at `root`, show each program of the
/// root's list that has no package as one.
pub(crate) fn show(root: &Path, receipt: &mut Receipt) -> Result<()> {
    let Some(list) = of(root, receipt)? else {
        return Ok(());
    };
    for program in &list.programs {
        // Its own package has the files; the base can have them as well.
        if let Some(package) = receipt.packages.get(&program.name) {
            let both: Vec<&String> = program
                .files
                .iter()
                .filter(|path| package.files.contains_key(*path))
                .collect();
            if let Some(base) = receipt.packages.get_mut(BASE_PACKAGE) {
                for path in both {
                    base.files.remove(path);
                }
            }
            continue;
        }
        let mut files = BTreeMap::new();
        if let Some(placed) = &program.for_1_3 {
            let paths = placed.paths().into_iter().cloned().collect();
            files = system::observe(root, receipt, &paths)?;
            files.retain(|_, entry| entry.kind == "file");
            if !files.contains_key(&placed.menu_entry) {
                continue;
            }
        }
        let Some(base) = receipt.packages.get_mut(BASE_PACKAGE) else {
            continue;
        };
        let mut held = false;
        for path in &program.files {
            if let Some(entry) = base.files.remove(path) {
                ensure!(
                    entry.kind != "dir",
                    "/{LIST} of {} gives {} the folder /{path}; it lists files and links only",
                    root.display(),
                    program.name
                );
                files.insert(path.clone(), entry);
                held = true;
            }
        }
        if !held {
            continue;
        }
        let package = Package {
            name: program.name.clone(),
            version: program.version.clone(),
            recipe: PathBuf::from(format!(
                "/{}/{}.rhai",
                crate::sources::RELEASE_RECIPES,
                program.name
            )),
            recipe_digest: program.recipe_digest.clone(),
            architecture: base.architecture.clone(),
            target: base.target.clone(),
            dependencies: Vec::new(),
            files,
            accounts: Vec::new(),
        };
        receipt.packages.insert(program.name.clone(), package);
    }
    receipt.own = Some(list);
    Ok(())
}

/// Give the package of `program` back to the base of `receipt`. What 1.3's
/// installer placed is no file of any base.
fn give_back(receipt: &mut Receipt, program: &Program) {
    if !receipt.packages.contains_key(BASE_PACKAGE) {
        return;
    }
    let Some(package) = receipt.packages.remove(&program.name) else {
        return;
    };
    if let Some(base) = receipt.packages.get_mut(BASE_PACKAGE) {
        for (path, entry) in package.files {
            let placed = program
                .for_1_3
                .as_ref()
                .is_some_and(|placed| placed.paths().contains(&&path));
            if !placed {
                base.files.entry(path).or_insert(entry);
            }
        }
    }
}

/// `receipt` as it is written: each program that is still the release's is in
/// the base.
pub(crate) fn write(receipt: &Receipt) -> Cow<'_, Receipt> {
    let Some(list) = &receipt.own else {
        return Cow::Borrowed(receipt);
    };
    let mut written = receipt.clone();
    for program in &list.programs {
        if receipt
            .packages
            .get(&program.name)
            .is_some_and(|package| program.is(package))
        {
            give_back(&mut written, program);
        }
    }
    Cow::Owned(written)
}

/// In `old`, whose base is about to be replaced, give the parts of the system
/// back to it: the new base brings its own. A newer version stays when the
/// base is of the `same_release`. A default program stays a package: the
/// release's recipe updates it, as that of any other.
pub(crate) fn return_to_base(old: &mut Receipt, same_release: bool) {
    let Some(list) = old.own.take() else {
        return;
    };
    for program in list.programs.iter().filter(|p| p.part_of_system()) {
        if old
            .packages
            .get(&program.name)
            .is_some_and(|package| !same_release || program.is(package))
        {
            give_back(old, program);
        }
    }
}

/// Refuse `incoming` when it has the name of one of the system's own programs
/// in `old` and is not the release's.
pub(crate) fn check_origin(old: &Receipt, incoming: &Package) -> Result<()> {
    if let Some(program) = old.own_program(&incoming.name) {
        ensure!(
            incoming.recipe_digest == program.recipe_digest,
            "{} is one of this system's own programs: it comes only with the system release or as a signed update, and {} is neither",
            incoming.name,
            incoming.recipe.display()
        );
    }
    Ok(())
}
