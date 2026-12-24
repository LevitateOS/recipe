//! The system route on an A/B system: recab's lock is taken before Recipe's
//! change lock, and the write into the other root is bracketed by
//! `recab other-check` / `recab other-written`
//! (docs/production-readiness-designs/01-per-machine-state.md, section 7;
//! 14-ab-rollback-robustness.md, RAB-08).
//!
//! These are end-to-end runs of the `recipe` binary against a fixture that
//! stands in for recab: a booted root and an other root under the fixture,
//! `RECIPE_KERNEL_CMDLINE` naming `recab.immutable`, `RECIPE_BOOTED_ROOT`
//! naming the booted root, and `RECIPE_RECAB_BIN` naming a shell script that
//! answers `recab status --json`, `recab other-check` and `recab other-written`
//! and records, for each mark, whether Recipe's change lock is held, whether
//! it inherited recab's lock on fd 9, and whether the write is in the other
//! root yet. A real recab does the same three things; nothing here needs a
//! block device, a VM or root.
//!
//! # Preconditions
//!
//! Missing preconditions are failures, never skipped tests:
//!
//! - `flock` (util-linux) on PATH, for the stand-in's lock check (the first
//!   case's held lock is `libc::flock`, not the binary);
//! - the runner is a normal user, or root: as root, `recipe` runs as uid and
//!   gid 65534 from a copy of the binary in the fixture.
use super::*;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const NOBODY: u32 = 65534;

fn as_root() -> bool {
    (unsafe { libc::geteuid() }) == 0
}

/// Give `path` and everything below it to uid/gid 65534 (root runners only).
fn give(path: &Path) {
    if !as_root() {
        return;
    }
    for entry in walkdir::WalkDir::new(path).follow_links(false) {
        let entry = entry.unwrap();
        std::os::unix::fs::lchown(entry.path(), Some(NOBODY), Some(NOBODY)).unwrap();
    }
}

/// The recipe the fixture installs into the other root: one file under its
/// profile, which is all the write needs to be visible in the stand-in's
/// marks.
const DEMO: &str = r#"
const RECIPE_API = 1;
const NEEDS = #{ outputs: #{ "package": "directory" } };
const PACKAGE = #{ name: "demo", version: "1.0", description: "A/B route fixture" };
fn build(src, out) {
    mkdir(out + "/share/demo");
    write_file(out + "/share/demo/a.txt", "one\n");
}
"#;

/// The recab stand-in. Every answer recab gives Recipe on this route, with
/// what must hold at each mark appended to `RECIPE_TEST_RECAB_LOG`:
/// `other-check` before the first write (the file is absent), `other-written`
/// after the last (present). `fd9` is the descriptor Recipe passes the shared
/// lock on, and `change-lock` is Recipe's own change lock, free or held.
const RECAB: &str = r#"#!/bin/sh
# A stand-in for recab's part of Recipe's system route (see the module
# comment of tests/e2e/system_route.rs). It fails on any other verb instead
# of pretending to be recab.
command -v flock >/dev/null 2>&1 || {
    echo "recab stand-in: precondition: flock (util-linux) is not on PATH" >&2
    exit 70
}
case "$1" in
status)
    if [ -n "$RECIPE_TEST_RECAB_EXIT" ]; then
        echo '{"schema_version":1,"class":"stand-in","code":'"$RECIPE_TEST_RECAB_EXIT"',"message":"recab stand-in: no status"}' >&2
        exit "$RECIPE_TEST_RECAB_EXIT"
    fi
    printf '{"booted":"%s","other":"%s","other_mount":"%s"}\n' \
        "$RECIPE_TEST_BOOTED_NAME" "$RECIPE_TEST_OTHER_NAME" "$RECIPE_TEST_OTHER_MOUNT"
    ;;
