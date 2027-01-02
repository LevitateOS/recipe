use anyhow::{Context, Result};
use levitate_recipe::approval::Approved;
use levitate_recipe::packages::{InstalledPackage, PackageStore};
use levitate_recipe::{RecipeEngine, bin_support};
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::path::PathBuf;

use levitate_recipe::execution::Placed;
use levitate_recipe::needs::ReadOnce;
use levitate_recipe::sources::{self, Sources};
use levitate_recipe::state::State;

use super::{
    cli::{Cli, Commands, SourceCommands},
    metadata::enumerate_recipes,
    outcome::{Outcomes, failed_step, recipe_ended},
    runtime,
};

// The text of list, info and hash has its colour only where a person sees it:
// not in a pipe or a file, and not with NO_COLOR set.
macro_rules! println {
    () => {
        std::println!()
    };
    ($($line:tt)*) => {
        print_line(format!($($line)*))
    };
}

fn print_line(line: String) {
    let colour = std::io::stdout().is_terminal()
        && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty());
    if colour || !line.contains('\x1b') {
        std::println!("{line}");
    } else {
        std::println!("{}", uncoloured(&line));
    }
}

/// `line` without its colour sequences (`ESC [ ... m`).
fn uncoloured(line: &str) -> String {
    let mut parts = line.split("\x1b[");
    let mut plain = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        plain.push_str(part.split_once('m').map_or(part, |(_, rest)| rest));
    }
    plain
}

/// Where a recipe named on the command line is looked for.
pub(super) struct Lookup<'a> {
    pub(super) folders: &'a [PathBuf],
    /// None with an explicit collection, which stays isolated.
    pub(super) sources: Option<&'a Sources>,
    /// What a recipe of a remote source is fetched for.
    pub(super) purpose: sources::Purpose,
    /// A system change (`--system install|update|remove`): a bare name the
    /// release source carries is its recipe before the recipe folder's, and a
    /// system group of a remote source is refused on a root with a release
    /// source.
    pub(super) system: bool,
}

/// The package a change is about, as a front end names it: without its source
/// and without `.rhai`; `Some(None)` for a change of several recipes, None
/// for a command that changes nothing.
fn changed_package(command: &Commands) -> Option<Option<String>> {
    let recipe = match command {
        Commands::Replay { .. } => return Some(None),
        Commands::Install { recipe, .. }
        | Commands::Update { recipe, .. }
        | Commands::Download { recipe, .. }
        | Commands::Build { recipe, .. }
        | Commands::Remove { recipe, .. }
        | Commands::Cleanup {
            recipe: Some(recipe),
            ..
        } => recipe,
        _ => return None,
    };
    let several = matches!(
        command,
        Commands::Install { more, .. }
        | Commands::Update { more, .. }
        | Commands::Remove { more, .. } if !more.is_empty()
    );
    Some((!several).then(|| change_name(recipe)))
}

/// A recipe named on the command line, as a front end shows it: without its
/// source and without `.rhai`.
fn change_name(recipe: &Path) -> String {
    // Only `.rhai` is an ending: a name may hold a dot (python3.12).
    let file = recipe.file_name().unwrap_or_default().to_string_lossy();
    let text = file.strip_suffix(".rhai").unwrap_or(&file).to_owned();
    match text.split_once(':') {
        Some((source, name)) if levitate_recipe::catalog::is_source_name(source) => name.to_owned(),
        _ => text,
    }
}

pub(crate) fn execute(mut cli: Cli) -> Result<()> {
    // A front end that stops a change by closing its standard input
    // (through the root helper, which cannot signal it): one watcher per
    // process, feeding the same latch the signal handlers set.
    if cli.stop_on_stdin_close {
        bin_support::start_stop_on_stdin_close();
    }
    // The runtime commands need no package root, recipes or Ginux.
    if let Commands::Runtime { command } = &cli.command {
        return runtime::execute(command, &cli);
    }
    let changed = changed_package(&cli.command);
    let machine_events = cli.machine_events;
    let result = match super::system_route::route(&mut cli) {
        Ok(false) => {
            // `recipe refresh` as root is also `recipe refresh system`; everybody
            // else reads what root's look keeps.
            let all = matches!(cli.command, Commands::Refresh { name: None })
                && !super::system_route::explicit(&cli)
                && unsafe { libc::geteuid() } == 0;
            let programs = if all {
                super::system_route::change_lock(&cli, true)
                    .and_then(|_change| super::program_route::refresh(&cli, false))
            } else {
                Ok(())
            };
            match (run_own(cli), programs) {
                (Err(error), Err(programs)) => {
                    bin_support::warning(&format!("{}: {programs:#}", sources::RELEASE));
                    Err(error)
                }
                (own, programs) => own.and(programs),
            }
        }
        Ok(true) => Ok(()),
        Err(error) => Err(error),
    };
    let Some(recipe) = changed else {
        return result;
    };
    let event = bin_support::final_event(recipe.as_deref(), &result);
    // The run a system change starts for a recipe also leaves its last word
    // for the command that started it.
    if let Some(file) = std::env::var_os(SYSTEM_OUTCOME_ENV) {
        let _ = std::fs::write(file, event.to_string());
    }
    if machine_events && !super::system_route::told() {
        // For a front end: how the change ended, as the last event. The
        // write is ignored when it fails: the front end is gone, which is
        // itself a stop, and must not panic over the failed event.
        let _ = writeln!(std::io::stderr(), "{event}");
    }
    result
}

/// Any command that is not a system one.
fn run_own(cli: Cli) -> Result<()> {
    match &cli.command {
        Commands::ApplyRelease { folder, .. } => anyhow::bail!(
            "apply-release changes a system root: recipe --system apply-release {}",
            folder.display()
        ),
        Commands::RecordBase { release } => anyhow::bail!(
            "record-base writes into an image tree: recipe --system --root TREE record-base --release {}",
            release.display()
        ),
        Commands::ReleaseState => anyhow::bail!(
            "release-state reads a system root: recipe --system release-state (or --system --root DIR for a root that is not running)"
        ),
        Commands::CheckLibraries => anyhow::bail!(
            "check-libraries reads a system root: recipe --system check-libraries (or --system --root DIR for a root that is not running)"
        ),
        Commands::RepairModes => anyhow::bail!(
            "repair-modes repairs a system root: recipe --system --root DIR repair-modes"
        ),
        Commands::Recover { .. } => anyhow::bail!(
            "recover finishes or undoes an interrupted system change: recipe --system recover (or --system --root DIR for a root that is not running)"
        ),
        _ => {}
    }
    run(cli)
}

