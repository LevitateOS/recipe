//! `recipe replay --receipt FILE --plan FILE`, which `recab merge` and `recab update` run once
//! it has copied the running system over the other root: the other root's own
//! system changes go into it again.
//!
//! FILE is the other root's receipt from before the copy, and the plan names
//! its programs: `put_back` are installed and `remove` are removed. A program
//! is put back from exactly the recipe that receipt names by digest: the copy
//! kept when it was installed (`system_records::keep_recipe`), else the
//! recorded file while it is still that recipe. One that is no longer here
//! fails by name; no newer version ever takes its place.
//!
//! The root says what is done: a program it holds from that recipe already,
//! and one it no longer has, are left alone. So a run that was cut off is run
//! again, and only what is missing follows.
use anyhow::{Context, Result, bail, ensure};
use levitate_recipe::needs;
use levitate_recipe::program_updates;
use levitate_recipe::system::{self, Package, Receipt};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::cli::Cli;
use super::outcome::{Outcomes, recipe_ended};
use super::recab_lock::{self, WriteMarks};
use super::system_records;
use super::system_route::{
    Effects, ProducedBatchItem, ProducerFailure, Site, change_lock, check_stop, discard_outputs,
    effects, event, finish, immutable, mend, produce_for_batch, producer_args, recover_first,
    remove_from, roots, search_folder, write_produced_batch,
};

/// What recab asks for, by package name.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    schema_version: u32,
    put_back: Vec<String>,
    remove: Vec<String>,
    /// Programs the copy gave up. Nothing is done about them: what is not in
    /// the root stays away.
    #[serde(default)]
    #[allow(dead_code)]
    drop: Vec<String>,
}

const PLAN_KIND: levitate_recipe::schema::Kind<'static> = levitate_recipe::schema::Kind {
    what: "plan of what a copy puts back",
    field: "schema_version",
    current: 1,
    newest: 1,
    oldest: 1,
    migrations: &[],
    newer: "Start the root whose recab wrote it and run the recab command there.",
    older: "Run the recab command again to make a new one.",
};

pub(super) fn replay(cli: &Cli, receipt: &Path, plan: &Path) -> Result<()> {
    ensure!(
        cli.root.is_none() && immutable(),
        "replay belongs to recab on a system with two roots; there is nothing for it to do here"
    );
    let read = |path: &Path| {
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
    };
    let recorded = Receipt::parse(Some(&read(receipt)?))
        .with_context(|| format!("{} is not a usable receipt", receipt.display()))?;
    let plan = levitate_recipe::schema::read::<Plan>(&read(plan)?, &PLAN_KIND)
        .with_context(|| format!("{} is not a usable plan", plan.display()))?
        .value;

    recab_lock::recab_lock()?;
    let _change = change_lock(cli, true)?;
    let roots = roots()?;
    system::share_accounts(&roots.booted, &roots.other_name);
    let _marks = WriteMarks::new();
    let site = Site::other(&roots);
    let finished = recover_first(cli, &site)?;
    let mut held = system::read_receipt(site.root)?;
    let before = digests(&held);
    event(
        cli,
        serde_json::json!({"event": "plan", "recipes": plan.put_back.iter().chain(&plan.remove)
            .map(|name| serde_json::json!({"name": name, "steps": []})).collect::<Vec<_>>()}),
    );

    let mut outcomes = Outcomes::new("replay", false);
    // A removal another program still stands in the way of is tried again
    // once the programs are put back: one of them may be its newer version.
    let mut blocked = remove_all(cli, &site, &plan.remove, &mut held)?;

    let mut items = Vec::new();
    let mut produced = held.clone();
    for name in &plan.put_back {
        // Skipped too: one an earlier program brought as what it needs. The
        // write reports it, so a stop does not.
        if holds(&held, &recorded, name)
            || (holds(&produced, &recorded, name)
                && produced.packages[name].version == recorded.packages[name].version)
        {
            continue;
        }
        if check_stop(cli).is_err() {
            outcomes.not_begun(name);
            continue;
        }
        match produce_recorded(cli, &site, &recorded, &held, &produced, name) {
            Ok(item) => {
                item.enter(&mut produced);
                items.push(item);
            }
            Err(error) => failed(cli, &mut outcomes, name, error),
        }
    }
    if !items.is_empty() {
        let names: Vec<&String> = plan
            .put_back
            .iter()
            .filter(|name| {
                items
                    .iter()
                    .flat_map(|item| &item.payloads)
                    .any(|payload| payload.package.name == **name)
            })
            .collect();
        let old = with_own_config(&held, site.root, &recorded, &items);
        // One write for all: a file may have moved from one to another.
        match write_produced_batch(cli, &site, &old, items) {
            Ok((_, wrote)) => held = wrote,
            Err(error) => {
                let (now, finished) = mend(cli, &site)?;
                held = now;
                if !finished {
                    for name in &names {
                        let error = recab_lock::refusal_of(&error)
                            .unwrap_or_else(|| anyhow::anyhow!("{error:#}"));
                        failed(cli, &mut outcomes, name, error);
                    }
                }
            }
        }
    }
    if !blocked.is_empty() {
        let names: Vec<String> = blocked.into_iter().map(|(name, _)| name).collect();
        blocked = remove_all(cli, &site, &names, &mut held)?;
    }
    for (name, error) in blocked {
        failed(
            cli,
            &mut outcomes,
            &name,
            error.context("it could not be removed"),
        );
    }

    for name in plan
        .put_back
        .iter()
        .filter(|name| holds(&held, &recorded, name))
    {
        outcomes.done(
            name,
            name,
            before.get(name) != Some(&recorded.packages[name].recipe_digest),
            Some(&recorded.packages[name].version),
        );
    }
    for name in plan
        .remove
        .iter()
        .filter(|name| !held.packages.contains_key(*name))
    {
        outcomes.done(name, name, before.contains_key(name), None);
    }

    let changed = finished
        || before != digests(&held)
        || system::effects_due(site.root)
        || system::ldconfig_due(site.root);
    let effects = if changed {
        effects(cli, site.root, &site.place, &held)
    } else {
        Effects::unchanged()
    };
    let mut value = serde_json::json!({
        "other_root": roots.other_name,
        "other_mount": roots.other,
        "running_root": roots.booted_name,
        "active_now": false,
        "effects": effects.json(),
    });
    let mut text = if outcomes.all_ok() {
        format!(
            "The changes root {} had of its own are in it again. They become active when it is started.",
            roots.other_name
        )
    } else {
        format!(
            "Not every change root {} had is in it again.",
            roots.other_name
        )
    };
    for line in outcomes.failures() {
        text.push_str(&format!("\n{line}"));
    }
    outcomes.fill(&mut value);
    finish(cli, value, text)?;
    let effects = effects.result();
    outcomes.result().and(effects)
}

