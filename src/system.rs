//! Recipe's system software contract: the receipt of what Recipe put in a root,
//! the plan for a change, and writing that plan into a root. The root written
//! is always the other (unlocked) root of an A/B system, or the one root of a
//! mutable system; the booted root of an A/B system is never written.
use crate::accounts;
pub use crate::accounts::Account;
use crate::target::{self, Entry};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::{Path, PathBuf},
};
pub const RECEIPT: &str = "usr/lib/recipe/system.json";
mod journal;
pub use journal::{
    EFFECTS_DUE, JOURNAL, LDCONFIG_DUE, MODES_CHECKED, Record as RecoveredRecord, Recovered,
    date_icon_cache, describe as describe_change, effects_due, effects_ran, ldconfig_due,
    ldconfig_ran, mark_effects_due, mark_ldconfig_due, mark_modes_checked, modes_checked,
    pending as pending_change, pending_line as pending_change_line, recover, size,
    skip_space_check, written,
};
pub const PROFILE: &str = "usr/lib/recipe/profile";
/// Where a root keeps the recipe that rebuilds its whole-root caches.
pub const EFFECTS_RECIPE: &str = "usr/lib/recipe/effects.rhai";
/// The reserved package a root's effects recipe ([`EFFECTS_RECIPE`])
/// writes its caches as; no recipe installs under this name.
pub const EFFECTS_PACKAGE: &str = "system-effects";
/// The reserved package that is the root's base tree, the files of the system
/// release it runs (see `crate::release`). Only `recipe --system apply-release`
/// replaces it, and `record-base` writes it into an image tree at build time;
/// no recipe installs under this name and it is never removed.
pub const BASE_PACKAGE: &str = "base";
/// The reserved package that keeps the modules of the kernel a running root
/// booted when `apply-release` replaces its base (that kernel stays as the
/// second boot entry). Only one kernel's modules are kept: the next apply
/// gives them back to the base, which removes them unless they are the
/// running kernel's again.
pub const PREVIOUS_KERNEL_PACKAGE: &str = "previous-kernel";
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Package {
    pub name: String,
    pub version: String,
    pub recipe: PathBuf,
    pub recipe_digest: String,
    pub architecture: String,
    pub target: String,
    pub dependencies: Vec<String>,
    /// In the receipt as compact records ([`file_records`]).
    #[serde(with = "file_records")]
    pub files: BTreeMap<String, Entry>,
    /// Accounts this package's changes created in the root (kept when the
    /// package is removed).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<Account>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub schema_version: u32,
    pub packages: BTreeMap<String, Package>,
    /// The root's list of the system's own programs, by which `packages` shows
    /// them ([`crate::own_programs`]); None in a root without one.
    #[serde(skip)]
    pub own: Option<crate::own_programs::List>,
}
/// The receipt's format: version 2 records each package's files compactly
/// ([`file_records`]). Installed 1.0 systems hold schema 2.
pub const SCHEMA_VERSION: u32 = 2;
/// The newest receipt schema this Recipe reads. When a release carries the
/// model of schema N+1 it reads N+1 too and writes a receipt back in the
/// schema it found it in (the two-release rule, REQUIREMENTS.md).
pub const NEWEST_SCHEMA: u32 = SCHEMA_VERSION;
/// The oldest receipt schema this Recipe migrates: the schema of the oldest
/// supported release (1.0).
pub const OLDEST_SCHEMA: u32 = 2;
impl Default for Receipt {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            packages: BTreeMap::new(),
            own: None,
        }
    }
}
/// What [`crate::schema::read`] knows about the system receipt.
pub const RECEIPT_KIND: crate::schema::Kind<'static> = crate::schema::Kind {
    what: "root's system receipt",
    field: "schema_version",
    current: SCHEMA_VERSION,
    newest: NEWEST_SCHEMA,
    oldest: OLDEST_SCHEMA,
    migrations: &[],
    newer: "On an A/B system, boot the root that wrote it or run 'recab copy' to make the other root a copy of this one; on any other system, update it with 'recupdate apply'.",
    older: "That release is no longer supported: install the system again from a current image.",
};
impl Receipt {
    pub fn parse(text: Option<&str>) -> Result<Self> {
        let result: Self = match text {
            // A read never rewrites the file. A migrated receipt carries the
            // current schema and one this release reads ahead keeps its own:
            // `stage_receipt` writes it back so only when a change writes
            // the root anyway (never older, never newer than found).
            Some(t) => crate::schema::read::<Self>(t, &RECEIPT_KIND)?.value,
            None => Self::default(),
        };
        ensure!(result.packages.len() <= 4096, "too many selected packages");
        for (name, p) in &result.packages {
            valid_name(name)?;
            ensure!(*name == p.name, "package identity mismatch");
            for path in p.files.keys() {
                allowed(path)?;
            }
        }
        Ok(result)
    }
    pub fn find(&self, requested: &Path) -> Result<&Package> {
        self.packages
            .values()
            .find(|p| {
                requested == Path::new(&p.name)
                    || requested == p.recipe
                    || requested.canonicalize().ok().as_ref() == Some(&p.recipe)
            })
            .context("system package is not selected")
    }
    /// The program `name` in the root's list of the system's own.
    pub fn own_program(&self, name: &str) -> Option<&crate::own_programs::Program> {
        self.own.as_ref()?.program(name)
    }
    pub fn affected(&self, packages: &[Payload], remove: Option<&str>) -> BTreeSet<String> {
        self.packages
            .values()
            .filter(|p| {
                Some(p.name.as_str()) == remove || packages.iter().any(|i| i.package.name == p.name)
            })
            .flat_map(|p| p.files.keys().cloned())
            .chain(
                packages
                    .iter()
                    .flat_map(|p| p.package.files.keys().cloned()),
            )
            .collect()
    }
}
/// A package's files in the receipt, one array per path in path order:
///
/// `[shared, rest, kind, value..., extra?]`
///
/// - `shared`: how many leading bytes the path shares with the path before it
///   (front coding: a root's paths share long prefixes), `rest` the remainder;
/// - `kind`: `f` file, `l` symlink, `h` hardlink, `d` directory, followed by the
///   mode in octal unless it is the kind's usual one (files and hardlinks 644,
///   symlinks 777, directories 755);
/// - values: a file's SHA-256 (hex, or null); a symlink's target; a hardlink's
///   target, then its SHA-256 (or null); a directory has none;
/// - `extra`, only when needed: `uid` and `gid` when not 0, `user`, `group`,
///   `xattrs`, and a `link` or `sha256` the kind does not carry above.
///
/// Less than half the size of one object per path (12.1 MB to 5.5 MB on an
/// AcornOS desktop), with the same entries.
pub(crate) mod file_records {
    use super::Entry;
    use serde::de::{self, SeqAccess, Visitor};
    use serde::ser::SerializeSeq;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;

    #[derive(Serialize, Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    struct Extra {
        #[serde(default, skip_serializing_if = "is_zero")]
        uid: u32,
        #[serde(default, skip_serializing_if = "is_zero")]
        gid: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        xattrs: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        link: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
    }

    fn is_zero(value: &u32) -> bool {
        *value == 0
    }

    /// The code and usual mode of a kind.
    fn code(kind: &str) -> Option<(char, u32)> {
        Some(match kind {
            "file" => ('f', 0o644),
            "symlink" => ('l', 0o777),
            "hardlink" => ('h', 0o644),
            "dir" => ('d', 0o755),
            _ => return None,
        })
    }

    fn kind(code: char) -> Option<(&'static str, u32)> {
        Some(match code {
            'f' => ("file", 0o644),
            'l' => ("symlink", 0o777),
            'h' => ("hardlink", 0o644),
            'd' => ("dir", 0o755),
            _ => return None,
        })
    }

    struct Record<'a> {
        shared: usize,
        path: &'a str,
        entry: &'a Entry,
    }

    impl Serialize for Record<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            use serde::ser::Error;
            let entry = self.entry;
            let (code, usual) = code(&entry.kind)
                .ok_or_else(|| S::Error::custom(format!("unknown kind {}", entry.kind)))?;
            let kind = if entry.mode == usual {
                code.to_string()
            } else {
                format!("{code}{:o}", entry.mode)
            };
            // What the kind's values do not carry goes into `extra`.
            let link = entry.link.as_ref().filter(|_| !matches!(code, 'l' | 'h'));
            let sha256 = entry.sha256.as_ref().filter(|_| !matches!(code, 'f' | 'h'));
            let plain = entry.uid == 0
                && entry.gid == 0
                && entry.user.is_none()
                && entry.group.is_none()
                && entry.xattrs.is_empty()
                && link.is_none()
                && sha256.is_none();
            let mut seq = serializer.serialize_seq(None)?;
            seq.serialize_element(&self.shared)?;
            seq.serialize_element(&self.path[self.shared..])?;
            seq.serialize_element(&kind)?;
            match code {
                'f' => seq.serialize_element(&entry.sha256)?,
                'l' => seq.serialize_element(&entry.link)?,
                'h' => {
                    seq.serialize_element(&entry.link)?;
                    seq.serialize_element(&entry.sha256)?;
                }
                _ => {}
            }
            if !plain {
                seq.serialize_element(&Extra {
                    uid: entry.uid,
                    gid: entry.gid,
                    user: entry.user.clone(),
                    group: entry.group.clone(),
                    xattrs: entry.xattrs.clone(),
                    link: link.cloned(),
                    sha256: sha256.cloned(),
                })?;
            }
            seq.end()
        }
    }

    pub(crate) fn serialize<S: Serializer>(
        files: &BTreeMap<String, Entry>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(files.len()))?;
        let mut previous = "";
        for (path, entry) in files {
            let mut shared = previous
                .bytes()
                .zip(path.bytes())
                .take_while(|(a, b)| a == b)
                .count();
            while !path.is_char_boundary(shared) {
                shared -= 1;
            }
            seq.serialize_element(&Record {
                shared,
                path,
                entry,
            })?;
            previous = path;
        }
        seq.end()
    }

    /// One record, read against the path before it.
    struct Decoded {
        shared: usize,
        rest: String,
        entry: Entry,
    }

    impl<'de> Deserialize<'de> for Decoded {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct RecordVisitor;
            impl<'de> Visitor<'de> for RecordVisitor {
                type Value = Decoded;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("a receipt file record")
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Decoded, A::Error> {
                    let missing = || de::Error::custom("truncated receipt file record");
                    let shared: usize = seq.next_element()?.ok_or_else(missing)?;
                    let rest: String = seq.next_element()?.ok_or_else(missing)?;
                    let code: String = seq.next_element()?.ok_or_else(missing)?;
                    let mut chars = code.chars();
                    let (kind, usual) = chars
                        .next()
                        .and_then(kind)
                        .ok_or_else(|| de::Error::custom(format!("unknown kind {code}")))?;
                    let digits = chars.as_str();
                    let mode = if digits.is_empty() {
                        usual
                    } else {
                        u32::from_str_radix(digits, 8)
                            .map_err(|_| de::Error::custom(format!("bad mode {code}")))?
                    };
                    let (mut link, mut sha256) = (None, None);
                    match kind {
                        "file" => {
                            sha256 = seq.next_element::<Option<String>>()?.ok_or_else(missing)?
                        }
                        "symlink" => {
                            link = seq.next_element::<Option<String>>()?.ok_or_else(missing)?
                        }
                        "hardlink" => {
                            link = seq.next_element::<Option<String>>()?.ok_or_else(missing)?;
                            sha256 = seq.next_element::<Option<String>>()?.ok_or_else(missing)?;
                        }
                        _ => {}
                    }
                    let extra: Extra = seq.next_element()?.unwrap_or_default();
                    link = link.or(extra.link);
                    sha256 = sha256.or(extra.sha256);
                    if seq.next_element::<de::IgnoredAny>()?.is_some() {
                        return Err(de::Error::custom("overlong receipt file record"));
                    }
                    Ok(Decoded {
                        shared,
                        rest,
                        entry: Entry {
                            kind: kind.to_owned(),
                            mode,
                            uid: extra.uid,
                            gid: extra.gid,
                            user: extra.user,
                            group: extra.group,
                            xattrs: extra.xattrs,
                            link,
                            sha256,
                        },
                    })
                }
            }
            deserializer.deserialize_seq(RecordVisitor)
        }
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<String, Entry>, D::Error> {
        struct FilesVisitor;
        impl<'de> Visitor<'de> for FilesVisitor {
            type Value = BTreeMap<String, Entry>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("receipt file records")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut files = BTreeMap::new();
                let mut previous = String::new();
                while let Some(record) = seq.next_element::<Decoded>()? {
                    if record.shared > previous.len() || !previous.is_char_boundary(record.shared) {
                        return Err(de::Error::custom("receipt file record shares too much"));
                    }
                    previous.truncate(record.shared);
                    previous.push_str(&record.rest);
                    // In path order, each path once: what serializing a map
                    // writes.
                    if files
                        .last_key_value()
                        .is_some_and(|(last, _)| *last >= previous)
                    {
                        return Err(de::Error::custom(format!(
                            "receipt file records out of order at {previous}"
                        )));
                    }
                    files.insert(previous.clone(), record.entry);
                }
                Ok(files)
            }
        }
        deserializer.deserialize_seq(FilesVisitor)
    }
}