other-check|other-written)
    fd9=none
    if [ -e /proc/self/fd/9 ]; then fd9=$(readlink /proc/self/fd/9); fi
    # Recipe's own change lock: `missing` when the lock file is not there or
    # cannot be opened, `held` only when flock reports contention (exit 1,
    # with no message; an unopenable file makes flock print and fail).
    change=missing
    if [ -e "$RECIPE_TEST_CHANGE_LOCK" ]; then
        error=$(flock -n "$RECIPE_TEST_CHANGE_LOCK" true 2>&1 >/dev/null)
        status=$?
        if [ "$status" -eq 0 ]; then
            change=free
        elif [ "$status" -eq 1 ] && [ -z "$error" ]; then
            change=held
        fi
    fi
    written=absent
    if [ -e "$RECIPE_TEST_WRITTEN_PATH" ]; then written=present; fi
    printf '%s fd9=%s change-lock=%s write=%s\n' "$1" "$fd9" "$change" "$written" \
        >> "$RECIPE_TEST_RECAB_LOG"
    if [ "$1" = other-check ]; then
        echo "recab: root $RECIPE_TEST_OTHER_NAME was changed by hand since 2026-12-07T09:00:00Z (stand-in)"
    fi
    ;;
*)
    echo "recab stand-in: unexpected recab command: $*" >&2
    exit 64
    ;;
esac
"#;

struct Fixture {
    _dir: TempDir,
    base: PathBuf,
    booted: PathBuf,
    other: PathBuf,
    recipes: PathBuf,
    bin: PathBuf,
    recab: PathBuf,
    log: PathBuf,
    written: PathBuf,
    cmdline: PathBuf,
    change_lock: PathBuf,
}

/// The root's own account files of a fixture root, as a root of the OS
/// carries them.
fn account_files(root: &Path) {
    let etc = root.join("etc");
    std::fs::create_dir_all(&etc).unwrap();
    std::fs::write(etc.join("passwd"), "root:x:0:0:root:/root:/bin/sh\n").unwrap();
    std::fs::write(etc.join("group"), "root:x:0:\n").unwrap();
    std::fs::write(etc.join("shadow"), "root:!::0:::::\n").unwrap();
    std::fs::write(etc.join("gshadow"), "root:!::\n").unwrap();
}

impl Fixture {
    fn new() -> Self {
        let (dir, recipes) = create_test_env();
        let base = dir.path().to_path_buf();
        write_recipe(&recipes, "demo", DEMO);
        let booted = base.join("booted");
        let other = base.join("other");
        account_files(&booted);
        account_files(&other);
        std::fs::create_dir_all(booted.join("run/lock")).unwrap();
        std::fs::create_dir_all(booted.join("run/recab")).unwrap();
        std::fs::write(booted.join("run/recab/settings"), "shared\n").unwrap();
        let recab = base.join("recab");
        std::fs::write(&recab, RECAB).unwrap();
        std::fs::set_permissions(&recab, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cmdline = base.join("cmdline");
        std::fs::write(&cmdline, "console=ttyS0 recab.immutable\n").unwrap();
        let bin = if as_root() {
            let copy = base.join("bin/recipe");
            std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
            std::fs::copy(recipe_bin(), &copy).unwrap();
            copy
        } else {
            recipe_bin()
        };
        let fixture = Self {
            log: base.join("recab.log"),
            written: other.join("usr/lib/recipe/profile/share/demo/a.txt"),
            change_lock: base.join("data/recipe/system-producer/change.lock"),
            _dir: dir,
            base,
            booted,
            other,
            recipes,
            bin,
            recab,
            cmdline,
        };
        give(&fixture.base);
        fixture
    }

    /// The system route on this fixture's A/B system: no `--root`, so Recipe
    /// writes into the other root and calls the recab stand-in.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(&self.bin);
        for gone in GONE_VARIABLES {
            command.env_remove(gone);
        }
        command
            .env_remove("RECIPE_WORKER_BIN")
            // The test hooks of the `test-hooks` build: a value in the
            // runner's shell must not reach these runs.
            .env_remove("RECIPE_TEST_ABORT_AT")
            .env_remove("RECIPE_TEST_FREE_BYTES")
            .env_remove("RECIPE_TEST_RECAB_EXIT")
            .current_dir(&self.base)
            .env("HOME", &self.base)
            .env("XDG_DATA_HOME", self.base.join("data"))
            .env("XDG_STATE_HOME", self.base.join("state"))
            .env("XDG_CONFIG_HOME", self.base.join("config"))
            .env("XDG_CACHE_HOME", self.base.join("cache"))
            .env("RECIPE_MIRRORS", "")
            .env("RECIPE_KERNEL_CMDLINE", &self.cmdline)
            .env("RECIPE_BOOTED_ROOT", &self.booted)
            .env("RECIPE_RECAB_BIN", &self.recab)
            .env("RECIPE_TEST_RECAB_LOG", &self.log)
            .env("RECIPE_TEST_OTHER_MOUNT", &self.other)
            .env("RECIPE_TEST_BOOTED_NAME", "A")
            .env("RECIPE_TEST_OTHER_NAME", "B")
            .env("RECIPE_TEST_WRITTEN_PATH", &self.written)
            .env("RECIPE_TEST_CHANGE_LOCK", &self.change_lock)
            .arg("--system")
            .args(args)
            .arg("--recipes-path")
            .arg(&self.recipes)
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        if as_root() {
            command.uid(NOBODY).gid(NOBODY);
        }
        command
    }