/// Package name -> recipe digest.
fn digests(receipt: &Receipt) -> BTreeMap<String, String> {
    receipt
        .packages
        .values()
        .map(|package| (package.name.clone(), package.recipe_digest.clone()))
        .collect()
}

/// Whether `held` has `name` from the recipe `recorded` names.
fn holds(held: &Receipt, recorded: &Receipt, name: &str) -> bool {
    match (held.packages.get(name), recorded.packages.get(name)) {
        (Some(held), Some(recorded)) => held.recipe_digest == recorded.recipe_digest,
        _ => false,
    }
}

/// `name` was not carried over: its answer, its last event and a line.
fn failed(cli: &Cli, outcomes: &mut Outcomes, name: &str, error: anyhow::Error) {
    let said = error
        .downcast_ref::<ProducerFailure>()
        .is_some_and(|failure| failure.told);
    if cli.machine_events && !said {
        recipe_ended(name, Err(&error));
    }
    eprintln!("{name} was not carried over: {error:#}");
    outcomes.failed(name, error);
}

/// Remove those of `names` the root holds, each after those that need it.
/// Returns the ones that are still there, with why.
fn remove_all(
    cli: &Cli,
    site: &Site<'_>,
    names: &[String],
    held: &mut Receipt,
) -> Result<Vec<(String, anyhow::Error)>> {
    let mut left: Vec<&String> = names
        .iter()
        .filter(|name| held.packages.contains_key(*name))
        .collect();
    let mut failed = Vec::new();
    while !left.is_empty() {
        let free = left.iter().position(|name| {
            !left.iter().any(|other| {
                other != name
                    && held
                        .packages
                        .get(*other)
                        .is_some_and(|package| package.dependencies.contains(name))
            })
        });
        let name = left.remove(free.unwrap_or(0));
        let removed = check_stop(cli).and_then(|()| remove_from(cli, site, name, held));
        match removed {
            Ok(written) => {
                if let Some(wrote) = written.receipt {
                    *held = wrote;
                }
            }
            Err(error) => {
                *held = mend(cli, site)?.0;
                if held.packages.contains_key(name) {
                    failed.push((name.clone(), error));
                }
            }
        }
    }
    Ok(failed)
}

