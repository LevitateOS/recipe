//! Recipe helper functions
//!
//! This module contains all the functions available to recipe scripts.
//! These are the public API that recipe authors use.
//!
//! ## Design: explicit data flow
//!
//! Helpers take their inputs as arguments and return their results; paths
//! come from the engine's constants (`WORK`, `INPUTS`, ...) and the function's
//! arguments (`src`, `out`), not from a current directory. Commands, package
//! managers and the environment overlay are the side effects they exist for.
//!
//! ```rhai
//! // EXPLICIT: you can see where archive comes from and where it goes
//! let archive = download(url, join_path(WORK, "foo.tar.gz"), sha256);
//! extract(archive, WORK);
//! ```
//!
//! ## Module Organization (by kind)
//!
//! - **internal**: Internal utilities (NOT exposed to Rhai scripts)
//!   - cmd, fs_utils, hash, progress
//!
//! - **acquire**: getting sources
//!   - download, verify_sha256/512/blake3, http_get, git_checkout
//!
//! - **build**: transforming sources
//!   - extract, extract_with_format
//!
//! - **install**: placing files
//!   - exists, mkdir, rm, mv, ln, chmod, read_file, write_file, check_disk_space
//!
//! - **util**: General utilities
//!   - join_path, basename, dirname, trim, contains, replace, split
//!   - shell, shell_in, shell_output, exec_checked, exec, exec_output
//!   - env, log, debug, warn
//!

// Internal utility modules (used by other helpers, NOT exposed to Rhai)
pub mod internal;

// Recipe-facing helper modules organized by kind
pub mod acquire;
pub mod build;
pub(crate) mod confine;
pub mod install;
mod rpm_package;
pub(crate) mod target;
pub(crate) mod tree;
pub mod util;

use confine::{entry, look, read, write};
use rhai::Engine;

/// Every helper that starts a program or depends on the image (reads the root
/// image, or the running system's own files, instead of only the run's
/// directories). This list is the one place that says so:
///
/// - `crate::execution` puts a recipe that can reach any of these names
///   (directly, through `extends`, through an imported module, or through
///   `Fn("...")`) in a Ginux run, and runs the rest on the host;
/// - a host-mode worker does not register them at all ([`register_all`]), so
///   a call the analysis missed fails as an unknown function; the one
///   exception is a root's effects recipe ([`register_root_programs`]);
/// - [`register_programs`] registers exactly these names and checks it.
///
/// A new helper that starts a program or depends on the image is registered
/// in [`register_programs`] and named here.
pub(crate) const PROGRAM_HELPERS: &[&str] = &[
    // Any program the recipe names.
    "exec",
    "exec_checked",
    "exec_output",
    "shell",
    "shell_in",
    "shell_status",
    "shell_status_in",
    "shell_output",
    "shell_output_in",
    // Fixed tools from the image.
    "git_checkout",
    // Map package owner names to ids through the running system's
    // /etc/passwd and /etc/group (the image's, in a Ginux run).
    "target_extract_tar",
    "command_exists",
    "rpm_installed",
    "rpm_version",
    "dnf_package_available",
    "dnf_install",
    "dnf_install_allow_erasing",
    "dnf_add_repo",
    "dnf_download",
    "apk_installed",
    "apk_version",
    "apk_package_available",
    "apk_install",
    "apk_add_repo",
    "apk_download",
    // Read the image's shared libraries.
    "carry_link_flags",
    "carry_libraries",
];

/// Whether `name` is one of [`PROGRAM_HELPERS`].
pub(crate) fn is_program_helper(name: &str) -> bool {
    PROGRAM_HELPERS.contains(&name)
}

/// Register a fallible helper under `name`; its errors name the same function.
macro_rules! helper {
    ($engine:expr, $name:literal, |$($arg:ident : $ty:ty),*| $body:expr) => {
        $engine.register_fn($name, move |$($arg: $ty),*| helper_result($name, $body))
    };
}