    /// The stand-in's log lines.
    fn marks(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

/// The stand-in's line for mark `name` (`other-check` or `other-written`).
fn mark<'a>(marks: &'a [String], name: &str) -> &'a str {
    let found: Vec<&String> = marks
        .iter()
        .filter(|l| l.starts_with(&format!("{name} ")))
        .collect();
    assert_eq!(
        found.len(),
        1,
        "recab {name} ran {} times during one change; it must run once:\n{}",
        found.len(),
        marks.join("\n")
    );
    found[0]
}

/// Hold `path`'s exclusive lock in this process (the test process), as
/// `recab copy` does while it writes the other root.
fn hold(path: &Path) -> std::fs::File {
    use std::os::fd::AsRawFd;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) },
        0,
        "cannot lock {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
    give(path);
    file
}

/// Start `child` and collect its diagnostics as they arrive.
fn spawn_logged(mut child: Child) -> (Child, Arc<Mutex<String>>, std::thread::JoinHandle<()>) {
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let text = Arc::new(Mutex::new(String::new()));
    let sink = text.clone();
    let reader = std::thread::spawn(move || {
        let mut buffer = [0u8; 4096];
        loop {
            match stderr.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(n) => sink
                    .lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&buffer[..n])),
            }
        }
    });
    (child, text, reader)
}

fn diagnostics(text: &Arc<Mutex<String>>) -> String {
    text.lock().unwrap().clone()
}

#[test]
fn system_route_takes_recab_lock_before_the_change_lock() {
    let f = Fixture::new();
    let recab_lock = f.booted.join("run/lock/recab.lock");
    // Another writer of the other root (recab copy) holds recab's lock.
    let held = hold(&recab_lock);

    let mut command = f.command(&["install", "demo"]);
    command.stderr(Stdio::piped());
    let child = command.spawn().expect("cannot start recipe");
    let (mut child, text, reader) = spawn_logged(child);

    // Recipe waits for recab's lock and has taken nothing else.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if diagnostics(&text).contains("Waiting for recab (copy or update) to finish") {
            break;
        }
        if let Some(status) = child.try_wait().unwrap() {
            let _ = reader.join();
            panic!(
                "recipe ended ({status}) without waiting for the held {}:\n{}",
                recab_lock.display(),
                diagnostics(&text)
            );
        }
        assert!(
            Instant::now() < deadline,
            "recipe did not wait for the held {} within 60 s:\n{}",
            recab_lock.display(),
            diagnostics(&text)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // The lock order: nothing may take the change lock before recab's lock.
    assert!(
        !f.change_lock.exists(),
        "while recipe waits for {}, it has already created its change lock {}; recab's lock must come first (a copy could then write the other root under the change)",
        recab_lock.display(),
        f.change_lock.display()
    );

    drop(held);
    let status = child.wait().unwrap();
    let _ = reader.join();
    let stderr = diagnostics(&text);
    assert!(status.success(), "recipe ended {status}:\n{stderr}");
    assert!(
        f.change_lock.exists(),
        "recipe never took its change lock {}\nstderr:\n{stderr}",
        f.change_lock.display()
    );
    assert!(
        f.written.is_file(),
        "recipe did not write {} into the other root:\n{stderr}",
        f.written.display()
    );
    let marks = f.marks();
    let check = mark(&marks, "other-check");
    let written = mark(&marks, "other-written");
    assert!(
        check.contains(&format!("fd9={}", recab_lock.display())),
        "recab other-check did not inherit recab's lock on fd 9:\n{}\nRecipe must take `recab.lock` before `change.lock` and pass it as fd 9 (src/bin/recipe/recab_lock.rs)",
        marks.join("\n")
    );
    assert!(
        check.contains("change-lock=held") && written.contains("change-lock=held"),
        "recab's marks did not run under recipe's change lock:\n{}\nRecipe must take `recab.lock` before `change.lock` and pass it as fd 9 (src/bin/recipe/recab_lock.rs)",
        marks.join("\n")
    );
}

