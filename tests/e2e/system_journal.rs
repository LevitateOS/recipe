//! Journalled system changes (`recipe --system --root DIR`): an interrupted
//! change is reported, then undone or finished by `recover` (or by the next
//! change), and `--abandon` plus a plain retry take up what was put in place.
//!
//! These are end-to-end runs of the `recipe` binary on a temporary root,
//! with recipes that start no program (they run as confined host processes;
//! no Ginux, no image, no sudo).
//!
//! # Preconditions
//!
//! Missing preconditions are failures, never skipped tests:
//!
//! - the binary under test is built with the `test-hooks` feature
//!   (`cargo test --features test-hooks --test e2e system_journal::`). It
//!   gives `RECIPE_TEST_ABORT_AT=staging:N|committing:N`, which ends the
//!   process after the Nth step of a change, and `RECIPE_TEST_FREE_BYTES=N`,
//!   which stands for the free space. The shipped binary has neither;
//! - `/dev/shm` is a writable tmpfs on another filesystem than the folder
//!   the fixtures are made in (`TMPDIR`, else `/tmp`): the space case needs
//!   a root that a payload file is copied into, not moved;
//! - the runner is a normal user, or root: as root, every `recipe` command
//!   runs as uid and gid 65534 from a copy of the binary in the fixture (a
//!   system change as root would use the computer's `/var/lib/recipe`).
use super::*;
use std::collections::BTreeMap;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Output;

/// The exit status of a run the test hook stopped.
const STOPPED: i32 = 86;
const NOBODY: u32 = 65534;

fn require_hooks() {
    if !cfg!(feature = "test-hooks") {
        panic!(
            "the system_journal cases need the test hooks: run `cargo test --features test-hooks --test e2e system_journal::` (see the header of tests/e2e/system_journal.rs)"
        );
    }
}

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

struct Fixture {
    _dir: TempDir,
    _shm: Option<TempDir>,
    base: PathBuf,
    recipes: PathBuf,
    root: PathBuf,
    bin: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::make(false)
    }

    /// A fixture whose root is on `/dev/shm`, another filesystem than the
    /// producer's state: payload files are copied into it.
    fn on_shm() -> Self {
        Self::make(true)
    }

    fn make(shm: bool) -> Self {
        require_hooks();
        let (dir, recipes) = create_test_env();
        let base = dir.path().to_path_buf();
        let (shm_dir, root) = if shm {
            let shm_dir = tempfile::Builder::new()
                .prefix("recipe-e2e-root-")
                .tempdir_in("/dev/shm")
                .expect("precondition: /dev/shm must be a writable tmpfs (see the header)");
            let root = shm_dir.path().join("root");
            let shm_dev = std::fs::metadata(shm_dir.path()).unwrap().dev();
            let base_dev = std::fs::metadata(&base).unwrap().dev();
            assert_ne!(
                shm_dev,
                base_dev,
                "precondition: the fixtures ({}) must be on another filesystem than /dev/shm; set TMPDIR to a folder on a disk (see the header)",
                base.display()
            );
            (Some(shm_dir), root)
        } else {
            (None, base.join("root"))
        };
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bin = if as_root() {
            let copy = base.join("bin/recipe");
            std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
            std::fs::copy(recipe_bin(), &copy).unwrap();
            copy
        } else {
            recipe_bin()
        };
        let fixture = Self {
            _dir: dir,
            _shm: shm_dir,
            base,
            recipes,
            root,
            bin,
        };
        fixture.give_all();
        fixture
    }

    fn give_all(&self) {
        give(&self.base);
        if let Some(shm) = &self._shm {
            give(shm.path());
        }
    }

    fn recipe(&self, name: &str, version: &str, body: &str) {
        write_recipe(
            &self.recipes,
            name,
            &format!(
                "const RECIPE_API = 1;\nconst NEEDS = #{{ outputs: #{{ \"package\": \"directory\" }} }};\nconst PACKAGE = #{{ name: \"{name}\", version: \"{version}\", description: \"journal fixture\" }};\nfn build(src, out) {{\n{body}\n}}\n"
            ),
        );
        give(&self.recipes);
    }

    /// `recipe --system --root ROOT ARGS...` with `env`, as the fixture's
    /// user, its own package root (from XDG_DATA_HOME) and recipes.
    fn system(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut command = Command::new(&self.bin);
        for gone in GONE_VARIABLES {
            command.env_remove(gone);
        }
        command
            .env_remove("RECIPE_WORKER_BIN")
            .env_remove("RECIPE_TEST_ABORT_AT")
            .env_remove("RECIPE_TEST_FREE_BYTES")
            .current_dir(&self.base)
            .env("HOME", &self.base)
            .env("XDG_DATA_HOME", self.base.join("data"))
            .env("XDG_STATE_HOME", self.base.join("state"))
            .env("XDG_CONFIG_HOME", self.base.join("config"))
            .env("XDG_CACHE_HOME", self.base.join("cache"))
            .env("RECIPE_MIRRORS", "")
            .arg("--system")
            .arg("--root")
            .arg(&self.root)
            .args(args)
            .arg("--recipes-path")
            .arg(&self.recipes)
            .stdin(std::process::Stdio::null());
        for (key, value) in env {
            command.env(key, value);
        }
        if as_root() {
            command.uid(NOBODY).gid(NOBODY);
        }
        command.output().expect("cannot start recipe")
    }

    fn ok(&self, args: &[&str]) -> serde_json::Value {
        let output = self.system(args, &[]);
        assert_success(&output);
        last_json(&output)
    }

    fn tree(&self) -> BTreeMap<String, String> {
        tree(&self.root)
    }

    /// Make the root a copy of `snapshot`.
    fn reset(&self, snapshot: &Path) {
        std::fs::remove_dir_all(&self.root).unwrap();
        copy_tree(snapshot, &self.root);
        give(&self.root);
    }

    fn snapshot(&self, name: &str) -> PathBuf {
        let to = self.base.join("snapshots").join(name);
        copy_tree(&self.root, &to);
        to
    }

    fn journal(&self) -> PathBuf {
        self.root.join("usr/lib/recipe/change.json")
    }

    /// Says which process makes a change now: `PID START`.
    fn holder_path(&self) -> PathBuf {
        self.base.join("data/recipe/system-producer/change.holder")
    }
}

