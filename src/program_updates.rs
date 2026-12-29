//! Signed updates of the system's programs between two system releases: the
//! list of them, an index of recipes with a signature
//! ([`crate::catalog::programs`]; LevitateOS, docs/own-programs-as-packages.md,
//! section 5, and docs/release-engineering.md, section 10).
//!
//! [`refresh`] fetches the list and keeps it in [`FOLDER`], each in a folder of
//! its number with the recipes this computer can use. Whatever reads one later
//! checks it again ([`Judge`]): the keys and withdrawn keys of the root that is
//! written count, with the withdrawn keys this computer remembers. A list stays
//! as long as a root has a program from it.

use crate::catalog::{self, INDEX_FILE, Programs};
use crate::core::output::warning;
use crate::own_programs::List;
use crate::system::{self, Payload, Receipt};
use crate::updates::is_newer;
use anyhow::{Context, Result, bail, ensure};
use recipe_signed::channel::{self, PROGRAMS_LIMIT};
use recipe_signed::net::{NetError, net_error};
use recipe_signed::trust::{self, Need, Trust};
use recipe_signed::util;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Where the lists and their recipes are kept, one folder per number, relative
/// to the root whose `/var` it is.
pub const FOLDER: &str = "var/lib/recipe/signed";
const SIGNATURE: &str = "index.json.sig";
/// Beside the folders: the highest number accepted, so that an older list is
/// refused although it is signed.
const SEEN: &str = "seen.json";
/// Names another address of the list, with the recipes beside it (tests).
const ADDRESS_ENV: &str = "RECIPE_PROGRAMS_URL";
const RELEASES: &str = "https://raw.githubusercontent.com/LevitateOS/releases";

/// Marks a look for updates that nothing answered: worth trying again soon.
#[derive(Debug)]
pub struct Unreached;

impl std::fmt::Display for Unreached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "could not look for program updates")
    }
}

/// The number of the signed list the recipe file `recipe` was kept with, by
/// where it lies. It says nothing of the signature: see [`Judge::proof`].
pub fn number(recipe: &Path) -> Option<u64> {
    let folder = recipe.parent()?;
    if !folder.parent()?.ends_with("recipe/signed") {
        return None;
    }
    folder.file_name()?.to_str()?.parse().ok()
}

/// The newest system release when the list `recipe` was kept with was made;
/// None once that list is gone.
pub(crate) fn serial(recipe: &Path) -> Option<u64> {
    number(recipe)?;
    let bytes = read(&recipe.with_file_name(INDEX_FILE), PROGRAMS_LIMIT).ok()?;
    serde_json::from_slice::<serde_json::Value>(&bytes).ok()?["serial"].as_u64()
}

/// At most `limit` bytes of the plain file `path`.
fn read(path: &Path, limit: u64) -> Result<Vec<u8>> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("cannot read {}", path.display()))?;
    ensure!(
        file.metadata()?.is_file(),
        "{} is not a file",
        path.display()
    );
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= limit,
        "{} is larger than {limit} bytes",
        path.display()
    );
    Ok(bytes)
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// The files of a list's entry: name, SHA-256, size.
fn files(entry: &serde_json::Value) -> impl Iterator<Item = (&str, &str, u64)> {
    entry["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|file| {
            Some((
                file["path"].as_str()?,
                file["sha256"].as_str()?,
                file["bytes"].as_u64()?,
            ))
        })
}

/// What decides whether a signed list counts for one root.
pub struct Judge {
    trust: Trust,
    os: String,
    serial: u64,
    /// The root's release recipes: what an update needs and does not bring.
    recipes: Option<PathBuf>,
}

impl Judge {
    /// For the root at `root`; None when it has no channel: no system release,
    /// or no release key (a container, another system).
    pub fn of(root: &Path, need: Need) -> Result<Option<Judge>> {
        let Some(installed) = crate::release::installed(root)? else {
            return Ok(None);
        };
        Self::with_keys(root, root, installed.os, installed.serial, need)
    }