fn run(cli: Cli) -> Result<()> {
    anyhow::ensure!(
        !cli.no_persist_state
            || !matches!(
                &cli.command,
                Commands::Download { .. } | Commands::Build { .. }
            ),
        "download and build keep their result in Recipe's saved state, and --no-persist-state keeps nothing; drop --no-persist-state, or install"
    );
    let machine_events = cli.machine_events;
    // `--system list`, the one system command that comes here, shows what a
    // system change finds in the system's sources.
    let system_sources = cli
        .system
        .then(|| super::system_route::store(&cli))
        .transpose()?;
    let system_folders = cli
        .system
        .then(|| super::system_route::folders(&cli))
        .transpose()?;
    let mut execution = levitate_recipe::ExecutionOptions::default();
    execution.target_os = cli.target_os;
    execution.target_arch = cli.target_arch;
    execution.jobs = cli.jobs;
    execution.machine_events = cli.machine_events;
    execution.progress_file = cli.progress_file.clone();
    execution.exact_identity = cli.exact_identity || levitate_recipe::identity::exact_from_env()?;
    execution.execution = cli.execution;
    execution.ginux_backend = cli.ginux_backend;
    execution.work_max_bytes = cli.work_max_bytes;
    execution.work_overcommit = cli.work_overcommit;
    execution.narrowing = levitate_recipe::needs::Narrowing {
        timeout_secs: cli.timeout_secs,
        memory_mib: cli.memory_mib,
        storage_max_objects: cli.storage_max_objects,
        storage_max_bytes: cli.storage_max_bytes,
        network: if cli.no_network {
            Some(Vec::new())
        } else if cli.network_hosts.is_empty() {
            None
        } else {
            Some(cli.network_hosts)
        },
        network_max_bytes: cli.network_max_bytes,
    };
    if matches!(
        &cli.command,
        Commands::Validate { .. }
            | Commands::Inspect { .. }
            | Commands::Explain { .. }
            | Commands::Diff { .. }
    ) {
        execution.validate()?;
    }
    let explicit_collection =
        cli.recipes_path.is_some() || std::env::var_os("RECIPE_PATH").is_some();
    let recipe_paths = match system_folders {
        Some(folders) => folders,
        None => super::metadata::recipe_paths(cli.recipes_path),
    };
    let recipes_path = &recipe_paths[0];
    let package_root = match cli.package_root {
        Some(path) => std::path::absolute(path)?,
        None => super::metadata::default_package_root()?,
    };
    // The release source belongs to the root a system change targets.
    let mut all_sources = Sources::new(system_sources.as_deref().unwrap_or(&package_root))
        .with_release(super::system_route::target_release(cli.root.clone()));
    if cli.system {
        all_sources = all_sources.for_system_change();
    }
    let folders = recipe_paths.clone();
    let of_store = Sources::new(&package_root);
    let package_store = PackageStore::new(package_root)
        .naming(move |recipe| super::system_route::source_in(&of_store, &folders, recipe));
    let lookup = Lookup {
        folders: &recipe_paths,
        sources: (!explicit_collection).then_some(&all_sources),
        purpose: if matches!(
            cli.command,
            Commands::Install { .. }
                | Commands::Update { .. }
                | Commands::Download { .. }
                | Commands::Build { .. }
        ) {
            sources::Purpose::Install
        } else {
            sources::Purpose::Look
        },
        system: false,
    };
    let no_activate = cli.no_activate;
    let any_libc = cli.any_libc;
    let any_system = cli.any_system;
    anyhow::ensure!(
        !(any_libc || any_system)
            || matches!(
                &cli.command,
                Commands::Install { .. } | Commands::Update { .. }
            ),
        "--any-libc and --any-system apply to install and update"
    );

    let json_output = cli.json_output;
    let list_json = cli.json;
    let json = cli.json || !std::io::stdout().is_terminal();
    let engine_options = EngineOptions {
        build_dir: cli.build_dir.as_deref(),
        state_dir: cli.state_dir.as_deref(),
        execution,
        recipes_path: Some(recipes_path),
        defines: &cli.defines,
        inputs: &cli.inputs,
        effects_root: cli.effects_root.as_deref(),
        no_persist_state: cli.no_persist_state,
        activate_into: (!no_activate).then_some(&package_store),
        approved: Approved::new(cli.command.approvals()),
    };

    match cli.command {
        Commands::Validate { recipe } => {
            let recipe = resolve_recipe_path(&recipe, &lookup)?;
            let supplied = parse_inputs(engine_options.inputs)?;
            let defines = parse_defines(engine_options.defines)?;
            let graph = levitate_recipe::needs::declarations(&recipe, Some(recipes_path))?;
            levitate_recipe::needs::check_defines(&graph, &defines)?;
            let declared =
                levitate_recipe::catalog::entry_of(graph.last().context("empty recipe graph")?);
            let authority = levitate_recipe::needs::report::validate(
                &recipe,
                Some(recipes_path),
                &supplied,
                &engine_options.execution.narrowing,
            )?;
            emit_result(
                &serde_json::json!({"valid":true,"recipe":declared,"authority":authority}),
                json_output.as_deref(),
                json,
                "Validation passed",
            )?;
        }
        Commands::Inspect { recipe } => {
            let recipe = resolve_recipe_path(&recipe, &lookup)?;
            let authority = levitate_recipe::needs::report::inspect(
                &recipe,
                Some(recipes_path),
                &engine_options.execution.narrowing,
            )?;
            emit_result(
                &authority,
                json_output.as_deref(),
                json,
                "Recipe permissions and limits",
            )?;
        }
        Commands::Explain { subject, operation } => {
            let recorded = if subject.is_dir() {
                Some(subject.clone())
            } else {
                bin_support::retained_invocation(engine_options.state_dir, &subject)
            };
            let explanation = if let Some(directory) = recorded {
                levitate_recipe::needs::report::explain_invocation(&directory, &operation)?
            } else {
                let recipe = resolve_recipe_path(&subject, &lookup)?;
                levitate_recipe::needs::report::explain_recipe(
                    &recipe,
                    Some(recipes_path),
                    &operation,
                    &engine_options.execution.narrowing,
                )?
            };
            emit_result(
                &explanation,
                json_output.as_deref(),
                json,
                "Operation explanation",
            )?;
        }
        Commands::Diff { old, new } => {
            let old = resolve_recipe_path(&old, &lookup)?;
            let new = resolve_recipe_path(&new, &lookup)?;
            emit_result(
                &levitate_recipe::needs::report::diff(&old, &new, Some(recipes_path))?,
                json_output.as_deref(),
                json,
                "Recipe permission changes",
            )?;
        }
        Commands::Install {
            recipe, more, keep, ..
        } => {
            let names: Vec<PathBuf> = std::iter::once(recipe).chain(more).collect();
            let single = names.len() == 1;
            anyhow::ensure!(
                single || !no_activate,
                "with --no-activate an install answers with the outputs it published, so it takes one recipe; install them one at a time"
            );
            let env = InstallEnv {
                store: &package_store,
                options: &engine_options,
                recipes_path,
                json: list_json,
                machine_events,
                activate: !no_activate,
                any: (any_libc, any_system),
                keep: keep.choice(),
            };
            // Each name is resolved once, before anything runs. A recipe
            // named twice is one.
            let mut prepared: Vec<(String, Result<(PathBuf, PathBuf)>)> = Vec::new();
            for name in names {
                let named = change_name(&name);
                let found = resolve_recipe_path(&name, &lookup).map(|path| (name, path));
                let again = prepared.iter().any(|(other, that)| match (&found, that) {
                    (Ok((_, this)), Ok((_, that))) => this == that,
                    _ => *other == named,
                });
                if !again {
                    prepared.push((named, found));
                }
            }
            return run_each(
                "install",
                single,
                prepared,
                |(_, path)| Some(path),
                |(requested, path)| install_from(&env, &requested, &path),
                &engine_options,
                &Answer {
                    json,
                    json_output: json_output.as_deref(),
                    machine_events,
                },
            );
        }

        Commands::Update {
            recipe, more, keep, ..
        } => {
            anyhow::ensure!(
                !no_activate,
                "update manages active packages; use install --no-activate for producers"
            );
            let names: Vec<PathBuf> = std::iter::once(recipe).chain(more).collect();
            let env = UpdateEnv {
                store: &package_store,
                lookup: &lookup,
                sources: &all_sources,
                options: &engine_options,
                recipes_path,
                events: list_json || machine_events,
                explicit_collection,
                any: (any_libc, any_system),
                keep: keep.choice(),
            };
            // Each name is resolved once: the plan reads its steps from the
            // same recipe file the update then runs. A name given twice is one
            // program.
            let mut prepared: Vec<(String, Result<(InstalledPackage, PathBuf)>)> = Vec::new();
            for name in &names {
                let named = change_name(name);
                let target = update_target(&env, name);
                let again = prepared.iter().any(|(other, that)| match (&target, that) {
                    (Ok((this, _)), Ok((that, _))) => this.name == that.name,
                    _ => *other == named,
                });
                if !again {
                    prepared.push((named, target));
                }
            }
            return run_each(
                "update",
                names.len() == 1,
                prepared,
                |(_, path)| Some(path),
                |(installed, path)| update_from(&env, installed, &path),
                &engine_options,
                &Answer {
                    json,
                    json_output: json_output.as_deref(),
                    machine_events,
                },
            );
        }

        Commands::Download { recipe, .. } => {
            let recipe_path = resolve_recipe_path(&recipe, &lookup)?;
            let alone = require_approved(&engine_options, [recipe_path.as_path()], false);
            answer_refusal("download", alone, json_output.as_deref(), json)?;
            let engine = create_engine(&recipe_path, &engine_options)?;
            let mut result = engine.download(&recipe_path)?;
            let receipt = (!no_activate)
                .then(|| installed_package(&package_store, &recipe))
                .transpose()?
                .flatten();
            let state = if receipt.is_some() {
                State::Installed
            } else {
                let recorded = recorded_state(&recipe_path, &engine, &engine_options)?;
                recorded.state
            };
            // The downloads stay until the program is built, installed or
            // cleaned up.
            finish_run(&mut result, state, 0, true);
            emit_result(&result, json_output.as_deref(), json, "Downloaded")?;
        }

        Commands::Build { recipe, keep, .. } => {
            let recipe_path = resolve_recipe_path(&recipe, &lookup)?;
            let all = require_approved(&engine_options, [recipe_path.as_path()], true);
            answer_refusal("build", all, json_output.as_deref(), json)?;
            let receipt = (!no_activate)
                .then(|| installed_package(&package_store, &recipe))
                .transpose()?
                .flatten();
            // The keep option, as for install. --no-keep deletes the kept
            // material of an installed program at once, before this build
            // keeps its new result.
            let name = levitate_recipe::needs::declaration(&recipe_path, Some(recipes_path))?
                .name()
                .to_owned();
            let choice = keep.choice();
            let keep = remember_keep(engine_options.state_dir, &name, choice)?;
            let freed = if choice == Some(false) && receipt.is_some() {
                delete_material(&recipe_path, recipes_path, &engine_options)?
            } else {
                0
            };
            let engine = create_engine(&recipe_path, &engine_options)?.with_keep(keep);
            let mut result = engine.build(&recipe_path)?;
            let state = if receipt.is_some() {
                State::Installed
            } else {
                state_after(&recipe_path, recipes_path, State::Built)?
            };
            // A build keeps its result until it is installed or cleaned up.
            finish_run(&mut result, state, freed, true);
            emit_result(&result, json_output.as_deref(), json, "Built")?;
        }

        Commands::Snapshot { include_storage } => {
            let list = list_recipes_value(&lookup, &package_store, &engine_options)?;
            let updates = updates(&package_store, &lookup)?;
            let installed = installed_json(&package_store, &engine_options, &updates)?;
            let history = serde_json::json!({
                "schema_version": 1,
                "history": package_store.history()?,
            });
            let mut result = serde_json::json!({
                "schema_version": 1,
                "list": list,
                "installed": installed,
                "updates": updates,
                "history": history,
            });
            if include_storage
                && let Ok(storage) =
                    levitate_recipe::state::storage(engine_options.state_dir, &package_store)
            {
                result["storage"] = serde_json::to_value(&storage)?;
            }
            emit_result(&result, json_output.as_deref(), true, "Snapshot")?;
        }

        Commands::Installed => {
            let updates = updates(&package_store, &lookup)?;
            let result = installed_json(&package_store, &engine_options, &updates)?;
            emit_result(&result, json_output.as_deref(), json, "Installed packages")?;
        }

        Commands::Updates { upstream, names } => {
            let mut result = updates(&package_store, &lookup)?;
            if upstream {
                result["upstream_checked"] = true.into();
                result["upstream"] = upstream_check(
                    &package_store,
                    &lookup,
                    &engine_options,
                    &names,
                    explicit_collection,
                )?;
            }
            if json_output.is_some() || json {
                emit_result(&result, json_output.as_deref(), json, "Updates")?;
            } else {
                print_updates(&result);
            }
        }

        Commands::History => {
            let entries = package_store.history()?;
            if json_output.is_some() || json {
                let result = serde_json::json!({"schema_version": 1, "history": entries});
                emit_result(&result, json_output.as_deref(), json, "History")?;
            } else if entries.is_empty() {
                bin_support::info("Nothing has been done to the installed software yet");
            } else {
                for entry in &entries {
                    println!("{}", history_line(entry));
                }
            }
        }

        Commands::Storage => {
            let storage =
                levitate_recipe::state::storage(engine_options.state_dir, &package_store)?;
            if json_output.is_some() || json {
                emit_result(
                    &serde_json::to_value(&storage)?,
                    json_output.as_deref(),
                    json,
                    "Storage",
                )?;
            } else {
                print_storage(&storage);
            }
        }

        Commands::Remove {
            recipe, more, keep, ..
        } => {
            let names: Vec<PathBuf> = std::iter::once(recipe).chain(more).collect();
            let env = RemoveEnv {
                store: &package_store,
                lookup: &lookup,
                sources: &all_sources,
                options: &engine_options,
                recipes_path,
                activate: !no_activate,
                keep,
            };
            if let [name] = names.as_slice() {
                let (result, _) = remove_from(&env, name)?;
                emit_result(&result, json_output.as_deref(), json, "Removed")?;
                return Ok(());
            }
            // A name given twice is one program.
            let mut prepared: Vec<(String, Result<PathBuf>)> = Vec::new();
            for name in names {
                let named = change_name(&name);
                if !prepared.iter().any(|(other, _)| *other == named) {
                    prepared.push((named, Ok(name)));
                }
            }
            return run_each(
                "remove",
                false,
                prepared,
                |_| None,
                |name| remove_from(&env, &name),
                &engine_options,
                &Answer {
                    json,
                    json_output: json_output.as_deref(),
                    machine_events,
                },
            );
        }

        Commands::Cleanup {
            recipe,
            downloads,
            build,
            logs,
            approvals,
        } => {
            use levitate_recipe::state::Material;
            // Without a name no recipe runs, so there is none to approve.
            anyhow::ensure!(
                recipe.is_some() || approvals.approve.is_empty(),
                "--approve goes with a recipe name: without one, cleanup runs no recipe. Nothing was started."
            );
            let what = match (downloads, build) {
                (true, _) => Material::Downloads,
                (_, true) => Material::Build,
                _ => Material::All,
            };
            let steps = serde_json::json!([{"step": "cleanup", "status": "done"}]);
            let result = match recipe {
                // The diagnostic logs.
                None if logs => {
                    let freed = levitate_recipe::state::cleanup_logs(engine_options.state_dir)?;
                    let mut result = serde_json::json!({"operation": "cleanup", "name": null,
                        "version": null, "steps": steps, "outputs": {}, "dependencies": []});
                    finish_run(&mut result, State::None, freed, false);
                    result["state"] = serde_json::Value::Null;
                    result
                }
                None => {
                    let freed =
                        levitate_recipe::state::cleanup_all(engine_options.state_dir, what)?;
                    let mut result = serde_json::json!({"operation": "cleanup", "name": null,
                        "version": null, "steps": steps, "outputs": {}, "dependencies": []});
                    finish_run(&mut result, State::None, freed, false);
                    result["state"] = serde_json::Value::Null;
                    result
                }
                Some(recipe) => {
                    let recipe_path = resolve_recipe_path(&recipe, &lookup)?;
                    // Before the deletions: only the named recipe's own
                    // cleanup() runs, those it needs only lose material.
                    let alone = require_approved(&engine_options, [recipe_path.as_path()], false);
                    answer_refusal("cleanup", alone, json_output.as_deref(), json)?;
                    let engine = create_engine(&recipe_path, &engine_options)?;
                    let graph =
                        levitate_recipe::needs::declarations(&recipe_path, Some(recipes_path))?;
                    let main = graph.last().context("empty recipe graph")?;
                    let mut freed = levitate_recipe::state::cleanup(
                        engine_options.state_dir,
                        engine.destination(),
                        &graph,
                        what,
                    )?;
                    if what != Material::Downloads {
                        freed += levitate_recipe::state::cleanup_unfinished(
                            engine_options.state_dir,
                            &main.recipe,
                        )?;
                    }
                    // Then the recipe's own cleanup("manual"), after Recipe's
                    // own deletions (docs/recipe-format.md, section 3.7).
                    let mut result = if main.declared.cleanup {
                        engine.cleanup(&recipe_path)?
                    } else {
                        serde_json::json!({"name": main.name(), "version": main.version()})
                    };
                    result["operation"] = "cleanup".into();
                    result["steps"] = steps;
                    // The builder reads `outputs` from every result.
                    result["outputs"] = serde_json::json!({});
                    result["dependencies"] = serde_json::json!([]);
                    let receipt = (!no_activate)
                        .then(|| installed_package(&package_store, &recipe))
                        .transpose()?
                        .flatten();
                    let state = if receipt.is_some() {
                        State::Installed
                    } else {
                        recorded_state(&recipe_path, &engine, &engine_options)?.state
                    };
                    finish_run(&mut result, state, freed, false);
                    result
                }
            };
            emit_result(&result, json_output.as_deref(), json, "Cleanup completed")?;
        }

        Commands::State { recipe } => {
            let recipe_path = resolve_recipe_path(&recipe, &lookup)?;
            let graph = levitate_recipe::needs::declarations(&recipe_path, Some(recipes_path))?;
            let main = graph.last().context("empty recipe graph")?;
            let receipt = (!no_activate)
                .then(|| installed_package(&package_store, &recipe))
                .transpose()?
                .flatten();
            let engine = create_engine(&recipe_path, &engine_options)?;
            let recorded = recorded_state(&recipe_path, &engine, &engine_options)?;
            let state = if receipt.is_some() {
                State::Installed
            } else {
                recorded.state
            };
            let result = serde_json::json!({
                "schema_version": levitate_recipe::catalog::SCHEMA_VERSION,
                "name": main.name(),
                "version": main.version(),
                "state": state.as_str(),
                "installed_version": receipt.as_ref().map(|receipt| receipt.version.clone()),
                "keep": levitate_recipe::state::keep(engine_options.state_dir, main.name())?,
                "steps": main.declared.steps(),
                "on_disk": recorded.on_disk,
            });
            if json_output.is_some() || json {
                emit_result(&result, json_output.as_deref(), json, "State")?;
            } else {
                println!(
                    "{} {}: {}",
                    main.name(),
                    main.version().unwrap_or("?"),
                    state.as_str()
                );
            }
        }

        Commands::List => list_recipes(&lookup, &package_store, &engine_options, list_json)?,

        Commands::Source { command } => {
            anyhow::ensure!(
                !explicit_collection,
                "an explicit --recipes-path or $RECIPE_PATH uses no sources"
            );
            source_command(&all_sources, command, list_json)?;
        }

        Commands::Refresh { name } => {
            anyhow::ensure!(
                !explicit_collection,
                "an explicit --recipes-path or $RECIPE_PATH uses no sources"
            );
            let remote: Vec<_> = match name {
                Some(name) => vec![all_sources.get(&name)?],
                None => all_sources
                    .all()
                    .0
                    .into_iter()
                    .filter(|source| matches!(source.kind, sources::Kind::Remote { .. }))
                    .collect(),
            };
            if remote.is_empty() {
                bin_support::info("No remote sources to refresh");
            }
            let mut failed = 0;
            for source in &remote {
                match all_sources.refresh(source) {
                    Ok(index) => bin_support::info(&format!(
                        "{}: {} recipe{} at commit {}",
                        source.name,
                        index.recipes.len(),
                        if index.recipes.len() == 1 { "" } else { "s" },
                        &index.commit[..12]
                    )),
                    Err(error) => {
                        failed += 1;
                        bin_support::warning(&format!("{}: {error:#}", source.name));
                    }
                }
            }
            anyhow::ensure!(
                failed == 0,
                "{failed} of {} sources could not be refreshed; the index kept from before stays in use",
                remote.len()
            );
        }

        Commands::Index { folder, check } => {
            let index = levitate_recipe::catalog::index(&folder)?;
            let path = folder.join(levitate_recipe::catalog::INDEX_FILE);
            let summary = format!(
                "{} recipe{} at commit {}",
                index.recipes,
                if index.recipes == 1 { "" } else { "s" },
                &index.commit[..index.commit.len().min(12)]
            );
            if std::fs::read_to_string(&path).is_ok_and(|current| current == index.text) {
                bin_support::info(&format!("{} is current: {summary}", path.display()));
            } else if check {
                anyhow::bail!(
                    "{} is missing or out of date\nNext: run 'recipe index {}' and commit the result.",
                    path.display(),
                    folder.display()
                );
            } else {
                std::fs::write(&path, &index.text)
                    .with_context(|| format!("cannot write {}", path.display()))?;
                bin_support::info(&format!("Wrote {}: {summary}", path.display()));
            }
        }

        Commands::Info { recipe } => {
            let recipe_path = resolve_recipe_path(&recipe, &lookup)?;
            // Of the release's programs, what a system change would take.
            let release = lookup.sources.and_then(Sources::release);
            let name = recipe_path.file_stem().and_then(|name| name.to_str());
            // The release's newer recipe, when the one found is the release's own.
            let newer = release.zip(name).and_then(|(release, name)| {
                if release.own(name).as_ref() != Some(&recipe_path) {
                    return None;
                }
                let (newer, _) = release.update(name)?;
                Some((newer, &release.path))
            });
            match newer {
                Some((newer, folder)) => show_info(&newer, folder, list_json)?,
                None => show_info(&recipe_path, recipes_path, list_json)?,
            }
        }

        Commands::Runtime { .. } => unreachable!("handled before the engine is set up"),
        Commands::ApplyRelease { .. }
        | Commands::RecordBase { .. }
        | Commands::CheckLibraries
        | Commands::ReleaseState
        | Commands::RepairModes
        | Commands::Replay { .. }
        | Commands::NotifyUser
        | Commands::Recover { .. } => {
            unreachable!("system commands are handled by the system route")
        }
        Commands::Hash { file } => {
            use owo_colors::OwoColorize;

            if !file.exists() {
                anyhow::bail!("File not found: {}", file.display());
            }

            bin_support::info(&format!("Computing hashes for {}...", file.display()));

            let hashes = bin_support::compute_all_hashes(&file)
                .with_context(|| format!("Failed to compute hashes for {}", file.display()))?;

            println!();
            println!("{:<10} {}", "sha256:".bold(), hashes.sha256.cyan());
            println!("{:<10} {}", "sha512:".bold(), hashes.sha512.cyan());
            println!("{:<10} {}", "blake3:".bold(), hashes.blake3.cyan());
            println!();
            println!(
                "{}",
                "Copy the SHA-256 into the recipe's SOURCES entry:".dimmed()
            );
            println!("  {}", format!("sha256: \"{}\",", hashes.sha256).green());
        }
    }

    Ok(())
}

