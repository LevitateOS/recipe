use clap::{Parser, Subcommand};
use std::path::PathBuf;

/// The library owns option defaults; flags only expose them.
fn defaults() -> levitate_recipe::ExecutionOptions {
    levitate_recipe::ExecutionOptions::default()
}

/// A size in bytes: a plain number, or one with K, M, G or T (binary units,
/// an optional trailing B or iB: 32G, 512MiB).
fn parse_size(text: &str) -> Result<u64, String> {
    let upper = text.trim().to_ascii_uppercase();
    let bare = upper
        .strip_suffix("IB")
        .or_else(|| upper.strip_suffix('B'))
        .unwrap_or(&upper);
    let (digits, shift) = match bare.chars().last() {
        Some('K') => (&bare[..bare.len() - 1], 10),
        Some('M') => (&bare[..bare.len() - 1], 20),
        Some('G') => (&bare[..bare.len() - 1], 30),
        Some('T') => (&bare[..bare.len() - 1], 40),
        _ => (bare, 0),
    };
    digits
        .parse::<u64>()
        .ok()
        .and_then(|number| number.checked_mul(1u64 << shift))
        .ok_or_else(|| {
            format!("{text:?} is not a size: give bytes, or a number with K, M, G or T (32G)")
        })
}

#[derive(Parser)]
#[command(name = "recipe")]
#[command(about = "Local-first package manager using Rhai recipes")]
#[command(version)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Commands,

    /// Use JSON for execution/inspection results (default when piped; list, info and hash use text)
    #[arg(long, global = true)]
    #[arg(help_heading = "Output")]
    pub(crate) json: bool,

    /// Recipe collection used for name lookup and listing (the OS builder selects its own collection).
    #[arg(short = 'r', long, global = true)]
    #[arg(help_heading = "Recipes")]
    pub(crate) recipes_path: Option<PathBuf>,

    /// Independent package storage/profile; overrides the system route.
    #[arg(long, global = true, help_heading = "Installed software")]
    pub(crate) package_root: Option<PathBuf>,

    /// Produce outputs only; do not activate packages or use the installed-package receipt.
    #[arg(long, global = true, help_heading = "Installed software")]
    pub(crate) no_activate: bool,

    /// System scope: install, update, remove and report on software for the computer's root. On an A/B system the change is written into the other (unlocked) root and becomes active when that root is booted; the booted root is never written.
    #[arg(long, global=true, conflicts_with_all=["no_activate","package_root"], help_heading="Installed software")]
    pub(crate) system: bool,

    /// With --system: write the system change into DIR, a root that is not running (an installer's /mnt, an image tree), and read installed, state, updates and history from it. No recab call, no A/B record. Given before the command: `recipe --system --root /mnt install NAME`.
    #[arg(
        long,
        value_name = "DIR",
        requires = "system",
        help_heading = "Installed software"
    )]
    pub(crate) root: Option<PathBuf>,

    /// With --system: do not run the root's effects recipe (usr/lib/recipe/effects.rhai) after the change; it stays due, for a caller whose last change runs it once.
    #[arg(long, requires = "system", help_heading = "Installed software")]
    pub(crate) no_effects: bool,

    /// With --system: write the change even when the free space on the root's filesystem, less a 5% reserve, is smaller than what the change stages beside the old files (the copied files, the account files and the receipt).
    #[arg(long, requires = "system", help_heading = "Installed software")]
    pub(crate) no_space_check: bool,

    /// Logical build destination and lock (default: stable destination under the state directory).
    #[arg(short, long, global = true)]
    #[arg(help_heading = "Build and state")]
    pub(crate) build_dir: Option<PathBuf>,

    /// Store resumable state here (default: the per-user application-state directory).
    #[arg(long, global = true)]
    #[arg(help_heading = "Build and state")]
    pub(crate) state_dir: Option<PathBuf>,

    /// Execution target OS (only native Linux is currently supported).
    #[arg(long, global = true, default_value_t = defaults().target_os)]
    #[arg(help_heading = "Target")]
    pub(crate) target_os: String,
    /// Execution target architecture (only native x86_64 is currently supported).
    #[arg(long, global = true, default_value_t = defaults().target_arch)]
    #[arg(help_heading = "Target")]
    pub(crate) target_arch: String,
    /// Parallel jobs requested by recipes; Ginux task limits still apply.
    #[arg(short = 'j', long, global = true, default_value_t = defaults().jobs)]
    #[arg(help_heading = "Build and state")]
    pub(crate) jobs: u16,
    /// Where recipes run: auto (on the host when a recipe starts no program, else in Ginux), ginux, or host (refuse a recipe that starts a program).
    #[arg(long, global = true, default_value_t = defaults().execution, value_parser = clap::value_parser!(levitate_recipe::ExecutionMode))]
    #[arg(help_heading = "Build and state")]
    pub(crate) execution: levitate_recipe::ExecutionMode,
    /// Install or update a package whose build is linked against a C library other than this system's.
    #[arg(long, global = true)]
    #[arg(help_heading = "Target")]
    pub(crate) any_libc: bool,
    /// Install or update a package on a system its ABOUT.systems does not list (by os-release ID).
    #[arg(long, global = true)]
    #[arg(help_heading = "Target")]
    pub(crate) any_system: bool,

    /// Cap NEEDS.timeout_secs across the dependency graph (including silent work).
    #[arg(long, global = true)]
    #[arg(help_heading = "Resource limits")]
    pub(crate) timeout_secs: Option<u64>,

    /// Cap each recipe’s NEEDS.memory_mib: per-process virtual address space and storage budget.
    #[arg(long, global = true)]
    #[arg(help_heading = "Resource limits")]
    pub(crate) memory_mib: Option<u64>,
    /// Cap each recipe’s NEEDS.storage_max_objects.
    #[arg(long, global = true)]
    #[arg(help_heading = "Resource limits")]
    pub(crate) storage_max_objects: Option<u64>,
    /// Cap each recipe’s NEEDS.storage_max_bytes (also bounded by effective memory/metadata).
    #[arg(long, global = true)]
    #[arg(help_heading = "Resource limits")]
    pub(crate) storage_max_bytes: Option<u64>,
    /// Set the work space of each Ginux run (everything it writes into its root), overriding NEEDS.work_max_bytes and the 16 GiB default: bytes, or a number with K, M, G or T (32G). From 256M to 1T.
    #[arg(long, global = true, value_name = "SIZE", value_parser = parse_size)]
    #[arg(help_heading = "Resource limits")]
    pub(crate) work_max_bytes: Option<u64>,
    /// Start a Ginux run even when the work spaces of the runs already going leave too little free space for its own (the free-space watchdog still stops a run when the disk fills).
    #[arg(long, global = true)]
    #[arg(help_heading = "Resource limits")]
    pub(crate) work_overcommit: bool,

    /// Intersect each recipe’s NEEDS.network with these HOST:PORT endpoints (repeatable).
    #[arg(long = "network-host", global = true, value_name = "HOST:PORT")]
    #[arg(help_heading = "Network limits")]
    pub(crate) network_hosts: Vec<String>,
    /// Disable networking across the dependency graph.
    #[arg(long, global = true, conflicts_with = "network_hosts")]
    #[arg(help_heading = "Network limits")]
    pub(crate) no_network: bool,
    /// Cap cumulative sent and received network bytes in each recipe instance.
    #[arg(long, global = true)]
    #[arg(help_heading = "Network limits")]
    pub(crate) network_max_bytes: Option<u64>,

    /// Define scope constants (KEY=VALUE), injected into Rhai scope before execution
    #[arg(short, long = "define", global = true, value_name = "KEY=VALUE")]
    #[arg(help_heading = "Recipe inputs")]
    pub(crate) defines: Vec<String>,

    /// Import NAME=PATH as read-only /inputs/NAME; trees exclude root .git and target.
    #[arg(long = "input", global = true, value_name = "NAME=PATH")]
    #[arg(help_heading = "Recipe inputs")]
    pub(crate) inputs: Vec<String>,

    /// Run the effects recipe of the system root PATH (its usr/lib/recipe/effects.rhai, no other recipe) on the host, with PATH as its read-only input `root` and the right to start PATH's own programs. Root only; `--system` passes it itself.
    #[arg(long, global = true, value_name = "PATH", conflicts_with = "system")]
    #[arg(help_heading = "Recipe inputs")]
    pub(crate) effects_root: Option<PathBuf>,

    /// Write the full JSON result to a file instead of stdout
    #[arg(long, global = true)]
    #[arg(help_heading = "Output")]
    pub(crate) json_output: Option<PathBuf>,

    /// Emit machine-readable events (plan, step, fetch, progress, stoppable, done, failed) (JSON objects) alongside the normal human-readable progress log.
    #[arg(long, global = true)]
    #[arg(help_heading = "Output")]
    pub(crate) machine_events: bool,

    /// Stop a changing command at its next safe point when its standard
    /// input closes: how a graphical front end stops a run through the root
    /// helper, which cannot signal it. Bytes read on standard input are
    /// reserved and thrown away. A stop ends the command with the `cancelled`
    /// failure and exit 143, as a signal does. With --system it stops install,
    /// update and remove before anything of the running recipe is written, or
    /// after it is written in full. Reads and apply-release ignore it.
    #[arg(long, global = true)]
    #[arg(help_heading = "Output")]
    pub(crate) stop_on_stdin_close: bool,

    /// Keep this file current with the running recipe's `progress()` reports (one JSON object, replaced atomically at most once a second).
    #[arg(long, global = true, value_name = "PATH")]
    #[arg(help_heading = "Output")]
    pub(crate) progress_file: Option<PathBuf>,

    /// Disable state/file recovery. Filesystem effects still occur.
    #[arg(long = "no-persist-state", global = true, default_value_t = false)]
    #[arg(help_heading = "Build and state")]
    pub(crate) no_persist_state: bool,

    /// Reuse saved state only from byte-identical Recipe and Ginux (release builds); also RECIPE_EXACT_IDENTITY=1.
    #[arg(long, global = true)]
    #[arg(help_heading = "Build and state")]
    pub(crate) exact_identity: bool,
}