    /// With the key folder of the root `keys`.
    fn with_keys(
        root: &Path,
        keys: &Path,
        os: String,
        serial: u64,
        need: Need,
    ) -> Result<Option<Judge>> {
        let folder = trust::keys_dir_of(keys);
        let any = match std::fs::read_dir(&folder) {
            Ok(items) => items
                .flatten()
                .any(|item| item.path().extension().is_some_and(|end| end == "pub")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", folder.display()));
            }
        };
        if !any {
            return Ok(None);
        }
        Ok(Some(Judge {
            trust: trust::load_in(&folder, need)?,
            os,
            serial,
            recipes: crate::sources::Release::of(root).map(|release| release.path),
        }))
    }

    /// For the release `serial` of `os` whose base `payload` is about to be
    /// written into `root`: the keys that base brings.
    fn of_base(root: &Path, payload: &Payload, os: &str, serial: u64) -> Result<Option<Judge>> {
        let keys = tempfile::tempdir()?;
        let folder = "usr/share/levitate/release-keys/";
        for (path, entry) in payload.package.files.range(folder.to_owned()..) {
            if !path.starts_with(folder) {
                break;
            }
            let Some(sum) = entry.sha256.as_ref().filter(|_| entry.kind == "file") else {
                continue;
            };
            // A file the root holds already as the release has it is not unpacked.
            let unpacked = payload.paths.get(path).unwrap_or(path);
            let bytes = [
                payload.root.join(unpacked),
                system::confined(root, path, false)?,
            ]
            .iter()
            .filter_map(|file| std::fs::read(file).ok())
            .find(|bytes| sha256(bytes) == *sum)
            .with_context(|| format!("the release's /{path} is not the file its base names"))?;
            let copy = keys.path().join(path);
            std::fs::create_dir_all(copy.parent().context("a key has no folder")?)?;
            std::fs::write(copy, bytes)?;
        }
        Self::with_keys(root, keys.path(), os.to_owned(), serial, Need::Offline)
    }

    /// The list in `bytes`, whose signature was checked: of this system.
    fn list(&self, bytes: &[u8]) -> Result<Programs> {
        let list = std::str::from_utf8(bytes)
            .context("the list of program updates is not UTF-8")
            .and_then(catalog::programs)?;
        ensure!(
            list.os == self.os,
            "the list of program updates is for {}, and this system is {}",
            list.os,
            self.os
        );
        Ok(list)
    }

    /// The list kept in `folder`, its signature checked again.
    fn kept(&self, folder: &Path) -> Result<(Vec<u8>, Programs)> {
        let (index, signature) = (folder.join(INDEX_FILE), folder.join(SIGNATURE));
        let bytes = read(&index, PROGRAMS_LIMIT)?;
        self.trust.verify(
            &bytes,
            &read(&signature, PROGRAMS_LIMIT)?,
            &index.display().to_string(),
            &signature.display().to_string(),
        )?;
        let list = self
            .list(&bytes)
            .with_context(|| format!("{} is refused", index.display()))?;
        Ok((bytes, list))
    }

    /// Refuses the recipe file `recipe` of the program `name`, which gives
    /// `digest`, unless it is what the signed list it was kept with names, and
    /// the program works on this release.
    pub fn proof(&self, recipe: &Path, name: &str, digest: &str) -> Result<()> {
        let folder = recipe.parent().context("a recipe has no folder")?;
        let (_, list) = self.kept(folder)?;
        let entry = list
            .index
            .recipe(name)
            .with_context(|| format!("the signed list does not name {name}"))?;
        for (file, sum, bytes) in files(entry) {
            ensure!(
                sha256(&read(&folder.join(file), bytes)?) == sum,
                "{} is not the file the signed list names",
                folder.join(file).display()
            );
        }
        let declaration = crate::needs::declaration(
            &folder.join(format!("{name}.rhai")),
            self.recipes.as_deref(),
        )?;
        ensure!(
            declaration.producer_digest()? == digest,
            "it is not made from {name}.rhai of the signed list"
        );
        let update = list.update(name).context("the entry is gone")??;
        ensure!(
            update.min_serial <= self.serial,
            "it needs a newer system release"
        );
        Ok(())
    }
}

