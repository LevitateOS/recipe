//! What a front end may show about a recipe before anything runs.
//!
//! An entry is read from the compiled recipe alone: `PACKAGE` (name, version,
//! description; a group's version from its pins file), the optional `ABOUT`
//! block, NEEDS, the dependency names, the steps it has, the functions it
//! defines and where its newest version is found (docs/recipe-format.md,
//! section 8.1). No recipe code is evaluated and no Ginux launcher is needed,
//! so a whole collection can be listed by an ordinary user.

use crate::needs::ReadOnce;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The version of the JSON printed by `recipe list --json`.
pub const SCHEMA_VERSION: u32 = 1;

/// Map `f` over `items` in input order, using up to 8 worker threads when
/// there are enough items to amortize thread creation.
fn par_map<T: Sync, R: Send>(items: &[T], f: &(impl Fn(&T) -> R + Sync)) -> Vec<R> {
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, 8)
        .min(items.len());
    if items.len() < 4 || workers <= 1 {
        return items.iter().map(f).collect();
    }
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<R>>> = Mutex::new((0..items.len()).map(|_| None).collect());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let (next, results) = (&next, &results);
            scope.spawn(move || {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(index) else {
                        return;
                    };
                    let value = f(item);
                    results.lock().unwrap_or_else(|e| e.into_inner())[index] = Some(value);
                }
            });
        }
    });
    results
        .into_inner()
        .unwrap_or_else(|e| e.into_inner())
        .into_iter()
        .map(|slot| slot.expect("every item evaluated"))
        .collect()
}

/// Read catalog entries for `paths` in parallel, preserving input order.
/// `read` is the answer's.
pub fn read_entries(
    paths: &[PathBuf],
    search_path: Option<&Path>,
    read: &ReadOnce,
) -> Vec<Result<serde_json::Value>> {
    par_map(paths, &|path| {
        Ok(entry_of_file(
            &*read.declaration(path, search_path)?,
            search_path,
        ))
    })
}

/// Like [`read_entries`], skipping module files (`None`) in parallel.
pub fn read_non_module_entries(
    paths: &[PathBuf],
    search_path: Option<&Path>,
    read: &ReadOnce,
) -> Vec<Option<Result<serde_json::Value>>> {
    let entries = read_entries(paths, search_path, read);
    // A module never reads as a recipe: only what failed can be one.
    paths
        .iter()
        .zip(entries)
        .map(|(path, entry)| (entry.is_ok() || !is_module(path)).then_some(entry))
        .collect()
}

/// One recipe as a catalog entry.
///
/// `ABOUT` is the recipe author's own description (kind, category, longer
/// text, home page, licence, what it adds, notes on steps). It must be a
/// `const` literal map like NEEDS; its fields are passed through as written.
/// NEEDS is enforced by Ginux; `ABOUT` is a claim. What depends on this
/// system (`state`, `installed_version`, `keep`, `runs_here`) is added by
/// `recipe list`, not here: an index lists the same entry for every system.
pub fn entry(recipe: &Path, search_path: Option<&Path>) -> Result<serde_json::Value> {
    let declaration = crate::needs::declaration(recipe, search_path)?;
    Ok(entry_of_file(&declaration, search_path))
}

/// [`entry_of`] a recipe file on this computer, with where it runs and the
/// SHA-256 of the file. (An index has it under `files`.)
pub fn entry_of_file(
    declaration: &crate::needs::Declaration,
    search_path: Option<&Path>,
) -> serde_json::Value {
    let mut entry = entry_of(declaration);
    entry["runs_in"] = crate::execution::runs_in(declaration, search_path).into();
    entry["sha256"] = declaration.file_sha256().into();
    entry
}

/// The entry of a declaration already read.
pub fn entry_of(declaration: &crate::needs::Declaration) -> serde_json::Value {
    let declared = &declaration.declared;
    let names = |build_only: bool| -> Vec<&str> {
        declaration
            .dependencies
            .iter()
            .filter(|dependency| dependency.build_only == build_only)
            .map(|dependency| dependency.name.as_str())
            .collect()
    };
    serde_json::json!({
        "name": declared.package.name,
        "version": declared.package.version,
        "description": declared.package.description,
        "path": declaration.recipe,
        "about": declared.about,
        "needs": declaration.needs,
        "deps": names(false),
        "build_deps": names(true),
        "steps": declared.steps(),
        "functions": declared.functions,
        "upstream": declared.upstream_json(),
    })
}