fn last_json(output: &Output) -> serde_json::Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
        .unwrap_or_else(|| {
            panic!(
                "no JSON on stdout\nstdout:\n{stdout}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
    serde_json::from_str(line).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Every path under `root` with its kind, mode and content (digest or link).
fn tree(root: &Path) -> BTreeMap<String, String> {
    use sha2::{Digest, Sha256};
    let mut found = BTreeMap::new();
    for entry in walkdir::WalkDir::new(root).min_depth(1).follow_links(false) {
        let entry = entry.unwrap();
        let md = entry.path().symlink_metadata().unwrap();
        let relative = entry
            .path()
            .strip_prefix(root)
            .unwrap()
            .display()
            .to_string();
        let mode = md.mode() & 0o7777;
        let value = if md.is_dir() {
            format!("dir {mode:o}")
        } else if md.file_type().is_symlink() {
            format!(
                "link -> {}",
                std::fs::read_link(entry.path()).unwrap().display()
            )
        } else {
            let mut bytes = std::fs::read(entry.path()).unwrap();
            if relative.ends_with("system-history.jsonl") {
                // The same changes, at another time.
                bytes = String::from_utf8(bytes)
                    .unwrap()
                    .lines()
                    .map(|line| {
                        let mut entry: serde_json::Value = serde_json::from_str(line).unwrap();
                        entry.as_object_mut().unwrap().remove("at").unwrap();
                        format!("{entry}\n")
                    })
                    .collect::<String>()
                    .into_bytes();
            }
            format!("file {mode:o} {}", hex::encode(Sha256::digest(&bytes)))
        };
        found.insert(relative, value);
    }
    found
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in walkdir::WalkDir::new(from).min_depth(1).follow_links(false) {
        let entry = entry.unwrap();
        let dest = to.join(entry.path().strip_prefix(from).unwrap());
        let md = entry.path().symlink_metadata().unwrap();
        if md.is_dir() {
            std::fs::create_dir(&dest).unwrap();
        } else if md.file_type().is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(entry.path()).unwrap(), &dest).unwrap();
            continue;
        } else {
            std::fs::copy(entry.path(), &dest).unwrap();
        }
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(md.mode() & 0o7777))
            .unwrap();
    }
}

