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
//! answers `recab status --json`, `recab other-prepare --json`, `recab
//! other-check` and `recab other-written` and records, for each but the first,
//! whether Recipe's change lock is held, whether
//! it inherited recab's lock on fd 9, and whether the write is in the other
//! root yet. Asked to, its `other-prepare` copies the booted root over the other
//! one. A real recab does the same four things; nothing here needs a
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
/// `changes` when a pause would rest on an unchecked record (its status is
/// `RECIPE_TEST_STATUS_CHECKED`, and it fails without one), `other-prepare`
/// before anything is read of the other root (it copies or fails as
/// `RECIPE_TEST_PREPARE` says), `other-check` before the first write (the file is absent), `other-written`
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
# An other-check that no other-written followed: a change was cut off.
cut_off() {
    [ "$(grep -E '^other-(check|written) ' "$RECIPE_TEST_RECAB_LOG" 2>/dev/null | tail -n 1 | cut -d' ' -f1)" = other-check ]
}
status() {
    # What it says once changes or other-prepare has run, when that differs.
    if [ -n "$RECIPE_TEST_STATUS_CHECKED" ] && grep -q '^changes ' "$RECIPE_TEST_RECAB_LOG" 2>/dev/null; then
        RECIPE_TEST_STATUS_EXTRA=$RECIPE_TEST_STATUS_CHECKED
    fi
    if [ -n "$RECIPE_TEST_STATUS_AFTER" ] && grep -q '^other-prepare ' "$RECIPE_TEST_RECAB_LOG" 2>/dev/null; then
        RECIPE_TEST_STATUS_EXTRA=$RECIPE_TEST_STATUS_AFTER
    fi
    unfinished=
    if cut_off; then unfinished=',"unfinished":"recipe"'; fi
    printf '{"booted":"%s","other":"%s","other_mount":"%s"%s%s}\n' \
        "$RECIPE_TEST_BOOTED_NAME" "$RECIPE_TEST_OTHER_NAME" "$RECIPE_TEST_OTHER_MOUNT" \
        "$RECIPE_TEST_STATUS_EXTRA" "$unfinished"
}
case "$1" in
status)
    if [ -n "$RECIPE_TEST_RECAB_EXIT" ]; then
        echo '{"schema_version":1,"class":"stand-in","code":'"$RECIPE_TEST_RECAB_EXIT"',"message":"recab stand-in: no status"}' >&2
        exit "$RECIPE_TEST_RECAB_EXIT"
    fi
    status
    ;;