#[derive(Clone, Debug)]
pub struct Payload {
    pub package: Package,
    pub root: PathBuf,
    pub paths: BTreeMap<String, String>,
    pub removals: Vec<String>,
    /// sysusers.d `u`/`g`/`m` lines the recipe declared (`target_finalize`'s
    /// `accounts`).
    pub accounts: Vec<String>,
    /// State seeds (`target_finalize`'s `seed: "var"`): paths under `var/`,
    /// created in the root's `/var` where missing (see [`seed`]). Not owned.
    pub seeds: BTreeMap<String, Entry>,
}
pub(crate) fn valid_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 128
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
        "invalid system package name"
    );
    Ok(())
}
/// Checked for every path of every package each time a receipt is read, so
/// it allocates nothing: a normalized relative path (what
/// [`target::relative`] leaves unchanged) outside the shared and reserved
/// places.
pub fn allowed(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 4096
            && name
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != ".."),
        "invalid system path"
    );
    let under = |place: &str| {
        name.strip_prefix(place)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    };
    ensure!(
        ![
            "boot",
            "var",
            "home",
            "root",
            "proc",
            "sys",
            "dev",
            "run",
            "tmp",
            "lost+found"
        ]
        .iter()
        .any(|place| under(place)),
        "system package cannot own shared/runtime data: {name}"
    );
    ensure!(
        !name.starts_with("usr/lib/recab/")
            && name != RECEIPT
            && name
                .strip_prefix(PROFILE)
                .is_none_or(|rest| rest != "/.installed.json")
            && name != "etc/fstab",
        "reserved system identity/receipt path: {name}"
    );
    Ok(())
}
/// Convert coordinator-verified output sets, including runtime dependencies.
/// Normal `package` outputs live in this root's profile; explicit `system`
/// outputs use installed root paths and require authored target metadata.
pub fn payloads(result: &serde_json::Value, target: &str) -> Result<Vec<Payload>> {
    ensure!(
        result["outputs"]["system"].is_string() || result["outputs"]["package"].is_string(),
        "selected recipe produced no installable system/package output"
    );
    let producers=result["system_producers"].as_array().context("Recipe did not return coordinator-owned system provenance; use a compatible Recipe runtime")?;
    let mut payloads = Vec::new();
    let mut identities = BTreeMap::new();
    // Dependencies the root already holds (not produced again) keep their
    // place in the written packages' `dependencies`.
    let mut held = BTreeMap::new();
    for present in result["system_present"].as_array().into_iter().flatten() {
        if let (Some(recipe), Some(name)) = (present["recipe"].as_str(), present["name"].as_str()) {
            held.insert(recipe.to_owned(), name.to_owned());
        }
    }
    for producer in producers {
        let outputs = &producer["outputs"];
        let (path, prefix, system) = if let Some(p) = outputs["system"].as_str() {
            (p, "", true)
        } else if let Some(p) = outputs["package"].as_str() {
            (p, PROFILE, false)
        } else {
            continue;
        };
        let root = PathBuf::from(path);
        ensure!(
            fs::symlink_metadata(&root)?.is_dir(),
            "system output must be a real directory"
        );
        if !system {
            let profile = Path::new("/").join(PROFILE);
            let agents = crate::packages::declared_agents(producer)?;
            crate::packages::full_paths_in_output(&root, &profile.join("bin"), &agents)?;
            crate::packages::wrap_agents_in_output(&root, &profile, &agents)?;
        }
        if system {
            ensure!(
                root.join(target::MANIFEST).is_file(),
                "system outputs require target_finalize and intended metadata"
            );
        }
        let manifest = if root.join(target::MANIFEST).exists() {
            target::load(&root)?
        } else {
            target::inspect(&root)?
        };
        let proof = &producer["producer"];
        ensure!(proof["version"] == 1, "unsupported producer receipt");
        let name = producer["name"]
            .as_str()
            .context("a system output's result names the recipe")?
            .to_owned();
        valid_name(&name)?;
        ensure!(
            target == "effects" || name != EFFECTS_PACKAGE,
            "{EFFECTS_PACKAGE} is reserved for the root's effects recipe; rename the recipe"
        );
        ensure!(
            name != BASE_PACKAGE && name != PREVIOUS_KERNEL_PACKAGE,
            "{BASE_PACKAGE} is reserved for the root's base tree, which only `recipe --system apply-release` replaces; rename the recipe"
        );
        ensure!(
            !identities.values().any(|n| n == &name),
            "duplicate producer package name"
        );
        identities.insert(
            proof["recipe"]
                .as_str()
                .context("producer recipe missing")?
                .to_owned(),
            name.clone(),
        );
        let mut files = BTreeMap::new();
        let mut paths = BTreeMap::new();
        let mut seeds = BTreeMap::new();
        let var_seed = system && manifest.var_seed;
        let mut seed_links = Vec::new();
        for (relative, mut entry) in manifest.entries {
            if relative.is_empty() {
                continue;
            }
            if var_seed && (relative == "var" || relative.starts_with("var/")) {
                if entry.kind == "hardlink" {
                    // A seed is copied, not linked: it takes its first name's bytes.
                    seed_links.push(relative.clone());
                }
                paths.insert(relative.clone(), relative.clone());
                seeds.insert(relative, entry);
                continue;
            }
            let path = if prefix.is_empty() {
                relative.clone()
            } else {
                format!("{prefix}/{relative}")
            };
            allowed(&path)?;
            // Owner names are resolved against the root the change is
            // written into (`resolve_owners`).
            if entry.kind == "hardlink" {
                entry.link = Some(if prefix.is_empty() {
                    entry.link.context("missing hardlink")?
                } else {
                    format!("{prefix}/{}", entry.link.context("missing hardlink")?)
                });
            }
            paths.insert(path.clone(), relative);
            files.insert(path, entry);
        }
        for (path, entry) in &files {
            if entry.kind == "hardlink" {
                let to = entry.link.as_ref().context("missing hardlink target")?;
                let first = files
                    .get(to)
                    .context("hardlink target is outside the package")?;
                ensure!(
                    first.kind == "file"
                        && first.sha256 == entry.sha256
                        && first.uid == entry.uid
                        && first.gid == entry.gid
                        && first.mode == entry.mode
                        && first.xattrs == entry.xattrs,
                    "inconsistent intended hardlink at {path}"
                );
            }
        }
        for path in seed_links {
            let entry = seeds.get_mut(&path).unwrap();
            let link = entry.link.take().context("missing hardlink")?;
            entry.kind = "file".into();
            let source = paths
                .get(&link)
                .cloned()
                .context("hardlink seed has no target")?;
            paths.insert(path, source);
        }
        // An effects recipe may have nothing to rebuild.
        ensure!(
            target == "effects" || !files.is_empty(),
            "empty system output"
        );
        let declared = manifest.accounts.clone();
        let removals = manifest
            .removals
            .into_iter()
            .map(|p| {
                if prefix.is_empty() {
                    p
                } else {
                    format!("{prefix}/{p}")
                }
            })
            .collect::<Vec<_>>();
        for p in &removals {
            allowed(p)?;
        }
        let package = Package {
            name,
            version: producer["version"]
                .as_str()
                .context("a system output needs a version (PACKAGE.version, or the pins file's)")?
                .into(),
            recipe: PathBuf::from(proof["recipe"].as_str().unwrap()),
            recipe_digest: proof["recipe_digest"]
                .as_str()
                .context("producer digest missing")?
                .into(),
            architecture: proof["architecture"]
                .as_str()
                .context("producer architecture missing")?
                .into(),
            target: target.into(),
            dependencies: proof["dependencies"]
                .as_array()
                .context("producer dependency identities missing")?
                .iter()
                .map(|d| d.as_str().context("invalid dependency").map(str::to_owned))
                .collect::<Result<_>>()?,
            files,
            accounts: Vec::new(),
        };
        payloads.push(Payload {
            package,
            root,
            paths,
            removals,
            accounts: declared,
            seeds,
        });
    }
    ensure!(
        !payloads.is_empty(),
        "recipe produced no installable system/package output"
    );
    for payload in &mut payloads {
        payload.package.dependencies = payload
            .package
            .dependencies
            .iter()
            .filter_map(|p| identities.get(p).or_else(|| held.get(p)).cloned())
            .collect();
    }
    Ok(payloads)
}
/// One package a change writes or removes, as the history tells it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Changed {
    /// `install`, `update` or `remove`.
    pub what: String,
    pub package: String,
    pub from: Option<String>,
    pub to: Option<String>,
    /// The recipe it was produced from.
    pub recipe: PathBuf,
    pub recipe_digest: String,
}