#[test]
fn system_route_brackets_the_other_root_write_with_recab_marks() {
    let f = Fixture::new();
    let output = f
        .command(&["install", "demo"])
        .output()
        .expect("cannot start recipe");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_success(&output);
    assert!(
        f.written.is_file(),
        "recipe did not write {} into the other root:\n{stderr}",
        f.written.display()
    );
    // What other-check printed is shown, not swallowed.
    assert!(
        stderr.contains("recab: root B was changed by hand since 2026-12-07T09:00:00Z (stand-in)"),
        "recipe did not show recab other-check's line:\n{stderr}"
    );
    let marks = f.marks();
    assert_eq!(
        marks.len(),
        2,
        "the change must run recab other-check once and other-written once:\n{}",
        marks.join("\n")
    );
    let check = mark(&marks, "other-check");
    let written = mark(&marks, "other-written");
    assert!(
        check.ends_with("write=absent"),
        "recab other-check ran after the write into the other root began:\n{check}"
    );
    assert!(
        written.ends_with("write=present"),
        "recab other-written ran before {} existed:\n{written}",
        f.written.display()
    );
    assert!(
        check.contains("change-lock=held") && written.contains("change-lock=held"),
        "recab's marks did not run under recipe's change lock:\n{}\nRecipe must take `recab.lock` before `change.lock` and pass it as fd 9 (src/bin/recipe/recab_lock.rs)",
        marks.join("\n")
    );
    // A recipe that fails before its first write runs neither mark.
    std::fs::remove_file(&f.log).unwrap();
    write_recipe(&f.recipes, "demo", "this is not rhai\n");
    give(&f.recipes);
    let output = f.command(&["update", "demo"]).output().unwrap();
    assert!(
        !output.status.success(),
        "the broken recipe was not refused"
    );
    assert!(
        f.marks().is_empty(),
        "a change that wrote nothing still ran recab's marks:\n{}",
        f.marks().join("\n")
    );
}

/// A folder on another filesystem than `base`, to stand for the mounted other
/// root (a precondition of the case below).
fn elsewhere(base: &Path) -> TempDir {
    use std::os::unix::fs::MetadataExt;
    let here = base.metadata().unwrap().dev();
    ["/dev/shm", "/var/tmp", "/tmp"]
        .iter()
        .filter(|dir| std::fs::metadata(dir).is_ok_and(|m| m.dev() != here))
        .find_map(|dir| tempfile::tempdir_in(dir).ok())
        .expect("precondition: /dev/shm, /var/tmp or /tmp is on another filesystem than the fixture and can be written")
}