/// Complete a finished run's result (docs/recipe-format.md, section 8.6):
/// `schema_version`, the program's `state` after the run, `activation`
/// (null when nothing was activated), `kept` (whether the downloads and build
/// material stay) and `freed_bytes`.
fn finish_run(result: &mut serde_json::Value, state: State, freed: u64, kept: bool) {
    result["schema_version"] = levitate_recipe::catalog::SCHEMA_VERSION.into();
    result["state"] = state.as_str().into();
    if result.get("activation").is_none() {
        result["activation"] = serde_json::Value::Null;
    }
    result["kept"] = kept.into();
    result["freed_bytes"] = freed.into();
}

/// The keep option of a program for this run: `choice` (`--keep`,
/// `--no-keep`), remembered from now on, or the remembered one.
fn remember_keep(state_dir: Option<&Path>, name: &str, choice: Option<bool>) -> Result<bool> {
    match choice {
        Some(on) => {
            levitate_recipe::state::set_keep(state_dir, name, on)?;
            Ok(on)
        }
        None => levitate_recipe::state::keep(state_dir, name),
    }
}

/// The cleanup step of an install that found the program installed: delete
/// its material, and report a run that holds it instead of failing (the
/// program is installed; `recipe cleanup` deletes the rest later). Returns
/// the bytes freed and the step's status.
fn clean_installed(
    recipe: &Path,
    search: &Path,
    options: &EngineOptions<'_>,
) -> (u64, &'static str) {
    match delete_material(recipe, search, options) {
        Ok(freed) => (freed, "done"),
        Err(error) => {
            eprintln!("recipe: warning: its material is kept for now: {error:#}");
            (0, "failed")
        }
    }
}

/// The state key a run of `recipe` with these options records
/// (`levitate_recipe::state::key`), kept in the receipt of what it installs.
fn state_key(recipe: &Path, options: &EngineOptions<'_>) -> Result<String> {
    let graph = levitate_recipe::needs::declarations(recipe, options.recipes_path)?;
    let defines = parse_defines(options.defines)?;
    let prefix = package_prefix(options.activate_into, recipe, options.recipes_path)?;
    levitate_recipe::state::key(
        &graph,
        &defines,
        prefix.as_deref(),
        &options.execution.host_libc,
        options.execution.host_os_id.as_deref(),
    )
}

/// Delete the downloads and build material of `recipe` (and of the
/// dependency runs made for it) at the destination its runs use. Returns the
/// bytes freed.
fn delete_material(recipe: &Path, search: &Path, options: &EngineOptions<'_>) -> Result<u64> {
    let engine = create_engine(recipe, options)?;
    let graph = levitate_recipe::needs::declarations(recipe, Some(search))?;
    levitate_recipe::state::cleanup(
        options.state_dir,
        engine.destination(),
        &graph,
        levitate_recipe::state::Material::All,
    )
}

/// `recipe storage` for a terminal: every kind with its size, what holds
/// it, and the command that removes it.
fn print_storage(storage: &levitate_recipe::state::Storage) {
    let size = |bytes: u64| {
        let mib = bytes as f64 / (1024.0 * 1024.0);
        if mib >= 1024.0 {
            format!("{:.1} GiB", mib / 1024.0)
        } else {
            format!("{mib:.1} MiB")
        }
    };
    println!("Recipe holds {} in all.", size(storage.total_bytes));
    for kind in &storage.kinds {
        let label = match kind.kind {
            "installed" => "Installed programs",
            "downloaded" => "Downloads of programs not installed",
            "built" => "Build material and results not installed",
            "kept" => "Material kept by choice (--keep)",
            "unfinished" => "Published outputs no command took",
            "build_image" => "Build image",
            _ => "Diagnostic logs",
        };
        println!("\n{label}: {}", size(kind.bytes));
        for program in &kind.programs {
            // Staging a crash left behind names no program.
            let unnamed = kind.kind == "unfinished" && program.name.starts_with(".pending-");
            let how = if unnamed {
                " (removed by: recipe cleanup --build)"
            } else {
                ""
            };
            println!("  {}: {}{how}", program.name, size(program.bytes));
        }
        if let Some(path) = &kind.path {
            println!("  in {}", path.display());
        }
        match kind.remove {
            Some(command) if kind.bytes > 0 => println!("  removed by: {command}"),
            None if kind.bytes > 0 => {
                println!("  installed with the system; not removed by Recipe")
            }
            _ => {}
        }
    }
}

/// The state after a build: built (the result is kept), or none for a
/// `RERUN` recipe, whose result is never kept.
fn state_after(recipe: &Path, search: &Path, built: State) -> Result<State> {
    let declaration = levitate_recipe::needs::declaration(recipe, Some(search))?;
    Ok(if declaration.declared.rerun {
        State::None
    } else {
        built
    })
}

/// What Recipe's records say of `recipe` at the engine's destination, with
/// the same defines and `PREFIX` a run with these options has.
fn recorded_state(
    recipe: &Path,
    engine: &RecipeEngine,
    options: &EngineOptions<'_>,
) -> Result<levitate_recipe::state::Recorded> {
    let graph = levitate_recipe::needs::declarations(recipe, options.recipes_path)?;
    let defines = parse_defines(options.defines)?;
    let prefix = package_prefix(options.activate_into, recipe, options.recipes_path)?;
    levitate_recipe::state::recorded(
        options.state_dir,
        engine.destination(),
        &graph,
        &defines,
        prefix.as_deref(),
        &options.execution.host_libc,
        options.execution.host_os_id.as_deref(),
    )
}

/// `recipe install` of a program already installed from this very recipe
/// file at this version, with its files intact: every step is `already`,
/// nothing runs. Like every install it ends with the cleanup step unless the
/// program keeps its material: what a `recipe download`, a `recipe build` or
/// an earlier `--keep` left is deleted (with `--no-keep`). None
/// when something is missing (another recipe file or version, a damaged
/// package), and the install goes ahead.
fn installed_already(
    store: &PackageStore,
    recipe: &Path,
    search: &Path,
    machine_events: bool,
    keep: bool,
    options: &EngineOptions<'_>,
) -> Result<Option<serde_json::Value>> {
    use sha2::{Digest, Sha256};
    let declaration = levitate_recipe::needs::declaration(recipe, Some(search))?;
    if !declaration.needs.outputs.contains_key("package") {
        return Ok(None);
    }
    let Some(receipt) = store
        .list()?
        .into_iter()
        .find(|package| package.name == declaration.name())
    else {
        return Ok(None);
    };
    let digest = hex::encode(Sha256::digest(
        std::fs::read(recipe).with_context(|| format!("cannot read {}", recipe.display()))?,
    ));
    // The same recipe file and version, built with the same state key (its
    // base, pins, modules, defines, PREFIX, HOST_LIBC, dependencies).
    let key = state_key(recipe, options)?;
    if receipt.sha256.as_deref() != Some(digest.as_str())
        || Some(receipt.version.as_str()) != declaration.version()
        || receipt.state_key.as_deref() != Some(key.as_str())
        || store.verify(&receipt.name).is_err()
    {
        return Ok(None);
    }
    let (freed, cleanup) = if keep {
        (0, "skipped")
    } else {
        clean_installed(recipe, search, options)
    };
    let has = declaration.declared.steps();
    let steps: Vec<serde_json::Value> = ["download", "build", "install", "cleanup"]
        .into_iter()
        .map(|step| {
            let status = match step {
                _ if !has.contains(&step) => "none",
                "cleanup" => cleanup,
                _ => "already",
            };
            serde_json::json!({"step": step, "status": status})
        })
        .collect();
    if machine_events {
        eprintln!(
            "{}",
            serde_json::json!({"event": "plan", "recipe": receipt.name, "steps": []})
        );
        for step in &steps {
            eprintln!(
                "{}",
                serde_json::json!({"event": "step", "recipe": receipt.name, "step": step["step"],
                    "status": step["status"], "msg": "installed from this recipe already"})
            );
        }
    }
    let profile = store.profile_path();
    let mut result = serde_json::json!({
        "operation": "install",
        "name": receipt.name,
        "version": receipt.version,
        "steps": steps,
        "outputs": {},
        "activation": {"name": receipt.name, "version": receipt.version,
            "profile": profile, "bin": profile.join("bin")},
        "dependencies": [],
    });
    finish_run(&mut result, State::Installed, freed, keep);
    Ok(Some(result))
}

/// `recipe installed --json` (docs/recipe-format.md, section 8.2): each
/// receipt with its state, the keep option, what it holds beside its files
/// (`on_disk`, from Recipe's records at its recipe's destination) and the
/// offline "Update" mark.
fn installed_json(
    store: &PackageStore,
    options: &EngineOptions<'_>,
    updates: &serde_json::Value,
) -> Result<serde_json::Value> {
    let marks: std::collections::BTreeMap<String, serde_json::Value> = updates["updates"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|update| {
            Some((
                update["name"].as_str()?.to_owned(),
                serde_json::json!({"to": update["to"], "reason": update["reason"],
                "source": update["source"]}),
            ))
        })
        .collect();
    let mut packages = Vec::new();
    for package in store.list()? {
        let on_disk = held_beside(&package.recipe, options).unwrap_or_default();
        let mut entry = serde_json::to_value(&package)?;
        entry["hidden"] = hidden_json(&store.hidden(&package));
        entry["state"] = State::Installed.as_str().into();
        entry["keep"] = levitate_recipe::state::keep(options.state_dir, &package.name)?.into();
        entry["on_disk"] = serde_json::to_value(on_disk)?;
        entry["update"] = marks
            .get(&package.name)
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        packages.push(entry);
    }
    Ok(serde_json::json!({
        "schema_version": levitate_recipe::catalog::SCHEMA_VERSION,
        "packages": packages,
        "profile": store.profile_path(),
    }))
}

/// The system commands a package's commands come before on PATH, for
/// `installed --json` and `list --json`: `[{"command", "hidden"}]`.
fn hidden_json(hidden: &[levitate_recipe::packages::Hidden]) -> serde_json::Value {
    hidden
        .iter()
        .map(|found| serde_json::json!({"command": found.command, "hidden": found.hidden}))
        .collect()
}

/// The destination a run of `recipe` with these options uses.
fn destination_of(recipe: &Path, options: &EngineOptions<'_>) -> Result<PathBuf> {
    match options.build_dir {
        Some(dir) => Ok(dir.to_owned()),
        None => levitate_recipe::default_destination(options.state_dir, recipe),
    }
}

/// What the recipe file `recipe` holds in Recipe's records beside an
/// installed program; None when the recipe cannot be read any more.
fn held_beside(
    recipe: &Path,
    options: &EngineOptions<'_>,
) -> Option<levitate_recipe::state::OnDisk> {
    if !recipe.is_file() {
        return None;
    }
    let destination = destination_of(recipe, options).ok()?;
    if !levitate_recipe::state::keeps_anything(options.state_dir, recipe, &destination) {
        return Some(Default::default());
    }
    let graph = levitate_recipe::needs::declarations(recipe, options.recipes_path).ok()?;
    levitate_recipe::state::on_disk(options.state_dir, &destination, &graph).ok()
}

/// Active package identity is recorded independently of mutable recipe sources.
fn installed_package(store: &PackageStore, requested: &Path) -> Result<Option<InstalledPackage>> {
    // A profile holds one package of a name, whichever source it came from.
    let name = requested
        .to_str()
        .filter(|_| requested.components().count() == 1)
        .map(|name| match name.split_once(':') {
            Some((source, name)) if levitate_recipe::catalog::is_source_name(source) => name,
            _ => name,
        });
    let canonical = requested.canonicalize().ok().or_else(|| {
        (requested.components().count() > 1)
            .then(|| std::path::absolute(requested).ok())
            .flatten()
    });
    Ok(store.list()?.into_iter().find(|installed| {
        name.is_some_and(|name| {
            name == installed.name || name == format!("{}.rhai", installed.name)
        }) || canonical
            .as_ref()
            .is_some_and(|path| path == &installed.recipe)
    }))
}