fn diff(a: &BTreeMap<String, String>, b: &BTreeMap<String, String>) -> String {
    let keys: std::collections::BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    keys.into_iter()
        .filter(|k| a.get(*k) != b.get(*k))
        .map(|k| format!("  {k}: {:?} / {:?}\n", a.get(k), b.get(k)))
        .collect()
}

const DEMO_V1: &str = r#"
    mkdir(out + "/share/demo/dir1");
    write_file(out + "/share/demo/a.txt", "one\n");
    write_file(out + "/share/demo/b.txt", "two\n");
    write_file(out + "/share/demo/old.txt", "old\n");
    write_file(out + "/share/demo/dir1/x", "x\n");
    ln("b.txt", out + "/share/demo/s");
    ln("a.txt", out + "/share/demo/link");
"#;

/// The second version changes a file into a folder, a folder into a file
/// and a link into a folder, changes a file, adds one, retargets a link and
/// drops a file.
const DEMO_V2: &str = r#"
    mkdir(out + "/share/demo/a.txt");
    mkdir(out + "/share/demo/s");
    write_file(out + "/share/demo/a.txt/inner", "inner\n");
    write_file(out + "/share/demo/b.txt", "two, second version\n");
    write_file(out + "/share/demo/c.txt", "three\n");
    write_file(out + "/share/demo/dir1", "dir1 is a file now\n");
    write_file(out + "/share/demo/s/y", "y\n");
    ln("c.txt", out + "/share/demo/link");
"#;

const PLAIN_V1: &str = r#"
    mkdir(out + "/share/plain");
    write_file(out + "/share/plain/a", "a one\n");
    write_file(out + "/share/plain/b", "b stays\n");
    write_file(out + "/share/plain/gone", "dropped in the second version\n");
"#;

const PLAIN_V2: &str = r#"
    mkdir(out + "/share/plain");
    write_file(out + "/share/plain/a", "a two\n");
    write_file(out + "/share/plain/b", "b stays\n");
    write_file(out + "/share/plain/c", "c is new\n");
"#;

const FRESH: &str = r#"
    mkdir(out + "/share/fresh/sub");
    write_file(out + "/share/fresh/p", "p\n");
    write_file(out + "/share/fresh/sub/q", "q\n");
    ln("p", out + "/share/fresh/r");
"#;

/// The trees before and after `args` run on the fixture's current root,
/// with the root left as it was before.
fn before_and_after(
    f: &Fixture,
    args: &[&str],
    prepare: impl Fn(),
) -> (PathBuf, BTreeMap<String, String>, BTreeMap<String, String>) {
    let snapshot = f.snapshot(&format!("before-{}", args.join("-")));
    let before = f.tree();
    prepare();
    f.ok(args);
    let after = f.tree();
    assert!(
        !after.contains_key("usr/lib/recipe/change.json"),
        "a finished change leaves no journal"
    );
    f.reset(&snapshot);
    (snapshot, before, after)
}

/// Run `args` with the hook at `phase:n`. None when the change finished
/// (n is past the phase's last step).
fn stop_at(f: &Fixture, args: &[&str], phase: &str, n: usize) -> Option<Output> {
    let at = format!("{phase}:{n}");
    let output = f.system(args, &[("RECIPE_TEST_ABORT_AT", &at)]);
    if output.status.success() {
        return None;
    }
    assert_eq!(
        output.status.code(),
        Some(STOPPED),
        "{args:?} at {at} failed instead of stopping:\n{}",
        stderr(&output)
    );
    Some(output)
}