changes|other-prepare|other-check|other-written)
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
    if [ "$1" = changes ]; then
        if [ "$2" != --json ]; then exit 64; fi
        if [ -z "$RECIPE_TEST_STATUS_CHECKED" ]; then
            echo '{"schema_version":1,"class":null,"code":1,"message":"cannot read root B (stand-in)"}' >&2
            exit 1
        fi
        printf '{"status":%s}\n' "$(status)"
    elif [ "$1" = other-check ]; then
        echo "recab: root $RECIPE_TEST_OTHER_NAME was changed by hand since 2026-12-07T09:00:00Z (stand-in)"
    elif [ "$1" = other-prepare ]; then
        if [ "$2" != --json ]; then exit 64; fi
        # As recab: a change that was cut off is Recipe's to finish.
        if cut_off; then RECIPE_TEST_PREPARE=; fi
        case "$RECIPE_TEST_PREPARE" in
        copy)
            rm -rf "${RECIPE_TEST_OTHER_MOUNT:?}/usr"
            cp -a "${RECIPE_BOOTED_ROOT:?}/usr" "${RECIPE_TEST_OTHER_MOUNT:?}/usr"
            echo '{"copied":true,"relation":"behind","note":"Root B is a copy of the running system now (stand-in)."}'
            ;;
        fail)
            echo '{"schema_version":1,"class":null,"code":1,"message":"no room in root B (stand-in)"}' >&2
            exit 1
            ;;
        *)
            echo '{"copied":false,"relation":"same","note":null}'
            ;;
        esac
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
        let mut command = self.bare();
        command
            .arg("--system")
            .args(args)
            .arg("--recipes-path")
            .arg(&self.recipes);
        command
    }

    /// The same without arguments.
    fn bare(&self) -> Command {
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
            .env_remove("RECIPE_TEST_PREPARE")
            .env("RECIPE_TEST_STATUS_EXTRA", "")
            .env("RECIPE_TEST_STATUS_AFTER", "")
            .env("RECIPE_TEST_STATUS_CHECKED", "")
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
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        if as_root() {
            command.uid(NOBODY).gid(NOBODY);
        }
        command
    }

    /// Run the system route and require success; returns its diagnostics.
    fn run(&self, args: &[&str]) -> String {
        let output = self.command(args).output().expect("cannot start recipe");
        assert_success(&output);
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    /// Write the recipe `name`, one file `share/NAME/a.txt` holding `text`.
    fn recipe(&self, name: &str, version: &str, text: &str) {
        write_recipe(
            &self.recipes,
            name,
            &DEMO
                .replace("demo", name)
                .replace("\"1.0\"", &format!("\"{version}\""))
                .replace("one", text),
        );
        give(&self.recipes);
    }

    /// Make the fixture root `to` what the fixture root `from` is, as a copy
    /// does.
    fn copy(&self, from: &Path, to: &Path) {
        let _ = std::fs::remove_dir_all(to.join("usr"));
        if from.join("usr").exists() {
            let status = Command::new("cp")
                .arg("-a")
                .args([from.join("usr"), to.join("usr")])
                .status()
                .unwrap();
            assert!(status.success(), "cp ended {status}");
        }
    }

    /// The names of `root`'s receipt with their versions.
    fn held(&self, root: &Path) -> Vec<String> {
        let text = std::fs::read(root.join("usr/lib/recipe/system.json")).unwrap_or_default();
        let receipt: serde_json::Value = serde_json::from_slice(&text).unwrap_or_default();
        receipt["packages"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, package)| format!("{name} {}", package["version"].as_str().unwrap()))
            .collect()
    }

    /// The A/B record: each change's action and package.
    fn waiting(&self) -> Vec<String> {
        let text = std::fs::read(self.base.join("data/recipe/other-root.json")).unwrap();
        let record: serde_json::Value = serde_json::from_slice(&text).unwrap();
        let mut changes: Vec<String> = record["changes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|change| {
                format!(
                    "{} {}",
                    change["action"].as_str().unwrap(),
                    change["package"].as_str().unwrap()
                )
            })
            .collect();
        changes.sort();
        changes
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
        3,
        "the change must run recab other-prepare, other-check and other-written once each:\n{}",
        marks.join("\n")
    );
    let check = mark(&marks, "other-check");
    let written = mark(&marks, "other-written");
    assert!(
        marks[0].starts_with("other-prepare ")
            && marks[0].contains("/run/lock/recab.lock change-lock=held"),
        "recab other-prepare must come first, under both locks:\n{}",
        marks.join("\n")
    );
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