/// The highest number this computer accepted.
#[derive(Serialize, Deserialize)]
struct Seen {
    number: u64,
    signer: String,
    sha256: String,
}

impl Seen {
    /// None as well when its key was withdrawn since: whoever has that key
    /// could else block every later list with one high number.
    fn read(state_root: &Path, trust: &Trust) -> Option<Seen> {
        let bytes = read(&state_root.join(FOLDER).join(SEEN), 4096).ok()?;
        let seen: Seen = serde_json::from_slice(&bytes).ok()?;
        (!trust.is_withdrawn(&seen.signer)).then_some(seen)
    }

    fn check(&self, number: u64, bytes: &[u8]) -> Result<()> {
        ensure!(
            number >= self.number,
            "the list of program updates has number {number}, lower than the {} this computer has seen",
            self.number
        );
        ensure!(
            number != self.number || sha256(bytes) == self.sha256,
            "the list of program updates has number {number}, and is not the one this computer has seen with it"
        );
        Ok(())
    }
}

/// What the signed list says of one program.
#[derive(Debug, Clone)]
pub struct Offer {
    pub version: String,
    pub date: String,
    pub notes: String,
    /// The serial of the oldest system release it works on.
    pub min_serial: u64,
    /// Its recipe is kept here.
    pub(crate) here: bool,
}

/// The newest list kept here that counts for a root.
#[derive(Debug, Clone)]
pub struct KeptList {
    pub(crate) path: PathBuf,
    pub number: u64,
    pub issued: String,
    pub expires: String,
    /// Past its date: it stays usable.
    pub stale: bool,
    pub(crate) programs: BTreeMap<String, Offer>,
}

/// The numbers of the lists kept in `folder`, the newest first.
fn numbers(folder: &Path) -> Vec<u64> {
    let mut numbers: Vec<u64> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|item| item.file_name().to_str()?.parse().ok())
        .collect();
    numbers.sort_unstable_by(|one, other| other.cmp(one));
    numbers
}

/// The newest list kept in `state_root`'s `/var` that counts for the root at
/// `root`; None without a list or a channel.
pub(crate) fn kept(root: &Path, state_root: &Path) -> Result<Option<KeptList>> {
    let folder = state_root.join(FOLDER);
    let numbers = numbers(&folder);
    if numbers.is_empty() {
        return Ok(None);
    }
    let Some(judge) = Judge::of(root, Need::Offline)? else {
        return Ok(None);
    };
    let seen = Seen::read(state_root, &judge.trust);
    let mut first = None;
    for number in numbers {
        match usable(
            &judge,
            seen.as_ref(),
            &folder.join(number.to_string()),
            number,
        ) {
            Ok(kept) => return Ok(Some(kept)),
            Err(error) => first = first.or(Some(error)),
        }
    }
    first.map_or(Ok(None), Err)
}

fn usable(judge: &Judge, seen: Option<&Seen>, path: &Path, number: u64) -> Result<KeptList> {
    let (bytes, list) = judge.kept(path)?;
    ensure!(
        list.number == number,
        "{} holds the list of another number",
        path.display()
    );
    if let Some(seen) = seen {
        seen.check(number, &bytes)?;
    }
    current(judge, &list)?;
    // A file beside a recipe is found before the release's of that name.
    let mut here = BTreeSet::new();
    let named: BTreeMap<&str, (&str, u64)> = list
        .index
        .recipes
        .iter()
        .flat_map(files)
        .map(|(file, sum, bytes)| (file, (sum, bytes)))
        .collect();
    for item in std::fs::read_dir(path)? {
        let name = item?.file_name();
        if name == INDEX_FILE || name == SIGNATURE {
            continue;
        }
        let name = name.to_str().unwrap_or_default();
        let (sum, bytes) = named
            .get(name)
            .with_context(|| format!("{} holds {name:?}, which no list names", path.display()))?;
        ensure!(
            sha256(&read(&path.join(name), *bytes)?) == *sum,
            "{} is not the file the signed list names",
            path.join(name).display()
        );
        here.insert(name.to_owned());
    }
    let mut programs = BTreeMap::new();
    for entry in &list.index.recipes {
        let name = entry["name"].as_str().unwrap_or_default();
        let update = list.update(name).context("the entry is gone")??;
        programs.insert(
            name.to_owned(),
            Offer {
                version: entry["version"].as_str().unwrap_or_default().to_owned(),
                date: update.date,
                notes: update.notes,
                min_serial: update.min_serial,
                here: files(entry).all(|(file, _, _)| here.contains(file)),
            },
        );
    }
    Ok(KeptList {
        path: path.to_owned(),
        number,
        stale: stale(&list),
        issued: list.issued,
        expires: list.expires,
        programs,
    })
}

