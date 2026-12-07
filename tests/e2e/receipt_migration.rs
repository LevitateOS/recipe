//! System receipts across schemas (`recipe --system --root DIR`): the receipts
//! the published 1.0 images carry are read as they are, a change writes a
//! receipt back in the schema it found, and a receipt from a newer or a
//! no longer supported Recipe is refused with the way forward.
//!
//! The 1.0 fixtures in `tests/fixtures/receipts/` are the
//! `usr/lib/recipe/system.json` files of the published 1.0 ISOs
//! (`levitateos-x86_64.iso` sha256 ae11db44…167f, `acornos-x86_64.iso` sha256
//! 1d6e9555…2589, release tags `levitateos-1` and `acornos-1` of
//! LevitateOS/releases), read out of `live/filesystem.erofs`. A receipt schema
//! bump adds its migration, a fixture of the old schema and a case here in the
//! same commit (REQUIREMENTS.md, "Record schemas").
//!
//! The store receipt's migration (schema 1 to 2, links) is in
//! `packages_links.rs`.
//!
//! # Preconditions
//!
//! None beyond a normal user: no Ginux, no image, no sudo. The recipe these
//! cases install starts no program, so it runs as a confined host process.
//! Missing preconditions are failures, never skipped tests.
use super::*;
use std::path::PathBuf;
use std::process::Output;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/fixtures/receipts/{name}"))
}

struct Root {
    _dir: TempDir,
    base: PathBuf,
    recipes: PathBuf,
    root: PathBuf,
}

impl Root {
    /// A temporary root whose receipt is `receipt` (the file's text).
    fn with(receipt: &str) -> Self {
        assert_ne!(
            unsafe { libc::geteuid() },
            0,
            "precondition: run the receipt_migration cases as a normal user (a system change as root uses the computer's /var/lib/recipe)"
        );
        let (dir, recipes) = create_test_env();
        let base = dir.path().to_path_buf();
        let root = base.join("root");
        std::fs::create_dir_all(root.join("usr/lib/recipe")).unwrap();
        std::fs::write(root.join(levitate_recipe::system::RECEIPT), receipt).unwrap();
        Self {
            _dir: dir,
            base,
            recipes,
            root,
        }
    }

    fn system(&self, args: &[&str]) -> Output {
        let mut command = Command::new(recipe_bin());
        for gone in GONE_VARIABLES {
            command.env_remove(gone);
        }
        command
            .env_remove("RECIPE_WORKER_BIN")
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
            .stdin(std::process::Stdio::null())
            .output()
            .expect("cannot start recipe")
    }

    fn receipt(&self) -> serde_json::Value {
        serde_json::from_slice(
            &std::fs::read(self.root.join(levitate_recipe::system::RECEIPT)).unwrap(),
        )
        .unwrap()
    }
}

fn json(output: &Output) -> serde_json::Value {
    assert_success(output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
        .unwrap_or_else(|| panic!("no JSON on stdout:\n{stdout}"));
    serde_json::from_str(line).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// A receipt like `text` with another schema number.
fn renumbered(text: &str, schema: u64) -> String {
    let mut value: serde_json::Value = serde_json::from_str(text).unwrap();
    value["schema_version"] = schema.into();
    serde_json::to_string(&value).unwrap()
}

#[test]
fn receipt_migration_reads_the_1_0_receipts() {
    for name in ["levitate-1.0.json", "acorn-1.0.json"] {
        let text = std::fs::read_to_string(fixture(name)).unwrap();
        let root = Root::with(&text);
        let value = json(&root.system(&["installed", "--json"]));
        let packages = value["packages"].as_array().unwrap();
        assert!(
            packages.iter().any(|p| p["name"] == "base"),
            "{name}: the 1.0 receipt's base is not reported: {value}"
        );
        // A read never rewrites the receipt.
        assert_eq!(
            std::fs::read_to_string(root.root.join(levitate_recipe::system::RECEIPT)).unwrap(),
            text,
            "{name}: reading the receipt changed it"
        );
    }
}

#[test]
fn receipt_migration_a_change_writes_the_receipt_back_in_its_schema() {
    let text = std::fs::read_to_string(fixture("levitate-1.0.json")).unwrap();
    let root = Root::with(&text);
    write_recipe(
        &root.recipes,
        "hello",
        "const RECIPE_API = 1;\nconst NEEDS = #{ outputs: #{ \"package\": \"directory\" } };\nconst PACKAGE = #{ name: \"hello\", version: \"1.0\", description: \"receipt migration fixture\" };\nfn build(src, out) {\n    mkdir(out + \"/share/hello\");\n    write_file(out + \"/share/hello/greeting.txt\", \"hello\\n\");\n}\n",
    );
    json(&root.system(&["install", "hello", "--json"]));
    let receipt = root.receipt();
    assert_eq!(
        receipt["schema_version"],
        levitate_recipe::system::SCHEMA_VERSION,
        "the receipt was not written back in the schema it was found in: {}",
        receipt["schema_version"]
    );
    let packages = receipt["packages"].as_object().unwrap();
    assert!(packages.contains_key("base") && packages.contains_key("hello"));
    // The base's record is carried over as 1.0 wrote it.
    let before: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(receipt["packages"]["base"], before["packages"]["base"]);
}

#[test]
fn receipt_migration_refuses_a_newer_receipt_with_the_way_forward() {
    let text = std::fs::read_to_string(fixture("acorn-1.0.json")).unwrap();
    let ahead = u64::from(levitate_recipe::system::NEWEST_SCHEMA) + 2;
    let root = Root::with(&renumbered(&text, ahead));
    let output = root.system(&["installed", "--json"]);
    assert!(
        !output.status.success(),
        "a receipt two schemas ahead was read"
    );
    let message = stderr(&output);
    assert!(
        message.contains(&format!("is schema {ahead}, written by a newer Recipe"))
            && message.contains("recab copy")
            && message.contains("recupdate apply"),
        "the newer-schema message is missing: {message}"
    );
    assert!(
        !message.contains("install the system again"),
        "a newer receipt got the reinstall message: {message}"
    );
}

#[test]
fn receipt_migration_refuses_an_unsupported_older_receipt() {
    let text = std::fs::read_to_string(fixture("acorn-1.0.json")).unwrap();
    let older = u64::from(levitate_recipe::system::OLDEST_SCHEMA) - 1;
    let root = Root::with(&renumbered(&text, older));
    let output = root.system(&["installed", "--json"]);
    assert!(
        !output.status.success(),
        "an unsupported older receipt was read"
    );
    let message = stderr(&output);
    assert!(
        message.contains("written by a Recipe older than any this one still reads")
            && message.contains("install the system again"),
        "the unsupported-schema message is missing: {message}"
    );
}