#[test]
fn journal_every_step_of_an_update_with_type_changes() {
    let f = Fixture::new();
    f.recipe("demo", "1.0", DEMO_V1);
    f.ok(&["install", "demo"]);
    let args = ["update", "demo"];
    let (snapshot, before, after) =
        before_and_after(&f, &args, || f.recipe("demo", "2.0", DEMO_V2));
    assert!(after["usr/lib/recipe/profile/share/demo/a.txt"].starts_with("dir"));
    assert!(after["usr/lib/recipe/profile/share/demo/dir1"].starts_with("file"));
    assert!(after["usr/lib/recipe/profile/share/demo/s"].starts_with("dir"));
    for phase in ["staging", "committing"] {
        let mut n = 1;
        loop {
            assert!(n < 500, "{phase} never finished");
            let Some(_) = stop_at(&f, &args, phase, n) else {
                assert!(
                    n > 1,
                    "the change ran to its end with RECIPE_TEST_ABORT_AT={phase}:1: the binary under test has no test hooks (build with --features test-hooks; see the header)"
                );
                assert_eq!(f.tree(), after, "the change after its last {phase} step");
                eprintln!(
                    "{phase}: stopped and recovered after each of {} steps",
                    n - 1
                );
                f.reset(&snapshot);
                break;
            };
            // The report changes nothing, and names the change.
            let stopped = f.tree();
            assert!(stopped.contains_key("usr/lib/recipe/change.json"));
            let report = f.ok(&["installed"]);
            assert_eq!(report["system_change"]["operation"], "update demo");
            assert_eq!(report["system_change"]["state"], "interrupted");
            assert_eq!(
                report["system_change"]["message"],
                format!(
                    "A system change (update demo) was interrupted. Run 'recipe --system --root {} recover' to undo or finish it; the next system change does this too.",
                    f.root.display()
                )
            );
            assert_eq!(
                f.tree(),
                stopped,
                "a report at {phase}:{n} changed the root"
            );
            let recovered = f.ok(&["recover"]);
            let word = recovered["recovered"].as_str().unwrap().to_owned();
            let now = f.tree();
            match word.as_str() {
                "undone" => {
                    assert_eq!(phase, "staging", "committing:{n} was undone");
                    assert_eq!(
                        recovered["message"],
                        "An interrupted system change (update demo) was undone. Nothing of it had been put in place."
                    );
                    assert!(
                        now == before,
                        "staging:{n}: the undone root differs from before:\n{}",
                        diff(&now, &before)
                    );
                }
                "finished" | "done" => {
                    assert_eq!(phase, "committing", "staging:{n} was {word}");
                    if word == "finished" {
                        assert_eq!(
                            recovered["message"],
                            "An interrupted system change (update demo) was finished."
                        );
                    }
                    assert!(
                        now == after,
                        "committing:{n}: the finished root differs from after:\n{}",
                        diff(&now, &after)
                    );
                }
                other => panic!("{phase}:{n}: recover did {other}"),
            }
            f.reset(&snapshot);
            n += 1;
        }
    }
}

#[test]
fn journal_report_leaves_a_running_change_alone() {
    let f = Fixture::new();
    f.recipe("demo", "1.0", DEMO_V1);
    f.ok(&["install", "demo"]);
    f.recipe("demo", "2.0", DEMO_V2);
    let args = ["update", "demo"];
    stop_at(&f, &args, "committing", 2)
        .expect("the hook stops the change (built with --features test-hooks?)");
    let stopped = f.tree();
    assert!(
        stopped.keys().any(|k| k.contains(".recipe-write-")),
        "the stopped change has staged files: {stopped:?}"
    );
    // The command that has the change lock lives (this process stands for
    // it): the change counts as running.
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let start = stat.rsplit_once(')').unwrap().1.split(' ').nth(20).unwrap();
    let ended = std::fs::read(f.holder_path()).unwrap();
    let namespace = std::fs::metadata("/proc/self/ns/pid").unwrap().ino();
    let holder = format!("{} {start}", std::process::id());
    std::fs::write(f.holder_path(), format!("{holder} {namespace}")).unwrap();
    let report = f.ok(&["installed"]);
    assert_eq!(report["system_change"]["state"], "running");
    assert_eq!(
        report["system_change"]["message"],
        "A system change (update demo) is running."
    );
    let state = f.ok(&["state", "demo"]);
    assert_eq!(state["system_change"]["state"], "running");
    assert_eq!(
        f.tree(),
        stopped,
        "a report removed a running change's files"
    );
    // Of another process-number namespace: not to be told from here.
    std::fs::write(f.holder_path(), format!("{holder} {}", namespace + 1)).unwrap();
    let report = f.ok(&["installed"]);
    assert_eq!(report["system_change"]["state"], "unknown");
    // The command that was stopped is gone.
    std::fs::write(f.holder_path(), ended).unwrap();
    let report = f.ok(&["installed"]);
    assert_eq!(report["system_change"]["state"], "interrupted");
    assert_eq!(f.tree(), stopped);
    // The next change finishes the interrupted one first, then runs.
    let again = f.system(&args, &[]);
    assert_success(&again);
    assert!(
        stderr(&again).contains("An interrupted system change (update demo) was finished."),
        "{}",
        stderr(&again)
    );
    let now = f.tree();
    assert!(!now.contains_key("usr/lib/recipe/change.json"));
    assert!(
        !now.keys()
            .any(|k| k.contains(".recipe-write-") || k.contains(".recipe-old-"))
    );
    let report = f.ok(&["installed"]);
    assert!(report.get("system_change").is_none());
    assert_eq!(report["packages"][0]["version"], "2.0");
}