/// Register the helper functions with the Rhai engine. A host-mode worker
/// passes `programs = false` and gets none of [`PROGRAM_HELPERS`]. Path
/// arguments go through [`confine`], which in a host run resolves them
/// beneath the run's directories and in a Ginux run passes them on unchanged.
pub fn register_all(engine: &mut Engine, programs: bool) {
    // ========================================================================
    // Pure helpers - all functions take explicit inputs, return explicit outputs
    // ========================================================================

    // Path utilities (util/paths)
    engine.register_fn("join_path", |a: &str, b: &str| util::join_path(a, b));
    engine.register_fn("basename", |path: &str| util::basename(path));
    engine.register_fn("dirname", |path: &str| util::dirname(path));

    // String utilities (util/string)
    engine.register_fn("trim", |s: &str| util::trim(s));
    engine.register_fn("starts_with", |s: &str, prefix: &str| {
        util::starts_with(s, prefix)
    });
    engine.register_fn("ends_with", |s: &str, suffix: &str| {
        util::ends_with(s, suffix)
    });
    engine.register_fn("contains", |s: &str, pat: &str| util::contains(s, pat));
    engine.register_fn("replace", |s: &str, from: &str, to: &str| {
        util::replace(s, from, to)
    });
    engine.register_fn("split", |s: &str, sep: &str| util::split(s, sep));

    // Logging utilities (util/log)
    engine.register_fn("log", |msg: &str| util::log(msg));
    // Rhai owns print/debug conversion. Registering a unit-returning `debug`
    // overload breaks its built-in formatter, which expects a string.
    engine.on_print(|msg| {
        crate::diagnostics::line(msg);
    });
    engine.on_debug(|msg, source, position| {
        util::debug(&format!("{}:{position}: {msg}", source.unwrap_or("recipe")));
    });
    engine.register_fn("warn", |msg: &str| util::warn(msg));
    engine.register_fn("progress", |done: i64, total: i64, what: &str| {
        util::log::progress(done, total, what)
    });
    engine.register_fn("progress", |done: i64, total: i64| {
        util::log::progress(done, total, "")
    });

    // I/O utilities (install/io)
    helper!(engine, "read_file", |path: &str| install::read_file(&read(
        path
    )?));
    // A path outside a host run's directories is an error, never "empty".
    helper!(engine, "read_file_or_empty", |path: &str| Ok(
        install::read_file_or_empty(&read(path)?)
    ));
    helper!(engine, "write_file", |path: &str, content: &str| {
        install::write_file(&write(path)?, content)
    });
    helper!(engine, "append_file", |path: &str, content: &str| {
        install::append_file(&write(path)?, content)
    });
    helper!(
        engine,
        "append_line_if_missing",
        |path: &str, line: &str| install::append_line_if_missing(&write(path)?, line)
    );
    helper!(engine, "glob_list", |pattern: &str| install::glob_list(
        &confine::pattern(pattern)?
    ));
    helper!(engine, "glob_exists", |pattern: &str| install::glob_exists(
        &confine::pattern(pattern)?
    ));
    helper!(engine, "copy_into_dir", |pattern: &str, dest_dir: &str| {
        install::copy_into_dir(&confine::pattern(pattern)?, &write(dest_dir)?)
    });
    helper!(engine, "copy_file", |src: &str, dst: &str| {
        install::copy_file(&read(src)?, &write(dst)?)
    });
    helper!(engine, "copy_file_reflink", |src: &str, dst: &str| {
        install::copy_file_reflink(&read(src)?, &write(dst)?)
    });
    helper!(
        engine,
        "copy_tree_contents",
        |src_dir: &str, dst_dir: &str| install::copy_tree_contents(
            &read(src_dir)?,
            &write(dst_dir)?
        )
    );
    helper!(
        engine,
        "copy_first_existing",
        |sources: rhai::Array, dst: &str| install::copy_first_existing(sources, &write(dst)?)
    );

    // Filesystem utilities (install/filesystem)
    helper!(engine, "exists", |path: &str| Ok(install::exists(&look(
        path
    )?)));
    helper!(engine, "is_file", |path: &str| Ok(install::is_file(&read(
        path
    )?)));
    helper!(engine, "is_dir", |path: &str| Ok(install::is_dir(&read(
        path
    )?)));
    helper!(engine, "mkdir", |path: &str| install::mkdir(&write(path)?));
    helper!(engine, "rm", |pattern: &str| install::rm_files(
        &confine::pattern(pattern)?
    ));
    helper!(engine, "mv", |src: &str, dst: &str| install::move_file(
        &entry(src)?,
        &entry(dst)?
    ));
    helper!(engine, "ln", |target: &str, link: &str| install::symlink(
        target,
        &entry(link)?
    ));
    helper!(engine, "ln_force", |target: &str, link: &str| {
        install::symlink_force(target, &entry(link)?)
    });
    helper!(
        engine,
        "chmod",
        |path: &str, mode: i64| install::chmod_file(&write(path)?, mode)
    );
    helper!(
        engine,
        "replace_in_file",
        |path: &str, from: &str, to: &str| install::replace_in_file(&write(path)?, from, to)
    );

    // Acquire helpers (acquire/download, acquire/verify)
    // download(url, dest, sha256[, resume]) -> path string
    // verify_sha256(path, expected) -> () (throws on mismatch)
    helper!(engine, "download", |url: &str, dest: &str, sha256: &str| {
        acquire::download(url, &write(dest)?, sha256, false)
    });
    helper!(
        engine,
        "download",
        |url: &str, dest: &str, sha256: &str, resume: bool| acquire::download(
            url,
            &write(dest)?,
            sha256,
            resume
        )
    );
    helper!(
        engine,
        "fetch_bounded",
        |url: &str, dest: &str, limit: i64| acquire::download::fetch_bounded(
            url,
            &write(dest)?,
            limit
        )
    );
    helper!(
        engine,
        "download_exact",
        |url: &str, dest: &str, sha: &str, size: i64| acquire::download::download_exact(
            url,
            &write(dest)?,
            sha,
            size
        )
    );
    helper!(
        engine,
        "fetch_bounded",
        |url: &str, dest: &str, limit: i64, prefixes: rhai::Array| {
            acquire::download::fetch_bounded_scoped(url, &write(dest)?, limit, prefixes)
        }
    );
    helper!(
        engine,
        "download_exact",
        |url: &str, dest: &str, sha: &str, size: i64, prefixes: rhai::Array| {
            acquire::download::download_exact_scoped(url, &write(dest)?, sha, size, prefixes)
        }
    );
    helper!(engine, "verify_sha256", |path: &str, expected: &str| {
        acquire::verify_sha256(&read(path)?, expected)
    });
    helper!(engine, "verify_sha512", |path: &str, expected: &str| {
        acquire::verify_sha512(&read(path)?, expected)
    });
    helper!(engine, "verify_blake3", |path: &str, expected: &str| {
        acquire::verify_blake3(&read(path)?, expected)
    });
    helper!(engine, "fetch_sha256", |url: &str, filename: &str| {
        acquire::fetch_sha256(url, filename)
    });

    // Target tree helpers: the archive is read, the tree root is written.
    // Members stay inside the root by the target model's own resolver
    // (`crate::target`), which never follows a link out of it.
    // (`target_extract_tar` is a program helper: it reads the image's
    // account files.)
    helper!(engine, "target_unpack_tree", |archive: &str, root: &str| {
        target::unpack_tree(&read(archive)?, &write(root)?)
    });
    helper!(engine, "target_pack_tree", |root: &str, archive: &str| {
        target::pack_tree(&read(root)?, &write(archive)?)
    });
    helper!(
        engine,
        "target_capture_apks",
        |root: &str, paths: rhai::Array| {
            let mut confined = rhai::Array::new();
            for path in paths {
                let path = path
                    .into_string()
                    .map_err(|_| "target_capture_apks paths must be strings")?;
                confined.push(read(&path)?.into());
            }
            target::capture_apks(&write(root)?, confined)
        }
    );
    helper!(
        engine,
        "target_mode",
        |root: &str, path: &str, mode: i64| target::mode(&write(root)?, path, mode)
    );
    helper!(
        engine,
        "target_owner",
        |root: &str, path: &str, user: &str, group: &str| target::set_owner(
            &write(root)?,
            path,
            user,
            group
        )
    );
    helper!(engine, "target_remove", |root: &str, path: &str| {
        target::remove(&write(root)?, path)
    });
    helper!(engine, "target_move", |root: &str, from: &str, to: &str| {
        target::move_file(&write(root)?, from, to)
    });
    helper!(engine, "target_finalize", |root: &str| target::finalize(
        &write(root)?
    ));
    helper!(
        engine,
        "target_finalize",
        |root: &str, options: rhai::Map| target::finalize_with(&write(root)?, options)
    );
    // Package extraction records owner names only and reads no account file,
    // so it runs on the host too.
    helper!(engine, "target_extract_rpm", |archive: &str, root: &str| {
        target::extract_rpm(&read(archive)?, &write(root)?)
    });
    helper!(
        engine,
        "target_extract_rpm",
        |archive: &str, root: &str, members: &str| target::extract_rpm_members(
            &read(archive)?,
            &write(root)?,
            &write(members)?
        )
    );
    helper!(engine, "target_extract_apk", |archive: &str, root: &str| {
        target::extract_apk(&read(archive)?, &write(root)?)
    });

    // Writing into a system tree (docs/recipe-format.md, section 5): the
    // tree first, then a path inside it. Paths are confined in `tree`.
    helper!(engine, "put", |tree: &str,
                            path: &str,
                            text: &str,
                            mode: i64| {
        tree::put(tree, path, text, mode)
    });
    helper!(
        engine,
        "put_link",
        |tree: &str, path: &str, target: &str| tree::put_link(tree, path, target)
    );
    helper!(engine, "tree_text", |tree: &str, path: &str| {
        tree::tree_text(tree, path)
    });
    helper!(
        engine,
        "enable_service",
        |tree: &str, unit: &str, service: &str| tree::enable_service(tree, unit, service)
    );
    helper!(engine, "enable_dbus_alias", |tree: &str, unit: &str| {
        tree::enable_dbus_alias(tree, unit)
    });

    // Build helpers (build/extract)
    // extract(archive, dest) -> ()
    // extract_with_format(archive, dest, format) -> ()
    helper!(engine, "extract", |archive: &str, dest: &str| {
        build::extract(&read(archive)?, &write(dest)?)
    });
    helper!(
        engine,
        "extract_with_format",
        |archive: &str, dest: &str, format: &str| build::extract_with_format(
            &read(archive)?,
            &write(dest)?,
            format
        )
    );

    // Environment utilities (util/env)
    engine.register_fn("env", |name: &str| util::get_env(name));
    helper!(engine, "http_get", |url: &str| acquire::http_get(url));
    helper!(engine, "github_latest_release", |repo: &str| {
        acquire::github_latest_release(repo)
    });
    helper!(engine, "github_latest_tag", |repo: &str| {
        acquire::github_latest_tag(repo)
    });
    engine.register_fn("parse_version", |s: &str| acquire::parse_version(s));
    helper!(
        engine,
        "github_download_release",
        |repo: &str, pattern: &str, dest: &str, sha256: &str| acquire::github_download_release(
            repo,
            pattern,
            &write(dest)?,
            sha256
        )
    );
    engine.register_fn(
        "check_disk_space",
        |path: &str, required: i64| -> Result<(), Box<rhai::EvalAltResult>> {
            let path = read(path)?;
            install::disk::check_disk_space(std::path::Path::new(&path), required as u64)
                .map_err(|e| helper_error("check_disk_space", e.to_string().into()))
        },
    );
    if programs {
        register_programs(engine);
    }
}