/// What a program a recipe starts in Ginux can reach, in words, or None
/// when `NEEDS.network` is empty. Ginux grants a connection by port, not by
/// host (`docs/runtime-limits.md`), so `NEEDS.network = ["go.dev:443"]` lets
/// the program reach any address on TCP port 443; `recipe info` and the
/// install confirmation say so.
pub fn network_note(network: &[String]) -> Option<String> {
    let ports: std::collections::BTreeSet<u16> = network
        .iter()
        .filter_map(|endpoint| endpoint.rsplit_once(':')?.1.parse().ok())
        .collect();
    let ports: Vec<String> = ports.iter().map(u16::to_string).collect();
    let (last, rest) = ports.split_last()?;
    let named = if rest.is_empty() {
        format!("port {last}")
    } else {
        format!("ports {} and {last}", rest.join(", "))
    };
    Some(format!(
        "Programs this recipe starts can reach any address on TCP {named}, not only the hosts \
         in NEEDS.network: Ginux grants network access by port."
    ))
}

/// What a recipe declares about its C library (`ABOUT.libc`,
/// `ABOUT.libc_carried`); None when it declares none, meaning any.
pub fn declared_libc(
    declaration: &crate::needs::Declaration,
) -> Result<Option<crate::clibrary::Declared>> {
    match &declaration.declared.about {
        Some(about) => crate::clibrary::declared(about),
        None => Ok(None),
    }
}

/// Whether a file of a recipe folder is a module (imported by recipes, never
/// listed): it declares neither `RECIPE_API` nor `NEEDS`.
pub fn is_module(path: &Path) -> bool {
    let Ok(source) = std::fs::read_to_string(path) else {
        return false;
    };
    if !source.contains("RECIPE_API") && !source.contains("NEEDS") {
        return true;
    }
    let Ok(ast) = crate::core::invocation::compile_engine().compile(&source) else {
        return false;
    };
    !ast.statements().iter().any(|statement| {
        matches!(statement, rhai::Stmt::Var(binding, _, _)
            if matches!(binding.0.name.as_str(), "RECIPE_API" | "NEEDS"))
    })
}

/// The file a source of recipes describes itself in, beside its recipes.
pub const SOURCE_FILE: &str = "repo.toml";
/// The file `recipe index` writes and a source publishes.
pub const INDEX_FILE: &str = "index.json";
/// The version of the JSON in [`INDEX_FILE`].
pub const INDEX_SCHEMA_VERSION: u32 = 1;

/// What a source says about itself. `name` is the short name in `SOURCE:NAME`;
/// `uses` names the other sources its recipes' dependencies may come from.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub name: String,
    pub title: String,
    pub about: String,
    pub address: String,
    pub keeper: String,
    #[serde(default)]
    pub uses: Vec<String>,
}

/// A source's short name: lower-case letters, digits and `-`.
pub fn is_source_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// A name a source's file may have: it goes into a download address as it is,
/// and into one flat folder when fetched.
pub fn is_file_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._+-".contains(&byte))
}

impl Source {
    /// `origin` says where the description was read, for the message.
    fn check(&self, origin: &str) -> Result<()> {
        ensure!(
            is_source_name(&self.name),
            "{origin}: name must be lower-case letters, digits and '-', got {:?}",
            self.name
        );
        for (field, value) in [
            ("title", &self.title),
            ("about", &self.about),
            ("address", &self.address),
            ("keeper", &self.keeper),
        ] {
            ensure!(!value.trim().is_empty(), "{origin}: {field} is empty");
        }
        for used in &self.uses {
            ensure!(
                is_source_name(used) && *used != self.name,
                "{origin}: uses must name other sources, got {used:?}"
            );
        }
        Ok(())
    }
}

/// Reads a folder's `repo.toml`.
pub fn source(folder: &Path) -> Result<Source> {
    let path = folder.join(SOURCE_FILE);
    let text = std::fs::read_to_string(&path).with_context(|| {
        format!(
            "cannot read {}; a source describes itself there (name, title, about, address, keeper)",
            path.display()
        )
    })?;
    let source: Source = toml::from_str(&text)
        .with_context(|| format!("{} does not describe a source", path.display()))?;
    source.check(&path.display().to_string())?;
    Ok(source)
}

/// What `recipe index` would write for a folder.
pub struct Index {
    /// The whole of `index.json`.
    pub text: String,
    pub recipes: usize,
    pub commit: String,
}