#[test]
fn journal_abandon_then_retry() {
    let f = Fixture::new();
    f.recipe("plain", "1.0", PLAIN_V1);
    f.ok(&["install", "plain"]);
    let args = ["update", "plain"];
    let (snapshot, _, after) = before_and_after(&f, &args, || f.recipe("plain", "2.0", PLAIN_V2));
    let mut stops = 0;
    for phase in ["staging", "committing"] {
        for n in 1.. {
            if stop_at(&f, &args, phase, n).is_none() {
                f.reset(&snapshot);
                break;
            }
            stops += 1;
            let abandoned = f.ok(&["recover", "--abandon"]);
            let word = abandoned["recovered"].as_str().unwrap();
            assert!(
                word == "abandoned" || word == "done",
                "{phase}:{n}: {abandoned}"
            );
            let now = f.tree();
            assert!(!now.contains_key("usr/lib/recipe/change.json"));
            assert!(
                !now.keys()
                    .any(|k| k.contains(".recipe-write-") || k.ends_with("system.json.new")),
                "{phase}:{n}: --abandon left staged files: {now:?}"
            );
            let retry = f.system(&args, &[]);
            assert_success(&retry);
            let now = f.tree();
            assert!(
                now == after,
                "{phase}:{n}: the retry after --abandon differs from after:\n{}",
                diff(&now, &after)
            );
            f.reset(&snapshot);
        }
    }
    assert!(stops > 2, "the hook stopped the change {stops} times");
}

