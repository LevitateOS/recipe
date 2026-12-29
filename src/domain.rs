//! The Ginux domain layout shared by the coordinator and the in-domain worker.
//!
//! Every path a recipe, the worker or the coordinator names inside the domain
//! is defined here. Coordinator code builds the domain from these values and
//! worker code reads them, so neither side spells a path itself.

macro_rules! inputs_root {
    () => {
        "/inputs"
    };
}
macro_rules! main_recipe_name {
    () => {
        "main.rhai"
    };
}
macro_rules! worker_name {
    () => {
        "recipe-worker"
    };
}
macro_rules! input_modes_name {
    () => {
        ".recipe-input-modes.json"
    };
}
macro_rules! offline_cache_name {
    () => {
        ".recipe-offline-cache"
    };
}
macro_rules! request_name {
    () => {
        ".recipe-request.json"
    };
}
macro_rules! work_root {
    () => {
        "/work"
    };
}
macro_rules! result_folder {
    () => {
        ".recipe"
    };
}
macro_rules! result_name {
    () => {
        "result.json"
    };
}

/// Read-only root holding every staged input.
pub const INPUTS: &str = inputs_root!();
/// Staged name of the invoked recipe. It is not the recipe's name: the worker
/// gets that from the request (`crate::worker::records::WorkerRequest::recipe_name`).
pub const MAIN_RECIPE_NAME: &str = main_recipe_name!();
/// Domain path of the invoked recipe.
pub const MAIN_RECIPE: &str = concat!(inputs_root!(), "/", main_recipe_name!());
/// Staged name of the worker executable.
pub const WORKER_NAME: &str = worker_name!();
/// Domain path of the worker executable (the domain init).
pub const WORKER: &str = concat!(inputs_root!(), "/", worker_name!());
/// Staged name of the input permission manifest ([`InputModes`]).
pub const INPUT_MODES_NAME: &str = input_modes_name!();
/// Domain path of the input permission manifest.
pub const INPUT_MODES: &str = concat!(inputs_root!(), "/", input_modes_name!());
/// Folder under [`INPUTS`] where a Ginux run sees the offline cache
/// (`crate::offline_cache`): `sha256/<hex>` copies of the cached files of the
/// recipe's declared pins (`crate::inputs::inject_archive`).
pub const OFFLINE_CACHE_NAME: &str = offline_cache_name!();
/// Domain path of the offline cache in a Ginux run.
pub const OFFLINE_CACHE: &str = concat!(inputs_root!(), "/", offline_cache_name!());
/// Input holding each dependency's published outputs, as `DEP/OUTPUT`. The
/// coordinator stages it; a recipe may not declare it in `NEEDS.inputs`.
pub const DEPENDENCY_INPUT: &str = "recipe-dependencies";
/// Input holding the dependencies' merged `tools` outputs; staged like
/// [`DEPENDENCY_INPUT`] and seeded into [`TOOLS`].
pub const DEPENDENCY_TOOLS: &str = "recipe-tools";
/// Staged name of the request file (`crate::worker::records::WorkerRequest`):
/// the coordinator writes it with the other inputs, the worker reads it once.
pub const REQUEST_NAME: &str = request_name!();
/// Domain path of the request file.
pub const REQUEST: &str = concat!(inputs_root!(), "/", request_name!());
/// Upper bound on the request file.
pub const MAX_REQUEST_BYTES: u64 = 4 * 1024 * 1024;
/// Input names the coordinator writes itself; nothing else may stage them.
pub const RESERVED_INPUT_NAMES: [&str; 4] = [
    WORKER_NAME,
    INPUT_MODES_NAME,
    OFFLINE_CACHE_NAME,
    REQUEST_NAME,
];

/// Logical input name → permission bits, written into [`INPUT_MODES`].
pub type InputModes = std::collections::BTreeMap<String, u32>;
/// Upper bound on the serialized [`InputModes`] manifest.
pub const MAX_INPUT_MODES_BYTES: u64 = 32 * 1024 * 1024;