/// `recab status` reads the boot files, which only root may (exit 13). What a
/// report needs is readable by everyone, so an ordinary account gets the same
/// report root gets; a change, and every other failure of recab, still fails.
#[test]
fn system_reports_need_no_root_when_recab_status_does() {
    let f = Fixture::new();
    // As on an installed system: recab's record, the booted partition on the
    // kernel command line, and the other root mounted at run/recab/other.
    let record = f.booted.join("var/lib/recab/installation.json");
    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
    std::fs::write(&record, r#"{"version":1,"roots":["aaaa-01","bbbb-02"]}"#).unwrap();
    let boot = |partition: &str| {
        std::fs::write(
            &f.cmdline,
            format!("root=/dev/ram0 root=PARTUUID={partition} ro recab.immutable\n"),
        )
        .unwrap();
    };
    boot("AAAA-01");
    let mounted = elsewhere(&f.base);
    let point = f.booted.join("run/recab/other");
    std::os::unix::fs::symlink(mounted.path(), &point).unwrap();
    for (root, version) in [(f.booted.as_path(), "1.0"), (mounted.path(), "2.0")] {
        let receipt = root.join("usr/lib/recipe/system.json");
        std::fs::create_dir_all(receipt.parent().unwrap()).unwrap();
        std::fs::write(
            receipt,
            serde_json::to_vec(&serde_json::json!({
                "schema_version": levitate_recipe::system::SCHEMA_VERSION,
                "packages": {"demo": {"name": "demo", "version": version,
                    "recipe": "/recipes/demo.rhai", "recipe_digest": "0",
                    "architecture": "x86_64", "target": "", "dependencies": [], "files": []}}
            }))
            .unwrap(),
        )
        .unwrap();
    }
    give(&f.base);
    give(mounted.path());
    let run = |args: &[&str], exit: &str| {
        let mut command = f.command(args);
        command
            .env("RECIPE_TEST_OTHER_MOUNT", &point)
            .env("RECIPE_TEST_RECAB_EXIT", exit)
            // Not this computer's own records of system changes.
            .arg("--package-root")
            .arg(f.base.join("data/recipe"))
            .stdout(Stdio::piped());
        command.output().expect("cannot start recipe")
    };
    let json = |output: &std::process::Output| -> serde_json::Value {
        assert_success(output);
        serde_json::from_slice(&output.stdout).unwrap()
    };

    for args in [
        &["installed", "--json"][..],
        &["state", "demo", "--json"],
        &["updates", "--json"],
        &["release-state", "--json"],
    ] {
        let asked = json(&run(args, ""));
        assert_eq!(
            json(&run(args, "13")),
            asked,
            "{args:?} differs without root"
        );
    }
    let report = json(&run(&["installed", "--json"], "13"));
    assert_eq!(report["booted"]["root"], "A");
    assert_eq!(report["booted"]["packages"][0]["version"], "1.0");
    assert_eq!(report["other"]["root"], "B");
    assert_eq!(report["other"]["mount"], point.to_str().unwrap());
    assert_eq!(report["other"]["packages"][0]["version"], "2.0");
    boot("bbbb-02");
    let report = json(&run(&["installed", "--json"], "13"));
    assert_eq!(report["booted"]["root"], "B");
    assert_eq!(report["other"]["root"], "A");

    let fails = |args: &[&str], exit: &str, says: &[&str]| {
        let output = run(args, exit);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{args:?} did not fail");
        for text in says {
            assert!(
                stderr.contains(text),
                "{args:?} does not say {text:?}:\n{stderr}"
            );
        }
    };
    // Another failure of recab stays one, and a change needs recab's answer.
    fails(
        &["installed"],
        "21",
        &["recab status failed", "\"code\":21"],
    );
    for change in ["install", "update", "remove"] {
        fails(
            &[change, "demo"],
            "13",
            &["recab status failed", "\"code\":13"],
        );
    }
    fails(&["recover"], "13", &["recab status failed", "\"code\":13"]);
    assert!(f.marks().is_empty(), "a refused change ran recab's marks");
    // Nothing is guessed: a partition of neither root, no record, no mount.
    boot("cccc-03");
    fails(&["installed"], "13", &["cannot tell which root", "sudo"]);
    boot("aaaa-01");
    std::fs::remove_file(&point).unwrap();
    std::fs::create_dir(&point).unwrap();
    fails(&["installed"], "13", &["The other root (B) is not mounted"]);
    std::fs::remove_file(&record).unwrap();
    fails(&["installed"], "13", &["cannot tell which root", "sudo"]);
}