/// Before anything is acquired: compare the C library and the systems the
/// recipe (and its runtime dependencies) declare with this system's. A
/// mismatch ends the command with the facts and the flag that installs anyway,
/// which [`failure_json`] gives as JSON; with that flag (`--any-libc`,
/// `--any-system`) it is one note line.
fn check_libc(
    recipe: &Path,
    search: &Path,
    verb: &str,
    requested: &Path,
    (any_libc, any_system): (bool, bool),
) -> Result<()> {
    use levitate_recipe::clibrary::Kind;
    let host = levitate_recipe::clibrary::detect();
    let requested = requested.to_string_lossy();
    let command = levitate_recipe::clibrary::command_for(
        &std::env::var(SYSTEM_PREFIX_ENV).unwrap_or_default(),
        verb,
        &requested,
    );
    let verdict = levitate_recipe::clibrary::check(recipe, Some(search), &host, &command)?;
    for note in &verdict.notes {
        eprintln!("{note}");
    }
    let (allowed, refused): (Vec<_>, Vec<_>) =
        verdict.mismatches.into_iter().partition(|m| match m.kind {
            Kind::Libc => any_libc,
            Kind::System => any_system,
        });
    for mismatch in &allowed {
        eprintln!("{}", mismatch.note());
    }
    if let Some(mismatch) = refused.into_iter().next() {
        return Err(mismatch.into());
    }
    Ok(())
}

/// The JSON record of a C library or system mismatch, or of a recipe that
/// `--approve` does not allow (recipe-format, section 8.6), when `error`
/// is one: `{"failure":{"kind":...}}`.
fn failure_json(error: &anyhow::Error) -> Option<serde_json::Value> {
    if let Some(refused) = error.downcast_ref::<levitate_recipe::approval::Refused>() {
        return Some(refused.json());
    }
    error
        .downcast_ref::<levitate_recipe::clibrary::Mismatch>()
        .map(|mismatch| mismatch.json())
}

/// Before anything starts: with `--approve`, every recipe a run of
/// `recipes` would run, with `dependencies` also those they need, is one that
/// was named. A recipe that cannot be read here fails by itself. The run
/// checks again what it then runs (`levitate_recipe::approval`).
fn require_approved<'p>(
    options: &EngineOptions<'_>,
    recipes: impl IntoIterator<Item = &'p Path>,
    dependencies: bool,
) -> Result<()> {
    let Some(approved) = &options.approved else {
        return Ok(());
    };
    let mut all = Vec::new();
    for recipe in recipes {
        if dependencies {
            all.extend(
                levitate_recipe::needs::declarations(recipe, options.recipes_path)
                    .unwrap_or_default(),
            );
        } else {
            all.extend(levitate_recipe::needs::declaration(
                recipe,
                options.recipes_path,
            ));
        }
    }
    Ok(approved.check(&all)?)
}

/// Print the record of a refusal of [`require_approved`] for a command that
/// otherwise answers only when it succeeded.
fn answer_refusal(
    operation: &str,
    checked: Result<()>,
    json_output: Option<&Path>,
    json: bool,
) -> Result<()> {
    checked.inspect_err(|error| {
        if (json || json_output.is_some())
            && let Some(mut value) = failure_json(error)
        {
            value["schema_version"] = levitate_recipe::catalog::SCHEMA_VERSION.into();
            value["operation"] = operation.into();
            // Nobody reads the answer: the error itself still ends it.
            let _ = emit_result(&value, json_output, json, "Nothing was started");
        }
    })
}

/// Set by a system change for the producer it starts: the options that go
/// before the command in the line a refusal suggests (`--system --root /mnt`).
pub(crate) const SYSTEM_PREFIX_ENV: &str = "RECIPE_SYSTEM_COMMAND_PREFIX";
/// Set by a system change for the recipe it starts: the file that run writes
/// its last event to, which says how it ended and which step failed.
pub(crate) const SYSTEM_OUTCOME_ENV: &str = "RECIPE_SYSTEM_OUTCOME";

/// Activate the published package of `result` in `store`, recording the
/// state key `key` in its receipt. Whatever happens, the publication does
/// not stay: on success its files are in the store, and on failure the kept
/// result publishes it again on the next install.
fn activate_package(
    store: &PackageStore,
    recipe: &Path,
    search: &Path,
    key: &str,
    result: &mut serde_json::Value,
    updating: Option<&str>,
    events: bool,
) -> Result<()> {
    let activated = activate_published(store, recipe, search, key, result, updating, events);
    if activated.is_err()
        && let Some(output) = result["outputs"]["package"].as_str()
        && let Some(publication) = Path::new(output).parent()
        && publication
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "exports")
    {
        levitate_recipe::fsx::make_removable(publication);
        if let Err(error) = std::fs::remove_dir_all(publication) {
            eprintln!(
                "recipe: warning: cannot delete the publication {}: {error}",
                publication.display()
            );
        }
    }
    activated
}

fn activate_published(
    store: &PackageStore,
    recipe: &Path,
    search: &Path,
    key: &str,
    result: &mut serde_json::Value,
    updating: Option<&str>,
    events: bool,
) -> Result<()> {
    let output = result
        .get("outputs")
        .and_then(|outputs| outputs.get("package"));
    if output.is_none() && updating.is_none() {
        return Ok(());
    }
    let output = output
        .and_then(|value| value.as_str())
        .context("user-managed recipe must publish a directory output named package")?
        .to_owned();
    let name = result
        .get("name")
        .and_then(|value| value.as_str())
        .context("a package output's result names the recipe")?;
    let version = result
        .get("version")
        .and_then(|value| value.as_str())
        .context("a package output needs PACKAGE.version")?;
    if let Some(expected) = updating {
        anyhow::ensure!(
            name == expected,
            "update recipe names {name}, expected {expected}"
        );
    }
    // What was carried was told this folder; it must be where it lands.
    if let Some(prefix) = result.get("prefix").and_then(|value| value.as_str()) {
        let expected = store.package_prefix(name)?;
        anyhow::ensure!(
            Path::new(prefix) == expected,
            "the package was built for {prefix} but would be activated at {}",
            expected.display()
        );
    }
    // What the recipe may use is kept with the package, so that a later
    // recipe can be compared with it ('recipe updates').
    let declaration = levitate_recipe::needs::declaration(recipe, Some(search))?;
    let agents = match &declaration.declared.about {
        Some(about) => levitate_recipe::packages::declared_agents(about)?,
        None => Vec::new(),
    };
    let needs = Some(declaration.needs);
    let installed = store.install(
        name,
        version,
        recipe,
        needs.as_ref(),
        Some(key),
        &agents,
        Path::new(&output),
        updating.is_some(),
    )?;
    // The store moved the package's files out of the publication: what is
    // left of it (its directories) goes, and the output is where the package
    // now lives.
    let publication = Path::new(&output);
    levitate_recipe::fsx::make_removable(publication);
    if let Err(error) = std::fs::remove_dir_all(publication) {
        eprintln!(
            "recipe: warning: cannot delete the publication {}: {error}",
            publication.display()
        );
    }
    if let Some(parent) = publication.parent() {
        let _ = std::fs::remove_dir(parent);
    }
    result["outputs"]["package"] = store
        .package_prefix(&installed.name)?
        .to_string_lossy()
        .into_owned()
        .into();
    let profile = store.profile_path();
    // A command of the package that comes before a system one on PATH is
    // told once, now (nothing is refused for it).
    let hidden = store.hidden(&installed);
    for found in &hidden {
        if events {
            eprintln!("{}", found.event());
        } else {
            eprintln!("{}", found.notice("recipe remove"));
        }
    }
    // The same for a file that has no effect in a profile.
    let not_connected = store.not_connected(&installed);
    for found in &not_connected {
        if events {
            eprintln!("{}", found.event());
        } else {
            eprintln!("{}", found.notice());
        }
    }
    result["activation"] = serde_json::json!({"name": installed.name, "version": installed.version,
        "profile": profile, "bin": profile.join("bin"), "hidden": hidden,
        "not_connected": not_connected});
    let bin = profile.join("bin");
    if !std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|p| p == bin))
    {
        eprintln!(
            "Recipe packages are active in {}. Add this directory to PATH to use them by name.",
            bin.display()
        );
    }
    Ok(())
}

fn emit_result(
    value: &serde_json::Value,
    path: Option<&Path>,
    json: bool,
    summary: &str,
) -> Result<()> {
    if let Some(path) = path {
        std::fs::write(path, serde_json::to_string(value)?)
            .with_context(|| format!("Failed to write JSON to {}", path.display()))?;
        if !json {
            println!("{summary}. Full result saved to {}.", path.display());
        }
    } else if json {
        writeln!(std::io::stdout(), "{}", serde_json::to_string(value)?)?;
    } else {
        println!("{summary}");
        print_summary(value);
        println!("\nUse --json for the full result, or --json-output <FILE> to save it.");
    }
    Ok(())
}

/// Terminal summaries expose the useful result; the full context and contract
/// remain available as JSON, including the historical output to pipes.
fn print_summary(value: &serde_json::Value) {
    if let Some(authority) = value.get("authority") {
        print_summary(authority);
        return;
    }
    for (field, label) in [
        ("name", "Package"),
        ("version", "Version"),
        ("recipe", "Recipe"),
        ("operation", "Operation"),
        ("phase", "Observation"),
        ("limitation", "Limitation"),
    ] {
        if let Some(text) = value.get(field).and_then(|v| v.as_str()) {
            println!("  {label}: {text}");
        }
    }
    for (field, label) in [
        ("activation", "Active package"),
        ("packages", "Installed packages"),
        ("profile", "Profile"),
        ("outputs", "Outputs"),
        ("effective", "Resource limits"),
        ("changes", "Changes"),
        ("decisions", "Recorded decisions"),
    ] {
        if let Some(details) = value.get(field) {
            println!("\n{label}:");
            print_details(details, 2);
        }
    }
    if let Some(needs) = value.get("needs") {
        for (field, label) in [
            ("inputs", "Inputs"),
            ("outputs", "Declared outputs"),
            ("network", "Declared network endpoints"),
        ] {
            if let Some(details) = needs.get(field) {
                println!("\n{label}:");
                print_details(details, 2);
            }
        }
    }
    if let Some(dependencies) = value.get("dependencies").and_then(|v| v.as_array()) {
        println!("\nDependencies: {}", dependencies.len());
        for dependency in dependencies {
            if let Some(recipe) = dependency
                .pointer("/declaration/recipe")
                .and_then(|v| v.as_str())
            {
                println!("  {recipe}");
            }
        }
    }
    if let Some(changed) = value.get("authority_changed").and_then(|v| v.as_bool()) {
        println!(
            "\nPermissions or limits changed: {}",
            if changed { "yes" } else { "no" }
        );
    }
    if let Some(text) = value.get("ginux").and_then(|v| v.as_str()) {
        println!("\n{text}");
    }
    if let Some(text) = value.get("recipe_rule").and_then(|v| v.as_str()) {
        println!("Recipe rule: {text}");
    }
}

fn print_details(value: &serde_json::Value, indent: usize) {
    match value {
        serde_json::Value::Object(fields) if !fields.is_empty() => {
            for (key, value) in fields {
                let label = match key.as_str() {
                    "memory_mib" => "Memory limit (MiB)".to_owned(),
                    "network" => "Network endpoints".to_owned(),
                    "network_max_bytes" => "Network transfer budget".to_owned(),
                    "storage_max_bytes" => "Storage byte limit".to_owned(),
                    "storage_max_objects" => "Storage object limit".to_owned(),
                    "timeout_secs" => "Time limit (seconds)".to_owned(),
                    _ => key.replace('_', " "),
                };
                if value.is_object() || value.is_array() {
                    println!("{:indent$}{label}:", "");
                    print_details(value, indent + 2);
                } else {
                    print!("{:indent$}{label}: ", "");
                    if key.ends_with("_bytes") && value.is_u64() {
                        let bytes = value.as_u64().unwrap();
                        let gib = bytes as f64 / (1024.0 * 1024.0 * 1024.0);
                        if gib >= 1.0 {
                            println!("{gib:.1} GiB ({bytes} bytes)");
                        } else {
                            println!("{bytes} bytes");
                        }
                    } else {
                        print_details(value, 0);
                    }
                }
            }
        }
        serde_json::Value::Array(items) if !items.is_empty() => {
            for item in items {
                print_details(item, indent);
            }
        }
        serde_json::Value::String(text) => println!("{:indent$}{text}", ""),
        serde_json::Value::Null => println!("{:indent$}not set", ""),
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
            println!("{:indent$}none", "")
        }
        other => println!("{:indent$}{other}", ""),
    }
}

/// How a command answers.
struct Answer<'a> {
    json: bool,
    json_output: Option<&'a Path>,
    machine_events: bool,
}