#[test]
fn journal_retry_without_a_journal() {
    let f = Fixture::new();
    f.recipe("plain", "1.0", PLAIN_V1);
    f.ok(&["install", "plain"]);
    f.recipe("plain", "2.0", PLAIN_V2);
    f.recipe("fresh", "1.0", FRESH);
    let update = ["update", "plain"];
    let (snapshot, _, after) = before_and_after(&f, &update, || {});
    // An update cut off at every step, then retried by a Recipe that finds
    // no journal: the files already put in place count as done.
    for phase in ["staging", "committing"] {
        for n in 1.. {
            if stop_at(&f, &update, phase, n).is_none() {
                f.reset(&snapshot);
                break;
            }
            std::fs::remove_file(f.journal()).unwrap();
            let retry = f.system(&update, &[]);
            assert_success(&retry);
            // Without the journal a retry that finds all of it in place writes
            // nothing, and so has nothing to add to Recipe's own records.
            let mut now = f.tree();
            for own in ["system-history.jsonl", "system-recipes.json"] {
                let own = format!("var/lib/recipe/{own}");
                now.insert(own.clone(), after[&own].clone());
            }
            assert!(
                now == after,
                "{phase}:{n}: the retry without a journal differs from after:\n{}",
                diff(&now, &after)
            );
            f.reset(&snapshot);
        }
    }
    // A new package cut off while committing: its files already in place
    // belong to no package, match exactly and are not folders, so they are
    // taken.
    let install = ["install", "fresh"];
    for n in 1.. {
        if stop_at(&f, &install, "committing", n).is_none() {
            break;
        }
        std::fs::remove_file(f.journal()).unwrap();
        let retry = f.system(&install, &[]);
        assert_success(&retry);
        let report = f.ok(&["installed"]);
        let fresh = report["packages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "fresh")
            .cloned();
        assert_eq!(
            fresh.map(|p| p["version"].clone()),
            Some(serde_json::json!("1.0")),
            "committing:{n}: {report}"
        );
        let profile = f.root.join("usr/lib/recipe/profile/share/fresh");
        assert_eq!(std::fs::read_to_string(profile.join("p")).unwrap(), "p\n");
        assert_eq!(
            std::fs::read_to_string(profile.join("sub/q")).unwrap(),
            "q\n"
        );
        assert_eq!(
            std::fs::read_link(profile.join("r")).unwrap(),
            Path::new("p")
        );
        assert!(!f.tree().keys().any(|k| k.contains(".recipe-write-")));
        f.reset(&snapshot);
    }
}

#[test]
fn journal_refuses_a_folder_that_holds_an_unowned_file() {
    let f = Fixture::new();
    f.recipe("demo", "1.0", DEMO_V1);
    f.ok(&["install", "demo"]);
    let local = f
        .root
        .join("usr/lib/recipe/profile/share/demo/dir1/local.conf");
    std::fs::write(&local, "an administrator's file\n").unwrap();
    give(&local);
    let before = f.tree();
    f.recipe("demo", "2.0", DEMO_V2);
    let output = f.system(&["update", "demo"], &[]);
    assert!(!output.status.success(), "the update was not refused");
    assert!(
        stderr(&output).contains(
            "/usr/lib/recipe/profile/share/demo/dir1 is a folder in this root and the new version needs a file there, but the folder holds /usr/lib/recipe/profile/share/demo/dir1/local.conf, which no package owns. Move that file away and run the change again."
        ),
        "{}",
        stderr(&output)
    );
    assert_eq!(f.tree(), before, "the refused change changed the root");
    // With the file moved away the same command works.
    std::fs::remove_file(&local).unwrap();
    f.ok(&["update", "demo"]);
}

#[test]
fn journal_space_check_counts_only_copies() {
    // 64 KiB of payload.
    let big = r#"
    mkdir(out + "/share/big");
    let text = "";
    for i in 0..1024 { text += "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"; }
    write_file(out + "/share/big/blob", text);
"#;
    let free = ("RECIPE_TEST_FREE_BYTES", "40000");
    // The root on the producer's filesystem: the payload is moved, so only
    // the receipt counts and the change fits.
    let moved = Fixture::new();
    moved.recipe("big", "1.0", big);
    let output = moved.system(&["install", "big"], &[free]);
    assert_success(&output);
    // The root on another filesystem: the payload is copied and does not fit.
    let copied = Fixture::on_shm();
    copied.recipe("big", "1.0", big);
    let before = copied.tree();
    let output = copied.system(&["install", "big"], &[free]);
    assert!(!output.status.success(), "the copy fitted into 40000 bytes");
    let text = stderr(&output);
    assert!(
        text.contains(&format!(
            " free on {}, and 39.1 KiB is free. Free some space, or run again with --no-space-check.",
            copied.root.display()
        )) && text.contains("This change needs 6"),
        "{text}"
    );
    assert_eq!(
        copied.tree(),
        before,
        "the refused change wrote into the root"
    );
    let output = copied.system(&["--no-space-check", "install", "big"], &[free]);
    assert_success(&output);
    assert_eq!(
        std::fs::metadata(copied.root.join("usr/lib/recipe/profile/share/big/blob"))
            .unwrap()
            .len(),
        65536
    );
}

#[test]
fn journal_batch_produces_a_shared_dependency_once() {
    let f = Fixture::new();
    let version = |version: &str| {
        for (name, deps) in [("shared", ""), ("one", "\"shared\""), ("two", "\"shared\"")] {
            f.recipe(
                name,
                version,
                &format!("    write_file(out + \"/{name}\", \"{version}\\n\");"),
            );
            let path = f.recipes.join(format!("{name}.rhai"));
            let text = std::fs::read_to_string(&path).unwrap();
            std::fs::write(&path, format!("{text}let deps = [{deps}];\n")).unwrap();
        }
    };
    // An older version of the dependency in the root is replaced once too.
    for (action, at) in [("install", "1.0"), ("update", "2.0")] {
        version(at);
        let output = f.system(&[action, "one", "two"], &[]);
        assert_success(&output);
        let text = stderr(&output);
        assert_eq!(
            text.matches("recipe: shared: runs on the host").count(),
            1,
            "{text}"
        );
        for name in ["shared", "one", "two"] {
            let file = f.root.join("usr/lib/recipe/profile").join(name);
            assert_eq!(std::fs::read_to_string(file).unwrap(), format!("{at}\n"));
        }
    }
}
