//! `recipe replay --receipt FILE --plan FILE`, which `recab combine` runs once
//! it has copied the running system over the other root: the other root's own
//! system changes go into it again.
//!
//! FILE is the other root's receipt from before the copy, and the plan names
//! its programs: `put_back` are installed, `remove` are removed, and what waits
//! for `drop` in Recipe's A/B record is forgotten. A program is put back from
//! exactly the recipe that receipt names by digest: the copy kept when it was
//! installed (`system_records::keep_recipe`), else the recorded file while it
//! is still that recipe. One that is no longer here fails by name; no newer
//! version ever takes its place.
//!
//! The root says what is done: a program it holds from that recipe already,
//! and one it no longer has, are left alone. So a run that was cut off is run
//! again, and only its records and what is missing follow. Nothing here calls
//! `recab other-prepare` or writes a wiped change again: the copy was just
//! made, and the plan decides what is in it.
use anyhow::{Context, Result, bail, ensure};
use levitate_recipe::needs;
use levitate_recipe::system::{self, Package, Receipt};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::cli::Cli;
use super::outcome::{Outcomes, recipe_ended};
use super::recab_lock::{self, WriteMarks};
use super::system_records;
use super::system_route::{
    Change, Effects, ProducedBatchItem, ProducerFailure, Site, State, change_lock, check_stop,
    discard_outputs, effects, event, finish, immutable, load_record, mend, now, produce_for_batch,
    producer_args, recover_first, remember, remove_from, roots, save_record, search_folder, state,
    write_produced_batch,
};

/// What recab asks for, by package name.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    schema_version: u32,
    put_back: Vec<String>,
    remove: Vec<String>,
    drop: Vec<String>,
}

const PLAN_KIND: levitate_recipe::schema::Kind<'static> = levitate_recipe::schema::Kind {
    what: "plan to combine the two roots",
    field: "schema_version",
    current: 1,
    newest: 1,
    oldest: 1,
    migrations: &[],
    newer: "Start the root whose recab wrote it and run 'recab combine' there.",
    older: "Run 'recab combine' again to make a new one.",
};