/// An install, update or removal of each recipe in `prepared` on its own: one
/// failure neither undoes nor stops the others. Each is the name asked for and
/// what it turned out to be; `path` is the recipe file of that (none for a
/// removal, which runs no recipe), and `run` makes the change, returning its
/// finished result and whether anything changed.
/// `single`: one recipe was asked for, so its run's result is the answer and
/// its failure the command's.
///
/// Only a recipe that `--approve` does not allow stops all of them:
/// that is known before the first begins, and nothing is started.
fn run_each<T>(
    operation: &'static str,
    single: bool,
    prepared: Vec<(String, Result<T>)>,
    path: impl Fn(&T) -> Option<&Path>,
    run: impl Fn(T) -> Result<(serde_json::Value, bool)>,
    options: &EngineOptions<'_>,
    answer: &Answer<'_>,
) -> Result<()> {
    let install = operation == "install";
    let remove = operation == "remove";
    // The answer is JSON whenever the caller asked for it, piped standard
    // output, or named a file for it; only a terminal with none of those gets
    // the human lines.
    let reads_json = answer.json || answer.json_output.is_some();
    let mut outcomes = Outcomes::new(operation, single);
    let found = prepared
        .iter()
        .filter_map(|(_, target)| target.as_ref().ok().and_then(&path));
    if let Err(refused) = require_approved(options, found, true) {
        for (named, target) in prepared {
            let why = target
                .err()
                .unwrap_or_else(|| anyhow::anyhow!("{refused:#}"));
            outcomes.failed(&named, why);
        }
        if reads_json {
            let mut value = failure_json(&refused).unwrap_or_default();
            outcomes.fill(&mut value);
            let _ = emit_result(
                &value,
                answer.json_output,
                answer.json,
                "Nothing was started",
            );
        }
        return Err(refused);
    }
    if answer.machine_events && !single {
        let plan: Vec<serde_json::Value> = prepared
            .iter()
            .map(|(named, target)| {
                let steps = target
                    .as_ref()
                    .ok()
                    .and_then(&path)
                    .and_then(|path| {
                        let folder = path.parent().unwrap_or(Path::new("/"));
                        levitate_recipe::needs::declaration(path, Some(folder)).ok()
                    })
                    .map(|declaration| declaration.declared.steps())
                    .unwrap_or_default();
                serde_json::json!({"name": named, "steps": steps})
            })
            .collect();
        eprintln!("{}", serde_json::json!({"event": "plan", "recipes": plan}));
    }
    // One recipe's answer is its finished run; `outcomes` is in both.
    let mut value = serde_json::json!({});
    let mut lines = Vec::new();
    for (named, target) in prepared {
        if bin_support::signal() != 0 {
            outcomes.not_begun(&named);
            continue;
        }
        match target.and_then(&run) {
            Ok((result, changed)) => {
                let package = result["name"].as_str().unwrap_or(&named).to_owned();
                let version = result["version"].as_str();
                let shown = version.unwrap_or("?");
                lines.push(match (install, changed) {
                    _ if remove && changed => format!("{package} {shown} removed"),
                    _ if remove => format!("{package} was not installed; its material was deleted"),
                    (true, true) => format!("{package} {shown} installed"),
                    (true, false) => format!("{package} {shown} was installed already"),
                    (false, true) => format!("{package} updated to {shown}"),
                    (false, false) => format!("{package} {shown} is current"),
                });
                outcomes.done(&named, &package, changed, version);
                if answer.machine_events && !single {
                    recipe_ended(&named, Ok(()));
                }
                if single {
                    value = result;
                }
            }
            Err(error) => {
                if single && let Some(failure) = failure_json(&error) {
                    value = failure;
                }
                // An install of one recipe says how it failed in its last
                // event alone.
                if answer.machine_events && !(install && single) {
                    failed_step(
                        &named,
                        bin_support::failed_step(&error).unwrap_or(if remove {
                            "remove"
                        } else {
                            "install"
                        }),
                        &error,
                    );
                    if !single {
                        recipe_ended(&named, Err(&error));
                    }
                }
                outcomes.failed(&named, error);
            }
        }
    }
    lines.extend(outcomes.failures());
    let changed = outcomes.changed();
    let ok = outcomes.all_ok();
    outcomes.fill(&mut value);
    if reads_json || (single && ok) {
        let summary = match (install, ok, changed) {
            (_, false, _) if remove => "Not everything was removed".to_owned(),
            (_, true, changed) if remove => format!("Removed {changed} package(s)"),
            (true, false, _) => "Not everything was installed".to_owned(),
            (false, false, _) => "Not everything was updated".to_owned(),
            (true, true, 0) if single => "Already installed".to_owned(),
            (false, true, 0) if single => "Package is current".to_owned(),
            (true, true, _) if single => "Installation completed".to_owned(),
            (false, true, _) if single => "Package updated".to_owned(),
            (true, true, 0) => "Every package asked for is installed already".to_owned(),
            (false, true, 0) => "Every package asked for is current".to_owned(),
            (true, true, changed) => format!("Installed {changed} package(s)"),
            (false, true, changed) => format!("Updated {changed} package(s)"),
        };
        let told = emit_result(&value, answer.json_output, answer.json, &summary);
        // Nobody reads the answer of a failure: the error itself still ends it.
        if ok {
            told?;
        }
    } else if !single {
        for line in &lines {
            println!("{line}");
        }
        let done = match operation {
            "install" => "Installed",
            "remove" => "Removed",
            _ => "Updated",
        };
        println!("{done} {changed} package(s)");
    }
    outcomes.result()
}

/// The store and this command's options, for one install of one recipe into
/// the person's own store, or of one producer (`activate` false).
struct InstallEnv<'a> {
    store: &'a PackageStore,
    options: &'a EngineOptions<'a>,
    recipes_path: &'a Path,
    json: bool,
    machine_events: bool,
    activate: bool,
    any: (bool, bool),
    /// `--keep`, `--no-keep`, or the option remembered for the package.
    keep: Option<bool>,
}

/// Install the recipe at `recipe_path`, named `requested` on the command
/// line. Returns the finished result, and whether anything changed.
fn install_from(
    env: &InstallEnv<'_>,
    requested: &Path,
    recipe_path: &Path,
) -> Result<(serde_json::Value, bool)> {
    let io_start = levitate_recipe::system::process_io();
    check_libc(recipe_path, env.recipes_path, "install", requested, env.any)?;
    // The keep option, remembered per program (section 6.4).
    let declaration = levitate_recipe::needs::declaration(recipe_path, Some(env.recipes_path))?;
    let name = declaration.name().to_owned();
    // Only a `package` output is put in place for one account.
    let outputs = &declaration.needs.outputs;
    if env.activate {
        anyhow::ensure!(
            !(outputs.len() == 1 && outputs.contains_key("system")),
            "{name} is made for the whole system and puts no program in place for this account. Install it with `sudo recipe --system install {name}`; `--no-activate` only builds its outputs. Nothing was started."
        );
        anyhow::ensure!(
            !(outputs.len() == 1 && outputs.contains_key("tools")),
            "{name} is a tool other recipes build with and puts no program in place for this account; `--no-activate` only builds it. Nothing was started."
        );
    }
    let keep = remember_keep(env.options.state_dir, &name, env.keep)?;
    if env.activate
        && let Some(result) = installed_already(
            env.store,
            recipe_path,
            env.recipes_path,
            env.machine_events,
            keep,
            env.options,
        )?
    {
        return Ok((result, false));
    }
    let engine = create_engine(recipe_path, env.options)?.with_keep(keep);
    // Activation runs inside the install, after the outputs are published and
    // before the material is deleted.
    let key = state_key(recipe_path, env.options)?;
    let activate = |result: &mut serde_json::Value| {
        activate_package(
            env.store,
            recipe_path,
            env.recipes_path,
            &key,
            result,
            None,
            env.json || env.machine_events,
        )
    };
    let mut result = engine.install_activating(
        recipe_path,
        env.activate
            .then_some(&activate as &levitate_recipe::Activate<'_>),
    )?;
    result["producer_io"] = levitate_recipe::system::io_delta(&io_start);
    // Installed: the package is active, or a producer's outputs are published.
    let freed = result["freed_bytes"].as_u64().unwrap_or(0);
    finish_run(&mut result, State::Installed, freed, keep);
    if env.activate {
        connect_agents();
    }
    Ok((result, true))
}

/// Without systemd (AcornOS) nothing watches for a new AI program: have recmcp,
/// where the system has it, connect this account's now, so that it is connected
/// in the same terminal. recmcp works on one account and not as root. It goes
/// on by itself, because it tries a failed command again for some minutes; the
/// install neither waits for it nor depends on it.
fn connect_agents() {
    let recmcp = Path::new("/usr/bin/recmcp");
    if unsafe { libc::geteuid() } == 0
        || Path::new("/run/systemd/system").is_dir()
        || !recmcp.exists()
    {
        return;
    }
    let _ = std::process::Command::new(recmcp)
        .args(["connect", "--quiet"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// The store, the catalog and this command's options, for one update of one
/// package of the person's own store.
struct UpdateEnv<'a> {
    store: &'a PackageStore,
    lookup: &'a Lookup<'a>,
    sources: &'a Sources,
    options: &'a EngineOptions<'a>,
    recipes_path: &'a Path,
    /// Whether the activation tells what it hides on PATH (--json, events).
    events: bool,
    explicit_collection: bool,
    any: (bool, bool),
    /// `--keep`, `--no-keep`, or the option remembered for the package.
    keep: Option<bool>,
}

/// The installed package an update is about, and the recipe file that
/// updates it: the catalog's, or the one it was installed from.
fn update_target(env: &UpdateEnv<'_>, recipe: &Path) -> Result<(InstalledPackage, PathBuf)> {
    let installed = installed_package(env.store, recipe)?
        .with_context(|| format!("package {} is not installed", recipe.display()))?;
    // A package fetched from a remote source is updated from that source,
    // unless the command names another.
    let named = match &installed.source {
        Some(source)
            if !env.explicit_collection && recipe.as_os_str() == installed.name.as_str() =>
        {
            PathBuf::from(format!("{source}:{}", installed.name))
        }
        _ => recipe.to_path_buf(),
    };
    let recipe_path = resolve_recipe_path(&named, env.lookup).or_else(|error| {
        if env.explicit_collection {
            return Err(error);
        }
        // Its source no longer has it: any other that does, as for a package
        // that came from none.
        let dropped = named != recipe
            && installed.source.as_ref().is_some_and(|source| {
                env.sources
                    .get(source)
                    .map_or(true, |source| env.sources.dropped(&source, &installed.name))
            });
        if dropped && let Ok(path) = resolve_recipe_path(recipe, env.lookup) {
            return Ok(path);
        }
        // Its source still lists it: the newer recipe could not be fetched,
        // which says nothing of whether the program is current.
        let listed = installed.source.as_ref().is_some_and(|source| {
            env.sources.get(source).is_ok_and(|source| {
                matches!(source.kind, sources::Kind::Remote { .. })
                    && !env.sources.dropped(&source, &installed.name)
            })
        });
        if listed {
            return Err(error);
        }
        resolve_recipe_path(&installed.recipe, env.lookup)
    })?;
    if !env.explicit_collection
        && recipe.as_os_str() == installed.name.as_str()
        && let Some(source) = env.sources.source_of(&recipe_path)
        && env.store.source_name(&installed).as_ref() != Some(&source)
    {
        let declared = levitate_recipe::needs::declaration(&recipe_path, recipe_path.parent())?;
        let version = declared.version().unwrap_or_default();
        sources::not_older(&installed.name, &installed.version, &source, version)?;
    }
    Ok((installed, recipe_path))
}

/// Update `installed` from the recipe at `recipe_path`. Returns the finished
/// result, and whether anything changed; the caller prints it.
fn update_from(
    env: &UpdateEnv<'_>,
    installed: InstalledPackage,
    recipe_path: &Path,
) -> Result<(serde_json::Value, bool)> {
    // The keep option, as for install.
    let keep = remember_keep(env.options.state_dir, &installed.name, env.keep)?;
    // The receipt's path has its links resolved.
    if installed.source.is_some()
        && std::fs::canonicalize(recipe_path).is_ok_and(|path| path == installed.recipe)
    {
        let freed = if keep {
            0
        } else {
            clean_installed(recipe_path, env.recipes_path, env.options).0
        };
        let mut result = serde_json::json!({"name": installed.name, "version": installed.version,
            "operation": "update", "profile": env.store.profile_path(),
            "steps": [], "outputs": {}, "dependencies": []});
        finish_run(&mut result, State::Installed, freed, keep);
        return Ok((result, false));
    }
    check_libc(
        recipe_path,
        env.recipes_path,
        "update",
        &PathBuf::from(&installed.name),
        env.any,
    )?;
    let engine = create_engine(recipe_path, env.options)?.with_keep(keep);
    let key = state_key(recipe_path, env.options)?;
    let activate = |result: &mut serde_json::Value| {
        activate_package(
            env.store,
            recipe_path,
            env.recipes_path,
            &key,
            result,
            Some(&installed.name),
            env.events,
        )
    };
    let mut result = engine.install_activating(recipe_path, Some(&activate))?;
    result["operation"] = "update".into();
    if let Some(source) = &installed.source {
        env.sources
            .forget(source, &installed.name, Some(recipe_path));
    }
    let freed = result["freed_bytes"].as_u64().unwrap_or(0);
    finish_run(&mut result, State::Installed, freed, keep);
    connect_agents();
    Ok((result, true))
}

/// The store, the catalog and this command's options, for one removal from the
/// person's own store.
struct RemoveEnv<'a> {
    store: &'a PackageStore,
    lookup: &'a Lookup<'a>,
    sources: &'a Sources,
    options: &'a EngineOptions<'a>,
    recipes_path: &'a Path,
    activate: bool,
    /// The downloads and build material stay.
    keep: bool,
}

/// Remove the program `recipe` names. Returns the finished result, and whether
/// it was installed; of a program that was not, only its material goes.
fn remove_from(env: &RemoveEnv<'_>, recipe: &Path) -> Result<(serde_json::Value, bool)> {
    // The installed files go by the receipt; no recipe code runs.
    let removed = match env
        .activate
        .then(|| installed_package(env.store, recipe))
        .transpose()?
        .flatten()
    {
        Some(installed) => Some(env.store.remove(&installed.name)?),
        None => None,
    };
    // The recipe the program was installed from names its material;
    // a program that is not installed is looked up by name.
    let recipe_path = match &removed {
        Some(removed) if removed.recipe.is_file() => Some(removed.recipe.clone()),
        Some(_) => resolve_recipe_path(recipe, env.lookup).ok(),
        None => Some(resolve_recipe_path(recipe, env.lookup)?),
    };
    let mut freed = removed
        .as_ref()
        .and_then(|removed| removed.size_bytes)
        .unwrap_or(0);
    let mut held = false;
    // Once the program is gone, a failure of what follows is told and does
    // not fail the removal (`recipe cleanup` deletes the rest later).
    let kept_for_now = |error: anyhow::Error| {
        if removed.is_none() {
            return Err(error);
        }
        eprintln!("recipe: warning: its material is kept for now: {error:#}");
        Ok(())
    };
    if let Some(recipe_path) = &recipe_path {
        let cleaned = (|| -> Result<()> {
            let engine = create_engine(recipe_path, env.options)?;
            let graph = levitate_recipe::needs::declarations(recipe_path, Some(env.recipes_path))?;
            if env.keep {
                let on_disk = levitate_recipe::state::on_disk(
                    env.options.state_dir,
                    engine.destination(),
                    &graph,
                )?;
                held = on_disk.downloads + on_disk.build > 0;
            } else {
                let material = levitate_recipe::state::cleanup(
                    env.options.state_dir,
                    engine.destination(),
                    &graph,
                    levitate_recipe::state::Material::All,
                )?;
                held = material > 0;
                freed += material;
            }
            Ok(())
        })();
        if let Err(error) = cleaned {
            kept_for_now(error)?;
        }
    }
    // `recipe remove NAME` forgets the keep option.
    let forget = removed
        .as_ref()
        .map(|removed| removed.name.clone())
        .or_else(|| {
            recipe_path.as_ref().and_then(|path| {
                levitate_recipe::needs::declaration(path, Some(env.recipes_path))
                    .ok()
                    .map(|declaration| declaration.name().to_owned())
            })
        });
    if let Some(name) = forget
        && let Err(error) = levitate_recipe::state::set_keep(env.options.state_dir, &name, false)
    {
        kept_for_now(error)?;
    }
    anyhow::ensure!(
        removed.is_some() || held,
        "{} is not installed in this profile, and Recipe keeps no downloads or build material of it",
        recipe.display()
    );
    let declared = recipe_path
        .as_ref()
        .and_then(|path| levitate_recipe::needs::declaration(path, Some(env.recipes_path)).ok());
    let name = removed
        .as_ref()
        .map(|removed| removed.name.clone())
        .or_else(|| declared.as_ref().map(|d| d.name().to_owned()));
    let version = removed
        .as_ref()
        .map(|removed| removed.version.clone())
        .or_else(|| {
            declared
                .as_ref()
                .and_then(|d| d.version().map(str::to_owned))
        });
    let state = match (&recipe_path, env.keep) {
        (Some(recipe_path), true) => {
            let recorded = create_engine(recipe_path, env.options)
                .and_then(|engine| recorded_state(recipe_path, &engine, env.options));
            match recorded {
                Ok(recorded) => recorded.state,
                Err(error) => {
                    kept_for_now(error)?;
                    State::None
                }
            }
        }
        _ => State::None,
    };
    let mut result = serde_json::json!({"operation": "remove", "name": name,
        "version": version, "steps": [], "outputs": {}, "dependencies": [],
        "profile": env.store.profile_path()});
    finish_run(&mut result, state, freed, env.keep);
    // Last: the fetched recipe is read above, and names the kept material.
    if let Some(removed) = &removed
        && let Some(source) = &removed.source
    {
        env.sources.forget(source, &removed.name, None);
    }
    Ok((result, removed.is_some()))
}

/// Configure one executable operation through mandatory Ginux. Metadata and
/// hashing commands do not evaluate recipe code and need no execution domain.
struct EngineOptions<'a> {
    build_dir: Option<&'a Path>,
    state_dir: Option<&'a Path>,
    execution: levitate_recipe::ExecutionOptions,
    recipes_path: Option<&'a Path>,
    defines: &'a [String],
    inputs: &'a [String],
    /// `--effects-root`: the system root whose effects recipe runs.
    effects_root: Option<&'a Path>,
    no_persist_state: bool,
    /// The store a package output will be activated in; None with
    /// --no-activate. It decides PREFIX.
    activate_into: Option<&'a PackageStore>,
    /// `--approve`: the recipes that may run; None for every one.
    approved: Option<Approved>,
}

fn create_engine(recipe: &Path, options: &EngineOptions<'_>) -> Result<RecipeEngine> {
    let EngineOptions {
        build_dir,
        state_dir,
        execution,
        recipes_path,
        defines,
        inputs,
        effects_root,
        no_persist_state,
        activate_into,
        approved,
    } = options;
    let mut execution = execution.clone();
    execution.package_prefix = package_prefix(*activate_into, recipe, *recipes_path)?;
    execution.validate()?;
    let engine = match build_dir {
        Some(dir) => {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("Failed to create build directory: {}", dir.display()))?;
            RecipeEngine::new(dir.to_path_buf())
        }
        None if *no_persist_state => RecipeEngine::with_temporary_destination()?,
        None => RecipeEngine::new(levitate_recipe::default_destination(*state_dir, recipe)?),
    };
    // Ginux (the ginux CLI) is resolved when a recipe of the run needs it;
    // a run entirely on the host needs none.
    let mut engine = engine
        .with_state_persistence(!*no_persist_state)
        .with_state_dir(state_dir.map(Path::to_owned))
        .with_execution_options(execution)
        .with_approved(approved.clone());

    if let Some(rp) = recipes_path {
        engine = engine.with_recipes_path(rp.to_path_buf());
    }

    for (key, value) in parse_defines(defines)? {
        engine.add_define(key, value);
    }

    for (name, path) in parse_inputs(inputs)? {
        engine.add_input(name, path);
    }
    if let Some(root) = effects_root {
        engine.add_system_root(std::path::absolute(root)?);
    }

    Ok(engine)
}