#[derive(Subcommand)]
pub(crate) enum Commands {
    /// Check a recipe's declared inputs, dependencies and permissions without running it
    #[command(
        after_help = "Examples:\n  recipe validate kitty\n  recipe validate ./recipes/kitty.rhai --input source=./source\n\nChecks declarations and required inputs without executing recipe code.\nRequires a compatible ginux CLI. Use --json to see the full report."
    )]
    Validate { recipe: PathBuf },
    /// Return list, installed, updates, history (and optionally storage) in a single JSON call
    Snapshot {
        /// Also include disk usage breakdown (`storage`); omitted by default so front-ends can paint immediately.
        #[arg(long)]
        include_storage: bool,
    },
    /// Show a recipe's permissions and resource limits without running it
    #[command(
        after_help = "Examples:\n  recipe inspect kitty\n  recipe inspect ./recipes/kitty.rhai --json\n\nShows declared inputs, outputs, network endpoints and effective resource limits.\nNo recipe code is executed. Requires a compatible ginux CLI."
    )]
    Inspect { recipe: PathBuf },
    /// Explain why an operation is allowed or denied for a recipe or past run
    #[command(
        after_help = "Examples:\n  recipe explain kitty filesystem.path.read\n  recipe explain /path/to/retained-invocation network.tcp.connect\n\nA recipe explains declared rules; a retained invocation explains recorded\ndecisions. Missing observations do not imply that an operation succeeded."
    )]
    Explain { subject: PathBuf, operation: String },
    /// Compare the permissions and resource limits of two recipes
    #[command(
        after_help = "Example:\n  recipe diff ./old/kitty.rhai ./new/kitty.rhai\n\nCompares declared inputs, outputs, network endpoints, dependencies and limits.\nNo recipe code is executed. Requires a compatible ginux CLI."
    )]
    Diff { old: PathBuf, new: PathBuf },
    /// Do every step still missing (download, build, install) and activate the package output, if declared
    #[command(
        after_help = "Examples:\n  recipe install ripgrep\n  recipe install ripgrep fd\n  recipe install ./hello.rhai\n  recipe install ./producer.rhai --no-activate\n  recipe install bat --approve bat=DIGEST\n\nRecipe decides what is done from its own records: downloads kept by SHA-256, a\nkept result with the current identity whose files still match, the receipt. A\nprogram installed from the same recipe file is not installed again. A directory\noutput named package is activated atomically in the selected package root's\nprofile; other outputs are published. OS builders use --no-activate. A failure\npreserves the old profile.\n\nSeveral names install each on its own: one failure neither undoes nor stops the\nothers, the plan event lists them all, each failure is a step with status failed,\nand the exit is not zero when one failed. (A --system install ends at its first\nfailure.)\n\nWith --json the result, of one name or several and also when it failed, has\n\"outcomes\": one entry per recipe with recipe, name and ok, and changed (false\nwhen it was installed already) and version, or error (and stopped, when a stop\nkept it from being done).\n\nA system change on an A/B system pauses (exit 21) when the other root lacks\nchanges of the running one and no copy is made by itself: it says what differs\nand the ways on, and asks on a terminal. --without-copy goes on."
    )]
    Install {
        /// Recipe path or recipe name. If the file is not found directly, recipe will also look in --recipes-path and try appending `.rhai`.
        recipe: PathBuf,

        /// More recipes installed in the same run, each on its own. With --system each is written once, and one the root already holds from the same recipe (digest and version) is skipped.
        #[arg(value_name = "MORE")]
        more: Vec<PathBuf>,

        #[command(flatten)]
        approvals: Approvals,

        #[command(flatten)]
        keep: KeepFlags,

        /// With a system change on an A/B system: go on although the other root lacks changes of the running one. A root that is only behind is still copied first, unless recab is set to wait some days.
        #[arg(long)]
        without_copy: bool,
    },

    /// Update installed packages to the versions pinned by their current recipes
    #[command(
        after_help = "Examples:\n  recipe update ripgrep\n  recipe update ripgrep fd\n  sudo recipe --system update ripgrep fd\n\nUses the current catalog recipe, or the installed source path if no catalog entry\nexists. It does not edit version pins or fetch an unverified latest release.\nThe previous package remains active until the replacement is active; then it is\ndeleted. Several names update each on its own: one failure neither undoes nor\nstops the others, the plan event lists them all, each failure is a step with\nstatus failed, and the exit is not zero when one failed. A program that is not\ninstalled is a failure.\n\nWith --json the result, of one name or several and also when it failed, has\n\"outcomes\": one entry per recipe with recipe, name and ok, and changed and\nversion, or error (and stopped, when a stop kept it from being done).\n\nA system change on an A/B system pauses (exit 21) when the other root lacks\nchanges of the running one and no copy is made by itself: it says what differs\nand the ways on, and asks on a terminal. --without-copy goes on."
    )]
    Update {
        /// Recipe path or recipe name. Name lookup follows the same rules as `recipe install`.
        recipe: PathBuf,

        /// More recipes updated in the same run, each on its own.
        #[arg(value_name = "MORE")]
        more: Vec<PathBuf>,

        #[command(flatten)]
        approvals: Approvals,

        #[command(flatten)]
        keep: KeepFlags,

        /// With a system change on an A/B system: go on although the other root lacks changes of the running one. A root that is only behind is still copied first, unless recab is set to wait some days.
        #[arg(long)]
        without_copy: bool,
    },

    /// Download a recipe's sources and pins only (the download step)
    #[command(
        after_help = "Example:\n  recipe download gh\n\nThe downloads are kept until the program is built, installed or cleaned up\n('recipe cleanup NAME --downloads'). Nothing is done when Recipe keeps them already."
    )]
    Download {
        /// Recipe path or recipe name. Name lookup follows the same rules as `recipe install`.
        recipe: PathBuf,

        #[command(flatten)]
        approvals: Approvals,
    },

    /// Download what is missing, then build; the result is kept, not installed
    #[command(
        after_help = "Example:\n  recipe build kitty\n\nA kept result with the current identity whose files still match is not built\nagain. 'recipe install' installs the kept result; 'recipe cleanup NAME --build'\nremoves it."
    )]
    Build {
        /// Recipe path or recipe name. Name lookup follows the same rules as `recipe install`.
        recipe: PathBuf,

        #[command(flatten)]
        approvals: Approvals,

        #[command(flatten)]
        keep: KeepFlags,
    },

    /// List package receipts; with --system on an A/B system, the running root's software and the other root's
    #[command(
        after_help = "With --json each package also names what its recipe was allowed to use when it\nwas installed (needs), when (installed_on), the length of its files\n(size_bytes), what it holds beside them (on_disk) and whether the recipe as last\nfetched names another version (update)."
    )]
    Installed,

    /// Say which installed packages 'recipe update' would change, and what the newer recipe may use that the installed one may not
    #[command(
        after_help = "Examples:\n  recipe updates\n  recipe updates --json\n  recipe updates --upstream\n  recipe updates --upstream ripgrep\n  recipe --system updates\n\nReads what is on this computer: the installed receipts and the recipes of the\ncollection and the sources as they were last fetched. Nothing is fetched and\nnothing is run; 'recipe refresh' fetches the sources' lists first. A package\nhas an update when its recipe names another version, or when its source\npublishes another recipe file for it. \"changes\" compares NEEDS with what was\nrecorded when the package was installed, and is null when nothing was (an\nolder install); \"changes_known\" says which, so that not known never reads as\nnothing asked for. A source whose list was never fetched is a problem that says\nto run 'recipe refresh'.\n\nWith --upstream (and optionally recipe names) Recipe also asks upstream, only now\nand only for this command: GitHub's newest release for a recipe with UPSTREAM, or\nthe recipe's latest() run on the host. It tells \"upstream has X, this recipe\ninstalls Y\" in a list of its own and never changes a recipe or installs a version\nthe recipe does not name. A failed question is an error field, not a failure.\n\nWith --system: what 'recipe --system update' would change in the root system\nchanges go to (the other root on an A/B system, the running one without A/B, or\nthe tree --root names), in the shape of 'recipe updates --json'. The NEEDS an\ninstalled system recipe asked for are kept in /var/lib/recipe by recipe digest;\nfor software installed before that, they are not known, and \"unknown_changes\"\nnames it with the reason. Anyone may ask: it reads the system's records and\nsources, not the person's, and writes nothing. --upstream applies to\nthe software of one user, not to a system root."
    )]
    Updates {
        /// Also ask upstream (GitHub, or the recipe's latest()) which version is newest; the only way a command here reaches the network for it
        #[arg(long)]
        upstream: bool,

        /// With --upstream: ask only about these programs (recipe names; need not be installed)
        #[arg(value_name = "NAME", requires = "upstream")]
        names: Vec<String>,
    },

    /// Show what was done to the installed software, newest first
    #[command(
        after_help = "Examples:\n  recipe history\n  recipe history --json\n  recipe --system history\n\nLists installs, updates and removals, from the log in the package root. The log\nkeeps the newest entries. With --json (and when piped) it prints\n{\"schema_version\": 1, \"history\": [...]}; each entry has at (seconds since 1970),\nwhat, package, from, to and source (a remote or folder source's name, or local\nfor the recipe folder), null where one does not apply.\n\nWith --system: the system changes that are in a root, from the log in\n/var/lib/recipe (or, with --root DIR, in DIR/var/lib/recipe), readable by\neveryone, with the root each one went into: installs, updates, removals, an\napplied release's base and groups, and changes that were cut off and finished. It needs neither recab nor a lock."
    )]
    History,

    /// Show everything Recipe holds on disk, by kind, and what removes each
    #[command(
        after_help = "Examples:\n  recipe storage\n  recipe storage --json\n\nSeven kinds, each byte counted once: installed (the package store), downloaded,\nbuilt, kept (material of installed programs with --keep), unfinished\n(published outputs no command took),\nbuild_image (the cached compiler image; 'recipe runtime remove') and logs\n('recipe cleanup --logs'). Nothing is changed."
    )]
    Storage,

    /// Remove installed programs by their receipts, and their downloads and build material
    #[command(
        after_help = "Examples:\n  recipe remove ripgrep\n  recipe remove ripgrep fd\n  recipe remove ripgrep --keep\n  recipe remove ./producer.rhai --no-activate\n\nThe installed files are removed by the receipt; no recipe code runs and no\nGinux is needed. Then whatever is left of the program's downloads and build\nmaterial is deleted, unless --keep. A program that is not installed loses only\nits material.\n\nSeveral names remove each on its own, as 'recipe install' installs several: one\nfailure neither undoes nor stops the others, and the exit is not zero when one\nfailed. With --json their result has \"outcomes\": one entry per program with\nrecipe, name and ok, and changed (false when it was not installed) and version,\nor error. (--system removes one program at a time.)\n\nA system change on an A/B system pauses (exit 21) when the other root lacks\nchanges of the running one and no copy is made by itself: it says what differs\nand the ways on, and asks on a terminal. --without-copy goes on."
    )]
    Remove {
        /// Recipe path or recipe name. Name lookup follows the same rules as `recipe install`.
        recipe: PathBuf,

        /// More programs removed in the same run, each on its own.
        #[arg(value_name = "MORE")]
        more: Vec<PathBuf>,

        /// Remove only the installed program; keep its downloads and build material.
        #[arg(long)]
        keep: bool,

        /// With a system change on an A/B system: go on although the other root lacks changes of the running one. A root that is only behind is still copied first, unless recab is set to wait some days.
        #[arg(long)]
        without_copy: bool,
    },

    /// Delete downloads and build material; installed programs stay
    #[command(
        after_help = "Examples:\n  recipe cleanup kitty\n  recipe cleanup kitty --downloads\n  recipe cleanup kitty --build\n  recipe cleanup\n  recipe cleanup --logs\n\nWith a name: that program's downloads and kept results (and\nthose of the dependency runs made for it); then the recipe's own\ncleanup(\"manual\") runs when it defines one. Without a name: the same for every\nprogram, and the published outputs no running invocation holds (those of system\nchanges that were cut off go with the next system change too). Material kept\nwith --keep is deleted too; the keep option stays on. The installed programs\nstay. --logs deletes the diagnostic logs instead."
    )]
    Cleanup {
        /// Recipe path or recipe name; without it, every program. Name lookup follows the same rules as `recipe install`.
        recipe: Option<PathBuf>,
        /// Only the downloads.
        #[arg(long, conflicts_with = "build")]
        downloads: bool,
        /// Only the build material: kept results.
        #[arg(long)]
        build: bool,
        /// The diagnostic logs of finished runs, instead of any program's material.
        #[arg(long, conflicts_with_all = ["recipe", "downloads", "build"])]
        logs: bool,

        #[command(flatten)]
        approvals: Approvals,
    },

    /// Print a program's state: none, downloaded, built or installed
    #[command(
        after_help = "Examples:\n  recipe state gh\n  recipe state gh --json\n\nDecided from Recipe's own records, never from recipe code: downloads kept by\nSHA-256, a kept result with the current identity whose files still match, the\nreceipt. With --json it also names the steps the recipe has and what it holds on\ndisk (on_disk). It exits 0 whatever the state."
    )]
    State {
        /// Recipe path or recipe name. Name lookup follows the same rules as `recipe install`.
        recipe: PathBuf,
    },

    /// List recipe declarations in the selected collection, not installed applications
    #[command(
        after_help = "Examples:\n  recipe list\n  recipe list --recipes-path ./recipes\n  recipe list --json\n\n--json prints one entry per recipe for a front end: name, version, description,\nABOUT, NEEDS, dependency names, steps, functions, upstream, and the state on this\nsystem, the recipe file's SHA-256, whether this system can run it (runs_here,\nelse not_runnable_reason), where the recipe runs (runs_in: host or ginux; null\nfor a recipe of a remote source whose index does not say) and why this account\ncannot run it for itself (account_reason, null when it can). Nothing is run and no Ginux is needed. A recipe that cannot be read is reported under \"problems\"."
    )]
    List,

    /// Show, add or remove the sources recipes come from
    #[command(
        after_help = "Examples:\n  recipe source list\n  recipe source add https://github.com/OWNER/NAME\n  recipe source add 'https://example.org/OWNER/NAME/raw/{rev}/{path}' --branch main\n  recipe source add --path ~/recipes\n  recipe source remove NAME\n\nA remote source is held as its published index (see 'recipe index'); a folder\nis read as it is. Sources belong to the package root: root's are in\n/var/lib/recipe/sources, a person's in their own Recipe data. An explicit\n--recipes-path or $RECIPE_PATH uses no sources."
    )]
    Source {
        #[command(subcommand)]
        command: SourceCommands,
    },

    /// Fetch the index of every remote source again, or of one
    #[command(after_help = "Examples:\n  recipe refresh\n  recipe refresh levitate")]
    Refresh {
        /// The source to refresh (default: all remote sources).
        name: Option<String>,
    },

    /// Write the index a source of recipes publishes
    #[command(
        after_help = "Examples:\n  recipe index\n  recipe index ./recipes\n  recipe index --check\n\nWrites index.json in the folder: the folder's repo.toml, every recipe as\n'recipe list --json' prints it, the SHA-256 and size of each recipe file and of\nthe files beside it that share its name, and the commit they are at. Commit the\nresult. Nothing is written while a recipe cannot be read or a listed file\ndiffers from what is committed. The same commit always gives the same index."
    )]
    Index {
        /// Folder of recipes with a repo.toml, inside a Git repository.
        #[arg(default_value = ".")]
        folder: PathBuf,
        /// Write nothing; fail when index.json is missing or out of date.
        #[arg(long)]
        check: bool,
    },

    /// Show, fetch or stage the runtime Recipe runs recipes in (Ginux and its image)
    #[command(
        after_help = "Examples:\n  recipe runtime status\n  recipe runtime fetch\n  recipe runtime stage --root ./pkg --ginux-cli ./ginux --ginux-helper ./ginux-helper \\\n      --ginux-image ./ginux-oci --ginux-runtime ./ginux-runtime \\\n      --ginux-allocator ./libginux_allocator.so \\\n      --recipe-guard ./recipe-ginux-guard \\\n      --reference local/recipe-compiler@sha256:MANIFEST --image ./image.oci.tar \\\n      --catalog ./recipes --sudoers wheel\n\nRecipe runs recipes that start programs in Ginux instances. The ginux CLI\n(RECIPE_GINUX, else the installed one) runs Recipe's guard, which runs Ginux's helper\nas root, through sudo, so Ginux runs need root or the sudoers rule\n/etc/sudoers.d/recipe-ginux (stage --sudoers GROUP writes it for the administrators'\ngroup; it names only the guard, which allows Recipe's instance verbs on instances\nnamed recipe-<uid>-*). Instances live under\nthe state root /var/lib/recipe/ginux (RECIPE_GINUX_STATE_ROOT; run root\n/run/recipe/ginux, RECIPE_GINUX_RUN_ROOT).\n\nRecipe has two runtime images, each an OCI image named by its manifest digest:\nthe full compiler image (RECIPE_IMAGE), and the minimal image a recipe with\nNEEDS.runtime \"minimal\" runs in (RECIPE_MINIMAL_IMAGE; without one named, it\nruns in the full image). An image is imported into Ginux once per computer, from\nits layout: RECIPE_IMAGE_LAYOUT (RECIPE_MINIMAL_IMAGE_LAYOUT), the layout\ninstalled with Recipe, or a download; 'fetch' does it now. RECIPE_RUNTIME_URL\nnames another download address ({digest} and {short} are replaced)."
    )]
    Runtime {
        #[command(subcommand)]
        command: RuntimeCommands,
    },

    /// With --system: apply a fetched system release to a root (its base, then its group recipes, then the root's effects)
    #[command(
        name = "apply-release",
        after_help = "Examples:\n  recipe --system apply-release /var/cache/recupdate/7\n  recipe --system --root /mnt apply-release ./levitateos-7\n\nThe folder holds release.json, base.tar.zst and recipes.tar.zst as 'recupdate\nfetch' leaves them; the signature is checked by the caller, the archives'\nSHA-256 here. The root's entry `base` becomes the release's base tree (files the\nrelease drops are removed, configuration the administrator changed under /etc is\nkept with the new version beside it as NAME.recipe-new, the machine's own files\nand accounts stay), every package the root holds that the release has a recipe\nfor is installed from the release's revision of it, and the effects run once.\nOn an A/B system the other root is written; on a system without A/B, the\nrunning root (an interrupted run is finished by running it again). The installed\nrelease is taken again, and finished, while 'recipe --system release-state' says\nit is not complete."
    )]
    ApplyRelease {
        /// The fetched release folder.
        folder: PathBuf,
        /// Apply the release even when it is installed completely (by default the
        /// installed serial is taken only while 'release-state' says it is not complete).
        #[arg(long)]
        reinstall: bool,
    },

    /// With --system --root TREE: record TREE's base tree as the receipt entry `base` (image builders)
    #[command(
        name = "record-base",
        after_help = "Example:\n  recipe --system --root ./rootfs record-base --release ./release.json\n\nCopies the manifest to TREE/usr/lib/levitate/release.json and records every\nfile of the tree's base (all but var/, mount points, machine files and what\nother packages of the receipt own) with its digest, mode, owner and attributes,\nso that a later 'apply-release' knows which files are the base's. Run it as the\nlast change to the tree before the image is made from it."
    )]
    RecordBase {
        /// The release manifest of the image being built (os, version and serial are read).
        #[arg(long, value_name = "FILE")]
        release: PathBuf,
    },

    /// With --system: list the installed programs that need a library the root no longer has (reads files, runs nothing)
    #[command(
        name = "check-libraries",
        after_help = "Examples:\n  recipe --system check-libraries\n  recipe --system check-libraries --json\n  recipe --system --root /mnt check-libraries\n\nFor every installed package but the base (and the reserved effects and\nprevious-kernel entries), reads each 64-bit ELF file it installed and lists the\nDT_NEEDED libraries that resolve nowhere in the root: not in the file's own\nRUNPATH or RPATH ($ORIGIN included), not in the loader paths (etc/ld.so.conf and\nits includes, etc/ld-musl-<arch>.path) and not in lib64, usr/lib64, lib, usr/lib\nor usr/local/lib. An OS release that moves the base to a newer branch can leave\nsuch programs behind; the way forward of each is to remove it and install it\nagain, which builds it against the root's libraries. --json prints\n{\"schema_version\": 1, \"broken\": [{\"package\", \"file\", \"missing\", \"way_forward\"}]}.\nThe exit status is 0 whether or not something is broken. 'recipe --system\ninstalled' shows the same findings."
    )]
    CheckLibraries,

    /// With --system: whether the system release is installed as a whole, or some programs are still the earlier release's
    #[command(
        name = "release-state",
        after_help = "Examples:\n  recipe --system release-state\n  recipe --system release-state --json\n  recipe --system --root /mnt release-state\n\nThe release the root records is complete when every package installed from a\nrelease's recipes is at this release's recipe, the root's caches are rebuilt and no\napply-release of it is cut off. While it is not, apply-release takes the same\nrelease once more without --reinstall and finishes it (recupdate apply, or recab\nupdate on an A/B system, does that). Reads files only, and takes no lock.\n--json prints {\"schema_version\": 1, \"root\", \"os\", \"version\", \"serial\",\n\"unfinished\": [NAME...], \"complete\": BOOL, \"apps\": {NAME: VERSION}}; unfinished names\nthe packages still at an earlier release's recipe. apps has the installed version of\neach program that also changes with a signed update between releases (firefox), which\nis no part of the release's state. The exit status is 0 either way."
    )]
    ReleaseState,

    /// With --system: undo or finish a system change that was interrupted (a power cut, a crash)
    #[command(
        after_help = "Examples:\n  recipe --system recover\n  recipe --system recover --abandon\n  recipe --system --root /mnt recover\n\nA system change stages every new file beside its final path, then puts them in\nplace by renames; its journal, usr/lib/recipe/change.json in the root, says\nhow far it got. A change cut off while staging is undone (nothing of it was in\nplace); one cut off while committing is finished, and recorded as its own\ncommand would have. Effects and a library cache that a change in the root still\nlacks then run. Every install, update, remove and apply-release does this first,\ntoo; reports ('installed', 'state')\nonly say that a change is running, was interrupted or may be running.\n\nWhen a path holds neither the old nor the new version, nothing more is changed\nand the message says so: --abandon then deletes the journal and the staged\nfiles and keeps the root as it is, with the receipt as it was before the\nchange; running the change again takes the files already in place as done.\n\nA mutable root that no longer boots: boot the install medium, mount the root\nand run 'recipe --system --root /mnt recover'."
    )]
    Recover {
        /// Keep the root as it is: delete the journal and the staged files, and leave the receipt as it was before the change.
        #[arg(long)]
        abandon: bool,
    },

    /// With --system --root DIR: give DIR back, once, the set-user-ID and set-group-ID bits Recipe up to 0.2.0 left out
    #[command(
        name = "repair-modes",
        hide = true,
        after_help = "Example:\n  recipe --system --root / repair-modes\n\nThe initramfs of an installed system runs this in a root before it is locked\n(chroot, as root); it needs no /proc, /dev, /run, /var or recab. It looks through\nthe files of every program in DIR's receipt, gives those that are otherwise as\nthe receipt says the set-user-ID or set-group-ID bit they lack, and leaves the\nmark usr/lib/recipe/modes-checked, also when nothing was missing. Nothing else\nis changed. A root with the mark, or without a receipt, stays as it is, and so\ndoes one with an interrupted system change (recover it first). A locked root\nis refused by its filesystem."
    )]
    RepairModes,

    /// Run by `recab combine`: put the other root's own system changes back after a copy
    #[command(
        name = "replay",
        hide = true,
        after_help = "Example:\n  recipe replay --receipt FILE --plan FILE --machine-events\n\nThe receipt is the other root's from before the copy. The plan is\n{\"schema_version\": 1, \"put_back\": [NAME...], \"remove\": [NAME...], \"drop\": [NAME...]}.\nEach put_back program is installed into the other root from exactly the recipe the\nreceipt names, by its digest, from the copies Recipe keeps of them; one that is no\nlonger here is a failure that names the program, never a newer version. remove\nprograms are removed, and the waiting changes of drop programs are forgotten. What\nis in the root already is left alone, so a run that was cut off is run again."
    )]
    Replay {
        /// The other root's receipt from before the copy.
        #[arg(long, value_name = "FILE")]
        receipt: PathBuf,
        /// What to put back, remove and forget.
        #[arg(long, value_name = "FILE")]
        plan: PathBuf,
    },

    /// Show what a recipe declares, read without running it
    #[command(
        after_help = "Examples:\n  recipe info kitty\n  recipe info ./recipes/kitty.rhai --json\n\nReads the declarations (PACKAGE, SOURCES, FILES, PACKAGES with the pins file, ...)\nand refuses an old recipe form with the line to change. --json prints the entry\n'recipe list --json' gives for it, without its state here, and also\nthe digest --approve takes (approval) and the files it covers beside the recipe,\neach with its SHA-256 (also_reads)."
    )]
    Info {
        /// Recipe path or recipe name. Name lookup follows the same rules as `recipe install`.
        recipe: PathBuf,
    },

    /// Compute hashes for a file
    #[command(
        after_help = "Examples:\n  recipe hash ./downloads/foo.tar.xz\n\nPrints sha256, sha512, and blake3 values for use in recipe acquire() steps."
    )]
    Hash {
        /// File path to hash.
        file: PathBuf,
    },
}