/// Register [`PROGRAM_HELPERS`], and check that this is exactly that list.
fn register_programs(engine: &mut Engine) {
    let mut registered = std::collections::BTreeSet::new();
    let mut engine = Programs {
        engine,
        registered: &mut registered,
    };
    let engine = &mut engine;
    // Shell utilities (util/shell)
    helper!(engine, "shell", |cmd: &str| util::shell(cmd));
    helper!(engine, "shell_in", |dir: &str, cmd: &str| util::shell_in(
        dir, cmd
    ));
    engine.register_fn("shell_status", |cmd: &str| util::shell_status(cmd));
    engine.register_fn("shell_status_in", |dir: &str, cmd: &str| {
        util::shell_status_in(dir, cmd)
    });
    helper!(engine, "shell_output", |cmd: &str| util::shell_output(cmd));
    helper!(engine, "shell_output_in", |dir: &str, cmd: &str| {
        util::shell_output_in(dir, cmd)
    });

    register_exec(engine);
    engine.register_fn("command_exists", |name: &str| util::command_exists(name));
    helper!(engine, "apk_installed", |name: &str| util::apk_installed(
        name
    ));
    helper!(engine, "apk_version", |name: &str| util::apk_version(name));
    helper!(engine, "apk_package_available", |name: &str| {
        util::apk_package_available(name)
    });
    helper!(engine, "apk_install", |packages: rhai::Array| {
        util::apk_install(packages)
    });
    helper!(engine, "apk_add_repo", |url: &str| util::apk_add_repo(url));
    helper!(
        engine,
        "apk_download",
        |packages: rhai::Array, dest_dir: &str| util::apk_download(packages, dest_dir)
    );
    helper!(engine, "rpm_installed", |name: &str| util::rpm_installed(
        name
    ));
    helper!(engine, "rpm_version", |name: &str| util::rpm_version(name));
    helper!(engine, "dnf_package_available", |name: &str| {
        util::dnf_package_available(name)
    });
    helper!(engine, "dnf_install", |packages: rhai::Array| {
        util::dnf_install(packages)
    });
    helper!(
        engine,
        "dnf_install_allow_erasing",
        |packages: rhai::Array| util::dnf_install_allow_erasing(packages)
    );
    helper!(engine, "dnf_add_repo", |url: &str| util::dnf_add_repo(url));
    helper!(
        engine,
        "dnf_download",
        |packages: rhai::Array, dest_dir: &str, arches: rhai::Array| util::dnf_download(
            packages, dest_dir, arches
        )
    );
    helper!(
        engine,
        "dnf_download",
        |packages: rhai::Array, dest_dir: &str, arches: rhai::Array, resolve: bool| {
            util::dnf_download_with_resolve(packages, dest_dir, arches, resolve)
        }
    );

    // Git utilities (acquire/git)
    helper!(
        engine,
        "git_checkout",
        |url: &str, dest: &str, commit: &str| acquire::git_checkout(url, dest, commit)
    );
    // Self-contained packages (trial): a package carries its shared libraries.
    engine.register_fn("carry_link_flags", install::carry::carry_link_flags);
    helper!(
        engine,
        "carry_libraries",
        |package: &str, prefix: &str, search: rhai::Array| {
            install::carry::carry_libraries(package, prefix, search)
        }
    );
    // PREFIX is unit when the package will not be activated.
    helper!(
        engine,
        "carry_libraries",
        |_package: &str, _prefix: (), _search: rhai::Array| install::carry::carry_without_prefix()
    );
    helper!(engine, "target_extract_tar", |archive: &str, root: &str| {
        target::extract_tar(archive, root)
    });
    let expected: std::collections::BTreeSet<&str> = PROGRAM_HELPERS.iter().copied().collect();
    assert_eq!(
        registered, expected,
        "register_programs must register exactly PROGRAM_HELPERS"
    );
}