/// `PREFIX` for a recipe whose package output will be activated in `store`:
/// the folder the package will live in, named by the recipe's file name
/// (docs/recipe-format.md, section 2.3).
fn package_prefix(
    store: Option<&PackageStore>,
    recipe: &Path,
    search: Option<&Path>,
) -> Result<Option<String>> {
    let Some(store) = store else {
        return Ok(None);
    };
    let declaration = levitate_recipe::needs::declaration(recipe, search)?;
    let Ok(prefix) = store.package_prefix(declaration.name()) else {
        return Ok(None); // activation refuses the name with its own message
    };
    let prefix = prefix
        .to_str()
        .with_context(|| format!("package folder {} is not UTF-8", prefix.display()))?;
    Ok(Some(prefix.to_owned()))
}

pub(super) fn resolve_recipe_path(recipe: &Path, lookup: &Lookup) -> Result<PathBuf> {
    if recipe.is_absolute() {
        if recipe.is_file() {
            return Ok(recipe.to_path_buf());
        }
        anyhow::bail!("Recipe file not found: {}", recipe.display());
    }

    if recipe.is_file() {
        return Ok(recipe.to_path_buf());
    }

    let text = recipe.to_string_lossy();

    // SOURCE:NAME names one source's recipe, whatever the others hold.
    if let Some((source, name)) = text.split_once(':')
        && levitate_recipe::catalog::is_source_name(source)
        && levitate_recipe::catalog::is_file_name(name)
    {
        let folder = match source {
            sources::LOCAL => lookup.folders.first().cloned(),
            _ => {
                let all = lookup.sources.with_context(|| {
                    format!("an explicit --recipes-path or $RECIPE_PATH uses no sources, so {text} names nothing")
                })?;
                let from = all.get(source)?;
                match &from.kind {
                    sources::Kind::Folder { path } => Some(path.clone()),
                    sources::Kind::Release(release) => {
                        if lookup.system
                            && let Some((file, _)) = release.update(name)
                        {
                            return Ok(file);
                        }
                        Some(release.path.clone())
                    }
                    sources::Kind::Remote { .. } => {
                        if let Some(path) = release_instead(all, &from, name, lookup)? {
                            return Ok(path);
                        }
                        return fetch_recipe(all, &from, name, lookup);
                    }
                }
            }
        };
        let file = folder
            .with_context(|| format!("there is no {source} folder in this run"))?
            .join(format!("{name}.rhai"));
        anyhow::ensure!(
            file.is_file(),
            "{source} has no recipe named {name} ({} is missing)",
            file.display()
        );
        return Ok(file);
    }

    // A system change takes the release's recipe of a name it carries,
    // whatever any other source holds.
    let name = text.strip_suffix(".rhai").unwrap_or(&text);
    let release = lookup.sources.and_then(Sources::release);
    if lookup.system
        && let Some(path) = release.and_then(|release| release.carries(name))
    {
        return Ok(path);
    }

    for recipes_path in lookup.folders {
        let in_recipes = recipes_path.join(recipe);
        if in_recipes.is_file() {
            return Ok(in_recipes);
        }
        let with_ext = recipes_path.join(format!("{}.rhai", recipe.display()));
        if with_ext.is_file() {
            return Ok(with_ext);
        }
    }

    // A bare name the folders do not hold means the release's recipe, else
    // the one source that has it.
    if let Some(path) = release.and_then(|release| release.own(name)) {
        return Ok(path);
    }
    if let Some(all) = lookup.sources
        && levitate_recipe::catalog::is_file_name(name)
    {
        let mut found = all.find(name);
        if found.len() > 1 {
            anyhow::bail!(
                "{name} is in more than one source\nNext: name the one you mean: {}",
                found
                    .iter()
                    .map(|found| format!("{}:{name}", found.source))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        if let Some(found) = found.pop() {
            return match found.path {
                Some(path) => Ok(path),
                None => {
                    let from = all.get(&found.source)?;
                    if let Some(path) = release_instead(all, &from, name, lookup)? {
                        return Ok(path);
                    }
                    fetch_recipe(all, &from, name, lookup)
                }
            };
        }
    }

    anyhow::bail!(
        "Recipe not found: {}\nSearched in the current directory, the sources and: {}\nNext: run 'recipe list' to see the recipes in the added sources, or write the recipe yourself: put NAME.rhai in a folder and run 'recipe source add --path FOLDER', or pass its .rhai path directly.",
        recipe.display(),
        lookup
            .folders
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// For a system change on a root with a release source, before a remote
/// source's recipe is fetched: the release's recipe of the same name instead
/// (said on stderr), or a refusal for a system group the release does not
/// carry. None when the remote recipe is the one to fetch.
fn release_instead(
    all: &Sources,
    from: &sources::Source,
    name: &str,
    lookup: &Lookup,
) -> Result<Option<PathBuf>> {
    let Some(release) = all.release().filter(|_| lookup.system) else {
        return Ok(None);
    };
    if let Some(path) = release.carries(name) {
        eprintln!(
            "{name} comes with this system's release, {}: installing {}:{name}, not {}:{name}.",
            release.title,
            sources::RELEASE,
            from.name
        );
        return Ok(Some(path));
    }
    if let Some(entry) = all.published_entry(from, name)
        && let Some(reason) = sources::release_refusal(&entry, release)
    {
        anyhow::bail!("{reason} Nothing was installed from {}.", from.name);
    }
    Ok(None)
}

/// Fetch a remote source's recipe. For a system change on a root with a
/// release source, the fetched recipe file is held to
/// [`sources::release_refusal`] too: an index entry may say less than it does.
fn fetch_recipe(
    all: &Sources,
    from: &sources::Source,
    name: &str,
    lookup: &Lookup,
) -> Result<PathBuf> {
    let path = all.fetch(from, name, lookup.purpose)?;
    if let Some(release) = all.release().filter(|_| lookup.system) {
        let entry = levitate_recipe::catalog::entry(&path, path.parent())?;
        if let Some(reason) = sources::release_refusal(&entry, release) {
            anyhow::bail!("{reason} Nothing was installed from {}.", from.name);
        }
    }
    Ok(path)
}

/// The catalog entry `recipe update NAME` would run for an installed package,
/// read without fetching or running anything: its own source's, else the
/// recipe folders', else the one source that has it, else the recipe file it
/// was installed from. [`update_target`] chooses the same way.
fn update_candidate(
    store: &PackageStore,
    installed: &InstalledPackage,
    lookup: &Lookup,
    catalog: &sources::Catalog,
) -> Result<Option<serde_json::Value>> {
    if let Some(source) = &installed.source {
        if let Some(problem) = catalog.unread(source) {
            anyhow::bail!("{}", sources::unread_source(source, problem));
        }
        if let Some((entry, _)) = catalog.entry(source, &installed.name)? {
            return Ok(Some(entry));
        }
    }
    for folder in lookup.folders {
        let path = folder.join(format!("{}.rhai", installed.name));
        if path.is_file() {
            let mut entry = levitate_recipe::catalog::entry(&path, Some(folder))?;
            entry["source"] = sources::LOCAL.into();
            return Ok(Some(entry));
        }
    }
    if let [only] = catalog.holders(&installed.name).as_slice()
        && let Some((entry, _)) = catalog.entry(only, &installed.name)?
    {
        let version = entry["version"].as_str().unwrap_or_default();
        if store.source_name(installed).as_ref() != Some(only) {
            sources::not_older(&installed.name, &installed.version, only, version)?;
        }
        return Ok(Some(entry));
    }
    if installed.recipe.is_file() {
        return levitate_recipe::catalog::entry(&installed.recipe, installed.recipe.parent())
            .map(Some);
    }
    Ok(None)
}

/// Which installed packages `recipe update` would change. See `recipe updates --help`.
fn updates(store: &PackageStore, lookup: &Lookup) -> Result<serde_json::Value> {
    let catalog = sources::Catalog::read(lookup.sources);
    // A source's list matters when a program is looked for in the sources.
    let mut looked = false;
    let mut found = Vec::new();
    let mut problems = Vec::new();
    let release = lookup.sources.and_then(Sources::release);
    for installed in store.list()? {
        // A package the release carries is at the release's version by
        // definition: only a system change brings another.
        if release.is_some_and(|release| release.own(&installed.name).is_some()) {
            continue;
        }
        let candidate = update_candidate(store, &installed, lookup, &catalog);
        looked |= !matches!(&candidate, Ok(Some(entry)) if entry["source"] == sources::LOCAL);
        let entry = match candidate {
            Ok(Some(entry)) => entry,
            Ok(None) => {
                problems.push(serde_json::json!({"name": installed.name,
                    "problem": "no recipe for it is in the collection or the added sources any more — add the folder or source it came from to update it"}));
                continue;
            }
            Err(error) => {
                problems.push(
                    serde_json::json!({"name": installed.name, "problem": format!("{error:#}")}),
                );
                continue;
            }
        };
        let to = entry["version"].as_str().unwrap_or_default();
        // A source publishes the checksum of each recipe file; a folder does not.
        let published = entry["files"][0]["sha256"].as_str();
        let other_file = published.is_some() && published != installed.sha256.as_deref()
            || sources::other_beside(&entry, &installed.recipe, None);
        let reason = if !to.is_empty() && to != installed.version {
            "version"
        } else if other_file {
            "recipe"
        } else {
            continue;
        };
        let newer: Option<levitate_recipe::needs::Needs> =
            serde_json::from_value(entry["needs"].clone()).ok();
        let changes = match (&installed.needs, &newer) {
            (Some(before), Some(after)) => {
                serde_json::to_value(levitate_recipe::updates::changes(before, after))?
            }
            _ => serde_json::Value::Null,
        };
        let known = !changes.is_null();
        found.push(serde_json::json!({
            "name": installed.name,
            "source": entry["source"],
            "from": installed.version,
            "to": if to.is_empty() { installed.version.as_str() } else { to },
            "reason": reason,
            "changes": changes,
            "changes_known": known,
        }));
    }
    if looked {
        for (source, problem) in &catalog.missing {
            problems
                .push(serde_json::json!({"name": source, "source": source, "problem": problem}));
        }
    }
    Ok(serde_json::json!({
        "schema_version": levitate_recipe::catalog::SCHEMA_VERSION,
        "upstream_checked": false,
        "updates": found,
        "problems": problems,
    }))
}

/// `recipe updates --upstream` (docs/recipe-format.md, sections 2.9 and
/// 8.3): for each installed program, or each named recipe, ask upstream
/// which version is newest. This is the only place Recipe asks: GitHub itself
/// for `UPSTREAM`, the recipe's `latest()` on the host otherwise. A question
/// that fails is the row's `error`; nothing is changed or installed.
fn upstream_check(
    store: &PackageStore,
    lookup: &Lookup,
    options: &EngineOptions<'_>,
    names: &[String],
    explicit_collection: bool,
) -> Result<serde_json::Value> {
    let mut targets: Vec<(String, Option<InstalledPackage>)> = Vec::new();
    if names.is_empty() {
        for installed in store.list()? {
            targets.push((installed.name.clone(), Some(installed)));
        }
    } else {
        for name in names {
            let installed = installed_package(store, Path::new(name))?;
            targets.push((name.clone(), installed));
        }
    }
    let catalog = sources::Catalog::read(lookup.sources);
    let mut rows = Vec::new();
    for (name, installed) in targets {
        let row = |recipe_version: Option<&str>,
                   latest: Option<&str>,
                   how: Option<&str>,
                   error: Option<String>| {
            serde_json::json!({
                "name": name,
                "installed": installed.as_ref().map(|installed| installed.version.as_str()),
                "recipe_version": recipe_version,
                "latest": latest,
                "newer": match (latest, recipe_version) {
                    (Some(latest), Some(version)) => levitate_recipe::updates::is_newer(latest, version),
                    _ => false,
                },
                "how": how,
                "error": error,
            })
        };
        // The recipe file, resolved the way `recipe update` resolves it.
        let path_of = || -> Result<PathBuf> {
            match &installed {
                Some(installed) => {
                    let named = match &installed.source {
                        Some(source) if !explicit_collection => {
                            PathBuf::from(format!("{source}:{}", installed.name))
                        }
                        _ => PathBuf::from(&installed.name),
                    };
                    resolve_recipe_path(&named, lookup).or_else(|error| {
                        if explicit_collection {
                            Err(error)
                        } else {
                            resolve_recipe_path(&installed.recipe, lookup)
                        }
                    })
                }
                None => resolve_recipe_path(Path::new(&name), lookup),
            }
        };
        let found: Result<(serde_json::Value, Option<PathBuf>)> = match &installed {
            Some(installed) => {
                update_candidate(store, installed, lookup, &catalog).and_then(|entry| {
                    entry.map(|entry| (entry, None)).ok_or_else(|| {
                        anyhow::anyhow!(
                            "no recipe for it is in the collection or the added sources any more — add the folder or source it came from to update it"
                        )
                    })
                })
            }
            None => path_of().and_then(|path| {
                let entry = levitate_recipe::catalog::entry(&path, path.parent())?;
                Ok((entry, Some(path)))
            }),
        };
        let (entry, path) = match found {
            Ok(found) => found,
            Err(error) => {
                rows.push(row(None, None, None, Some(format!("{error:#}"))));
                continue;
            }
        };
        let version = entry["version"].as_str().unwrap_or_default().to_owned();
        let version = Some(version.as_str()).filter(|version| !version.is_empty());
        let upstream = &entry["upstream"];
        let asked: Result<(String, &str), String> = if let Some(repo) = upstream["github"].as_str()
        {
            levitate_recipe::updates::github_newest(repo, upstream["prefix"].as_str())
                .map(|latest| (latest, "github"))
        } else if upstream["latest"] == true {
            path.map(Ok)
                .unwrap_or_else(path_of)
                .and_then(|path| create_engine(&path, options)?.latest(&path))
                .map(|latest| (latest.trim().to_owned(), "latest()"))
                .map_err(|error| format!("{error:#}"))
        } else {
            Err("the recipe says nowhere where its newest version is".to_owned())
        };
        rows.push(match asked {
            Ok((latest, how)) => row(version, Some(&latest), Some(how), None),
            Err(error) => row(version, None, None, Some(error)),
        });
    }
    Ok(serde_json::Value::Array(rows))
}

fn print_updates(result: &serde_json::Value) {
    let found = result["updates"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if found.is_empty() {
        bin_support::info("Everything installed is at its recipe's version");
    }
    if result["upstream_checked"] == true {
        for row in result["upstream"].as_array().into_iter().flatten() {
            let name = row["name"].as_str().unwrap_or("?");
            if let Some(error) = row["error"].as_str() {
                println!("  {name}: upstream could not be asked: {error}");
            } else if row["newer"] == true {
                println!(
                    "  {name}: upstream has {}, this recipe installs {} — update the recipe (version and checksum), then 'recipe update {name}'",
                    row["latest"].as_str().unwrap_or("?"),
                    row["recipe_version"].as_str().unwrap_or("?"),
                );
            } else {
                println!(
                    "  {name}: nothing newer upstream ({})",
                    row["latest"].as_str().unwrap_or("?")
                );
            }
        }
    }
    for update in found {
        let (name, from, to) = (
            update["name"].as_str().unwrap_or("?"),
            update["from"].as_str().unwrap_or("?"),
            update["to"].as_str().unwrap_or("?"),
        );
        if update["reason"] == "recipe" {
            println!("  {name} {from}: its source publishes another recipe");
        } else {
            println!("  {name} {from} -> {to}");
        }
        match update["changes"].as_array() {
            None => println!(
                "      what the newer recipe may use was not compared: nothing was recorded at install"
            ),
            Some(changes) if changes.is_empty() => println!("      it may use the same as before"),
            Some(changes) => {
                for change in changes {
                    println!(
                        "      {}: {} -> {} ({})",
                        change["field"].as_str().unwrap_or("?"),
                        change["before"].as_str().unwrap_or("?"),
                        change["after"].as_str().unwrap_or("?"),
                        change["kind"].as_str().unwrap_or("?"),
                    );
                }
            }
        }
    }
    for problem in result["problems"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        bin_support::warning(&format!(
            "{}: {}",
            problem["name"].as_str().unwrap_or("?"),
            problem["problem"].as_str().unwrap_or_default()
        ));
    }
}

/// One history entry as a line for a terminal: when (UTC), what, which package.
pub(super) fn history_line(entry: &levitate_recipe::packages::HistoryEntry) -> String {
    let days = (entry.at / 86_400) as i64;
    let seconds = entry.at % 86_400;
    // Civil date from days since 1970 (proleptic Gregorian).
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    let mut line = format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}  {}",
        seconds / 3600,
        seconds % 3600 / 60,
        seconds % 60,
        entry.what
    );
    if let Some(package) = &entry.package {
        line.push(' ');
        line.push_str(package);
    }
    match (entry.from.as_deref(), entry.to.as_deref()) {
        (Some(from), Some(to)) if from != to => line.push_str(&format!(" {from} -> {to}")),
        (Some(version), Some(_)) | (Some(version), None) | (None, Some(version)) => {
            line.push(' ');
            line.push_str(version);
        }
        (None, None) => {}
    }
    if let Some(source) = &entry.source {
        line.push_str(&format!(" (from {source})"));
    }
    if let Some(root) = &entry.root {
        line.push_str(&format!(" in root {root}"));
    }
    line
}

fn problem_json(problem: &sources::Problem) -> serde_json::Value {
    serde_json::json!({ "path": problem.path, "problem": problem.problem })
}

fn list_recipes_value(
    lookup: &Lookup,
    store: &PackageStore,
    options: &EngineOptions<'_>,
) -> Result<serde_json::Value> {
    list_recipes_inner(lookup, store, options, true)?
        .ok_or_else(|| anyhow::anyhow!("list_recipes produced no JSON value"))
}

fn list_recipes(
    lookup: &Lookup,
    store: &PackageStore,
    options: &EngineOptions<'_>,
    json: bool,
) -> Result<()> {
    if let Some(result) = list_recipes_inner(lookup, store, options, json)? {
        writeln!(std::io::stdout(), "{}", serde_json::to_string(&result)?)?;
    }
    Ok(())
}

fn list_recipes_inner(
    lookup: &Lookup,
    store: &PackageStore,
    options: &EngineOptions<'_>,
    json: bool,
) -> Result<Option<serde_json::Value>> {
    use owo_colors::OwoColorize;

    let read = ReadOnce::default();
    // The recipe folder first, as before sources existed.
    let folder_name = |_: usize| sources::LOCAL;
    let mut names = std::collections::BTreeSet::new();
    let mut about = Vec::new();
    let mut recipes = Vec::new();
    let mut problems = Vec::new();
    let (found, unreadable) = match lookup.sources {
        Some(all) => all.all(),
        None => (Vec::new(), Vec::new()),
    };
    // The release source first: a front end that takes the first recipe of a
    // name finds the release's.
    let (release, others): (Vec<_>, Vec<_>) = found
        .into_iter()
        .partition(|source| matches!(source.kind, sources::Kind::Release(_)));
    if let Some(all) = lookup.sources {
        for source in &release {
            let listing = all.listing(source, &read);
            about.push(listing.about);
            recipes.extend(listing.recipes);
            problems.extend(listing.problems.iter().map(problem_json));
        }
    }
    for (index, recipes_path) in lookup.folders.iter().enumerate() {
        about.push(serde_json::json!({
            "name": folder_name(index),
            "kind": "folder",
            "title": null,
            "path": recipes_path,
            "checked": null,
            "problem": null,
        }));
        let mut paths: Vec<_> = enumerate_recipes(recipes_path).collect();
        paths.sort();
        let to_read: Vec<_> = paths
            .into_iter()
            .filter(|path| names.insert(path.file_name().unwrap().to_owned()))
            .collect();
        for (path, result) in to_read.iter().zip(levitate_recipe::catalog::read_entries(
            &to_read,
            Some(recipes_path),
            &read,
        )) {
            // For a front end: every recipe it could offer, read without
            // running anything. One unreadable recipe must not hide the others.
            match result {
                Ok(mut entry) => {
                    entry["source"] = folder_name(index).into();
                    recipes.push(entry);
                }
                Err(error) => problems.push(serde_json::json!({
                    "path": path,
                    "problem": format!("{error:#}"),
                })),
            }
        }
    }
    let remote: std::collections::BTreeSet<String> = others
        .iter()
        .filter(|source| matches!(source.kind, sources::Kind::Remote { .. }))
        .map(|source| source.name.clone())
        .collect();
    if let Some(all) = lookup.sources {
        problems.extend(unreadable.iter().map(problem_json));
        for source in &others {
            let listing = all.listing(source, &read);
            about.push(listing.about);
            recipes.extend(listing.recipes);
            problems.extend(listing.problems.iter().map(problem_json));
        }
    }

    // The state on this system (docs/recipe-format.md, section 6.2): the
    // receipt, else Recipe's records at the recipe's default destination. A
    // recipe of a source that is not fetched yet has no records.
    let installed = store.list().unwrap_or_default();
    let keeping = levitate_recipe::state::keeping(options.state_dir).unwrap_or_default();
    for recipe in &mut recipes {
        let receipt = installed
            .iter()
            .find(|package| recipe["name"].as_str() == Some(package.name.as_str()));
        let state = match (receipt, recipe["path"].as_str()) {
            (Some(_), _) => State::Installed,
            (None, Some(path)) => recorded_in_list(Path::new(path), store, options),
            (None, None) => State::None,
        };
        recipe["state"] = state.as_str().into();
        recipe["installed_version"] = receipt.map(|package| package.version.clone()).into();
        recipe["hidden"] = hidden_json(
            &receipt
                .map(|package| store.hidden(package))
                .unwrap_or_default(),
        );
        recipe["keep"] = recipe["name"]
            .as_str()
            .is_some_and(|name| keeping.contains(name))
            .into();
    }
    if json {
        let host = levitate_recipe::clibrary::detect();
        let release = lookup.sources.and_then(Sources::release);
        // A recipe's dependencies are its source's, or another's that holds
        // the name.
        let listed: Vec<(String, String, serde_json::Value)> = recipes
            .iter()
            .map(|recipe| {
                let text = |field: &str| recipe[field].as_str().unwrap_or_default().to_owned();
                let placed = serde_json::json!({"runs_in": recipe["runs_in"],
                    "deps": recipe["deps"], "build_deps": recipe["build_deps"]});
                (text("name"), text("source"), placed)
            })
            .collect();
        for recipe in &mut recipes {
            // An index has the digest among the recipe's files, and from an
            // older Recipe not where the recipe runs.
            if recipe["sha256"].is_null() {
                recipe["sha256"] = recipe["files"][0]["sha256"].clone();
            }
            if recipe["runs_in"].is_null() {
                recipe["runs_in"] = serde_json::Value::Null;
            }
            levitate_recipe::clibrary::annotate(recipe, &host, &read);
            let source = recipe["source"].as_str().unwrap_or_default().to_owned();
            levitate_recipe::execution::annotate(recipe, &|needed| {
                let holds = |own: bool| {
                    listed
                        .iter()
                        .find(|(name, from, _)| name == needed && (*from == source) == own)
                };
                holds(true)
                    .or_else(|| holds(false))
                    .map(|(_, _, placed)| Placed::of_entry(placed))
            });
            // On a root with a release source, a remote source's system
            // group, or a recipe the release carries, is not installed from
            // there; no flag changes that.
            let from_remote = recipe["source"]
                .as_str()
                .is_some_and(|source| remote.contains(source));
            if let Some(release) = release.filter(|_| from_remote)
                && let Some(reason) = sources::release_refusal(recipe, release)
            {
                recipe["runs_here"] = false.into();
                recipe["not_runnable_override"] = serde_json::Value::Null;
                recipe["not_runnable_reason"] = reason.into();
            }
        }
        let result = serde_json::json!({
            "schema_version": levitate_recipe::catalog::SCHEMA_VERSION,
            "host_libc": host.libc,
            "collections": lookup.folders,
            "sources": about,
            "recipes": recipes,
            "problems": problems,
        });
        return Ok(Some(result));
    }
    for recipe in &recipes {
        let source = recipe["source"].as_str().unwrap_or_default();
        // The column of system commands an installed package hides on PATH.
        let hides: Vec<String> = recipe["hidden"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|found| found["hidden"].as_str().map(str::to_owned))
            .collect();
        println!(
            "  {} {}{}{}{}",
            recipe["name"].as_str().unwrap_or("?").bold(),
            recipe["version"].as_str().unwrap_or("?").cyan(),
            if source == sources::LOCAL {
                String::new()
            } else {
                format!("  {}", source.dimmed())
            },
            if hides.is_empty() {
                String::new()
            } else {
                format!("  hides {}", hides.join(", ")).yellow().to_string()
            },
            recipe["description"]
                .as_str()
                .map(|text| format!("  - {text}"))
                .unwrap_or_default()
        );
    }
    for problem in &problems {
        bin_support::warning(problem["problem"].as_str().unwrap_or_default());
    }
    if recipes.is_empty() {
        bin_support::info("No recipes found in the selected collections. Write one: put NAME.rhai in a folder and run 'recipe source add --path FOLDER', or pass the file to 'recipe install ./NAME.rhai'.");
    }

    Ok(None)
}

/// A listed recipe's state from Recipe's records, without a run's defines:
/// none when nothing is kept for it or it cannot be read.
fn recorded_in_list(recipe: &Path, store: &PackageStore, options: &EngineOptions<'_>) -> State {
    let Ok(destination) = levitate_recipe::default_destination(options.state_dir, recipe) else {
        return State::None;
    };
    if !levitate_recipe::state::keeps_anything(options.state_dir, recipe, &destination) {
        return State::None;
    }
    let recorded = (|| -> Result<State> {
        let graph = levitate_recipe::needs::declarations(recipe, recipe.parent())?;
        let prefix = package_prefix(Some(store), recipe, recipe.parent())?;
        Ok(levitate_recipe::state::recorded(
            options.state_dir,
            &destination,
            &graph,
            &[],
            prefix.as_deref(),
            &options.execution.host_libc,
            options.execution.host_os_id.as_deref(),
        )?
        .state)
    })();
    recorded.unwrap_or(State::None)
}

fn source_command(all: &Sources, command: SourceCommands, json: bool) -> Result<()> {
    use owo_colors::OwoColorize;

    match command {
        SourceCommands::List => {
            let (found, unreadable) = all.all();
            let read = ReadOnce::default();
            let listings: Vec<_> = found
                .iter()
                .map(|source| all.listing(source, &read))
                .collect();
            if json {
                let result = serde_json::json!({
                    "schema_version": levitate_recipe::catalog::SCHEMA_VERSION,
                    "sources": listings.iter().map(|listing| &listing.about).collect::<Vec<_>>(),
                    "problems": unreadable.iter().map(problem_json).collect::<Vec<_>>(),
                });
                writeln!(std::io::stdout(), "{}", serde_json::to_string(&result)?)?;
                return Ok(());
            }
            for listing in &listings {
                let about = &listing.about;
                let text = |field: &str| about[field].as_str().unwrap_or_default().to_owned();
                let place = match about["kind"].as_str() {
                    Some("remote") => format!("{} ({})", text("files"), text("branch")),
                    Some("release") => format!("{}, {}", text("title"), text("path")),
                    _ => text("path"),
                };
                println!(
                    "  {}  {}  {}",
                    text("name").bold(),
                    text("kind").cyan(),
                    place
                );
                let count = format!(
                    "{} recipe{}",
                    listing.recipes.len(),
                    if listing.recipes.len() == 1 { "" } else { "s" }
                );
                let state = match about["checked"].as_u64() {
                    Some(checked) => format!("{count}, fetched {}", sources::ago(checked)),
                    None if about["kind"] == "folder" || about["kind"] == "release" => count,
                    None if !listing.recipes.is_empty() => {
                        format!("{count}, from the copy that came with the system; not fetched yet")
                    }
                    None => String::new(),
                };
                if !state.is_empty() {
                    println!("      {}", state.dimmed());
                }
                if let Some(problem) = about["problem"].as_str() {
                    bin_support::warning(&format!("{}: {problem}", text("name")));
                }
            }
            for problem in &unreadable {
                bin_support::warning(&problem.problem);
            }
            if listings.is_empty() {
                bin_support::info("No sources; recipes come from the recipe folders only");
            }
        }
        SourceCommands::Add {
            address,
            branch,
            path,
            name,
        } => match (address, path) {
            (_, Some(folder)) => {
                let source = all.add_folder(&folder, name.as_deref())?;
                let count = all.listing(&source, &ReadOnce::default()).recipes.len();
                bin_support::info(&format!(
                    "Added the folder {} as {}: {count} recipe{}",
                    folder.display(),
                    source.name,
                    if count == 1 { "" } else { "s" }
                ));
            }
            (Some(address), None) => {
                let (source, index) = all.add_remote(&address, &branch)?;
                bin_support::info(&format!(
                    "Added {}: {}, kept by {} ({} recipe{})",
                    source.name,
                    index.source.title,
                    index.source.keeper,
                    index.recipes.len(),
                    if index.recipes.len() == 1 { "" } else { "s" }
                ));
            }
            (None, None) => unreachable!("clap requires an address or --path"),
        },
        SourceCommands::Remove { name } => match all.remove(&name)? {
            sources::Removed::Gone => bin_support::info(&format!("Removed the source {name}")),
            sources::Removed::SwitchedOff(file) => bin_support::info(&format!(
                "{name} comes with the system, so it is switched off; delete {} to bring it back",
                file.display()
            )),
        },
    }
    Ok(())
}

/// The `account_reason` of one recipe's `entry`, from the recipes it needs.
fn annotate_account(entry: &mut serde_json::Value, recipe_path: &Path, search_path: Option<&Path>) {
    let graph = levitate_recipe::needs::declarations(recipe_path, search_path).unwrap_or_default();
    levitate_recipe::execution::annotate(entry, &|needed| {
        let found = graph.iter().find(|recipe| recipe.name() == needed)?;
        let needs = found.dependencies.iter();
        Some(Placed {
            runs_in: levitate_recipe::execution::runs_in(found, search_path).map(str::to_owned),
            needs: needs.map(|dependency| dependency.name.clone()).collect(),
        })
    });
}

fn show_info(recipe_path: &Path, recipes_path: &Path, json: bool) -> Result<()> {
    use owo_colors::OwoColorize;

    let search_path = Some(recipes_path);
    let declaration = levitate_recipe::needs::declaration(recipe_path, search_path)?;
    // Only a recipe that starts programs runs them in Ginux, where the
    // network grant is by port.
    let network_note = levitate_recipe::execution::eligibility(&declaration, search_path)
        .ok()
        .filter(|eligibility| eligibility.blocker.is_some())
        .and_then(|_| levitate_recipe::catalog::network_note(&declaration.needs.network));
    if json {
        let mut entry = levitate_recipe::catalog::entry_of_file(&declaration, search_path);
        entry["schema_version"] = levitate_recipe::catalog::SCHEMA_VERSION.into();
        entry["network_note"] = serde_json::json!(network_note);
        entry["approval"] = declaration.approval().into();
        entry["also_reads"] = declaration
            .source_digests
            .iter()
            .filter(|(path, _)| **path != declaration.recipe)
            .map(|(path, sha256)| serde_json::json!({"path": path, "sha256": sha256}))
            .collect();
        levitate_recipe::clibrary::annotate(
            &mut entry,
            &levitate_recipe::clibrary::detect(),
            &ReadOnce::default(),
        );
        annotate_account(&mut entry, recipe_path, search_path);
        writeln!(std::io::stdout(), "{}", serde_json::to_string(&entry)?)?;
        return Ok(());
    }
    let declared = &declaration.declared;
    let package = &declared.package;
    let row = |label: &str, value: &str| println!("{:<12} {value}", label.bold());

    println!("{:<12} {}", "Name:".bold(), package.name.bold().cyan());
    println!(
        "{:<12} {}",
        "Version:".bold(),
        package.version.as_deref().unwrap_or("?").green()
    );
    if let Some(desc) = &package.description {
        row("Description:", desc);
    }
    println!(
        "{:<12} {}",
        "Recipe:".bold(),
        recipe_path.display().to_string().dimmed()
    );
    row("Steps:", &declared.steps().join(", "));
    if !declared.functions.is_empty() {
        row("Functions:", &declared.functions.join(", "));
    }
    let needs = &declaration.needs;
    let outputs: Vec<String> = needs
        .outputs
        .iter()
        .map(|(name, kind)| format!("{name} ({})", kind.as_str()))
        .collect();
    row(
        "Outputs:",
        &if outputs.is_empty() {
            "none (a base its children complete)".to_owned()
        } else {
            outputs.join(", ")
        },
    );
    if !needs.inputs.is_empty() {
        let inputs: Vec<String> = needs
            .inputs
            .iter()
            .map(|(name, need)| {
                format!(
                    "{name} ({}{})",
                    need.kind.as_str(),
                    if need.optional { ", optional" } else { "" }
                )
            })
            .collect();
        row("Inputs:", &inputs.join(", "));
    }
    if !needs.defines.is_empty() {
        let defines: Vec<String> = needs
            .defines
            .iter()
            .map(|(name, default)| match default {
                Some(default) => format!("{name}={default:?}"),
                None => format!("{name} (required)"),
            })
            .collect();
        row("Defines:", &defines.join(", "));
    }
    for (name, source) in &declared.sources {
        let origin = match &source.origin {
            levitate_recipe::declarations::Origin::Url { url, .. } => url.clone(),
            levitate_recipe::declarations::Origin::Git { git, commit, .. } => {
                format!("{git} at {commit}")
            }
        };
        let libc = source
            .libc
            .map(|libc| format!(" ({} only)", libc.as_str()))
            .unwrap_or_default();
        row("Source:", &format!("{name}: {origin}{libc}"));
    }
    if !declared.files.is_empty() {
        let count = declared.files.len();
        row(
            "Files:",
            &format!("{count} entr{}", if count == 1 { "y" } else { "ies" }),
        );
    }
    if let Some(pins) = &declared.pins {
        let sections: Vec<String> = pins
            .sections
            .iter()
            .map(|section| {
                format!(
                    "{} packages for {} ({}, {} bytes)",
                    section.packages.len(),
                    section.libc.as_str(),
                    section.format.as_str(),
                    section.bytes()
                )
            })
            .collect();
        row("Packages:", &sections.join("; "));
    }
    if !declared.accounts.is_empty() {
        let accounts: Vec<String> = declared
            .accounts
            .iter()
            .map(|(libc, lines)| format!("{libc}: {}", lines.join(", ")))
            .collect();
        row("Accounts:", &accounts.join("; "));
    }
    let deps: Vec<String> = declaration
        .dependencies
        .iter()
        .map(|dependency| {
            if dependency.build_only {
                format!("{} (build)", dependency.name)
            } else {
                dependency.name.clone()
            }
        })
        .collect();
    if !deps.is_empty() {
        row("Needs:", &deps.join(", "));
    }
    match (&declared.upstream, declared.functions.contains(&"latest")) {
        (Some(upstream), _) => row("Upstream:", &format!("github.com/{}", upstream.github)),
        (None, true) => row("Upstream:", "asked through latest()"),
        (None, false) => {}
    }
    row("Approval:", &declaration.approval());
    if declared.rerun {
        row("Reruns:", "every time it is asked for (RERUN)");
    }
    if let Some(about) = &declared.about
        && let Some(declared) = levitate_recipe::clibrary::declared(about)?
    {
        if !declared.libc.is_empty() {
            let host = levitate_recipe::clibrary::detect();
            let build = declared.libc.join(" or ");
            let carried = if declared.carried {
                format!(", and its package brings its own {build} and loader")
            } else {
                String::new()
            };
            println!(
                "{:<12} its build is linked against {build}{carried}; this system's C library is {} ({})",
                "C library:".bold(),
                host.libc,
                host.found
            );
        }
        if !declared.systems.is_empty() {
            let host = levitate_recipe::clibrary::detect();
            println!(
                "{:<12} made for {} (os-release ID); this system is {} ({})",
                "Systems:".bold(),
                declared.systems.join(", "),
                host.os_id.as_deref().unwrap_or("unknown"),
                host.os_found
            );
        }
    }
    if let Some(about) = &declared.about {
        let agents = levitate_recipe::packages::declared_agents(about)?;
        if !agents.is_empty() {
            row("AI agents:", &agents.join(", "));
        }
    }
    // Where `--execution auto` runs it, from its source alone.
    if let Ok(eligibility) = levitate_recipe::execution::eligibility(&declaration, search_path) {
        let minimal = levitate_recipe::needs::declarations(recipe_path, search_path)
            .ok()
            .and_then(|graph| graph.last().map(|d| d.needs.runtime))
            == Some(levitate_recipe::runtime::Image::Minimal);
        let minimal_named = if minimal && eligibility.blocker.is_some() {
            levitate_recipe::runtime::minimal_named()
        } else {
            Ok(false)
        };
        let runs = match &eligibility.blocker {
            None => "on the host (it starts no program)".to_owned(),
            Some(blocker) if minimal && minimal_named.is_err() => format!(
                "in Ginux, but the minimal runtime image is not usable: {:#} (it {blocker})",
                minimal_named.as_ref().unwrap_err()
            ),
            Some(blocker) if minimal && matches!(minimal_named, Ok(true)) => {
                format!("in Ginux, in the minimal runtime image (it {blocker})")
            }
            Some(blocker) if minimal => format!(
                "in Ginux, in the full image: it asks for the minimal runtime image, but none is named \
                 (RECIPE_MINIMAL_IMAGE, or an installed minimal-reference) (it {blocker})"
            ),
            Some(blocker) => format!("in Ginux (it {blocker})"),
        };
        row("Runs:", &runs);
    }
    let mut entry = levitate_recipe::catalog::entry_of_file(&declaration, search_path);
    annotate_account(&mut entry, recipe_path, search_path);
    if let Some(reason) = entry["account_reason"].as_str() {
        row("Account:", reason);
    }
    if let Some(note) = &network_note {
        row("Network:", note);
    }

    Ok(())
}

fn parse_defines(values: &[String]) -> Result<Vec<(String, String)>> {
    values
        .iter()
        .map(|define| {
            let (key, value) = define.split_once('=').with_context(|| {
                format!("Invalid --define format: '{define}' (expected KEY=VALUE)")
            })?;
            Ok((key.to_owned(), value.to_owned()))
        })
        .collect()
}

fn parse_inputs(values: &[String]) -> Result<Vec<(String, PathBuf)>> {
    values
        .iter()
        .map(|value| {
            let (name, path) = value
                .split_once('=')
                .context("--input requires NAME=PATH")?;
            if name.is_empty() || path.is_empty() {
                anyhow::bail!("--input requires nonempty NAME=PATH");
            }
            Ok((name.to_owned(), PathBuf::from(path)))
        })
        .collect()
}