#[test]
fn a_change_goes_onto_the_copy_recab_makes_first() {
    let f = Fixture::new();
    // The booted root has a program the other one lacks: it is behind.
    f.recipe("base-tool", "1.0", "tool");
    f.run(&["install", "base-tool"]);
    f.copy(&f.other, &f.booted);
    std::fs::remove_dir_all(f.other.join("usr")).unwrap();
    std::fs::remove_file(&f.log).unwrap();
    // As if base-tool had been installed and started long ago.
    std::fs::remove_file(f.base.join("data/recipe/other-root.json")).unwrap();

    // What only reads, and a name nobody knows, cost no copy.
    for args in [
        &["installed"][..],
        &["state", "demo"],
        &["updates"],
        &["history"],
        &["list"],
    ] {
        let mut command = f.command(args);
        command.env("RECIPE_TEST_PREPARE", "copy");
        assert_success(&command.output().unwrap());
    }
    let mut unknown = f.command(&["install", "no-such-program"]);
    unknown.env("RECIPE_TEST_PREPARE", "copy");
    assert!(!unknown.output().unwrap().status.success());
    assert!(f.marks().is_empty(), "{}", f.marks().join("\n"));
    assert!(f.held(&f.other).is_empty());

    // A failure there leaves the root as it was, with recab's own words.
    let mut command = f.command(&["install", "demo"]);
    let output = command.env("RECIPE_TEST_PREPARE", "fail").output().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not begun: no room in root B (stand-in)"),
        "{stderr}"
    );
    assert!(f.held(&f.other).is_empty());

    let mut command = f.command(&["install", "demo"]);
    let output = command.env("RECIPE_TEST_PREPARE", "copy").output().unwrap();
    assert_success(&output);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Root B is a copy of the running system now (stand-in)."),
        "{stderr}"
    );
    // The receipt read after the copy has the program the copy brought.
    assert_eq!(f.held(&f.other), ["base-tool 1.0", "demo 1.0"]);
}

#[test]
fn a_change_dropped_on_purpose_stays_dropped() {
    let f = Fixture::new();
    f.run(&["install", "demo"]);
    let record = f.base.join("data/recipe/other-root.json");
    let text: serde_json::Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    let written_at = text["changes"][0]["written_at"].as_u64().unwrap();
    let recab = f.booted.join("var/lib/recab");
    std::fs::create_dir_all(&recab).unwrap();
    let base = |before: u64| {
        std::fs::write(
            recab.join("base.json"),
            format!("{{\"schema_version\":1,\"discarded_before\":{before}}}"),
        )
        .unwrap();
        give(&f.booted);
    };

    // Dropped before this change was made: a copy wiped it, and the next
    // change makes it again first. (A report settles too, but reads the
    // system's own store, not this fixture's.)
    f.recipe("next", "1.0", "next");
    base(written_at - 1);
    f.copy(&f.booted, &f.other);
    f.run(&["install", "next"]);
    assert_eq!(f.held(&f.other), ["demo 1.0", "next 1.0"]);

    // Dropped with it: only what is asked for now is written.
    base(written_at + 3600);
    f.copy(&f.booted, &f.other);
    let stderr = f.run(&["install", "next"]);
    assert!(
        stderr.contains("The waiting install of demo was dropped on purpose"),
        "{stderr}"
    );
    assert_eq!(f.held(&f.other), ["next 1.0"]);
    assert_eq!(f.waiting(), ["install next"]);
}