/// Writable scratch filesystem root.
pub const WORK: &str = work_root!();
/// The user id domain processes run as (and own the files they write).
pub const UID: u64 = 1000;
/// The main recipe's build directory, `WORK` to a recipe.
pub const BUILD: &str = "/work/build";
/// Shared install prefix for dependency tools.
pub const TOOLS: &str = "/work/tools";
/// Tool executable directories below [`TOOLS`], in PATH order.
pub const TOOL_BIN_DIRS: [&str; 4] = ["usr/bin", "usr/sbin", "bin", "sbin"];
/// Temporary directory (`TMPDIR`).
pub const TMP: &str = "/work/tmp";
/// The run's download store (docs/recipe-format.md, section 2.4): each
/// `SOURCES` download and pinned package at `DOWNLOADS/<sha256>/<file>`, each
/// `git` checkout at `DOWNLOADS/<commit>`. The worker creates it below
/// [`WORK`] when a recipe downloads.
pub const DOWNLOADS: &str = "/work/downloads";
/// Where the worker unpacks each archive source, `SOURCES/<name>`: `src.NAME`
/// of an archive. Created below [`WORK`] like [`DOWNLOADS`].
pub const SOURCES: &str = "/work/sources";
/// The output tree: each declared output is placed below it by the engine
/// ([`output_path`]); publication takes them from there.
pub const OUT: &str = "/out";
/// Places of the image any program may write to, for the backend that needs
/// them named (`crate::options::GinuxBackend::Kernel`). Never published.
pub const SHARED_WRITABLE: [&str; 2] = ["/tmp", "/dev/shm"];
/// Every writable directory the domain gets, parents first.
pub const WRITABLE_DIRS: [&str; 6] = [WORK, BUILD, TOOLS, TMP, RESULT_DIR, OUT];
/// Top-level names of the writable trees, as they appear in the export archive.
pub const WRITABLE_ROOTS: [&str; 2] = ["work", "out"];
/// Folder of the result file, with nothing else in it: Ginux hands back
/// folders, not files, so a run whose [`WORK`] is not kept can be asked for
/// this one alone (`crate::launch::lifecycle`).
pub const RESULT_DIR: &str = concat!(work_root!(), "/", result_folder!());
/// Domain path of the result file (`crate::worker::records::WorkerResult`).
/// It is below [`WORK`], a writable tree the coordinator reads back after the
/// run (the export archive of a Ginux run, the run directory of a host run),
/// and never an output: outputs are `/out/NAME`, and a name with a `.` is
/// not a valid output name ([`valid_name`]).
pub const RESULT: &str = concat!(work_root!(), "/", result_folder!(), "/", result_name!());
/// The result file's name in [`RESULT_DIR`].
pub const RESULT_NAME: &str = result_name!();
/// Where the worker writes the result before renaming it to [`RESULT`] (the
/// same directory, so the rename is atomic).
pub const RESULT_STAGING: &str = concat!(
    work_root!(),
    "/",
    result_folder!(),
    "/",
    result_name!(),
    ".partial"
);
/// The result file as a member of the export archive (relative to the
/// domain root, below one of [`WRITABLE_ROOTS`]).
pub const RESULT_MEMBER: &str = concat!("work/", result_folder!(), "/", result_name!());
/// Upper bound on the result file.
pub const MAX_RESULT_BYTES: u64 = 4 * 1024 * 1024;
/// Space the worker reserves for the result file before any recipe code
/// runs ([`RESULT_STAGING`], allocated up front), so a run that fills its
/// disk can still record its failure. A result larger than this is
/// replaced by a failed result that says so.
pub const RESULT_RESERVE_BYTES: u64 = 64 * 1024;
/// Top-level names a root image may not provide.
pub const RESERVED_ROOTS: [&str; 3] = ["inputs", "work", "out"];

/// Longest domain path Recipe names (a path buffer of 256 bytes minus the NUL).
pub const MAX_PATH: usize = 255;
/// Longest published export path (Linux `PATH_MAX`).
pub const MAX_EXPORT_PATH: usize = 4096;
/// Longest component of a published export path (Linux `NAME_MAX`).
pub const MAX_EXPORT_COMPONENT: usize = 255;
/// Longest staged input name, so `/inputs/NAME` fits [`MAX_PATH`].
pub const MAX_INPUT_NAME: usize = MAX_PATH - INPUTS.len() - 1;

/// Private argv marker the coordinator passes to the staged worker.
pub const WORKER_ENTRY_ARG: &str = "--__recipe-worker";
/// Worker argv after argv[0] (Ginux supplies argv[0] from the init).
pub const WORKER_ARGS: [&str; 2] = [WORKER_ENTRY_ARG, MAIN_RECIPE];
/// Worker argv after argv[0] for a host-mode worker (`crate::execution`). A
/// worker that predates host mode refuses it at its bootstrap check instead
/// of running domain paths on the host.
pub const WORKER_HOST_ARGS: [&str; 2] = [WORKER_ENTRY_ARG, "--host"];
/// Environment flag that marks a coordinator-started worker.
pub const ENV_WORKER: &str = "RECIPE_WORKER";
/// Environment variable carrying the invocation id into the worker.
pub const ENV_INVOCATION: &str = "RECIPE_INVOCATION";
/// The pid of the coordinator that started a host-mode worker: the worker
/// ends as soon as that is no longer its parent (`crate::worker`).
pub const ENV_COORDINATOR: &str = "RECIPE_COORDINATOR_PID";
/// The host directory standing in for the domain root of a host-mode worker
/// ([`set_host_root`]): it holds `inputs`, `work/{build,tools,tmp}` and
/// `out`. Set only for a host-mode worker; the request file is below it
/// ([`REQUEST`] through [`local`]), so it cannot come from the request.
pub const ENV_HOST_ROOT: &str = "RECIPE_HOST_ROOT";
/// Longest host path a worker is given (its host root, the offline cache).
pub const MAX_HOST_PATH: usize = 4096;