/// Refuses a list from before the release `judge` is for.
fn current(judge: &Judge, list: &Programs) -> Result<()> {
    ensure!(
        list.serial >= judge.serial,
        "the list of program updates is from before the installed system release (serial {}, and {} is installed)",
        list.serial,
        judge.serial
    );
    Ok(())
}

/// Whether the list is past its date, which is said once and refuses nothing.
fn stale(list: &Programs) -> bool {
    static TOLD: std::sync::Once = std::sync::Once::new();
    let past = util::parse_rfc3339(&list.expires).is_none_or(|end| util::now_secs() > end);
    if past {
        TOLD.call_once(|| {
            warning(&format!(
                "the list of program updates was signed on {} and expired on {}, so newer updates may be hidden from this computer; if its clock is wrong, fix that first",
                &list.issued[..10],
                &list.expires[..10]
            ));
        });
    }
    past
}

/// What a look for program updates found.
pub enum Looked {
    /// This root has no channel of program updates.
    NoChannel,
    /// Its channel has no list yet.
    NoList,
    /// The list with this number is kept; `new` when it was not before.
    List { number: u64, new: bool },
}

/// Fetch the list of program updates and keep it, with the recipes that are
/// newer than what `roots` have. The first of `roots` is the one updates are
/// written into, whose keys decide; `state_root`'s `/var` holds the lists.
/// Whatever fails leaves the list from before.
pub fn refresh(state_root: &Path, roots: &[PathBuf]) -> Result<Looked> {
    let written = roots.first().context("no root to look for")?;
    let Some(judge) = Judge::of(written, Need::BestEffort)? else {
        return Ok(Looked::NoChannel);
    };
    if !judge.trust.checked {
        let reason = judge.trust.unchecked_reason.as_deref().unwrap_or_default();
        if trust::skips_revocation_check() {
            warning(&format!(
                "could not check the list of withdrawn release keys ({reason}); going on with the list this computer last saw ({}) because of the override",
                judge.trust.list_date
            ));
        } else {
            let error = anyhow::anyhow!(
                "could not check the list of withdrawn release keys ({reason}), so no new list of program updates is taken; --skip-revocation-check goes on with the list this computer last saw ({})",
                judge.trust.list_date
            );
            return Err(if judge.trust.unreached {
                error.context(Unreached)
            } else {
                error
            });
        }
    }
    let given = util::env_source(ADDRESS_ENV).and_then(|value| value.into_string().ok());
    let address = given.clone().unwrap_or_else(|| {
        format!(
            "{RELEASES}/main/channels/{}/programs/{INDEX_FILE}",
            judge.os
        )
    });
    let signed = match channel::fetch_within(&judge.trust, &address, PROGRAMS_LIMIT) {
        Ok(signed) => signed,
        Err(error) => match net_error(&error) {
            Some(NetError::Status { code: 404, .. }) => return Ok(Looked::NoList),
            Some(NetError::Transport { .. }) => return Err(error.context(Unreached)),
            _ => return Err(error),
        },
    };
    let list = judge.list(&signed.bytes)?;
    current(&judge, &list)?;
    if let Some(seen) = Seen::read(state_root, &judge.trust) {
        seen.check(list.number, &signed.bytes)?;
    }
    stale(&list);
    let receipts = roots
        .iter()
        .map(|root| system::read_receipt(root))
        .collect::<Result<Vec<_>>>()?;

    let folder = state_root.join(FOLDER);
    crate::fsx::shared_dir(&folder)?;
    let path = folder.join(list.number.to_string());
    let kept = read(&path.join(INDEX_FILE), PROGRAMS_LIMIT)
        .is_ok_and(|bytes| bytes == signed.bytes)
        && read(&path.join(SIGNATURE), PROGRAMS_LIMIT).is_ok_and(|sig| sig == signed.sig);
    // Made whole beside its place, then put there in one step.
    let new = tempfile::Builder::new()
        .prefix(".new-")
        .tempdir_in(&folder)?;
    let beside = match &given {
        Some(address) => address
            .rsplit_once('/')
            .map_or(address.as_str(), |(folder, _)| folder)
            .to_owned(),
        None => format!(
            "{RELEASES}/{}/channels/{}/programs",
            list.index.commit, judge.os
        ),
    };
    let mut wanted: BTreeMap<&str, (&str, u64)> = BTreeMap::new();
    for entry in needed(&list, &receipts) {
        wanted.extend(files(entry).map(|(file, sum, bytes)| (file, (sum, bytes))));
    }
    for (file, (sum, bytes)) in wanted {
        let have = read(&path.join(file), bytes)
            .ok()
            .filter(|have| kept && sha256(have) == sum);
        let content = match have {
            Some(have) => have,
            None => {
                let address = format!("{beside}/{file}");
                let got = recipe_signed::net::get_bounded(&address, bytes).map_err(|error| {
                    if matches!(net_error(&error), Some(NetError::Transport { .. })) {
                        error.context(Unreached)
                    } else {
                        error
                    }
                })?;
                ensure!(
                    sha256(&got) == sum,
                    "{address} is not the file the signed list names"
                );
                got
            }
        };
        util::write_atomic(&new.path().join(file), &content, 0o644)?;
    }
    if kept {
        for item in std::fs::read_dir(new.path())? {
            let item = item?;
            std::fs::rename(item.path(), path.join(item.file_name()))?;
        }
    } else {
        util::write_atomic(&new.path().join(SIGNATURE), &signed.sig, 0o644)?;
        util::write_atomic(&new.path().join(INDEX_FILE), &signed.bytes, 0o644)?;
        std::fs::set_permissions(
            new.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )?;
        if std::fs::symlink_metadata(&path).is_ok() {
            std::fs::remove_dir_all(&path)?;
        }
        std::fs::rename(new.path(), &path)?;
    }
    util::sync_dir(&folder)?;
    let seen = Seen {
        number: list.number,
        signer: signed.signer,
        sha256: sha256(&signed.bytes),
    };
    util::write_atomic(&folder.join(SEEN), &serde_json::to_vec(&seen)?, 0o644)?;
    if let Err(error) = drop_unused(state_root, list.number, &receipts) {
        warning(&format!("an old list of program updates stays: {error:#}"));
    }
    Ok(Looked::List {
        number: list.number,
        new: !kept,
    })
}