impl Commands {
    /// Whether `--without-copy` was given (install, update, remove).
    pub(crate) fn without_copy(&self) -> bool {
        matches!(
            self,
            Commands::Install {
                without_copy: true,
                ..
            } | Commands::Update {
                without_copy: true,
                ..
            } | Commands::Remove {
                without_copy: true,
                ..
            }
        )
    }

    /// What `--approve` gave; empty for a command without it.
    pub(crate) fn approvals(&self) -> &[(String, String)] {
        match self {
            Commands::Install { approvals, .. }
            | Commands::Update { approvals, .. }
            | Commands::Download { approvals, .. }
            | Commands::Build { approvals, .. }
            | Commands::Cleanup { approvals, .. } => &approvals.approve,
            _ => &[],
        }
    }
}

/// `--approve` of install, update, build, download and cleanup
/// (`levitate_recipe::approval`).
#[derive(clap::Args, Clone, Debug, Default)]
pub(crate) struct Approvals {
    /// Run only recipes that were looked at: NAME must still be what DIGEST stands for (repeatable).
    ///
    /// For a program that shows a person a recipe and starts the command on
    /// their yes: what they saw is what runs, or nothing is started. Given
    /// once, it must be given for every recipe that would run, those this one
    /// needs (deps, build_deps) included; download and cleanup run the named
    /// recipe alone. A recipe that has another digest, or is not named, stops the
    /// whole command before anything starts, and the error names it with its
    /// digest. With several names, so does one wrong digest for all of them.
    ///
    /// NAME is the recipe's name without a source. DIGEST is the `approval` of
    /// `recipe info NAME --json`. It covers every file the recipe is compiled
    /// from: the recipe, its pins file (NAME.pins), the base it extends and the
    /// modules they import. Not for a system change.
    #[arg(long, value_name = "NAME=DIGEST", value_parser = levitate_recipe::approval::parse)]
    pub(crate) approve: Vec<(String, String)>,
}

