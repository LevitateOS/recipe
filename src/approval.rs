//! `--approve NAME=DIGEST`: only the recipes the caller has seen run.
//!
//! A front end reads a recipe, shows a person what it may do, and starts the
//! command on their yes. In between the recipe can change. With the digests it
//! read (`approval` in `recipe info --json`) it says what that yes was for,
//! and Recipe refuses the whole command, before anything starts, when a recipe
//! that would run has another digest or is not named.
//!
//! The digest ([`crate::needs::Declaration::approval`]) covers every file the
//! recipe is compiled from: the recipe, its pins file, the base it extends and
//! the modules they import, which `recipe info --json` names as `sha256` and
//! `also_reads`. It is made from the bytes Recipe read the declaration from,
//! and the run that follows stages and runs only files with those bytes
//! (`crate::backend`, `crate::inputs`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use crate::needs::Declaration;

/// The recipes that may run: each name with the digests given for it.
#[derive(Clone, Debug, Default)]
pub struct Approved(BTreeMap<String, BTreeSet<String>>);

impl Approved {
    /// From `(name, digest)` pairs ([`parse`]); None when there are none, and
    /// then every recipe may run.
    pub fn new(given: &[(String, String)]) -> Option<Self> {
        let mut approved = Self::default();
        for (name, digest) in given {
            approved
                .0
                .entry(name.clone())
                .or_default()
                .insert(digest.clone());
        }
        (!given.is_empty()).then_some(approved)
    }

    /// Refuse unless every one of `recipes`, all that would run, is named
    /// with the digest it was read with. The error lists every one that is
    /// not.
    pub fn check<'a>(
        &self,
        recipes: impl IntoIterator<Item = &'a Declaration>,
    ) -> Result<(), Refused> {
        let mut refused = BTreeMap::new();
        for recipe in recipes {
            let given = self.0.get(recipe.name());
            let found = recipe.approval();
            if !given.is_some_and(|given| given.contains(&found)) {
                refused.insert(
                    recipe.recipe.clone(),
                    Unapproved {
                        name: recipe.name().to_owned(),
                        path: recipe.recipe.clone(),
                        approval: found,
                        given: given.into_iter().flatten().cloned().collect(),
                    },
                );
            }
        }
        if refused.is_empty() {
            return Ok(());
        }
        Err(Refused(refused.into_values().collect()))
    }
}

/// One `NAME=DIGEST` of the command line.
pub fn parse(text: &str) -> Result<(String, String), String> {
    let (name, digest) = text.rsplit_once('=').ok_or(
        "expected NAME=DIGEST, a recipe name and its `approval` in `recipe info NAME --json`",
    )?;
    if name.is_empty() || name.contains(['/', ':']) || name.ends_with(".rhai") {
        return Err(format!(
            "{name:?} is not a recipe name: give it as `recipe info` does, without a source and without .rhai"
        ));
    }
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!(
            "{digest:?} is not an approval digest: 64 hexadecimal digits"
        ));
    }
    Ok((name.to_owned(), digest.to_ascii_lowercase()))
}

/// One recipe that would run and is not the one the caller named.
#[derive(Debug)]
struct Unapproved {
    name: String,
    path: PathBuf,
    /// The digest of the recipe as it is now.
    approval: String,
    /// The digests given for the name; none when it was not named.
    given: Vec<String>,
}

/// Nothing was started: these recipes would run and are not the ones named.
#[derive(Debug)]
pub struct Refused(Vec<Unapproved>);

impl Refused {
    /// The machine-readable record of this failure, as a mismatch has one
    /// (`crate::clibrary::Mismatch::json`).
    pub fn json(&self) -> serde_json::Value {
        let recipes: Vec<serde_json::Value> = self
            .0
            .iter()
            .map(|recipe| {
                serde_json::json!({
                    "name": recipe.name,
                    "path": recipe.path,
                    "approval": recipe.approval,
                    "given": recipe.given,
                })
            })
            .collect();
        serde_json::json!({"failure": {
            "kind": "not_approved",
            "recipes": recipes,
            "message": self.to_string(),
        }})
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Nothing was started: not every recipe that would run is approved."
        )?;
        for recipe in &self.0 {
            let (name, found, path) = (&recipe.name, &recipe.approval, recipe.path.display());
            if recipe.given.is_empty() {
                write!(
                    f,
                    "\n  {name} would run too and is not approved: its digest is {found} ({path})"
                )?;
            } else {
                write!(
                    f,
                    "\n  {name} is not as it was approved, its recipe or a file it reads changed: digest {} was given, and it is now {found} ({path})",
                    recipe.given.join(" or ")
                )?;
            }
        }
        write!(
            f,
            "\nNext: read these recipes again, then give --approve NAME=DIGEST for each recipe that may run ('recipe info NAME' shows the digest)."
        )
    }
}

impl std::error::Error for Refused {}