/// The entries of `list` that are newer than what a root has, and those of
/// what they need that are not older than it.
fn needed<'a>(list: &'a Programs, receipts: &[Receipt]) -> Vec<&'a serde_json::Value> {
    let version =
        |entry: &serde_json::Value| entry["version"].as_str().unwrap_or_default().to_owned();
    let held = |name: &str| -> Vec<&str> {
        receipts
            .iter()
            .filter_map(|receipt| Some(receipt.packages.get(name)?.version.as_str()))
            .collect()
    };
    let mut names: Vec<&str> = list
        .index
        .recipes
        .iter()
        .filter(|entry| {
            let name = entry["name"].as_str().unwrap_or_default();
            held(name)
                .iter()
                .any(|held| is_newer(&version(entry), held))
        })
        .filter_map(|entry| entry["name"].as_str())
        .collect();
    let mut at = 0;
    while let Some(name) = names.get(at) {
        at += 1;
        let needs = list
            .index
            .recipe(name)
            .and_then(|entry| entry["deps"].as_array())
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str);
        for need in needs {
            if !names.contains(&need)
                && let Some(entry) = list.index.recipe(need)
                && held(need)
                    .iter()
                    .all(|held| !is_newer(held, &version(entry)))
            {
                names.push(need);
            }
        }
    }
    names
        .into_iter()
        .filter_map(|name| list.index.recipe(name))
        .collect()
}