#[derive(Subcommand)]
pub(crate) enum SourceCommands {
    /// List the sources, and when each remote one was last fetched
    List,
    /// Add a remote source by its address, or a folder with --path
    Add {
        /// A repository on github.com or gitlab.com, or the address its files
        /// are fetched from with {rev} and {path} in it.
        #[arg(required_unless_present = "path", conflicts_with = "path")]
        address: Option<String>,
        /// The branch whose index is followed.
        #[arg(long, default_value = "main", conflicts_with = "path")]
        branch: String,
        /// Add a folder of recipes that is read as it is.
        #[arg(long, value_name = "FOLDER")]
        path: Option<PathBuf>,
        /// The name of a folder that has no repo.toml (default: the folder's name).
        #[arg(long, requires = "path")]
        name: Option<String>,
    },
    /// Remove a source; a source the image ships is switched off
    Remove { name: String },
}

#[derive(Subcommand)]
pub(crate) enum RuntimeCommands {
    /// Show the ginux CLI, the Ginux files, the state root, sudo, the selected runtime images and the shipped sources
    Status,
    /// Import the selected runtime images into Ginux now, downloading their layouts when needed
    Fetch,
    /// Delete the downloaded runtime image layouts; images imported into Ginux stay
    Remove,
    /// Write a runtime tree (ginux CLI, helper tools and Recipe's guard, image references and layouts, sources, profile snippet, sudoers rule) into a staging root
    Stage(Box<StageArgs>),
}