#[test]
fn replay_puts_back_exactly_the_recorded_recipes() {
    let f = Fixture::new();
    f.recipe("old-tool", "1.0", "old");
    f.run(&["install", "old-tool"]);
    f.copy(&f.other, &f.booted);
    // The other root's own changes: a program more, one less, and one that a
    // clash decided against.
    f.recipe("unwanted", "1.0", "unwanted");
    f.run(&["install", "demo", "unwanted"]);
    f.run(&["remove", "old-tool"]);
    assert_eq!(f.held(&f.other), ["demo 1.0", "unwanted 1.0"]);
    let receipt = f.base.join("receipt.json");
    std::fs::copy(f.other.join("usr/lib/recipe/system.json"), &receipt).unwrap();
    let plan = f.base.join("plan.json");
    std::fs::write(
        &plan,
        r#"{"schema_version":1,"put_back":["demo"],"remove":["old-tool"],"drop":["unwanted"]}"#,
    )
    .unwrap();
    give(&f.base);
    // The recipe moves on, and the copy takes the other root's changes.
    f.recipe("demo", "2.0", "two");
    f.copy(&f.booted, &f.other);
    std::fs::remove_file(&f.log).unwrap();
    let replay = || {
        let mut command = f.bare();
        command
            .args(["replay", "--machine-events", "--receipt"])
            .arg(&receipt)
            .arg("--plan")
            .arg(&plan);
        command.output().unwrap()
    };

    assert_success(&replay());
    assert_eq!(f.held(&f.other), ["demo 1.0"]);
    assert_eq!(std::fs::read_to_string(&f.written).unwrap(), "one\n");
    assert_eq!(f.waiting(), ["install demo", "remove old-tool"]);
    let marks = f.marks();
    assert_eq!(marks.len(), 2, "{}", marks.join("\n"));
    mark(&marks, "other-check");
    mark(&marks, "other-written");

    // Run again after a cut-off: what is in the root stays, and the record
    // that was not written yet follows.
    std::fs::write(
        f.base.join("data/recipe/other-root.json"),
        r#"{"schema_version":1,"changes":[]}"#,
    )
    .unwrap();
    give(&f.base);
    std::fs::remove_file(&f.log).unwrap();
    assert_success(&replay());
    assert_eq!(f.held(&f.other), ["demo 1.0"]);
    assert_eq!(f.waiting(), ["install demo", "remove old-tool"]);
    assert!(f.marks().is_empty(), "{}", f.marks().join("\n"));

    // Without the recorded recipe it fails by name; 2.0 does not take its place.
    std::fs::remove_dir_all(f.base.join("data/recipe/system-kept")).unwrap();
    f.copy(&f.booted, &f.other);
    let output = replay();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("the recipe demo 1.0 was installed from is no longer on this computer"),
        "{stderr}"
    );
    assert!(f.held(&f.other).is_empty());
}

/// What `recab status` adds about the two roots: A is booted, B is the other.
fn apart(relation: &str, mode: &str, changes: serde_json::Value) -> String {
    let status = serde_json::json!({"relation": relation, "changes": changes,
        "by_hand_checked": false, "booted_is_default": true, "unfinished": null,
        "relation_note": (relation == "unknown").then_some("No record of a copy (stand-in)."),
        "copy_when": {"mode": mode, "days": null, "due": null}})
    .to_string();
    format!(",{}", &status[1..status.len() - 1])
}

fn change(root: &str, name: &str, action: &str, from: &str, to: &str) -> serde_json::Value {
    let version = |v: &str| (!v.is_empty()).then(|| v.to_owned());
    serde_json::json!({"root": root,
        "kind": if name == "base" { "release" } else { "package" }, "name": name,
        "action": action, "from": version(from), "to": version(to),
        "by_hand": false, "count": 1})
}

/// What the running root A got since the last copy.
fn running_got() -> Vec<serde_json::Value> {
    vec![
        change("A", "base", "updated", "1.2", "1.3"),
        change("A", "firefox", "updated", "140.1", "140.2"),
        change("A", "micro", "installed", "", "2.0"),
        change("A", "nano", "removed", "8", ""),
    ]
}

fn run_with(f: &Fixture, extra: &str, args: &[&str]) -> std::process::Output {
    f.command(args)
        .env("RECIPE_TEST_STATUS_EXTRA", extra)
        .stdout(Stdio::piped())
        .output()
        .expect("cannot start recipe")
}