/// The index of a folder of recipes: every [`entry`] without its path, with the
/// checksum and size of the recipe file and of the files beside it that share
/// its name, the source's own description and the commit those files are at.
///
/// The same folder at the same commit always gives the same text. Nothing is
/// returned while a recipe cannot be read or a listed file differs from what
/// is committed, so a published index never promises a file nobody can fetch.
pub fn index(folder: &Path) -> Result<Index> {
    let source = source(folder)?;

    let mut names = Vec::new();
    for item in
        std::fs::read_dir(folder).with_context(|| format!("cannot read {}", folder.display()))?
    {
        let name = item?.file_name();
        let Some(name) = name.to_str() else {
            bail!("{}: file name is not UTF-8", folder.join(&name).display());
        };
        names.push(name.to_owned());
    }
    names.sort();
    let stems: Vec<&str> = names
        .iter()
        .filter_map(|name| name.strip_suffix(".rhai"))
        .collect();
    // A file beside a recipe belongs to the longest recipe name it starts
    // with: `python3.12.svg` is `python3.12`'s, not `python3`'s.
    let owner = |name: &str| -> Option<&str> {
        stems
            .iter()
            .copied()
            .filter(|stem| {
                !name.ends_with(".rhai")
                    && name.len() > stem.len() + 1
                    && name.starts_with(stem)
                    && name.as_bytes()[stem.len()] == b'.'
            })
            .max_by_key(|stem| stem.len())
    };
    let file = |name: &str| -> Result<serde_json::Value> {
        let path = folder.join(name);
        ensure!(
            is_file_name(name),
            "{}: a source's file names are letters, digits, '.', '_', '+' and '-', and do not start with '.'",
            path.display()
        );
        ensure!(
            path.symlink_metadata()?.is_file(),
            "{} is not a regular file",
            path.display()
        );
        let bytes =
            std::fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
        Ok(serde_json::json!({
            "path": name,
            "sha256": hex::encode(Sha256::digest(&bytes)),
            "bytes": bytes.len(),
        }))
    };

    let mut recipes = Vec::new();
    let mut problems = Vec::new();
    let mut listed = vec![SOURCE_FILE.to_owned()];
    let canonical_folder = folder.canonicalize().ok();
    let compiled_stems = par_map(&stems, &|stem| {
        let recipe = format!("{stem}.rhai");
        let path = folder.join(&recipe);
        if is_module(&path) {
            return None; // listed with the recipes that import it
        }
        Some(
            crate::needs::declaration(&path, Some(folder)).map(|compiled| {
                let mut value = entry_of(&compiled);
                value["runs_in"] = crate::execution::runs_in(&compiled, Some(folder)).into();
                (compiled, value)
            }),
        )
    });
    for (stem, compiled_stem) in stems.iter().zip(compiled_stems) {
        let Some(compiled_stem) = compiled_stem else {
            continue;
        };
        let recipe = format!("{stem}.rhai");
        let (compiled, mut value) = match compiled_stem {
            Ok(pair) => pair,
            Err(error) => {
                problems.push(format!("{recipe}: {error:#}"));
                continue;
            }
        };
        // A published recipe is a catalog recipe: ABOUT and PACKAGE are
        // what a front end shows (docs/recipe-format.md, section 1).
        if compiled.declared.about.is_none() {
            problems.push(format!(
                "{recipe}: a recipe in a published source declares ABOUT, what a front end shows about it"
            ));
            continue;
        }
        if value["name"] != *stem {
            problems.push(format!(
                "{recipe}: declares the name {}; a recipe is looked up by its file name, so they must agree",
                value["name"]
            ));
            continue;
        }
        let mut files = vec![file(&recipe)?];
        // What the recipe is compiled from besides itself (a base it extends,
        // its pins file, the modules it imports) is fetched with it, so it
        // must be a file of this folder too.
        let pins = crate::pins::Pins::path_of(&compiled.recipe);
        for source in compiled
            .source_digests
            .keys()
            .filter(|source| **source != pins)
        {
            let name = source
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            if name == recipe {
                continue;
            }
            if source.parent() != canonical_folder.as_deref() {
                problems.push(format!(
                    "{recipe}: is compiled from {}, which is not in this folder",
                    source.display()
                ));
                continue;
            }
            if !files.iter().any(|listed| listed["path"] == name) {
                files.push(file(name)?);
                listed.push(name.to_owned());
            }
        }
        listed.push(recipe);
        for name in names.iter().filter(|name| owner(name) == Some(*stem)) {
            files.push(file(name)?);
            listed.push(name.clone());
        }
        let fields = value.as_object_mut().expect("an entry is an object");
        fields.remove("path");
        fields.insert("files".to_owned(), files.into());
        recipes.push(value);
    }
    ensure!(
        problems.is_empty(),
        "no index for {}: {} cannot be listed\n  {}",
        folder.display(),
        if problems.len() == 1 {
            "a recipe"
        } else {
            "some recipes"
        },
        problems.join("\n  ")
    );

    let commit = commit(folder, &listed)?;
    let count = recipes.len();
    let index = serde_json::json!({
        "schema_version": INDEX_SCHEMA_VERSION,
        "source": source,
        "commit": commit,
        "recipes": recipes,
    });
    Ok(Index {
        text: serde_json::to_string_pretty(&index)? + "\n",
        recipes: count,
        commit,
    })
}