/// The helpers that start a program by its path and arguments
/// (util/process): among [`PROGRAM_HELPERS`] in a Ginux worker, and the only
/// ones of them a worker with a system root has ([`register_root_programs`]).
fn register_exec(engine: &mut Programs<'_>) {
    helper!(engine, "exec", |cmd: &str, args: rhai::Array| util::exec(
        cmd, args
    ));
    helper!(
        engine,
        "exec",
        |cmd: &str, args: rhai::Array, options: rhai::Map| util::exec_with_options(
            cmd, args, options
        )
    );
    helper!(engine, "exec_checked", |cmd: &str, args: rhai::Array| {
        util::exec_checked(cmd, args)
    });
    helper!(
        engine,
        "exec_checked",
        |cmd: &str, args: rhai::Array, options: rhai::Map| util::exec_checked_with_options(
            cmd, args, options
        )
    );
    helper!(engine, "exec_output", |cmd: &str, args: rhai::Array| {
        util::exec_output(cmd, args)
    });
    helper!(
        engine,
        "exec_output",
        |cmd: &str, args: rhai::Array, options: rhai::Map| util::exec_output_with_options(
            cmd, args, options
        )
    );
}

/// The program helpers of the one host-mode worker that may start programs,
/// that of a root's effects recipe: `exec`, `exec_checked` and
/// `exec_output`, which then take only programs of that root
/// (`util::process`). No shell, nothing looked up on a PATH.
pub(crate) fn register_root_programs(engine: &mut Engine) {
    register_exec(&mut Programs {
        engine,
        registered: &mut std::collections::BTreeSet::new(),
    });
}