#[test]
fn a_change_pauses_when_the_other_root_lacks_something_and_writes_nothing() {
    let f = Fixture::new();
    let behind = apart("behind", "days", serde_json::json!(running_got()));
    let mut both = running_got();
    both.push(change("B", "htop", "installed", "", "3.4"));
    let both = apart("both", "before-change", serde_json::json!(both));
    let unknown = apart("unknown", "before-change", serde_json::json!(running_got()));
    let cases = [
        (
            "behind",
            &behind,
            vec![
                "Root B does not have everything the running root A has.",
                "  Not in B: release 1.3 (B has 1.2); firefox 140.2 (B has 140.1); micro 2.0; nano, removed in A",
                "  Files changed by hand were not checked; 'sudo recab changes' looks at them.",
                "If you change B now and start it, you will not have these there.",
                "  Copy A to B first:   sudo recab copy",
            ],
            serde_json::json!("recab copy"),
            serde_json::Value::Null,
        ),
        (
            "both",
            &both,
            vec![
                "Roots A and B each have changes the other lacks.",
                "  Only in B: htop 3.4",
                "  Bring both together: sudo recab combine",
            ],
            serde_json::Value::Null,
            serde_json::json!("recab combine"),
        ),
        (
            "unknown",
            &unknown,
            vec![
                "Root B does not have everything the running root A has.",
                "  No record of a copy (stand-in).",
                "  Look first:          sudo recab changes",
                "sudo recab copy --discard-changes",
            ],
            serde_json::Value::Null,
            serde_json::Value::Null,
        ),
    ];
    for (relation, extra, lines, copy, combine) in cases {
        for args in [["install", "demo"], ["update", "demo"], ["remove", "demo"]] {
            let output = run_with(&f, extra, &args);
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            assert_eq!(
                output.status.code(),
                Some(21),
                "{relation} {args:?}: {stderr}"
            );
            for line in &lines {
                assert!(stderr.contains(line), "{args:?}: no {line:?} in:\n{stderr}");
            }
            let answer: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            let failure = &answer["failure"];
            assert_eq!(failure["class"], "other_root_behind", "{answer}");
            assert_eq!(failure["code"], 21, "{answer}");
            let facts = &failure["other_root_behind"];
            assert_eq!(facts["other_root"], "B");
            assert_eq!(facts["running_root"], "A");
            assert_eq!(facts["relation"], relation);
            assert_eq!(facts["by_hand_checked"], false);
            assert_eq!(facts["missing"], serde_json::json!(running_got()));
            assert_eq!(
                facts["only_other"].as_array().unwrap().len(),
                usize::from(relation == "both")
            );
            assert_eq!(facts["copy"], copy, "{answer}");
            assert_eq!(facts["combine"], combine, "{answer}");
            assert_eq!(facts["go_on"], "--without-copy");
        }
    }
    // A front end's own flags are not part of the line a person types.
    let report = f.base.join("report.json").display().to_string();
    for json_output in [
        vec!["--json-output".to_owned(), report.clone()],
        vec![format!("--json-output={report}")],
    ] {
        let mut args = vec![
            "install",
            "demo",
            "--machine-events",
            "--stop-on-stdin-close",
        ];
        args.extend(json_output.iter().map(String::as_str));
        // Standard input stays open as a front end holds it: closed, it asks
        // for a stop.
        let mut child = f
            .command(&args)
            .env("RECIPE_TEST_STATUS_EXTRA", &behind)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("cannot start recipe");
        let held = child.stdin.take();
        let output = child.wait_with_output().expect("cannot wait for recipe");
        drop(held);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(21), "{args:?}: {stderr}");
        let failed = stderr
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .rfind(|event| event["event"] == "failed")
            .unwrap_or_else(|| panic!("no failed event: {stderr}"));
        assert_eq!(failed["class"], "other_root_behind", "{failed}");
        let message = failed["message"].as_str().unwrap();
        let go_on = message.lines().last().unwrap();
        assert!(
            go_on.starts_with("  Go on as it is:      sudo recipe --system install demo")
                && go_on.ends_with("--without-copy"),
            "{message}"
        );
        for gone in ["--machine-events", "--json-output", "--stop-on-stdin-close"] {
            assert!(!go_on.contains(gone), "{message}");
        }
    }
    assert!(!f.marks().is_empty(), "the check was not tried");
    assert!(!f.written.exists(), "the change was written");
    assert!(
        f.marks().iter().all(|line| line.starts_with("changes ")),
        "a write was marked: {:?}",
        f.marks()
    );
    assert!(!f.other.join("usr").exists(), "the other root was written");
}