/// The commit the listed files are at: the last one that changed anything in
/// the folder other than the index, so committing the index does not change
/// what the next index says.
fn commit(folder: &Path, listed: &[String]) -> Result<String> {
    let git = |literal: bool, arguments: &[&str]| -> Result<String> {
        let mut command = std::process::Command::new("git");
        command.arg("-C").arg(folder).args(arguments);
        if literal {
            command.env("GIT_LITERAL_PATHSPECS", "1");
        }
        let output = command
            .output()
            .context("recipe index reads the commit with git; cannot run git")?;
        ensure!(
            output.status.success(),
            "git {} failed in {}: {}\nA source is a Git repository; the index names the commit its files are at.",
            arguments[0],
            folder.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
    };

    // With history cut off, the last commit would look like the one that
    // changed every file, and each index would name a different commit.
    ensure!(
        git(false, &["rev-parse", "--is-shallow-repository"])? != "true",
        "{} is a shallow clone; recipe index needs the full history (in CI, fetch all of it)",
        folder.display()
    );
    let mut status = vec![
        "status",
        "--porcelain",
        "--untracked-files=all",
        "--ignored",
        "--",
    ];
    status.extend(listed.iter().map(String::as_str));
    let changed = git(true, &status)?;
    ensure!(
        changed.is_empty(),
        "these files differ from what is committed; commit them, then run recipe index:\n{changed}"
    );
    let exclude = format!(":(exclude){INDEX_FILE}");
    let commit = git(false, &["log", "-1", "--format=%H", "--", ".", &exclude])?;
    ensure!(!commit.is_empty(), "{} has no commit yet", folder.display());
    Ok(commit)
}

/// An index as a source published it, checked for form.
pub struct Published {
    pub source: Source,
    pub commit: String,
    /// Each as [`entry`] gives it, without `path` and with `files`.
    pub recipes: Vec<serde_json::Value>,
}

impl Published {
    pub fn recipe(&self, name: &str) -> Option<&serde_json::Value> {
        self.recipes.iter().find(|recipe| recipe["name"] == name)
    }
}

/// Reads the text of an `index.json`. Everything a later download relies on
/// is checked here: the names that go into addresses and the checksums.
pub fn published(text: &str) -> Result<Published> {
    #[derive(Deserialize)]
    struct File {
        schema_version: u32,
        source: Source,
        commit: String,
        recipes: Vec<serde_json::Value>,
    }
    let is_hex = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_hexdigit());

    let file: File = serde_json::from_str(text).context("not an index of recipes")?;
    ensure!(
        file.schema_version == INDEX_SCHEMA_VERSION,
        "the index is version {}; this recipe reads version {INDEX_SCHEMA_VERSION}",
        file.schema_version
    );
    file.source.check("the index")?;
    ensure!(
        matches!(file.commit.len(), 40 | 64) && is_hex(&file.commit),
        "the index names no commit"
    );
    let mut names = std::collections::BTreeSet::new();
    for recipe in &file.recipes {
        let name = recipe["name"]
            .as_str()
            .context("a recipe in the index has no name")?;
        ensure!(names.insert(name), "the index lists {name} twice");
        let files = recipe["files"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        ensure!(
            files
                .first()
                .is_some_and(|file| file["path"] == format!("{name}.rhai")),
            "the index does not list {name}.rhai first among the files of {name}"
        );
        for file in files {
            let path = file["path"].as_str().unwrap_or_default();
            ensure!(
                is_file_name(path)
                    && file["sha256"]
                        .as_str()
                        .is_some_and(|sum| sum.len() == 64 && is_hex(sum))
                    && file["bytes"].is_u64(),
                "the index lists a file of {name} without a usable name, SHA-256 or size: {file}"
            );
        }
    }
    Ok(Published {
        source: file.source,
        commit: file.commit,
        recipes: file.recipes,
    })
}

/// The value of `kind` in the signed list of program updates, by which no other
/// signed file passes for one.
pub const PROGRAMS_KIND: &str = "programs";

/// The signed list of program updates of one system: an index, and what the
/// list says beside it (LevitateOS, docs/release-engineering.md, section 10).
/// Its signature is the caller's to check.
pub struct Programs {
    pub index: Published,
    /// The os-release `ID` of the system it is for.
    pub os: String,
    /// Goes up with each list, across releases.
    pub number: u64,
    /// The serial of the newest system release when it was made.
    pub serial: u64,
    pub issued: String,
    pub expires: String,
}

/// What an entry of the signed list says beside an ordinary one.
#[derive(Debug, Deserialize)]
pub struct ProgramUpdate {
    pub date: String,
    /// An `https://` address, or empty.
    pub notes: String,
    /// The serial of the oldest system release it works on.
    pub min_serial: u64,
}

impl Programs {
    /// What the list says of the update of `name`.
    pub fn update(&self, name: &str) -> Option<Result<ProgramUpdate>> {
        self.index.recipe(name).map(program_update)
    }
}

fn program_update(entry: &serde_json::Value) -> Result<ProgramUpdate> {
    let name = entry["name"].as_str().unwrap_or_default();
    let update = ProgramUpdate::deserialize(entry)
        .with_context(|| format!("the list has no date, notes or min_serial of {name}"))?;
    ensure!(
        like(&update.date, "0000-00-00"),
        "the date of {name} is not YYYY-MM-DD: {:?}",
        update.date
    );
    ensure!(
        update.notes.is_empty() || update.notes.starts_with("https://"),
        "the notes of {name} are not an https:// address: {:?}",
        update.notes
    );
    ensure!(
        entry["version"].as_str().is_some_and(|v| !v.is_empty()),
        "the list names no version of {name}"
    );
    Ok(update)
}

/// Whether `text` has the form of `form`, where `0` stands for any digit.
fn like(text: &str, form: &str) -> bool {
    text.len() == form.len()
        && text.bytes().zip(form.bytes()).all(|(byte, form)| {
            if form == b'0' {
                byte.is_ascii_digit()
            } else {
                byte == form
            }
        })
}

/// Reads the text of a signed list of program updates.
pub fn programs(text: &str) -> Result<Programs> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct File {
        kind: String,
        os: String,
        number: u64,
        serial: u64,
        issued: String,
        expires: String,
        // Of an ordinary index: `published` checks them.
        #[serde(rename = "schema_version")]
        _schema_version: serde::de::IgnoredAny,
        #[serde(rename = "source")]
        _source: serde::de::IgnoredAny,
        #[serde(rename = "commit")]
        _commit: serde::de::IgnoredAny,
        #[serde(rename = "recipes")]
        _recipes: serde::de::IgnoredAny,
    }
    let index = published(text)?;
    let file: File = serde_json::from_str(text).context("not a list of program updates")?;
    ensure!(
        file.kind == PROGRAMS_KIND,
        "the file is a list of {:?}, not of {PROGRAMS_KIND:?}",
        file.kind
    );
    ensure!(
        index.source.name == crate::sources::RELEASE,
        "a list of program updates is of the source {:?}, not {:?}",
        crate::sources::RELEASE,
        index.source.name
    );
    ensure!(!file.os.is_empty(), "the list names no system");
    ensure!(
        file.number > 0 && file.serial > 0,
        "the list has no number or serial"
    );
    for (field, value) in [("issued", &file.issued), ("expires", &file.expires)] {
        ensure!(
            like(value, "0000-00-00T00:00:00Z"),
            "{field} is not YYYY-MM-DDTHH:MM:SSZ: {value:?}"
        );
    }
    ensure!(
        file.issued < file.expires,
        "the list expires before it was issued"
    );
    for entry in &index.recipes {
        let update = program_update(entry)?;
        ensure!(
            update.min_serial <= file.serial,
            "{} is for a release newer than the newest the list knows",
            entry["name"]
        );
    }
    Ok(Programs {
        index,
        os: file.os,
        number: file.number,
        serial: file.serial,
        issued: file.issued,
        expires: file.expires,
    })
}
