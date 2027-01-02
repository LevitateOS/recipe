//! Recipe CLI - Local-first package manager
//!
//! Usage:
//!   recipe install <path>           Do every missing step and activate the package
//!   recipe download <path>          The download step only
//!   recipe build <path>             Download what is missing, then build; keep the result
//!   recipe update <name>...         Update active packages from their current recipes
//!   recipe remove <name>            Remove an installed package and its material
//!   recipe installed                List active packages
//!   recipe updates                  Say what update would change
//!   recipe history                  List what was installed, updated and removed
//!   recipe cleanup [<path>]         Delete downloads and build material
//!   recipe state <path>             Print the state: none, downloaded, built, installed
//!   recipe list                     List recipes in directory
//!   recipe info <path>              Show recipe info

use anyhow::Result;
use clap::{CommandFactory, FromArgMatches};

// std's eprintln! panics when nothing reads the line any more (a closed pipe,
// say of the recupdate that runs apply-release), which would stop a change half
// way. This writes and goes on. Before the modules, so that it holds in all of
// them.
macro_rules! eprintln {
    ($($line:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($line)*);
    }};
}

#[path = "recipe/cli.rs"]
mod cli;
#[path = "recipe/commands.rs"]
mod commands;
#[path = "recipe/metadata.rs"]
mod metadata;
#[path = "recipe/outcome.rs"]
mod outcome;
#[path = "recipe/recab_lock.rs"]
mod recab_lock;
#[path = "recipe/program_route.rs"]
mod program_route;
#[path = "recipe/release_route.rs"]
mod release_route;
#[path = "recipe/replay.rs"]
mod replay;
#[path = "recipe/runtime.rs"]
mod runtime;
#[path = "recipe/system_records.rs"]
mod system_records;
#[path = "recipe/system_route.rs"]
mod system_route;

fn default_help_footer() -> String {
    format!(
        "Defaults:\n  Override recipes directory: {}\n  Shipped sources: {}\n  Build destination: stable directory under state storage unless --build-dir is set\n  Results: readable summaries in terminals; JSON when piped or with --json\n  Logs and helper output stay on stderr; --json-output FILE saves the full result\n  list, info and hash print text\n\nExamples:\n  recipe list\n  recipe info ripgrep\n  recipe install ripgrep\n  recipe install ripgrep --json\n  recipe install ./custom/foo.rhai --define VERSION=1.2.3\n  recipe update ripgrep\n  recipe installed\n  recipe remove ripgrep\n\nA recipe is one readable .rhai file: pass it directly or add its folder with\n  recipe source add --path FOLDER\n\nManual pages:\n  man recipe\n  man 5 recipe-recipe\n  man 7 recipe-helpers\n\nRun 'recipe <command> --help' for command-specific options.",
        metadata::default_recipes_path().display(),
        levitate_recipe::runtime::shipped_sources().display()
    )
}

fn run() -> Result<()> {
    // Private worker command: same binary, driven by its request file; environment
    // variables alone never change public CLI dispatch. The worker reads the
    // request file, runs the existing engine in-process under the worker
    // execution context, writes line records on stdout and exactly one result
    // file.
    // Private dispatch precedes public CLI parsing; the recipe path follows
    // the coordinator-supplied marker.
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new(
            levitate_recipe::bin_support::WORKER_ENTRY_ARG,
        ))
    {
        return levitate_recipe::bin_support::run_worker();
    }
    levitate_recipe::bin_support::install_cli_handlers()?;
    let matches = cli::Cli::command()
        .after_help(default_help_footer())
        .get_matches();
    let cli = cli::Cli::from_arg_matches(&matches).expect("clap validated arguments");
    recipe_signed::trust::start(
        "recipe",
        cli.skip_revocation_check,
        cli.trust_revoked_key.clone(),
    );
    commands::execute(cli)
}

fn main() -> std::process::ExitCode {
    // First, while the process has one thread and no child: a lock recab
    // passed down (RECAB_LOCK_FD) is adopted and leaves the environment.
    recab_lock::adopt();
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            // The write is ignored when it fails: with the reader gone the
            // stop is already recorded, and this line must not panic over it.
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "Error: {error:#}");
            let signal = levitate_recipe::bin_support::signal();
            std::process::ExitCode::from(if signal != 0 {
                (128 + signal) as u8
            } else if recab_lock::refused(&error) {
                // recab's refusal, passed through.
                recab_lock::REFUSED_EXIT
            } else if program_route::unreached(&error) {
                program_route::UNREACHED_EXIT
            } else {
                1
            })
        }
    }
}