/// The options of `recipe runtime stage`.
#[derive(clap::Args)]
pub(crate) struct StageArgs {
    /// The staging root; it may already hold other files.
    #[arg(long, value_name = "DIR")]
    pub(crate) root: PathBuf,
    /// Where the runtime lives under the root, as installed.
    #[arg(long, default_value = "/usr", value_name = "PREFIX")]
    pub(crate) prefix: PathBuf,
    /// The ginux CLI to ship, as PREFIX/libexec/recipe/ginux.
    #[arg(long, value_name = "FILE")]
    pub(crate) ginux_cli: PathBuf,
    /// Ginux's privileged helper, as /usr/libexec/ginux/ginux-helper.
    #[arg(long, value_name = "FILE")]
    pub(crate) ginux_helper: PathBuf,
    /// Ginux's image tool (ginux-oci), as /usr/libexec/ginux/ginux-image.
    #[arg(long, value_name = "FILE")]
    pub(crate) ginux_image: PathBuf,
    /// Ginux's runtime (ginux-init --bin ginux), as /usr/libexec/ginux/ginux-runtime.
    #[arg(long, value_name = "FILE")]
    pub(crate) ginux_runtime: PathBuf,
    /// Ginux's allocator library, as /usr/lib64/ginux/libginux_allocator.so.
    #[arg(long, value_name = "FILE")]
    pub(crate) ginux_allocator: PathBuf,
    /// Recipe's guard (recipe-ginux-guard, built next to recipe), as
    /// /usr/libexec/recipe/recipe-ginux-guard: the only program the sudoers rule names.
    #[arg(long, value_name = "FILE")]
    pub(crate) recipe_guard: PathBuf,
    /// The runtime image reference, local/recipe-compiler@sha256:MANIFEST.
    #[arg(long, value_name = "REF")]
    pub(crate) reference: String,
    /// The image layout tar (image.oci.tar) to ship; without it the image is downloaded on first use.
    #[arg(long, value_name = "FILE")]
    pub(crate) image: Option<PathBuf>,
    /// The minimal runtime image reference, local/recipe-minimal@sha256:MANIFEST,
    /// which a recipe with NEEDS.runtime "minimal" runs in.
    #[arg(long, value_name = "REF")]
    pub(crate) minimal_reference: Option<String>,
    /// The minimal image layout tar to ship; without it the image is downloaded on first use.
    #[arg(long, value_name = "FILE", requires = "minimal_reference")]
    pub(crate) minimal_image: Option<PathBuf>,
    /// The official recipes folder, with its index.json.
    #[arg(long, value_name = "DIR")]
    pub(crate) catalog: PathBuf,
    /// Also write etc/sudoers.d/recipe-ginux, which lets the members of GROUP
    /// (the administrators: wheel, or sudo on Debian and Ubuntu) run Ginux's
    /// guard on Recipe's roots without a password.
    #[arg(long, value_name = "GROUP")]
    pub(crate) sudoers: Option<String>,
}

/// The keep option of install, update and build (docs/recipe-format.md,
/// section 6.4).
#[derive(clap::Args, Clone, Copy, Debug, Default)]
pub(crate) struct KeepFlags {
    /// Keep the downloads and build material after a successful install; remembered for this program.
    #[arg(long, conflicts_with = "no_keep")]
    pub(crate) keep: bool,
    /// Turn the keep option off, and delete kept material of an installed program.
    #[arg(long)]
    pub(crate) no_keep: bool,
}

impl KeepFlags {
    /// `Some(true)` for --keep, `Some(false)` for --no-keep, None to leave
    /// the remembered setting.
    pub(crate) fn choice(self) -> Option<bool> {
        match (self.keep, self.no_keep) {
            (true, _) => Some(true),
            (_, true) => Some(false),
            _ => None,
        }
    }
}