pub(super) fn replay(cli: &Cli, receipt: &Path, plan: &Path) -> Result<()> {
    ensure!(
        cli.root.is_none() && immutable(),
        "replay belongs to `recab combine` on a system with two roots; there is nothing for it to do here"
    );
    let read = |path: &Path| {
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
    };
    let recorded = Receipt::parse(Some(&read(receipt)?))
        .with_context(|| format!("{} is not a usable receipt", receipt.display()))?;
    let plan = levitate_recipe::schema::read::<Plan>(&read(plan)?, &PLAN_KIND)
        .with_context(|| format!("{} is not a usable plan", plan.display()))?
        .value;

    recab_lock::recab_lock(true)?;
    let _change = change_lock(cli, true)?;
    let roots = roots()?;
    system::share_accounts(&roots.booted, &roots.other_name);
    let _marks = WriteMarks::new();
    let site = Site::other(&roots);
    let finished = recover_first(cli, &site)?;
    let mut held = system::read_receipt(site.root)?;
    let before = digests(&held);
    drop_waiting(cli, &plan.drop, &held)?;
    event(
        cli,
        serde_json::json!({"event": "plan", "recipes": plan.put_back.iter().chain(&plan.remove)
            .map(|name| serde_json::json!({"name": name, "steps": []})).collect::<Vec<_>>()}),
    );

    let mut outcomes = Outcomes::new("replay", false);
    let args = producer_args(cli)?;
    // A removal another program still stands in the way of is tried again
    // once the programs are put back: one of them may be its newer version.
    let mut blocked = remove_all(cli, &site, &plan.remove, &mut held, &args)?;

    let mut items = Vec::new();
    let mut produced = held.clone();
    for name in &plan.put_back {
        if check_stop(cli).is_err() {
            outcomes.not_begun(name);
            continue;
        }
        if holds(&held, &recorded, name) {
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
    let mut written = Vec::new();
    if !items.is_empty() {
        let names: Vec<String> = items.iter().map(|item| item.named.clone()).collect();
        let old = with_own_config(&held, site.root, &recorded, &items);
        // One write for all: a file may have moved from one to another. The
        // A/B record follows below, for each with its own recipe and options.
        match write_produced_batch(cli, &site, &old, items, &args, None) {
            Ok((all, wrote)) => {
                held = wrote;
                written = all;
            }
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
        blocked = remove_all(cli, &site, &names, &mut held, &args)?;
    }
    for (name, error) in blocked {
        failed(
            cli,
            &mut outcomes,
            &name,
            error.context("it could not be removed"),
        );
    }

    // The A/B record: what the booted root lacks waits for the other one to
    // start, and is made again should a copy wipe it.
    let booted = system::read_receipt(&roots.booted)?;
    for name in plan
        .put_back
        .iter()
        .filter(|name| holds(&held, &recorded, name))
    {
        let package = &recorded.packages[name];
        let mut expects = BTreeMap::from([(name.clone(), package.recipe_digest.clone())]);
        expects.extend(
            written
                .iter()
                .filter(|written| written.name == *name)
                .flat_map(|written| written.expects.clone()),
        );
        // Held already, and its recipe is gone since: this run's options.
        let args =
            recorded_recipe(cli, &site, package).map_or_else(|_| args.clone(), |(_, args)| args);
        let change = Change {
            package: name.clone(),
            action: if booted.packages.contains_key(name) {
                "update"
            } else {
                "install"
            }
            .into(),
            recipe: Some(package.recipe.clone()),
            producer_args: args,
            expects,
            written_at: now(),
        };
        note(cli, &site, &booted, change, &held)?;
        outcomes.done(
            name,
            name,
            before.get(name) != Some(&package.recipe_digest),
            Some(&package.version),
        );
    }
    for name in plan
        .remove
        .iter()
        .filter(|name| !held.packages.contains_key(*name))
    {
        let change = Change {
            package: name.clone(),
            action: "remove".into(),
            recipe: None,
            producer_args: args.clone(),
            expects: BTreeMap::new(),
            written_at: now(),
        };
        note(cli, &site, &booted, change, &held)?;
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

/// Forget what waits for the programs `names`. Another change that brought one
/// of them along expects it from now on as the root holds it.
fn drop_waiting(cli: &Cli, names: &[String], held: &Receipt) -> Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    let mut record = load_record(cli)?;
    record
        .changes
        .retain(|change| !names.contains(&change.package));
    for change in &mut record.changes {
        change
            .expects
            .retain(|name, _| !names.contains(name) || held.packages.contains_key(name));
        for (name, digest) in &mut change.expects {
            if names.contains(name) {
                digest.clone_from(&held.packages[name].recipe_digest);
            }
        }
    }
    record
        .changes
        .retain(|change| change.action == "remove" || !change.expects.is_empty());
    save_record(cli, &record)
}

/// Remove those of `names` the root holds, each after those that need it.
/// Returns the ones that are still there, with why.
fn remove_all(
    cli: &Cli,
    site: &Site<'_>,
    names: &[String],
    held: &mut Receipt,
    args: &[String],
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
        let removed = check_stop(cli).and_then(|()| remove_from(cli, site, name, held, args));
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
                "the recipe {} {} was installed from is no longer on this computer, and no other version is put in its place. To have the version the recipe sources have now, run `recab copy --discard-changes` and then `recipe --system install {}`.",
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

/// Keep `change`, which the other root holds, in the A/B record, unless it is
/// there already or the booted root has it too.
fn note(
    cli: &Cli,
    site: &Site<'_>,
    booted: &Receipt,
    change: Change,
    held: &Receipt,
) -> Result<()> {
    let there = load_record(cli)?.changes.into_iter().any(|kept| {
        kept.package == change.package
            && (kept.action == "remove") == (change.action == "remove")
            && state(&kept, booted, held) == State::InOther
    });
    if there || state(&change, booted, held) == State::Booted {
        return Ok(());
    }
    remember(cli, site, change, held)
}