/// The rule for a host path given to a worker: absolute, bounded, no NUL and
/// no `.` or `..` component.
pub fn valid_host_path(path: &str) -> bool {
    path.starts_with('/')
        && path.len() <= MAX_HOST_PATH
        && !path.contains('\0')
        && !path.split('/').any(|part| part == "." || part == "..")
}
/// The value of [`ENV_WORKER`] in a coordinator-started worker.
pub const ENV_WORKER_VALUE: &str = "1";

/// Longest invocation id or output name.
pub const MAX_NAME: usize = 64;

/// The rule for invocation ids and output names, `[A-Za-z0-9_-]{1,64}`: they
/// travel in the environment, result records and host paths.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Pinned addresses one run may be granted, over all its declared endpoints;
/// also the most outbound ports its Ginux config lists.
pub const MAX_NETWORK_ENDPOINTS: usize = 8;
/// Longest execution or output-stall deadline, in seconds.
pub const MAX_TIMEOUT_SECS: u64 = 86_400;

/// Domain path of the declared output `name`: `/out/NAME`. The engine chooses
/// it (docs/recipe-format.md, sections 3.1 and 3.2); a recipe never names it.
pub fn output_path(name: &str) -> String {
    format!("{OUT}/{name}")
}

/// Domain path of a staged input.
pub fn input_path(name: &str) -> String {
    format!("{INPUTS}/{name}")
}

/// Tool executable directories as absolute domain paths, in PATH order.
pub fn tool_bin_dirs() -> impl Iterator<Item = String> {
    TOOL_BIN_DIRS.iter().map(|dir| format!("{TOOLS}/{dir}"))
}

/// Domain-path bounds, traversal and reserved names. Source filenames may use
/// spaces, punctuation and Unicode; they are never interpolated into commands.
pub fn validate_input_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty() || name.len() > MAX_INPUT_NAME {
        anyhow::bail!(
            "input preparation failure: input name {name:?} has {} B, want 1..={MAX_INPUT_NAME} B \
             (so `/inputs/` + NAME fits the domain path bound)",
            name.len(),
        );
    }
    if name
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
        || name
            .split('/')
            .next()
            .is_some_and(|first| RESERVED_INPUT_NAMES.contains(&first))
    {
        anyhow::bail!("input preparation failure: input name {name:?} is reserved");
    }
    if name.chars().any(char::is_control) {
        anyhow::bail!("input preparation failure: input name {name:?} contains control characters");
    }
    Ok(())
}

/// The rule for a published path, relative to the domain root: real Linux
/// limits (4096 bytes total, 255 bytes per component), no traversal, and
/// inside a writable tree.
pub fn validate_export_path(path: &str) -> anyhow::Result<()> {
    if path.is_empty() || path.len() > MAX_EXPORT_PATH || path.contains('\0') {
        anyhow::bail!("invalid export path {path:?}");
    }
    if path
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == ".." || part.len() > MAX_EXPORT_COMPONENT)
    {
        anyhow::bail!("invalid export path {path:?}");
    }
    if !path
        .split('/')
        .next()
        .is_some_and(|root| WRITABLE_ROOTS.contains(&root))
    {
        anyhow::bail!("output is outside the writable domain filesystem: {path:?}");
    }
    Ok(())
}

/// The host directory standing in for the domain root in a host-mode worker
/// (`crate::execution`), set once from [`ENV_HOST_ROOT`] before the request
/// is read.
/// Unset in a Ginux worker, where the domain paths above are real.
static HOST_ROOT: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Select the host root of this worker process. Only the worker calls it,
/// once, before it loads a recipe.
pub fn set_host_root(root: std::path::PathBuf) -> anyhow::Result<()> {
    anyhow::ensure!(
        root.is_absolute() && root.parent().is_some(),
        "host root must be an absolute directory"
    );
    HOST_ROOT
        .set(root)
        .map_err(|_| anyhow::anyhow!("host root is already set"))
}

/// The host root when this worker runs on the host.
pub fn host_root() -> Option<&'static std::path::Path> {
    HOST_ROOT.get().map(std::path::PathBuf::as_path)
}

/// Where this worker reaches the system root it makes caches of
/// (`crate::worker::records::HostRun::system_root`). Unset in every other
/// worker, which may then start no program at all.
static SYSTEM_ROOT: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Select the system root of this worker process, once, before it loads a
/// recipe.
pub fn set_system_root(root: std::path::PathBuf) -> anyhow::Result<()> {
    SYSTEM_ROOT
        .set(root)
        .map_err(|_| anyhow::anyhow!("the system root is already set"))
}

/// The system root of this worker, when it runs a root's effects recipe.
pub fn system_root() -> Option<&'static std::path::Path> {
    SYSTEM_ROOT.get().map(std::path::PathBuf::as_path)
}

/// Where the worker reaches the domain path `path` (one of the constants
/// above, or a path below them): the path itself in Ginux, the same path
/// below the host root on the host.
pub fn local(path: &str) -> std::path::PathBuf {
    match host_root() {
        Some(root) => root.join(path.trim_start_matches('/')),
        None => std::path::PathBuf::from(path),
    }
}