/// The recipe `package` was installed from, by its digest, and the options its
/// producer ran with, less those for who is told of the run.
fn recorded_recipe(
    cli: &Cli,
    site: &Site<'_>,
    package: &Package,
) -> Result<(PathBuf, Vec<String>)> {
    let digest = &package.recipe_digest;
    let (file, mut args) = match system_records::kept_recipe(cli, &package.name, digest)? {
        Some(kept) => kept,
        None => {
            let search = search_folder(&package.recipe, site.root);
            let same = needs::declaration(&package.recipe, search.as_deref())
                .and_then(|declaration| declaration.producer_digest())
                .is_ok_and(|found| found == *digest);
            ensure!(
                same,
                "the recipe {} {} was installed from is no longer on this computer, and no other version is put in its place. To have the version the recipe sources have now, run `recab copy --fresh` (all that the other root had of its own is then gone) and then `recipe --system install {}`.",
                package.name,
                package.version,
                package.name
            );
            (package.recipe.clone(), producer_args(cli)?)
        }
    };
    args.retain(|arg| arg != "--machine-events");
    Ok((file, without(args, "--progress-file")))
}

/// `args` without the option `flag` and its value.
fn without(args: Vec<String>, flag: &str) -> Vec<String> {
    let mut kept = Vec::with_capacity(args.len());
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == flag {
            args.next();
        } else {
            kept.push(arg);
        }
    }
    kept
}

/// Produce `name` from its recorded recipe. `held` is the root's receipt and
/// `produced` the same with what this run produced before.
fn produce_recorded(
    cli: &Cli,
    site: &Site<'_>,
    recorded: &Receipt,
    held: &Receipt,
    produced: &Receipt,
    name: &str,
) -> Result<ProducedBatchItem> {
    ensure!(
        ![
            system::BASE_PACKAGE,
            system::EFFECTS_PACKAGE,
            system::PREVIOUS_KERNEL_PACKAGE
        ]
        .contains(&name),
        "{name} belongs to the system release and is not put back like a program"
    );
    let package = recorded
        .packages
        .get(name)
        .context("the other root did not hold it before the copy")?;
    program_updates::check_origin(
        site.root,
        held,
        name,
        &package.recipe_digest,
        &package.recipe,
    )?;
    let (recipe, mut args) = recorded_recipe(cli, site, package)?;
    if recipe != package.recipe {
        // A kept recipe has all it needs beside it, and looks nowhere else.
        let folder = recipe.parent().context("a kept recipe has no folder")?;
        args = without(args, "--recipes-path");
        args.extend([
            "--recipes-path".into(),
            folder.to_string_lossy().into_owned(),
        ]);
    }
    if cli.machine_events {
        args.push("--machine-events".into());
    }
    let mut item = produce_for_batch(cli, site, produced, name, &recipe, &args)?;
    // Its recipe brings what it needs as that was then. A program the other
    // root had in another version since, or the root holds already, is not
    // this recipe's to write.
    item.payloads.retain_mut(|payload| {
        let made = &mut payload.package;
        let Some(was) = recorded
            .packages
            .get(&made.name)
            .filter(|was| was.recipe_digest == made.recipe_digest)
        else {
            return false;
        };
        // Its receipt names the recipe as before: where it came from decides
        // what updates it.
        made.recipe.clone_from(&was.recipe);
        made.name == name || !held.packages.contains_key(&made.name)
    });
    if !item
        .payloads
        .iter()
        .any(|payload| payload.package.name == name)
    {
        // Nothing takes these outputs any more.
        if let Err(error) = discard_outputs(cli, &item.produced) {
            eprintln!("recipe: warning: {error:#}; 'recipe cleanup' deletes it");
        }
        bail!("its recipe did not make {name} {} again", package.version);
    }
    Ok(item)
}

/// `held` as the write of `items` takes it: a configuration file of theirs
/// that is in the root already, though no program there owns it, is the one
/// recab put back as the person had changed it. It counts as the program's
/// own, so it is kept as any changed configuration file is.
fn with_own_config(
    held: &Receipt,
    root: &Path,
    recorded: &Receipt,
    items: &[ProducedBatchItem],
) -> Receipt {
    let mut old = held.clone();
    for payload in items.iter().flat_map(|item| &item.payloads) {
        let was = &recorded.packages[&payload.package.name];
        for (path, entry) in &was.files {
            if !path.starts_with("etc/")
                || entry.kind == "dir"
                || held
                    .packages
                    .values()
                    .any(|package| package.files.contains_key(path))
                || std::fs::symlink_metadata(root.join(path)).is_err()
            {
                continue;
            }
            old.packages
                .entry(was.name.clone())
                .or_insert_with(|| Package {
                    name: was.name.clone(),
                    version: was.version.clone(),
                    recipe: was.recipe.clone(),
                    recipe_digest: was.recipe_digest.clone(),
                    architecture: was.architecture.clone(),
                    target: was.target.clone(),
                    dependencies: Vec::new(),
                    files: BTreeMap::new(),
                    accounts: Vec::new(),
                })
                .files
                .insert(path.clone(), entry.clone());
        }
    }
    old
}