/// Delete the lists that are neither the one with `number` nor the proof of a
/// program in one of `receipts`. While recab has the plan of an unfinished
/// copy, that plan can still name others.
fn drop_unused(state_root: &Path, number: u64, receipts: &[Receipt]) -> Result<()> {
    if std::fs::read_dir(state_root.join("var/lib/recab/combine"))
        .is_ok_and(|mut plan| plan.next().is_some())
    {
        return Ok(());
    }
    let used: BTreeSet<u64> = receipts
        .iter()
        .flat_map(|receipt| receipt.packages.values())
        .filter_map(|package| self::number(&package.recipe))
        .chain([number])
        .collect();
    let folder = state_root.join(FOLDER);
    for number in numbers(&folder) {
        if !used.contains(&number) {
            std::fs::remove_dir_all(folder.join(number.to_string()))?;
        }
    }
    Ok(())
}

/// The programs in `held` that stay when the release whose list of its own
/// programs is `list` is written: a signed update newer than the release's
/// version. When one of them no longer counts for `judge`, that of the
/// release, none stays: the release's own set always fits together. The reason
/// is said.
pub fn staying(judge: Option<&Judge>, held: &Receipt, list: Option<&List>) -> BTreeSet<String> {
    let mut stay = BTreeSet::new();
    for program in list.iter().flat_map(|list| &list.programs) {
        let Some(package) = held.packages.get(&program.name).filter(|package| {
            number(&package.recipe).is_some() && is_newer(&package.version, &program.version)
        }) else {
            continue;
        };
        let counts = judge
            .context("the release has no release key")
            .and_then(|judge| judge.proof(&package.recipe, &package.name, &package.recipe_digest));
        if let Err(error) = counts {
            warning(&format!(
                "{} {} is newer than the release's {}, and its signature no longer counts: {error:#}. Every program updated since the release goes back to the release's version",
                package.name, package.version, program.version
            ));
            return BTreeSet::new();
        }
        stay.insert(package.name.clone());
    }
    stay
}

/// [`staying`] for the release `serial` of `os`, whose base `payload` is about
/// to be written into `root`.
pub fn staying_with_base(
    root: &Path,
    held: &Receipt,
    payload: &Payload,
    os: &str,
    serial: u64,
) -> Result<BTreeSet<String>> {
    let list = crate::own_programs::brought(root, payload)?;
    let judge = Judge::of_base(root, payload, os, serial)?;
    Ok(staying(judge.as_ref(), held, list.as_ref()))
}

/// Refuses a recipe of the program `name` that gives `digest`, when `name` is
/// one of the own programs of the root at `root` (its receipt is `old`):
/// unless it is the release's, or one a signed list names. Asked before the
/// recipe runs and again where the change is planned.
pub fn check_origin(
    root: &Path,
    old: &Receipt,
    name: &str,
    digest: &str,
    recipe: &Path,
) -> Result<()> {
    let Some(program) = old.own_program(name) else {
        return Ok(());
    };
    if digest == program.recipe_digest {
        return Ok(());
    }
    if number(recipe).is_none() {
        bail!(
            "{name} is one of this system's own programs: it comes only with the system release or as a signed update, and {} is neither",
            recipe.display()
        );
    }
    Judge::of(root, Need::Offline)
        .and_then(|judge| judge.context("this system has no release key"))
        .and_then(|judge| judge.proof(recipe, name, digest))
        .with_context(|| format!("the update of {name} in {} is refused", recipe.display()))
}