/// The engine as [`register_programs`] sees it: every registration names a
/// listed helper and is recorded.
struct Programs<'e> {
    engine: &'e mut Engine,
    registered: &'e mut std::collections::BTreeSet<&'static str>,
}

impl Programs<'_> {
    fn register_fn<A: 'static, const N: usize, const X: bool, R, const F: bool>(
        &mut self,
        name: &'static str,
        function: impl rhai::RhaiNativeFunc<A, N, X, R, F> + Send + Sync + 'static,
    ) -> &mut Self
    where
        R: rhai::Variant + Clone,
    {
        assert!(
            is_program_helper(name),
            "{name} is registered as a program helper but missing from PROGRAM_HELPERS"
        );
        self.registered.insert(name);
        self.engine.register_fn(name, function);
        self
    }
}

// Keep native failures catchable in Rhai, and name the helper that failed.
fn helper_result<T>(
    name: &str,
    result: Result<T, Box<rhai::EvalAltResult>>,
) -> Result<T, Box<rhai::EvalAltResult>> {
    result.map_err(|error| helper_error(name, error))
}

fn helper_error(name: &str, error: Box<rhai::EvalAltResult>) -> Box<rhai::EvalAltResult> {
    rhai::EvalAltResult::ErrorInFunctionCall(
        name.into(),
        "<recipe-helper>".into(),
        error,
        rhai::Position::NONE,
    )
    .into()
}