#[test]
fn without_copy_goes_on_and_other_relations_do_not_pause() {
    let behind = apart("behind", "days", serde_json::json!(running_got()));
    let f = Fixture::new();
    let output = run_with(&f, &behind, &["install", "demo", "--without-copy"]);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_success(&output);
    assert!(f.written.is_file(), "{stderr}");
    assert!(
        f.marks().iter().all(|line| !line.starts_with("changes ")),
        "--without-copy ran the check: {:?}",
        f.marks()
    );
    assert!(
        stderr.contains("recipe: warning: Root B does not have everything"),
        "{stderr}"
    );

    let other_only = serde_json::json!([change("B", "htop", "installed", "", "3.4")]);
    for extra in [
        apart("behind", "before-change", serde_json::json!(running_got())),
        apart("same", "days", serde_json::json!([])),
        apart("ahead", "days", other_only.clone()),
        apart("unknown", "days", other_only),
    ] {
        let f = Fixture::new();
        let output = run_with(&f, &extra, &["install", "demo"]);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_success(&output);
        assert!(f.written.is_file(), "{extra}: {stderr}");
        assert!(
            !stderr.contains("you will not have these there"),
            "{extra}: {stderr}"
        );
    }

    // Software of one user has no copy to go without.
    let cmdline = f.base.join("cmdline-plain");
    std::fs::write(&cmdline, "console=ttyS0\n").unwrap();
    give(&cmdline);
    let output = f
        .bare()
        .args(["install", "demo", "--without-copy"])
        .env("RECIPE_KERNEL_CMDLINE", &cmdline)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("belongs to system changes"), "{stderr}");
}

/// `status` (from [`apart`]) as recab gives it after a full check.
fn checked(status: String) -> String {
    status.replace(r#""by_hand_checked":false"#, r#""by_hand_checked":true"#)
}

/// The marks' verbs, in the order they ran.
fn verbs(f: &Fixture) -> Vec<String> {
    f.marks()
        .iter()
        .map(|line| line.split(' ').next().unwrap().to_owned())
        .collect()
}

/// Cut `install demo` off at `at` (`RECIPE_TEST_ABORT_AT`).
fn cut_off_install(f: &Fixture, at: &str) {
    let output = f
        .command(&["install", "demo"])
        .env("RECIPE_TEST_ABORT_AT", at)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(86),
        "the change was not cut off (build with --features test-hooks):\n{stderr}"
    );
    // Keep only the stand-in's line of the write that was cut off.
    let check = f
        .marks()
        .into_iter()
        .rfind(|line| line.starts_with("other-check "))
        .expect("the cut-off change ran no other-check");
    std::fs::write(&f.log, check + "\n").unwrap();
}

#[test]
fn a_cut_off_change_is_finished_before_the_pause() {
    let f = Fixture::new();
    f.recipe("second", "1.0", "two");
    cut_off_install(&f, "committing:1");
    let mut changes = running_got();
    changes.push(change("B", "demo", "installed", "", "1.0"));
    let both = apart("both", "before-change", serde_json::json!(changes));
    let output = f
        .command(&["install", "second"])
        .env("RECIPE_TEST_STATUS_EXTRA", &both)
        .env("RECIPE_TEST_STATUS_CHECKED", checked(both.clone()))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(21), "{stderr}");
    assert!(stderr.contains("each have changes"), "{stderr}");
    assert_eq!(f.held(&f.other), ["demo 1.0"], "{stderr}");
    assert_eq!(f.waiting(), ["install demo"]);
    assert_eq!(
        verbs(&f),
        [
            "other-check",
            "other-check",
            "other-written",
            "changes",
            "other-prepare"
        ],
        "{stderr}"
    );
}