impl Changed {
    /// What `payloads` and the removal of `remove` change in a root whose
    /// receipt is `old`.
    fn of(old: &Receipt, payloads: &[Payload], remove: Option<&str>) -> Vec<Changed> {
        let version = |name: &str| old.packages.get(name).map(|held| held.version.clone());
        let written = payloads.iter().map(|payload| {
            let package = &payload.package;
            let from = version(&package.name);
            Changed {
                what: if from.is_some() { "update" } else { "install" }.into(),
                package: package.name.clone(),
                from,
                to: Some(package.version.clone()),
                recipe: package.recipe.clone(),
                recipe_digest: package.recipe_digest.clone(),
            }
        });
        let removed = remove
            .and_then(|name| old.packages.get(name))
            .map(|package| Changed {
                what: "remove".into(),
                package: package.name.clone(),
                from: Some(package.version.clone()),
                to: None,
                recipe: package.recipe.clone(),
                recipe_digest: package.recipe_digest.clone(),
            });
        written.chain(removed).collect()
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Plan {
    pub receipt: Receipt,
    /// What the change does, package by package.
    #[serde(skip)]
    pub changes: Vec<Changed>,
    pub wanted: BTreeMap<String, Entry>,
    pub removals: Vec<String>,
    /// Configuration files under `etc/` the administrator changed since they
    /// were installed: left in place, no longer removed or overwritten.
    #[serde(default)]
    pub kept: Vec<String>,
    /// Wanted files whose path is a kept configuration file: written beside
    /// it as `NAME.recipe-new`.
    #[serde(default)]
    pub beside: BTreeSet<String>,
    /// Directories the change stops owning; removed when left empty.
    #[serde(default)]
    pub dirs: Vec<String>,
    /// The root's new account files, when the change creates accounts.
    #[serde(default)]
    pub accounts: Option<accounts::Files>,
    /// The accounts added to this computer's account files at apply time:
    /// the running `/etc` in shared mode ([`share_accounts`]), and the files
    /// of the running root when the change is written into it.
    #[serde(default)]
    pub running_accounts: Option<RunningAccounts>,
    /// `NAME.recipe-new` files an earlier update wrote that this change no
    /// longer needs, with the digest they were written with: removed when
    /// still unchanged.
    #[serde(default)]
    pub stale_new: Vec<(String, String)>,
    /// Kept configuration files the incoming version carries exactly as the
    /// package's previous version did: nothing new to put beside them, so
    /// they are neither written nor given a `.recipe-new`.
    #[serde(default)]
    pub untouched: BTreeSet<String>,
    /// Paths whose kind changes between a directory and anything else, as
    /// the root holds them when the change is written: `to-dir` (the new
    /// subtree is staged as one temp directory) or `from-dir` (the old
    /// directory is moved aside in the commit). Filled in by [`apply`] and
    /// kept in the journal.
    #[serde(default)]
    pub type_changes: BTreeMap<String, String>,
    /// Directories the change makes, removed again (when empty) if it is
    /// undone. Filled in by [`apply`] and kept in the journal.
    #[serde(default)]
    pub new_dirs: Vec<String>,
}

impl Plan {
    /// Whether the change writes or removes anything outside Recipe's profile
    /// ([`PROFILE`]). Only then are the root's caches due: its effects recipe
    /// is given the root without the profile.
    pub fn beyond_profile(&self) -> bool {
        self.accounts.is_some()
            || self
                .running_accounts
                .as_ref()
                .is_some_and(|r| r.root_name.is_none() && !r.lines.is_empty())
            || self
                .wanted
                .keys()
                .chain(&self.removals)
                .chain(&self.dirs)
                .chain(self.stale_new.iter().map(|(path, _)| path))
                .any(|path| !Path::new(path).starts_with(PROFILE))
    }

    /// Whether the change writes or removes any file that can affect `etc/ld.so.cache`.
    pub fn affects_library_cache(&self) -> bool {
        self.wanted
            .keys()
            .filter(|path| !self.untouched.contains(*path))
            .chain(&self.removals)
            .any(|path| {
                if Path::new(path).starts_with(PROFILE) {
                    return false;
                }
                path == "etc/ld.so.conf"
                    || path.starts_with("etc/ld.so.conf.d/")
                    || path.starts_with("lib/")
                    || path.starts_with("lib64/")
                    || path.starts_with("usr/lib/")
                    || path.starts_with("usr/lib64/")
                    || path.starts_with("usr/local/lib/")
                    || path.starts_with("usr/local/lib64/")
                    || Path::new(path)
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.ends_with(".so") || name.contains(".so."))
            })
    }
}

/// Where a configuration file the administrator changed is kept: a file or
/// link under `etc/` whose installed version differs from what is there (or
/// that is gone). Anything else that changed is refused.
fn edited_config(path: &str, prior: &Entry, current: Option<&Entry>) -> bool {
    path.starts_with("etc/") && prior.kind != "dir" && current.is_none_or(|c| c.kind != "dir")
}

/// Refuse ownership conflicts and administrator edits before publication. An
/// unchanged compatible file may have several owners; removing one retains it.
/// A configuration file under `etc/` the administrator changed is kept (see
/// [`Plan::kept`]); any other changed owned file refuses the change.
pub fn reconcile(
    old: &Receipt,
    payloads: &[Payload],
    remove: Option<&str>,
    observed: &BTreeMap<String, Entry>,
) -> Result<Plan> {
    let names = payloads
        .iter()
        .map(|p| p.package.name.as_str())
        .chain(remove)
        .collect::<BTreeSet<_>>();
    let mut receipt = old.clone();
    let mut wanted = BTreeMap::new();
    let mut removals = BTreeSet::new();
    let mut kept = BTreeSet::new();
    let mut dirs = BTreeSet::new();
    for name in &names {
        if let Some(package) = old.packages.get(*name) {
            for (path, prior) in &package.files {
                let mut current = observed.get(path).cloned();
                // Unspecified SELinux labels are assigned by installed kernel
                // policy; an authored label remains an exact constraint.
                if !prior.xattrs.contains_key("security.selinux")
                    && let Some(current) = &mut current
                {
                    current.xattrs.remove("security.selinux");
                }
                // The effects package holds caches that other programs
                // regenerate in place (fc-cache, glib-compile-schemas, ...);
                // the next effects output replaces or removes them whatever
                // their content, so a changed file is not an administrator edit.
                if *name != EFFECTS_PACKAGE && current.as_ref() != Some(prior) {
                    ensure!(
                        edited_config(path, prior, current.as_ref()),
                        "administrator edit or damaged owned file at {path}; refusing to overwrite/remove it. If a change of {name} was cut short, run it again with the recipe it ran: files already as that recipe makes them count as done"
                    );
                    if current.is_some() {
                        kept.insert(path.clone());
                    }
                    continue;
                }
                if prior.kind == "dir" {
                    dirs.insert(path.clone());
                } else {
                    removals.insert(path.clone());
                }
            }
        } else {
            ensure!(Some(*name) != remove, "package is not selected");
        }
        receipt.packages.remove(*name);
    }
    let mut beside = BTreeSet::new();
    let mut untouched = BTreeSet::new();
    // A directory several packages of one change carry: a package that only
    // has it as the parent of its files carries it as root:root 0755 (what an
    // unpacked tree makes), while the package it belongs to states its owner
    // and mode. The stated one is the directory's; two stated ones that
    // differ are refused below.
    let plain = |e: &Entry| {
        e.kind == "dir"
            && e.mode & 0o7777 == 0o755
            && e.uid == 0
            && e.gid == 0
            && e.user.as_deref().is_none_or(|user| user == "root")
            && e.group.as_deref().is_none_or(|group| group == "root")
            && e.xattrs.keys().all(|key| key == "security.selinux")
    };
    let mut stated = BTreeMap::<String, Option<Entry>>::new();
    for payload in payloads.iter() {
        for (path, entry) in &payload.package.files {
            if entry.kind != "dir" || plain(entry) {
                continue;
            }
            match stated.get(path) {
                None => {
                    stated.insert(path.clone(), Some(entry.clone()));
                }
                Some(Some(prior)) if prior != entry => {
                    stated.insert(path.clone(), None);
                }
                _ => {}
            }
        }
    }
    for payload in payloads {
        let mut package = payload.package.clone();
        let mut base_dirs = Vec::new();
        for (path, entry) in &mut package.files {
            if plain(entry)
                && let Some(Some(owner)) = stated.get(path)
            {
                *entry = owner.clone();
            }
            if entry.kind == "dir" {
                if let Some(current) = observed.get(path) {
                    if current.kind == "dir" {
                        // A directory the root already had and Recipe does not
                        // own is the base's: it is neither recorded nor changed.
                        if !old.packages.values().any(|p| p.files.contains_key(path)) {
                            base_dirs.push(path.clone());
                            continue;
                        }
                        // It keeps the owner and mode it has, unless this
                        // change states others for a folder that no package
                        // outside it records. A plain parent states none.
                        let mut same = current.clone();
                        if !entry.xattrs.contains_key("security.selinux") {
                            same.xattrs.remove("security.selinux");
                        }
                        if plain(entry)
                            || *entry == same
                            || old.packages.values().any(|p| {
                                !names.contains(p.name.as_str()) && p.files.contains_key(path)
                            })
                        {
                            *entry = current.clone();
                            untouched.insert(path.clone());
                        }
                    } else {
                        ensure!(
                            old.packages
                                .values()
                                .any(|p| names.contains(p.name.as_str())
                                    && p.files.contains_key(path)),
                            "directory conflicts with an unowned path: {path}"
                        );
                    }
                }
            } else if let Some(existing) = observed.get(path) {
                let owned = old.packages.values().any(|p| p.files.contains_key(path));
                if !owned
                    && (package.name == BASE_PACKAGE
                        || (path.starts_with("etc/") && existing.kind != "dir"))
                {
                    // A file no package owns where a package now carries one.
                    // Under etc/ (an edited file of a removed program, or one
                    // made by hand or by the installation) the machine's
                    // version stays and the package's goes beside it.
                    // Elsewhere only the base comes here (a service link, the
                    // installer's recab), and the release's version replaces
                    // it.
                    if path.starts_with("etc/") && existing != entry {
                        kept.insert(path.clone());
                        beside.insert(path.clone());
                    } else if existing == entry && matches!(entry.kind.as_str(), "file" | "symlink")
                    {
                        untouched.insert(path.clone());
                    }
                } else {
                    ensure!(owned, "unowned administrator/base file conflict at {path}");
                    if kept.contains(path) && existing != entry {
                        let same = old
                            .packages
                            .get(&package.name)
                            .and_then(|p| p.files.get(path))
                            == Some(&*entry);
                        if same {
                            untouched.insert(path.clone());
                        } else {
                            beside.insert(path.clone());
                        }
                    } else if !kept.contains(path)
                        && existing == entry
                        && matches!(entry.kind.as_str(), "file" | "symlink")
                    {
                        untouched.insert(path.clone());
                    }
                }
            }
            for other in receipt.packages.values() {
                if let Some(prior) = other.files.get(path) {
                    ensure!(
                        prior == entry,
                        "incompatible system package ownership at {path}"
                    );
                }
            }
            if let Some(prior) = wanted.insert(path.clone(), entry.clone()) {
                ensure!(prior == *entry, "incompatible incoming ownership at {path}");
            }
            removals.remove(path);
        }
        for path in base_dirs {
            package.files.remove(&path);
        }
        for path in &payload.removals {
            ensure!(
                old.packages
                    .get(&package.name)
                    .is_some_and(|p| p.files.contains_key(path)),
                "removal is not owned by {}: {path}",
                package.name
            );
        }
        // Accounts an earlier version created stay recorded.
        if let Some(prior) = old.packages.get(&package.name) {
            let mut all = prior.accounts.clone();
            all.extend(std::mem::take(&mut package.accounts));
            package.accounts = all;
        }
        receipt.packages.insert(package.name.clone(), package);
    }
    for package in receipt.packages.values() {
        for dependency in &package.dependencies {
            ensure!(
                receipt.packages.contains_key(dependency)
                    // Every base brings it, as a file of its own until it is
                    // read again.
                    || receipt
                        .own_program(dependency)
                        .is_some_and(|program| program.part_of_system()),
                "{} still requires {dependency}",
                package.name
            );
        }
        for path in package.files.keys() {
            removals.remove(path);
            dirs.remove(path);
        }
    }
    // A `.recipe-new` an earlier update wrote beside an `etc/` file of these
    // packages goes when this change does not write it again, unless the file
    // is still the edited one and this change brings the same new version.
    let mut stale_new = Vec::new();
    for name in &names {
        if let Some(package) = old.packages.get(*name) {
            for (path, prior) in &package.files {
                if path.starts_with("etc/")
                    && prior.kind == "file"
                    && !beside.contains(path)
                    && !(kept.contains(path) && untouched.contains(path))
                    && let Some(sha) = &prior.sha256
                {
                    stale_new.push((format!("{path}.recipe-new"), sha.clone()));
                }
            }
        }
    }
    // A kept file that is wanted again belongs to its package as before.
    let kept = kept
        .into_iter()
        .filter(|p| !wanted.contains_key(p) || beside.contains(p) || untouched.contains(p))
        .collect();
    Ok(Plan {
        receipt,
        changes: Vec::new(),
        wanted,
        removals: removals.into_iter().collect(),
        kept,
        beside,
        dirs: dirs.into_iter().collect(),
        accounts: None,
        running_accounts: None,
        stale_new,
        untouched,
        type_changes: BTreeMap::new(),
        new_dirs: Vec::new(),
    })
}

/// The account files of the root at `root` (empty text for a missing file).
pub(crate) fn account_files(root: &Path) -> Result<accounts::Files> {
    let read = |name: &str| -> Result<String> {
        let path = confined(root, name, false)?;
        match fs::read_to_string(&path) {
            Ok(text) => Ok(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    };
    Ok(accounts::Files {
        passwd: read("etc/passwd")?,
        group: read("etc/group")?,
        shadow: read("etc/shadow")?,
        gshadow: read("etc/gshadow")?,
    })
}

const ACCOUNT_FILES: [&str; 4] = ["etc/passwd", "etc/group", "etc/shadow", "etc/gshadow"];

/// Where a change's accounts go when it writes into the other root of a
/// running A/B system. Set once per run by [`share_accounts`]; anything else
/// (`--root DIR`, a one-root system) keeps [`AccountsMode::Own`].
#[derive(Clone)]
enum AccountsMode {
    /// The root's own account files only.
    Own,
    /// This computer's account files (the running `/etc`, the settings the
    /// roots share) and the root's own, with the same names and ids.
    Shared { running: PathBuf, root_name: String },
    /// An A/B system whose `/etc` is not shared at this boot (`temporary`,
    /// `locked`, or not recorded): the root's own account files only, said
    /// once when an account is added.
    OwnAtThisBoot { word: String, root_name: String },
}

static ACCOUNTS_MODE: std::sync::Mutex<AccountsMode> = std::sync::Mutex::new(AccountsMode::Own);
static OWN_ROOT_TOLD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn accounts_mode() -> AccountsMode {
    ACCOUNTS_MODE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Called once by a run that writes into root `root_name`, the other root of
/// the running A/B system whose root is `running`. When the first line of
/// `running`'s `/run/recab/settings` is `shared`, the computer's account
/// files are the running `/etc` (an overlay over the booted root, writable):
/// owners in the other root get the ids their names have there, and an
/// account the change needs goes into both those files and the other root's
/// own, with the same name and id. Otherwise the root's own files are used,
/// as for any root.
pub fn share_accounts(running: &Path, root_name: &str) {
    let settings = fs::read_to_string(running.join("run/recab/settings")).unwrap_or_default();
    let word = settings
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_owned();
    let mode = if word == "shared" {
        AccountsMode::Shared {
            running: running.to_path_buf(),
            root_name: root_name.to_owned(),
        }
    } else {
        AccountsMode::OwnAtThisBoot {
            word: if word.is_empty() {
                "not set up".into()
            } else {
                word
            },
            root_name: root_name.to_owned(),
        }
    };
    *ACCOUNTS_MODE.lock().unwrap_or_else(|e| e.into_inner()) = mode;
}

/// The running root whose `/etc` holds this computer's account files, in
/// shared mode ([`share_accounts`]).
pub fn shared_accounts_root() -> Option<PathBuf> {
    match accounts_mode() {
        AccountsMode::Shared { running, .. } => Some(running),
        _ => None,
    }
}

/// What resolving a change's owners decided about accounts.
#[derive(Default)]
pub struct Resolved {
    /// The root's own new account files, when they change.
    pub files: Option<accounts::Files>,
    /// In shared mode, or when the running root is written into, what goes
    /// into this computer's account files.
    pub running: Option<RunningAccounts>,
}

/// The accounts a change adds to this computer's account files (the running
/// `/etc`), written at apply time ([`apply`]): in shared mode, and when the
/// running root is written into.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct RunningAccounts {
    /// The running root.
    pub root: PathBuf,
    /// The other root's name, for messages; none when the change is written
    /// into the running root.
    pub root_name: Option<String>,
    /// sysusers.d lines with explicit ids: applied to the files as they are
    /// at apply time, so the ids are the ones the plan gave the owners.
    pub lines: Vec<String>,
    /// `kind:name` of the accounts created here that also went into the
    /// root's own account files.
    pub both: BTreeSet<String>,
    /// Accounts this computer's settings had that were added to the root's
    /// own account files, with the id they have there.
    pub own_only: Vec<Account>,
}

/// One word of a sysusers.d line, quoted when it must be.
fn sysusers_word(value: &str) -> String {
    if value.is_empty() {
        "''".into()
    } else if !value.contains([' ', '\t', '\'', '"']) {
        value.into()
    } else if !value.contains('\'') {
        format!("'{value}'")
    } else {
        format!("\"{}\"", value.replace('"', ""))
    }
}

/// The fields of `name`'s line in a passwd, group or shadow file.
fn account_line<'a>(text: &'a str, name: &str) -> Option<Vec<&'a str>> {
    text.lines()
        .map(|l| l.split(':').collect::<Vec<_>>())
        .find(|f| f.first() == Some(&name))
}

/// A sysusers.d line that makes `kind` (`user` or `group`) `name` as `files`
/// has it, with id `id` (`None`: the id `files` gives it).
fn line_from(files: &accounts::Files, kind: &str, name: &str, id: Option<&str>) -> Option<String> {
    if kind == "group" {
        let f = account_line(&files.group, name)?;
        return Some(format!("g {name} {}", id.unwrap_or(f.get(2)?)));
    }
    let f = account_line(&files.passwd, name)?;
    if f.len() < 7 {
        return None;
    }
    let id = match id {
        Some(id) => id.to_owned(),
        None => {
            let group = f[3]
                .parse::<u32>()
                .ok()
                .and_then(|gid| {
                    accounts::ids(&files.group)
                        .into_iter()
                        .find(|(_, g)| *g == gid)
                        .map(|(n, _)| n)
                })
                .unwrap_or_else(|| f[3].to_owned());
            format!("{}:{group}", f[2])
        }
    };
    let locked = account_line(&files.shadow, name).is_some_and(|s| s.get(7) == Some(&"1"));
    Some(format!(
        "{} {name} {id} {} {} {}",
        if locked { "u!" } else { "u" },
        sysusers_word(f[4]),
        sysusers_word(f[5]),
        sysusers_word(f[6])
    ))
}

/// The sysusers.d lines, with explicit ids, that make the accounts `created`
/// as `after` has them. Groups first: a user line names its group.
fn lines_of(after: &accounts::Files, created: &BTreeMap<usize, Vec<Account>>) -> Vec<String> {
    let mut lines = Vec::new();
    for account in created.values().flatten() {
        match account.kind.as_str() {
            "member" => lines.push(format!(
                "m {} {}",
                account.name,
                account.group.clone().unwrap_or_default()
            )),
            kind => lines.extend(line_from(after, kind, &account.name, None)),
        }
    }
    lines.sort_by_key(|l| match l.split(' ').next() {
        Some("g") => 0,
        Some("m") => 2,
        _ => 1,
    });
    lines
}

/// Whether `root` is the root that is running.
fn is_running_root(root: &Path) -> bool {
    let running = std::env::var_os("RECIPE_BOOTED_ROOT").map_or_else(|| "/".into(), PathBuf::from);
    matches!(
        (fs::canonicalize(root), fs::canonicalize(running)),
        (Ok(root), Ok(running)) if root == running
    )
}

/// The accounts of `lines` in shared mode: created in this computer's
/// account files (under `running`), with ids free there and in the root's own
/// files (the id the root's own files give a name, when it is free in this
/// computer's), and every account the change needs (the lines' names and the
/// owner names in `wanted`, users then groups) that the root's own files
/// lack added to those with the same name and id. Returns this computer's
/// files as they will be (owners resolve to them), the accounts created
/// there by package index, the root's own new files when they change, and
/// what apply writes into this computer's files.
#[allow(clippy::type_complexity)]
fn shared_accounts(
    root: &Path,
    running: &Path,
    root_name: &str,
    lines: &[(usize, String)],
    wanted: &(BTreeSet<String>, BTreeSet<String>),
) -> Result<(
    accounts::Files,
    BTreeMap<usize, Vec<Account>>,
    Option<accounts::Files>,
    Option<RunningAccounts>,
)> {
    let computer = account_files(running)?;
    let own = account_files(root)?;
    let (c_users, c_groups) = (
        accounts::ids(&computer.passwd),
        accounts::ids(&computer.group),
    );
    let (o_users, o_groups) = (accounts::ids(&own.passwd), accounts::ids(&own.group));
    let declared = |kinds: &[&str], name: &str| {
        lines.iter().any(|(_, l)| {
            let w = accounts::words(l.trim());
            w.len() >= 2 && kinds.contains(&w[0].as_str()) && w[1] == name
        })
    };
    let mut lines = lines.to_vec();
    // An owner the root's own files have and this computer's lack (added at
    // a boot whose settings were not shared) is made here as the root has it.
    for name in &wanted.1 {
        if !c_groups.contains_key(name) && o_groups.contains_key(name) && !declared(&["g"], name) {
            lines.push((0, format!("g {name} -")));
        }
    }
    for name in &wanted.0 {
        if !c_users.contains_key(name)
            && o_users.contains_key(name)
            && !declared(&["u", "u!"], name)
            && let Some(line) = line_from(&own, "user", name, Some("-"))
        {
            lines.push((0, line));
        }
    }
    // The id the root's own files give a name, where this computer's files
    // have it free; those ids are not avoided, every other id they use is.
    let mut preferred = BTreeSet::new();
    for (_, line) in lines.iter_mut() {
        let mut w = accounts::words(line.trim());
        if w.len() < 2 || w.get(2).is_some_and(|id| id != "-") {
            continue;
        }
        let (kind, name) = (w[0].clone(), w[1].clone());
        let id = match kind.as_str() {
            "g" if !c_groups.contains_key(&name) => o_groups.get(&name),
            "u" | "u!" if !c_users.contains_key(&name) => o_users.get(&name),
            _ => None,
        };
        let Some(id) = id.copied() else { continue };
        let taken = if kind == "g" {
            c_groups.values().any(|v| *v == id)
        } else {
            c_users.values().any(|v| *v == id)
        };
        if taken {
            continue;
        }
        preferred.insert(id);
        w.resize(w.len().max(3), String::new());
        w[2] = id.to_string();
        *line = w
            .iter()
            .enumerate()
            .map(|(i, v)| if i < 3 { v.clone() } else { sysusers_word(v) })
            .collect::<Vec<_>>()
            .join(" ");
    }
    let avoid: BTreeSet<u32> = o_users
        .values()
        .chain(o_groups.values())
        .copied()
        .filter(|id| !preferred.contains(id))
        .collect();
    let (after, created) = accounts::create_avoiding(computer.clone(), &lines, &avoid)?;
    let (a_users, a_groups) = (accounts::ids(&after.passwd), accounts::ids(&after.group));
    // Every account the change needs.
    let (mut users, mut groups) = (wanted.0.clone(), wanted.1.clone());
    for (_, line) in &lines {
        let w = accounts::words(line.trim());
        match w.first().map(String::as_str) {
            Some("g") if w.len() >= 2 => {
                groups.insert(w[1].clone());
            }
            Some("u" | "u!") if w.len() >= 2 => {
                users.insert(w[1].clone());
            }
            Some("m") if w.len() >= 3 => {
                users.insert(w[1].clone());
                groups.insert(w[2].clone());
            }
            _ => {}
        }
    }
    for user in &users {
        if let Some(f) = account_line(&after.passwd, user)
            && let Some(gid) = f.get(3).and_then(|g| g.parse::<u32>().ok())
            && let Some((name, _)) = a_groups.iter().find(|(_, g)| **g == gid)
        {
            groups.insert(name.clone());
        }
    }
    // The same names and ids in the root's own files; an id the root's own
    // files give another name is replaced there by a free one.
    let mut derived = Vec::new();
    let mut moved = Vec::new();
    for (kind, names, have, mine) in [
        ("group", &groups, &a_groups, &o_groups),
        ("user", &users, &a_users, &o_users),
    ] {
        for name in names {
            let Some(id) = have.get(name) else { continue };
            match mine.get(name) {
                Some(theirs) if theirs != id => eprintln!(
                    "recipe: warning: {kind} {name} is {id} in this computer's settings and {theirs} in root {root_name}'s own account files; the change's files get {id}."
                ),
                Some(_) => {}
                None => {
                    let other = mine.iter().find(|(_, v)| *v == id).map(|(n, _)| n.clone());
                    let line = match &other {
                        Some(other) => {
                            moved.push((kind, name.clone(), *id, other.clone()));
                            line_from(&after, kind, name, Some("-"))
                        }
                        None => line_from(&after, kind, name, None),
                    };
                    derived.extend(line.map(|l| (0, l)));
                }
            }
        }
    }
    for (_, line) in &lines {
        if accounts::words(line.trim())
            .first()
            .is_some_and(|k| k == "m")
        {
            derived.push((0, line.clone()));
        }
    }
    let (own_after, own_created) = accounts::create(own.clone(), &derived)?;
    let own_ids = (
        accounts::ids(&own_after.passwd),
        accounts::ids(&own_after.group),
    );
    for (kind, name, id, other) in moved {
        let now = if kind == "user" {
            own_ids.0.get(&name)
        } else {
            own_ids.1.get(&name)
        };
        eprintln!(
            "recipe: warning: root {root_name}'s own account files give {id} to {other}, so {kind} {name} is {} there and {id} in this computer's settings.",
            now.map_or_else(|| "missing".into(), u32::to_string)
        );
    }
    let own_new: Vec<Account> = own_created.into_values().flatten().collect();
    let key = |a: &Account| format!("{}:{}", a.kind, a.name);
    let made: BTreeSet<String> = created.values().flatten().map(key).collect();
    let running = RunningAccounts {
        root: running.to_path_buf(),
        root_name: Some(root_name.to_owned()),
        lines: lines_of(&after, &created),
        both: own_new
            .iter()
            .map(key)
            .filter(|k| made.contains(k))
            .collect(),
        own_only: own_new
            .iter()
            .filter(|a| !made.contains(&key(a)))
            .cloned()
            .collect(),
    };
    let own_files = (own_after != own).then_some(own_after);
    Ok((after, created, own_files, Some(running)))
}

/// The account lock of the files under `etc` (`lckpwdf`): a write lock on
/// `.pwd.lock`, tried for up to 15 seconds as glibc does. Held while the
/// returned file is open.
fn account_lock(etc: &Path) -> Result<fs::File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let path = etc.join(".pwd.lock");
    let file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    let start = std::time::Instant::now();
    loop {
        let mut lock: libc::flock = unsafe { std::mem::zeroed() };
        lock.l_type = libc::F_WRLCK as libc::c_short;
        lock.l_whence = libc::SEEK_SET as libc::c_short;
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) } == 0 {
            return Ok(file);
        }
        let error = std::io::Error::last_os_error();
        let busy = matches!(error.raw_os_error(), Some(libc::EACCES | libc::EAGAIN));
        ensure!(busy, "cannot lock {}: {error}", path.display());
        ensure!(
            start.elapsed() < std::time::Duration::from_secs(15),
            "{} stayed locked for 15 seconds (passwd, useradd or another account tool is changing the accounts); nothing was written, and the same command can run again",
            path.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// The account files of this computer, in the order their `<file>+` files
/// are taken (one fixed order, so two writers that both take them all never
/// wait on each other crosswise), with the mode a missing one is made with.
const RUNNING_ACCOUNT_FILES: [(&str, u32); 4] = [
    ("group", 0o644),
    ("gshadow", 0o600),
    ("passwd", 0o644),
    ("shadow", 0o600),
];

/// The `<file>+` files of this computer's four account files, created
/// exclusively and held until each is renamed over its file. Whatever is
/// still held when this is dropped (an error, or a file that did not change)
/// is removed.
struct AccountPlusFiles {
    held: Vec<(PathBuf, Option<fs::File>)>,
}

impl Drop for AccountPlusFiles {
    fn drop(&mut self) {
        for (path, file) in &mut self.held {
            if file.take().is_some() {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// Take `<file>+` of all four account files under `etc`, in the order of
/// [`RUNNING_ACCOUNT_FILES`], each created exclusively and waited for up to
/// 3 seconds as BusyBox does. BusyBox (AcornOS) never takes `.pwd.lock`:
/// its `passwd`, `adduser` and `addgroup` only create `<file>+` with
/// `O_CREAT|O_EXCL`, write it and rename it over the file, so holding all
/// four `+` files is what keeps them out while Recipe writes. If one cannot
/// be taken, the ones already taken are removed and the run refuses.
fn take_account_plus_files(etc: &Path) -> Result<AccountPlusFiles> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut taken = AccountPlusFiles { held: Vec::new() };
    for (name, _) in RUNNING_ACCOUNT_FILES {
        let plus = etc.join(format!("{name}+"));
        let start = std::time::Instant::now();
        let file = loop {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&plus)
            {
                Ok(file) => break file,
                Err(e)
                    if e.kind() == std::io::ErrorKind::AlreadyExists
                        && start.elapsed() < std::time::Duration::from_secs(3) =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => anyhow::bail!(
                    "{} exists: another program is changing accounts, or a crashed one left it. If no passwd/useradd/adduser is running, remove it and run the command again. Nothing was written to this computer's account files.",
                    plus.display()
                ),
                Err(e) => {
                    return Err(e).with_context(|| format!("creating {}", plus.display()));
                }
            }
        };
        taken.held.push((plus, Some(file)));
    }
    Ok(taken)
}

/// Replace this computer's account file `path` with `text` through its held
/// `<file>+` (`out`, at `plus`): written, flushed, given the old file's mode
/// and owner (or `mode` for a new file), renamed over it.
fn write_running_account_file(
    path: &Path,
    plus: &Path,
    mut out: fs::File,
    text: &str,
    mode: u32,
) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let (mode, owner) = match fs::symlink_metadata(path) {
        Ok(md) => {
            ensure!(
                md.is_file(),
                "{} is not a regular file, so accounts cannot be added to it",
                path.display()
            );
            (md.mode() & 0o7777, Some((md.uid(), md.gid())))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (mode, None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    (|| -> Result<()> {
        out.write_all(text.as_bytes())?;
        out.sync_all()?;
        drop(out);
        if let Some((uid, gid)) = owner
            && unsafe { libc::geteuid() } == 0
        {
            std::os::unix::fs::lchown(plus, Some(uid), Some(gid))?;
        }
        fs::set_permissions(plus, fs::Permissions::from_mode(mode))?;
        fs::rename(plus, path)?;
        Ok(())
    })()
    .with_context(|| format!("writing {}", path.display()))
}

/// Write the accounts of a plan into this computer's account files, on the
/// files as they are now. An id the plan gave a name that
/// another account took since is refused: the change's file owners are that
/// id.
///
/// Locking: first `.pwd.lock` (`lckpwdf`, which glibc and shadow-utils
/// honour), then all four `<file>+` files ([`take_account_plus_files`],
/// which BusyBox honours); only then are the files read, checked, written
/// into their `+` files and renamed over. On any error the `+` files still
/// held are removed.
///
/// Remaining risk: BusyBox opens the old file, and later reads that
/// descriptor, before it takes `<file>+`. A BusyBox `passwd`/`adduser` that
/// read a file just before Recipe renamed over it writes back its own copy,
/// without Recipe's new line. The account is then missing from this
/// computer's files (the other root's own files keep it); a later change that
/// declares the account again adds it back, and an unrelated change does not.
fn write_running_accounts(running: &RunningAccounts) -> Result<()> {
    if running.lines.is_empty() {
        return Ok(());
    }
    let etc = confined(&running.root, "etc", false)?;
    let _lock = account_lock(&etc)?;
    let mut plus = take_account_plus_files(&etc)?;
    let before = account_files(&running.root)?;
    let (users, groups) = (accounts::ids(&before.passwd), accounts::ids(&before.group));
    for line in &running.lines {
        let w = accounts::words(line.trim());
        let (kind, map) = match w.first().map(String::as_str) {
            Some("g") => ("group", &groups),
            Some("u" | "u!") => ("user", &users),
            _ => continue,
        };
        let (Some(name), Some(id)) = (w.get(1), w.get(2)) else {
            continue;
        };
        let Ok(id) = id.split(':').next().unwrap_or_default().parse::<u32>() else {
            continue;
        };
        let clash = match map.get(name) {
            Some(have) => (*have != id).then(|| format!("{kind} {name} is {have} there now")),
            None => map
                .iter()
                .find(|(_, v)| **v == id)
                .map(|(other, _)| format!("{other} has {id} there now")),
        };
        if let Some(clash) = clash {
            anyhow::bail!(
                "this computer's account files ({}) changed while the change was prepared: {clash}, and the change gives {kind} {name} the id {id}. Nothing was written; the same command plans again with the accounts as they are now.",
                etc.display()
            );
        }
    }
    let lines: Vec<(usize, String)> = running.lines.iter().map(|l| (0, l.clone())).collect();
    let (after, _) = accounts::create(before.clone(), &lines)?;
    let texts = [
        (&before.group, &after.group),
        (&before.gshadow, &after.gshadow),
        (&before.passwd, &after.passwd),
        (&before.shadow, &after.shadow),
    ];
    for (((name, mode), (old, new)), (plus_path, held)) in RUNNING_ACCOUNT_FILES
        .iter()
        .zip(texts)
        .zip(plus.held.iter_mut())
    {
        if old == new {
            continue;
        }
        let out = held.take().context("an account file's + file is held")?;
        let written = write_running_account_file(&etc.join(name), plus_path, out, new, *mode);
        if written.is_err() {
            let _ = fs::remove_file(&*plus_path);
        }
        written?;
    }
    Ok(())
}

/// Create the accounts the payloads need in the root at `root` and resolve
/// their file owner names to that root's ids. The lines are the payloads'
/// own `usr/lib/sysusers.d/*.conf` files (by file name, as one directory
/// lists them), then the accounts their recipes declared. Returns the root's
/// new account files when accounts are created; each payload's package
/// records the accounts it created. In shared mode ([`share_accounts`]) the
/// ids are this computer's (the running `/etc`), and the accounts go into
/// both places ([`shared_accounts`]). Accounts of the running root are not
/// returned as whole new files: apply adds them to the files as they are then.
pub fn resolve_owners(root: &Path, payloads: &mut [Payload]) -> Result<Resolved> {
    let mut files_lines: Vec<(String, usize, String)> = Vec::new();
    for (index, payload) in payloads.iter().enumerate() {
        for (path, entry) in &payload.package.files {
            let Some(name) = path.strip_prefix("usr/lib/sysusers.d/") else {
                continue;
            };
            if name.contains('/') || !name.ends_with(".conf") {
                continue;
            }
            let source = match entry.kind.as_str() {
                "file" => payload.paths.get(path),
                "hardlink" => entry.link.as_ref().and_then(|l| payload.paths.get(l)),
                _ => None,
            };
            let Some(source) = source else { continue };
            let text = fs::read_to_string(payload.root.join(source))
                .with_context(|| format!("reading {path} of {}", payload.package.name))?;
            files_lines.push((name.to_owned(), index, text));
        }
    }
    files_lines.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()).then(a.1.cmp(&b.1)));
    let mut lines: Vec<(usize, String)> = Vec::new();
    // The base's accounts come first: they are its own account files' lines,
    // with the ids its files were made with, which a sysusers.d `-` line
    // must not take first.
    for (index, payload) in payloads.iter().enumerate() {
        if payload.package.name == BASE_PACKAGE {
            lines.extend(payload.accounts.iter().map(|l| (index, l.clone())));
        }
    }
    for (_, index, text) in &files_lines {
        lines.extend(text.split('\n').map(|l| (*index, l.to_owned())));
    }
    for (index, payload) in payloads.iter().enumerate() {
        if payload.package.name != BASE_PACKAGE {
            lines.extend(payload.accounts.iter().map(|l| (index, l.clone())));
        }
    }
    let named = payloads.iter().any(|p| {
        p.package
            .files
            .values()
            .chain(p.seeds.values())
            .any(|e| e.user.is_some() || e.group.is_some())
    });
    if lines.is_empty() && !named {
        return Ok(Resolved::default());
    }
    let mode = accounts_mode();
    let in_running = matches!(mode, AccountsMode::Own) && is_running_root(root);
    let (after, created, own, running) = match &mode {
        AccountsMode::Shared { running, root_name } => {
            let mut wanted = (BTreeSet::new(), BTreeSet::new());
            for payload in payloads.iter() {
                for entry in payload.package.files.values().chain(payload.seeds.values()) {
                    wanted.0.extend(entry.user.clone());
                    wanted.1.extend(entry.group.clone());
                }
            }
            shared_accounts(root, running, root_name, &lines, &wanted)?
        }
        _ => {
            let before = account_files(root)?;
            let (after, created) = accounts::create(before.clone(), &lines)?;
            if in_running {
                let running = (!created.is_empty()).then(|| RunningAccounts {
                    root: root.to_path_buf(),
                    root_name: None,
                    lines: lines_of(&after, &created),
                    both: BTreeSet::new(),
                    own_only: Vec::new(),
                });
                (after, created, None, running)
            } else {
                let own = (after != before).then(|| after.clone());
                (after, created, own, None)
            }
        }
    };
    if let AccountsMode::OwnAtThisBoot { word, root_name } = &mode
        && created.values().any(|a| !a.is_empty())
        && !OWN_ROOT_TOLD.swap(true, std::sync::atomic::Ordering::Relaxed)
    {
        eprintln!(
            "This computer's settings in /etc are {word} at this boot, so accounts a system change adds go only into root {root_name}'s own account files; the next system change after a normal boot adds them to this computer's settings too."
        );
    }
    let changed = !created.is_empty() || own.is_some();
    if changed {
        for payload in payloads.iter() {
            for name in ACCOUNT_FILES {
                ensure!(
                    !payload.package.files.contains_key(name),
                    "{} brings its own {name}, and the change also creates accounts in it; \
                     a system package cannot carry the root's account files",
                    payload.package.name
                );
            }
        }
    }
    let mut users = accounts::ids(&after.passwd);
    let mut groups = accounts::ids(&after.group);
    users.entry("root".into()).or_insert(0);
    groups.entry("root".into()).or_insert(0);
    for (index, payload) in payloads.iter_mut().enumerate() {
        let package = &mut payload.package;
        package.accounts = created.get(&index).cloned().unwrap_or_default();
        let wheel = groups.get("wheel");
        for account in &package.accounts {
            let joins = match account.kind.as_str() {
                "member" => account.group.as_deref() == Some("wheel"),
                "user" => account_line(&after.passwd, &account.name)
                    .and_then(|f| f.get(3)?.parse::<u32>().ok())
                    .is_some_and(|gid| wheel == Some(&gid)),
                _ => false,
            };
            if joins {
                eprintln!(
                    "recipe: {} adds the account {} to the group wheel, the administrators.",
                    package.name, account.name
                );
            }
        }
        for (path, entry) in package.files.iter_mut().chain(payload.seeds.iter_mut()) {
            if let Some(user) = entry.user.take() {
                entry.uid = *users.get(&user).with_context(|| {
                    format!(
                        "{path} of {} belongs to user {user}, which {} does not have and which \
                         no sysusers.d file of the change creates; the recipe can declare it: \
                         target_finalize(root, #{{ owners: \"apply\", accounts: [\"u {user} -\"] }})",
                        package.name,
                        root.display()
                    )
                })?;
            }
            if let Some(group) = entry.group.take() {
                entry.gid = *groups.get(&group).with_context(|| {
                    format!(
                        "{path} of {} belongs to group {group}, which {} does not have and which \
                         no sysusers.d file of the change creates; the recipe can declare it: \
                         target_finalize(root, #{{ owners: \"apply\", accounts: [\"g {group} -\"] }})",
                        package.name,
                        root.display()
                    )
                })?;
            }
        }
    }
    Ok(Resolved {
        files: if running.is_some() || in_running {
            own
        } else {
            changed.then_some(after)
        },
        running,
    })
}

/// The whole plan of a change to the root at `root`: accounts and owners,
/// what the root holds now, and the reconciled result.
pub fn plan(
    root: &Path,
    old: &Receipt,
    payloads: &mut [Payload],
    remove: Option<&str>,
) -> Result<Plan> {
    let accounts = resolve_owners(root, payloads)?;
    let changes = Changed::of(old, payloads, remove);
    // Files an interrupted change already put in place as these payloads
    // have them count as done (see [`adopt_written`]).
    let mut old = old.clone();
    for payload in payloads.iter_mut() {
        let incoming = &payload.package;
        crate::program_updates::check_origin(
            root,
            &old,
            &incoming.name,
            &incoming.recipe_digest,
            &incoming.recipe,
        )?;
        if old.own.is_none() {
            take_tool(root, &mut old, &mut payload.package)?;
        }
        adopt_written(root, &mut old, &payload.package)?;
    }
    let old = &old;
    let observed = observe(root, old, &old.affected(payloads, remove))?;
    let mut plan = reconcile(old, payloads, remove, &observed)?;
    plan.changes = changes;
    plan.accounts = accounts.files;
    plan.running_accounts = accounts.running;
    Ok(plan)
}

/// In `old`, hand the files of a system tool from the base to `incoming`, a
/// signed update of that tool: the change then replaces them as the files of
/// an earlier version of it. Only an update signed for the release this root
/// runs does so. It brings all of the tool's programs, and may bring its other
/// files ([`crate::sources::Tool`]) and its licence notice, nothing else. A
/// file the installer puts into one kind of installation leaves `incoming`
/// where this root has none. Any other recipe with a tool's name meets the
/// base's files as every recipe does, and is refused.
fn take_tool(root: &Path, old: &mut Receipt, incoming: &mut Package) -> Result<()> {
    let name = incoming.name.clone();
    let (Some(tool), Some(serial)) = (
        crate::sources::tool(&name),
        crate::sources::app_update_serial(&incoming.recipe),
    ) else {
        return Ok(());
    };
    ensure!(
        crate::release::installed(root)?.is_some_and(|release| release.serial == serial),
        "the update of {name} is signed for the release with serial {serial}, which is not the one in {}",
        root.display()
    );
    let notice = format!("usr/share/licenses/{name}/");
    for (path, entry) in &incoming.files {
        ensure!(
            entry.kind == "dir"
                || (entry.kind == "file" && (tool.brings(path) || path.starts_with(&notice))),
            "the update of {name} brings /{path}, which is not one of its files"
        );
    }
    let mut taken = old
        .packages
        .get(&name)
        .map(|held| held.files.clone())
        .unwrap_or_default();
    // An earlier update brought it in place of the base's: without a newer one
    // the change would delete it.
    for path in taken.keys().filter(|path| tool.brings(path)) {
        ensure!(
            incoming.files.contains_key(path),
            "the update of {name} lacks /{path}, which the update before it brought"
        );
    }
    // No package owns these: what is there now is what the change replaces.
    let placed: BTreeSet<String> = tool
        .placed
        .iter()
        .filter(|path| incoming.files.contains_key(**path) && !taken.contains_key(**path))
        .map(|path| (*path).to_owned())
        .collect();
    let mut there = observe(root, old, &placed)?;
    for path in placed {
        match there.remove(&path) {
            Some(entry) => {
                ensure!(entry.kind == "file", "/{path} is not a plain file");
                taken.insert(path, entry);
            }
            None => {
                incoming.files.remove(&path);
                // Nor the folders that were for it alone.
                for folder in Path::new(&path).ancestors().skip(1) {
                    let folder = folder.to_string_lossy();
                    let below = format!("{folder}/");
                    if incoming.files.keys().any(|path| path.starts_with(&below)) {
                        break;
                    }
                    incoming.files.remove(folder.as_ref());
                }
            }
        }
    }
    let base = old
        .packages
        .get_mut(BASE_PACKAGE)
        .with_context(|| format!("{} records no base", root.display()))?;
    for path in tool.own {
        if incoming.files.contains_key(*path)
            && let Some(entry) = base.files.remove(*path)
        {
            ensure!(
                entry.kind == "file",
                "/{path} is not a plain file in the base"
            );
            taken.insert((*path).to_owned(), entry);
        }
    }
    for path in tool.programs {
        ensure!(
            incoming.files.contains_key(*path),
            "the update of {name} lacks /{path}"
        );
        if let Some(entry) = base.files.remove(*path) {
            ensure!(
                entry.kind == "file",
                "/{path} is not a plain file in the base"
            );
            taken.insert((*path).to_owned(), entry);
        }
        ensure!(
            taken.contains_key(*path),
            "this system has no /{path}, so there is no {name} to update"
        );
    }
    let mut package = incoming.clone();
    package.files = taken;
    package.dependencies.clear();
    package.accounts.clear();
    old.packages.insert(name, package);
    Ok(())
}

/// In `old`, give the base back what signed updates of the system's tools took
/// from it ([`take_tool`]): a newer release brings its own. What the installer
/// put there is no file of any base: it stays as it is, and no package's again.
fn return_tools(old: &mut Receipt) {
    if !old.packages.contains_key(BASE_PACKAGE) {
        return;
    }
    let tools: Vec<(String, &crate::sources::Tool)> = old
        .packages
        .values()
        .filter(|package| crate::sources::app_update_serial(&package.recipe).is_some())
        .filter_map(|package| Some((package.name.clone(), crate::sources::tool(&package.name)?)))
        .collect();
    for (name, tool) in tools {
        let Some(package) = old.packages.remove(&name) else {
            continue;
        };
        if let Some(base) = old.packages.get_mut(BASE_PACKAGE) {
            for (path, entry) in package.files {
                if !tool.placed.contains(&path.as_str()) {
                    base.files.entry(path).or_insert(entry);
                }
            }
        }
    }
}

/// What planning a new base did besides the plan itself.
pub struct BasePlan {
    pub plan: Plan,
    /// Paths of the old base an interrupted apply had already brought to the
    /// new release (written as the release has them, or removed when the
    /// release drops them): taken as done instead of as damage.
    pub adopted: Vec<String>,
    /// Paths another package of the root owns with other contents: that
    /// package keeps them, and the base's version is not written.
    pub left_to_others: Vec<(String, String)>,
    /// Files of the running kernel's modules kept as
    /// [`PREVIOUS_KERNEL_PACKAGE`].
    pub kept_modules: usize,
}

/// The plan that replaces the root's `base` with `payload` (the new release's
/// base tree, see `crate::release`). Accounts and owners as for any change,
/// then three things only a base has: a file an interrupted apply already wrote
/// as the release has it (or removed as the release drops it) counts as done,
/// so the same command finishes the job; a file a package of `updating` owns
/// with other contents becomes the base's, because that package is installed
/// from the release's recipe next and the release gives the file to its base;
/// and a file any other package owns with other contents (the effects
/// package's caches, a group the release does not change) stays that
/// package's.
///
/// `keep_modules` is the release of the running kernel when the root is the
/// running one: the old base's files under `usr/lib/modules/RELEASE/` the
/// new base does not carry move to [`PREVIOUS_KERNEL_PACKAGE`] and stay. The
/// modules an earlier apply kept go back to the base first, so they are
/// removed unless they are kept again. Writing the same release's base once
/// more leaves them: the boot entry they belong to stays as well.
///
/// The programs of `stay` ([`crate::program_updates::staying`]) keep their
/// newer version: the base's files of them are not written.
pub fn plan_base(
    root: &Path,
    old: &Receipt,
    payload: &mut Payload,
    updating: &[String],
    stay: &BTreeSet<String>,
    keep_modules: Option<&str>,
    verified_untouched: Option<&BTreeMap<String, Entry>>,
) -> Result<BasePlan> {
    ensure!(
        payload.package.name == BASE_PACKAGE,
        "a base plan needs the base package"
    );
    let own = crate::own_programs::brought(root, payload)?;
    let changes = Changed::of(old, std::slice::from_ref(&*payload), None);
    let mut old = old.clone();
    // What is never the base's (machine files, the target metadata, the
    // receipt; `crate::release::is_base_path`) is neither written nor
    // compared, also where an older base entry recorded it: such an entry
    // forgets the path and leaves the file as it is.
    if let Some(base) = old.packages.get_mut(BASE_PACKAGE) {
        base.files
            .retain(|path, _| crate::release::is_base_path(path));
    }
    payload
        .package
        .files
        .retain(|path, _| crate::release::is_base_path(path));
    let mut kept_modules = 0;
    let same_release = old
        .packages
        .get(BASE_PACKAGE)
        .is_some_and(|base| base.recipe_digest == payload.package.recipe_digest);
    crate::own_programs::return_to_base(&mut old, stay);
    for program in own.iter().flat_map(|list| &list.programs) {
        if stay.contains(&program.name) {
            for path in &program.files {
                payload.package.files.remove(path);
            }
        }
    }
    if !same_release {
        return_tools(&mut old);
    }
    if !same_release
        && let Some(previous) = old.packages.remove(PREVIOUS_KERNEL_PACKAGE)
        && let Some(base) = old.packages.get_mut(BASE_PACKAGE)
    {
        for (path, entry) in previous.files {
            base.files.entry(path).or_insert(entry);
        }
    }
    if let Some(release) = keep_modules
        && !release.is_empty()
        && !release.contains('/')
        && let Some(base) = old.packages.get_mut(BASE_PACKAGE)
    {
        let dir = format!("usr/lib/modules/{release}");
        let prefix = format!("{dir}/");
        let keep: BTreeMap<String, Entry> = base
            .files
            .iter()
            .filter(|(path, _)| {
                (**path == dir || path.starts_with(&prefix))
                    && !payload.package.files.contains_key(*path)
            })
            .map(|(p, e)| (p.clone(), e.clone()))
            .collect();
        if !keep.is_empty() {
            kept_modules = keep.len();
            for path in keep.keys() {
                base.files.remove(path);
            }
            let package = Package {
                name: PREVIOUS_KERNEL_PACKAGE.into(),
                version: release.into(),
                recipe: base.recipe.clone(),
                recipe_digest: base.recipe_digest.clone(),
                architecture: base.architecture.clone(),
                target: "release".into(),
                dependencies: Vec::new(),
                files: keep,
                accounts: Vec::new(),
            };
            old.packages.insert(PREVIOUS_KERNEL_PACKAGE.into(), package);
        }
    }
    let accounts = resolve_owners(root, std::slice::from_mut(payload))?;
    take_over(&mut old, &payload.package, updating);
    let mut left_to_others = Vec::new();
    payload.package.files.retain(|path, entry| {
        if entry.kind == "dir" {
            return true;
        }
        match old
            .packages
            .values()
            .filter(|p| p.name != BASE_PACKAGE)
            .find(|p| p.files.get(path).is_some_and(|e| e != entry))
        {
            Some(other) => {
                left_to_others.push((path.clone(), other.name.clone()));
                false
            }
            None => true,
        }
    });
    // A hardlink whose first name went with it goes too.
    let files = payload.package.files.clone();
    payload.package.files.retain(|_, entry| {
        entry.kind != "hardlink" || entry.link.as_ref().is_some_and(|l| files.contains_key(l))
    });
    let adopted = adopt_written(root, &mut old, &payload.package)?;
    let payloads = std::slice::from_ref(&*payload);
    let observed = observe_with_known(
        root,
        &old,
        &old.affected(payloads, None),
        verified_untouched,
    )?;
    // The receipt this makes is written by the new base's list.
    old.own = own;
    let mut plan = reconcile(&old, payloads, None, &observed)?;
    plan.changes = changes;
    plan.accounts = accounts.files;
    plan.running_accounts = accounts.running;
    Ok(BasePlan {
        plan,
        adopted,
        left_to_others,
        kept_modules,
    })
}

/// In `old`, hand every file of the new `base` that a package of `updating`
/// owns with other contents to the old base: the plan then replaces it as a
/// file of the base, and that package's update no longer removes it.
fn take_over(old: &mut Receipt, base: &Package, updating: &[String]) {
    let mut taken = BTreeMap::new();
    for name in updating {
        let Some(package) = old.packages.get_mut(name) else {
            continue;
        };
        let paths: BTreeSet<String> = package
            .files
            .iter()
            .filter(|(path, entry)| {
                base.files
                    .get(*path)
                    .is_some_and(|new| new.kind != "dir" && new != *entry)
            })
            .map(|(path, _)| path.clone())
            .collect();
        // The names of one file can end up in two packages: each is then
        // recorded as a file of its own.
        for (path, entry) in &mut package.files {
            if entry.kind == "hardlink"
                && (paths.contains(path)
                    || entry.link.as_ref().is_some_and(|link| paths.contains(link)))
            {
                entry.kind = "file".into();
                entry.link = None;
            }
        }
        for path in paths {
            if let Some(entry) = package.files.remove(&path) {
                taken.insert(path, entry);
            }
        }
    }
    if let Some(held) = old.packages.get_mut(BASE_PACKAGE) {
        for (path, entry) in taken {
            held.files.entry(path).or_insert(entry);
        }
    }
}

/// In `old`'s copy of `incoming`'s package, take every path the root already
/// holds as `incoming` has it as recorded, and forget every path `incoming`
/// drops that is already gone. Returns those paths. Only exact matches count,
/// so nothing an administrator changed is taken; directories are left out.
/// Called for every install, update and base: a change cut off without its
/// journal (or abandoned with `recover --abandon`) is then taken up again by
/// the same command instead of refused as damage.
///
/// For a package the receipt does not hold yet, its files are adopted when
/// the content matches exactly and no other package of the receipt owns the
/// path: they are recorded as an entry of that package holding only them,
/// which the change then replaces as it replaces any earlier version.
fn adopt_written(root: &Path, old: &mut Receipt, incoming: &Package) -> Result<Vec<String>> {
    if !old.packages.contains_key(&incoming.name) {
        let owned: BTreeSet<&String> = old.packages.values().flat_map(|p| p.files.keys()).collect();
        let candidates: BTreeSet<String> = incoming
            .files
            .iter()
            .filter(|(path, entry)| entry.kind != "dir" && !owned.contains(path))
            .map(|(path, _)| path.clone())
            .collect();
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let mut probe = Receipt::default();
        probe
            .packages
            .insert(incoming.name.clone(), incoming.clone());
        let now = observe(root, &probe, &candidates)?;
        let mut files = BTreeMap::new();
        for path in candidates {
            let want = &incoming.files[&path];
            let mut have = now.get(&path).cloned();
            if !want.xattrs.contains_key("security.selinux")
                && let Some(have) = &mut have
            {
                have.xattrs.remove("security.selinux");
            }
            if have.as_ref() == Some(want) {
                files.insert(path, want.clone());
            }
        }
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let adopted = files.keys().cloned().collect();
        let mut package = incoming.clone();
        package.files = files;
        package.dependencies.clear();
        package.accounts.clear();
        old.packages.insert(incoming.name.clone(), package);
        return Ok(adopted);
    }
    let prior = &old.packages[&incoming.name];
    let changed: BTreeSet<String> = incoming
        .files
        .iter()
        .filter(|(path, entry)| entry.kind != "dir" && prior.files.get(*path) != Some(*entry))
        .map(|(path, _)| path.clone())
        .collect();
    let dropped: BTreeSet<String> = prior
        .files
        .iter()
        .filter(|(path, entry)| entry.kind != "dir" && !incoming.files.contains_key(*path))
        .map(|(path, _)| path.clone())
        .collect();
    let mut probe = Receipt::default();
    probe
        .packages
        .insert(incoming.name.clone(), incoming.clone());
    let now = observe(root, &probe, &changed)?;
    let still = observe(root, old, &dropped)?;
    let package = old.packages.get_mut(&incoming.name).unwrap();
    let mut adopted = Vec::new();
    for path in changed {
        let want = &incoming.files[&path];
        let mut have = now.get(&path).cloned();
        if !want.xattrs.contains_key("security.selinux")
            && let Some(have) = &mut have
        {
            have.xattrs.remove("security.selinux");
        }
        if have.as_ref() == Some(want) {
            package.files.insert(path.clone(), want.clone());
            adopted.push(path);
        }
    }
    for path in dropped {
        if !still.contains_key(&path) {
            package.files.remove(&path);
            adopted.push(path);
        }
    }
    Ok(adopted)
}

/// `relative` inside `root`, with every directory above it a real directory in
/// that root (a link there could lead out of the root). With `create`, missing
/// directories above it are made.
pub(crate) fn confined(root: &Path, relative: &str, create: bool) -> Result<PathBuf> {
    let mut path = root.to_path_buf();
    let parts: Vec<&str> = relative.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        ensure!(
            !part.is_empty() && *part != "." && *part != "..",
            "invalid system path"
        );
        if i + 1 == parts.len() {
            path.push(part);
            break;
        }
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => anyhow::bail!(
                "{} in the target root is not a plain directory, so {relative} cannot be written there",
                path.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {
                fs::create_dir(&path)?;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
            }
            // Nothing exists below a missing directory; the caller sees "not found".
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                path.extend(&parts[i + 1..]);
                break;
            }
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }
    Ok(path)
}

/// The system receipt of the root at `root`; a root without one has no system
/// software. The system's own programs are packages in it
/// ([`crate::own_programs::show`]).
pub fn read_receipt(root: &Path) -> Result<Receipt> {
    let mut receipt = recorded_receipt(root)?;
    crate::own_programs::show(root, &mut receipt)?;
    Ok(receipt)
}

/// The receipt as it lies on the disk. Only for what makes the base entry
/// itself (`crate::release::record_base`).
pub(crate) fn recorded_receipt(root: &Path) -> Result<Receipt> {
    let path = confined(root, RECEIPT, false)?;
    let text = match fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    Receipt::parse(text.as_deref())
        .with_context(|| format!("the system receipt of {} is not usable", root.display()))
}

/// The value of the extended attribute `name` of `path` (not followed).
pub(crate) fn xattr(path: &Path, name: &str) -> Result<Option<Vec<u8>>> {
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let n = std::ffi::CString::new(name)?;
    let mut buffer = vec![0u8; 65536];
    let len = unsafe {
        libc::lgetxattr(
            c.as_ptr(),
            n.as_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    if len < 0 {
        let error = std::io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ENODATA) | Some(libc::ENOTSUP) => Ok(None),
            _ => Err(error).with_context(|| format!("reading {name} of {}", path.display())),
        };
    }
    buffer.truncate(len as usize);
    Ok(Some(buffer))
}

/// What the root at `root` holds now for each of `paths`. Owners and extended
/// attributes are only set when Recipe runs as root (see `dress`); another
/// user's run reports what the receipt recorded for them.
pub fn observe(
    root: &Path,
    old: &Receipt,
    paths: &BTreeSet<String>,
) -> Result<BTreeMap<String, Entry>> {
    observe_with_known(root, old, paths, None)
}

pub fn observe_with_known(
    root: &Path,
    old: &Receipt,
    paths: &BTreeSet<String>,
    known: Option<&BTreeMap<String, Entry>>,
) -> Result<BTreeMap<String, Entry>> {
    use std::os::unix::fs::MetadataExt;
    let root_user = unsafe { libc::geteuid() } == 0;
    let mut found = BTreeMap::new();
    let mut to_hash: Vec<(String, PathBuf)> = Vec::new();
    let mut dirs = journal::DirCache::default();
    for name in paths {
        if let Some(entry) = known.and_then(|k| k.get(name)) {
            found.insert(name.clone(), entry.clone());
            continue;
        }
        // Below a path that is not a directory (a file that becomes a
        // directory in this change) nothing can be there.
        let Some(path) = dirs.lookup(root, name)? else {
            continue;
        };
        let md = match fs::symlink_metadata(&path) {
            Ok(md) => md,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let (kind, link, sha256) = if md.is_dir() {
            ("dir", None, None)
        } else if md.file_type().is_symlink() {
            (
                "symlink",
                Some(fs::read_link(&path)?.to_string_lossy().into_owned()),
                None,
            )
        } else if md.is_file() {
            // Hashed below, all at once across the CPUs.
            to_hash.push((name.clone(), path.clone()));
            ("file", None, None)
        } else {
            anyhow::bail!("unsupported inode at {}", path.display())
        };
        let prior = old.packages.values().find_map(|p| p.files.get(name));
        let (uid, gid, xattrs) = if root_user {
            let mut xattrs = BTreeMap::new();
            for key in prior.map(|p| p.xattrs.keys()).into_iter().flatten() {
                if let Some(value) = xattr(&path, key)? {
                    xattrs.insert(key.clone(), hex::encode(value));
                }
            }
            (md.uid(), md.gid(), xattrs)
        } else {
            prior.map_or((0, 0, BTreeMap::new()), |p| {
                (p.uid, p.gid, p.xattrs.clone())
            })
        };
        found.insert(
            name.clone(),
            Entry {
                kind: kind.into(),
                mode: md.mode() & 0o7777,
                uid,
                gid,
                user: None,
                group: None,
                xattrs,
                link,
                sha256,
            },
        );
    }
    let digests = target::hash_all(&to_hash.iter().map(|(_, p)| p.as_path()).collect::<Vec<_>>())?;
    for ((name, _), digest) in to_hash.iter().zip(digests) {
        if let Some(entry) = found.get_mut(name) {
            entry.sha256 = Some(digest);
        }
    }
    // A later path of one file is recorded as a hardlink to the first path.
    for (name, entry) in &mut found {
        let prior = old.packages.values().find_map(|p| p.files.get(name));
        if let Some(prior) = prior
            && prior.kind == "hardlink"
            && entry.kind == "file"
            && entry.sha256 == prior.sha256
        {
            entry.kind = "hardlink".into();
            entry.link = prior.link.clone();
        }
    }
    Ok(found)
}

/// Give `path` the owner, mode and extended attributes of `entry`, in this
/// order: a change of owner clears the set-user-ID and set-group-ID bits and
/// file capabilities.
fn dress(path: &Path, entry: &Entry) -> Result<()> {
    use std::os::fd::AsFd;
    let opened =
        crate::fsx::open_path(path).with_context(|| format!("opening {}", path.display()))?;
    dress_open(opened.as_fd(), path, entry)
}

/// [`dress`] for what `opened` names, which is at `path`: nothing swapped in
/// at that path since is followed or touched.
fn dress_open(opened: std::os::fd::BorrowedFd<'_>, path: &Path, entry: &Entry) -> Result<()> {
    use std::os::fd::AsRawFd;
    let found = fs::File::from(opened.try_clone_to_owned()?)
        .metadata()?
        .file_type();
    let expected = match entry.kind.as_str() {
        "dir" => found.is_dir(),
        "symlink" => found.is_symlink(),
        _ => found.is_file(),
    };
    ensure!(
        expected,
        "{} was replaced by something else while Recipe wrote it",
        path.display()
    );
    // Ownership and extended attributes are set when Recipe runs as root, which
    // a system change does. Another user's run (a check, not a system) skips them.
    let root = unsafe { libc::geteuid() } == 0;
    ensure!(
        !root
            || unsafe {
                libc::fchownat(
                    opened.as_raw_fd(),
                    c"".as_ptr(),
                    entry.uid,
                    entry.gid,
                    libc::AT_EMPTY_PATH,
                )
            } == 0,
        "cannot set the owner of {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
    if entry.kind != "symlink" {
        crate::fsx::chmod_fd(opened, entry.mode)
            .with_context(|| format!("cannot set the mode of {}", path.display()))?;
    }
    if !root {
        return Ok(());
    }
    // An attribute has no call for such a descriptor, only its /proc name; a
    // link's own is set by the link's path, which `lsetxattr` does not follow.
    let c = if entry.kind == "symlink" {
        std::ffi::CString::new(path.as_os_str().as_bytes())?
    } else {
        std::ffi::CString::new(format!("/proc/self/fd/{}", opened.as_raw_fd()))?
    };
    let set = if entry.kind == "symlink" {
        libc::lsetxattr
    } else {
        libc::setxattr
    };
    for (name, value) in &entry.xattrs {
        let value = hex::decode(value)?;
        let name = std::ffi::CString::new(name.as_bytes())?;
        ensure!(
            unsafe {
                set(
                    c.as_ptr(),
                    name.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                )
            } == 0,
            "cannot set an attribute of {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
    }
    Ok(())
}

/// Whether the mode `have` is `entry`'s but for set-user-ID and set-group-ID
/// bits it lacks: so did Recipe leave such files up to 0.2, which set the
/// owner after the mode.
fn lacks_set_id(have: u32, entry: &Entry) -> bool {
    entry.mode & 0o6000 != 0 && have & 0o7777 == entry.mode & 0o1777
}

/// The files in the root at `root` that are as its `receipt` says but for the
/// set-user-ID and set-group-ID bits they lack (see [`lacks_set_id`]).
pub fn without_set_id(root: &Path, receipt: &Receipt) -> Result<Vec<String>> {
    let recorded: BTreeMap<&String, &Entry> = receipt
        .packages
        .values()
        .flat_map(|package| &package.files)
        .filter(|(_, entry)| entry.kind != "dir" && entry.mode & 0o6000 != 0)
        .collect();
    let paths = recorded.keys().map(|path| (*path).clone()).collect();
    Ok(observe(root, receipt, &paths)?
        .into_iter()
        .filter(|(path, have)| {
            let entry = recorded[path];
            lacks_set_id(have.mode, entry)
                && (have.uid, have.gid, &have.sha256) == (entry.uid, entry.gid, &entry.sha256)
        })
        .map(|(path, _)| path)
        .collect())
}

/// Give the files `paths` of the root at `root` the mode its `receipt` says.
/// [`without_set_id`] found their owner and content as recorded, and only the
/// mode is set: setting an owner too would drop a file's capabilities until
/// they are set again.
pub fn give_set_id(root: &Path, receipt: &Receipt, paths: &[String]) -> Result<()> {
    use std::os::fd::AsFd;
    for path in paths {
        let entry = receipt
            .packages
            .values()
            .find_map(|package| package.files.get(path))
            .context("no package has this file")?;
        let file = confined(root, path, false)?;
        let opened =
            crate::fsx::open_path(&file).with_context(|| format!("opening {}", file.display()))?;
        ensure!(
            opened.metadata()?.is_file(),
            "{} was replaced by something else",
            file.display()
        );
        crate::fsx::chmod_fd(opened.as_fd(), entry.mode)
            .with_context(|| format!("cannot set the mode of {}", file.display()))?;
    }
    Ok(())
}

/// Check the payload file `source` against `entry` (its digest) and move it
/// to `dest` with the entry's mode and owner. False when it cannot be moved
/// (another filesystem, or another name still uses it); the caller copies it.
fn move_payload(
    source: &Path,
    dest: &Path,
    entry: &Entry,
    name: &str,
    digest: Option<&String>,
) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let md = fs::symlink_metadata(source)?;
    let parent = dest.parent().context("system path has no directory")?;
    if !md.is_file() || md.nlink() != 1 || fs::metadata(parent)?.dev() != md.dev() {
        return Ok(false);
    }
    ensure!(
        digest.is_some() && digest == entry.sha256.as_ref(),
        "{name} changed after the recipe published it"
    );
    dress(source, entry)?;
    match fs::rename(source, dest) {
        Ok(()) => Ok(true),
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => Ok(false),
        Err(e) => Err(e).with_context(|| format!("moving {name} into place")),
    }
}

/// Flush the whole filesystem holding `root`: one `syncfs` for every file an
/// apply wrote, instead of one sync per file. (On a filesystem other writers
/// keep busy it also waits for their data; a sync per written file was tried
/// and is slower still on such a disk.)
fn sync_root(root: &Path) -> Result<()> {
    use std::os::fd::AsRawFd;
    let dir = fs::File::open(root)?;
    ensure!(
        unsafe { libc::syncfs(dir.as_raw_fd()) } == 0,
        "cannot flush {}: {}",
        root.display(),
        std::io::Error::last_os_error()
    );
    Ok(())
}

/// Write `plan` into the root at `root`, journalled: everything is staged
/// beside its final path first, then put in place by renames, then the old
/// files go and the receipt is replaced (`system/journal.rs`). An
/// interrupted change is undone or finished by [`recover`]; the caller
/// chose `root`, which is never the booted root of an A/B system.
///
/// The payloads' state seeds are made in `state_root` (whose `var/` is the
/// system's `/var`: the root itself, or on an A/B system the running root,
/// where the shared `/var` is mounted; None makes none) with the same change:
/// each only where nothing exists, and never recorded as owned or removed.
/// Returns the seeds made.
///
/// The change stays journalled, with `record` (what the caller records of
/// it), until the caller has recorded it and calls [`written`].
pub fn apply(
    root: &Path,
    state_root: Option<&Path>,
    payloads: &[Payload],
    plan: &Plan,
    record: serde_json::Value,
) -> Result<Vec<String>> {
    journal::apply(root, state_root, payloads, plan, record)
}

/// Record `receipt` as the system receipt of the root at `root`, durably.
pub fn write_receipt(root: &Path, receipt: &Receipt) -> Result<()> {
    let staged = stage_receipt(root, receipt)?;
    fs::File::open(&staged.temp)?.sync_all()?;
    staged.commit()
}

/// A new receipt written beside the root's receipt, not yet in its place.
struct StagedReceipt {
    temp: PathBuf,
    path: PathBuf,
}

/// Write `receipt` beside the receipt of the root at `root`, unflushed.
fn stage_receipt(root: &Path, receipt: &Receipt) -> Result<StagedReceipt> {
    let path = confined(root, RECEIPT, true)?;
    let temp = path.with_extension("json.new");
    let mut out = crate::fsx::shared_file(&temp)?;
    out.write_all(&serde_json::to_vec(&crate::own_programs::write(receipt))?)?;
    Ok(StagedReceipt { temp, path })
}

impl StagedReceipt {
    /// Put the staged receipt in place, durably. Its bytes must be on the
    /// disk already (flushed by the caller).
    fn commit(self) -> Result<()> {
        fs::rename(&self.temp, &self.path)?;
        fs::File::open(self.path.parent().context("receipt has no directory")?)?.sync_all()?;
        Ok(())
    }
}

/// The glibc dynamic loader whose presence makes a root a glibc root (the same
/// test as the root effects recipe's `libc_of`).
const GLIBC_LOADER: &str = "usr/lib64/ld-linux-x86-64.so.2";
/// The musl loader: a root with it is never given glibc's ldconfig run.
const MUSL_LOADER: &str = "lib/ld-musl-x86_64.so.1";
/// Where a glibc root's own ldconfig is, in order.
const LDCONFIG: [&str; 2] = ["usr/sbin/ldconfig", "usr/bin/ldconfig"];

/// The rule for who runs with a system root and its programs
/// (`crate::host::root_view`): root alone, and of the root at `root` only its
/// own effects recipe, a file only root can change that is the whole of its
/// code (no base, module, pins or dependency from anywhere else). `graph` is
/// what would run.
pub(crate) fn check_effects_recipe(root: &Path, graph: &[crate::needs::Declaration]) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    ensure!(
        unsafe { libc::geteuid() } == 0,
        "only root can run the effects recipe of a system root: its programs need a user of their own, which cannot change the root"
    );
    let [recipe] = graph else {
        anyhow::bail!("the effects recipe of a root has no dependencies");
    };
    let own = crate::fsx::open_in_root(root, EFFECTS_RECIPE, libc::O_RDONLY | libc::O_NONBLOCK)
        .map(fs::File::from)
        .and_then(|file| file.metadata())
        .with_context(|| format!("reading /{EFFECTS_RECIPE} of {}", root.display()))?;
    let given = fs::metadata(&recipe.recipe)?;
    ensure!(
        own.is_file() && (own.dev(), own.ino()) == (given.dev(), given.ino()),
        "{} is not /{EFFECTS_RECIPE} of {}, the only recipe that runs with that root's programs",
        recipe.recipe.display(),
        root.display()
    );
    ensure!(
        own.uid() == 0 && own.mode() & 0o022 == 0,
        "/{EFFECTS_RECIPE} of {} can be changed by others than root",
        root.display()
    );
    ensure!(
        recipe.source_digests.len() == 1,
        "/{EFFECTS_RECIPE} of {} extends, imports or pins another file; it must be one file",
        root.display()
    );
    Ok(())
}

/// Rebuild the glibc library cache (`etc/ld.so.cache`) of the root at `root`
/// after a system change, with that root's own `ldconfig`. The cache must be
/// written inside the root, which the effects recipe sees only read-only, and
/// a locked A/B root never runs `ldconfig.service`; without a cache the loader
/// ignores `etc/ld.so.conf.d/`. Returns false, having run nothing, for a root
/// that is not a glibc root (a musl root's `ldconfig` is another program and
/// is never run), has no `etc/ld.so.conf`, or has no `ldconfig`.
///
/// Running a program of the target root as root is safe enough here: the root
/// is the system itself, the program is this one fixed name found inside it
/// (never a path from a recipe or the environment), and ldconfig only reads
/// the root's library folders and writes its cache. `-r ROOT` prefixes every
/// path with ROOT; `-X` writes the cache without creating or changing any
/// soname link in folders packages own (such a link would be an unowned file
/// a later package collides with); `-i` makes it not read the auxiliary
/// cache under `var/cache/ldconfig`, so stale shared state there cannot
/// decide what the new cache says (ldconfig may still write that file, as it
/// does on any system).
pub fn rebuild_library_cache(root: &Path) -> Result<bool> {
    let has = |relative: &str| {
        confined(root, relative, false).is_ok_and(|path| fs::symlink_metadata(path).is_ok())
    };
    if !has(GLIBC_LOADER) || has(MUSL_LOADER) || !has("etc/ld.so.conf") {
        return Ok(false);
    }
    let root = fs::canonicalize(root).with_context(|| format!("reading {}", root.display()))?;
    let mut program = None;
    for relative in LDCONFIG {
        let fd = match crate::fsx::open_in_root(&root, relative, libc::O_PATH) {
            Ok(fd) => fd,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("opening /{relative} in {}", root.display()));
            }
        };
        let metadata = fs::File::from(fd.try_clone()?).metadata()?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            continue;
        }
        // Where the descriptor's file is, which resolving in the root keeps
        // inside the root.
        use std::os::fd::AsRawFd;
        let path = fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
        ensure!(
            path.starts_with(&root),
            "/{relative} of {} resolves to {}, outside it",
            root.display(),
            path.display()
        );
        program = Some(path);
        break;
    }
    let Some(program) = program else {
        return Ok(false);
    };
    let mut command = std::process::Command::new(&program);
    command
        .env_clear()
        .current_dir("/")
        .args(["-X", "-i", "-r"])
        .arg(&root);
    // A stop does not reach it: the change it belongs to is written.
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let finished = crate::process::Run::new(command)
        .into_its_end()
        .keep(crate::process::Keep::Tail(4096))
        .deadline(std::time::Duration::from_secs(120))
        .run()?;
    ensure!(
        finished.exit.success(),
        "{} -X -i -r {} ended with {}: {}",
        program.display(),
        root.display(),
        finished.exit,
        String::from_utf8_lossy(&finished.tail).trim()
    );
    Ok(true)
}

/// Kernel process I/O counters, including streams and reaped children. These
/// are not filesystem/SMART totals; the final result serialization follows it.
pub fn process_io() -> BTreeMap<String, u64> {
    std::fs::read_to_string("/proc/self/io")
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (k, v) = line.split_once(':')?;
            Some((k.to_owned(), v.trim().parse().ok()?))
        })
        .collect()
}
pub fn io_delta(before: &BTreeMap<String, u64>) -> serde_json::Value {
    serde_json::json!(
        process_io()
            .into_iter()
            .map(|(k, v)| {
                let delta = v.saturating_sub(*before.get(&k).unwrap_or(&0));
                (k, delta)
            })
            .collect::<BTreeMap<_, _>>()
    )
}