#[test]
fn a_cut_off_change_leaves_a_root_that_is_only_behind_to_be_copied() {
    let f = Fixture::new();
    // The booted root has a program the other one lacks: it is behind.
    f.recipe("base-tool", "1.0", "tool");
    f.run(&["install", "base-tool"]);
    f.copy(&f.other, &f.booted);
    std::fs::remove_dir_all(f.other.join("usr")).unwrap();
    std::fs::remove_file(f.base.join("data/recipe/other-root.json")).unwrap();
    // Cut off before the commit point: undone, so B has nothing of its own.
    cut_off_install(&f, "staging:1");
    let behind = apart("behind", "before-change", serde_json::json!(running_got()));
    let output = f
        .command(&["install", "demo"])
        .env("RECIPE_TEST_STATUS_EXTRA", behind)
        .env("RECIPE_TEST_PREPARE", "copy")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_success(&output);
    assert_eq!(f.held(&f.other), ["base-tool 1.0", "demo 1.0"], "{stderr}");
    assert_eq!(
        verbs(&f),
        [
            "other-check",
            "other-check",
            "other-written",
            "other-prepare",
            "other-check",
            "other-written"
        ],
        "{stderr}"
    );
}

#[test]
fn a_record_that_did_not_look_at_hand_changes_is_checked_before_a_pause() {
    // A file of B changed by hand and since restored: B is only behind.
    let f = Fixture::new();
    std::fs::create_dir_all(f.booted.join("usr")).unwrap();
    let mut changes = running_got();
    changes.push(change("B", "htop", "installed", "", "3.4"));
    let both = apart("both", "before-change", serde_json::json!(changes));
    let behind = apart("behind", "before-change", serde_json::json!(running_got()));
    let output = f
        .command(&["install", "demo"])
        .env("RECIPE_TEST_STATUS_EXTRA", &both)
        .env("RECIPE_TEST_STATUS_CHECKED", checked(behind))
        .env("RECIPE_TEST_PREPARE", "copy")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_success(&output);
    assert!(
        stderr.contains("Comparing roots A and B, files changed by hand included..."),
        "{stderr}"
    );
    let marks = f.marks();
    assert!(
        marks[0].starts_with("changes fd9=")
            && marks[0].contains("/run/lock/recab.lock ")
            && !marks[0].contains("change-lock=held"),
        "the check gets recab's lock and no change lock: {marks:?}"
    );
    assert_eq!(
        verbs(&f),
        ["changes", "other-prepare", "other-check", "other-written"],
        "{stderr}"
    );

    // Waiting days, B changed by hand since the last check: not only behind.
    let f = Fixture::new();
    let first = apart("behind", "days", serde_json::json!(running_got()));
    let found = apart("both", "days", serde_json::json!(changes));
    let output = f
        .command(&["install", "demo"])
        .env("RECIPE_TEST_STATUS_EXTRA", first)
        .env("RECIPE_TEST_STATUS_CHECKED", checked(found))
        .stdout(Stdio::piped())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(21), "{stderr}");
    assert!(!stderr.contains("were not checked"), "{stderr}");
    let answer: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let facts = &answer["failure"]["other_root_behind"];
    assert_eq!(facts["relation"], "both", "{answer}");
    assert_eq!(facts["combine"], "recab combine", "{answer}");
    assert_eq!(facts["copy"], serde_json::Value::Null, "{answer}");
    assert_eq!(facts["by_hand_checked"], true, "{answer}");
    assert_eq!(verbs(&f), ["changes"], "{stderr}");
    assert!(!f.other.join("usr").exists(), "the other root was written");
}

/// The full check of `recab other-prepare` can find changes the first look
/// did not know of: then the command ends without a question.
#[test]
fn a_difference_found_by_other_prepare_stops_the_change_under_the_locks() {
    let f = Fixture::new();
    let first = apart("behind", "before-change", serde_json::json!(running_got()));
    let mut found = running_got();
    found.push(change("B", "htop", "installed", "", "3.4"));
    let after = apart("both", "before-change", serde_json::json!(found));
    let output = f
        .command(&["install", "demo"])
        .env("RECIPE_TEST_STATUS_EXTRA", first)
        .env("RECIPE_TEST_STATUS_AFTER", after)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(21), "{stderr}");
    assert!(stderr.contains("each have changes"), "{stderr}");
    let marks = f.marks();
    assert!(
        marks.len() == 1 && marks[0].starts_with("other-prepare "),
        "{marks:?}"
    );
    assert!(!f.other.join("usr").exists(), "the other root was written");
}
