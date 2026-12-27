//! Package symlinks and the user store receipt schemas (root-safety design,
//! sections 5 to 7), end to end through the `recipe` binary.
//!
//! The recipes here start no program, so they run as host processes
//! (`host_command`): no Ginux, no root and no sudo. Each case uses its own
//! package folder (`XDG_DATA_HOME` of the fixture).
//!
//! This release (K of the two-release rule) writes receipt schema 1 into a
//! new store and refuses links there; a store found at schema 2 (written by
//! the next release) is kept at schema 2 and takes links by the rules of
//! docs/recipe-format.md, "Package symlinks". A schema 2 store is made here
//! by rewriting a schema 1 receipt in the schema 2 form, as the next release
//! writes it.

use super::*;
use std::path::PathBuf;

/// A recipe whose `build` runs `body` (Rhai, with `out` the package folder).
fn package_recipe(recipes: &Path, name: &str, body: &str) {
    write_recipe(
        recipes,
        name,
        &format!(
            r#"const RECIPE_API = 1;
const NEEDS = #{{ outputs: #{{ "package": "directory" }} }};
const PACKAGE = #{{ version: "1.0.0", description: "Package links case {name}" }};
fn build(src, out) {{
{body}
}}
"#
        ),
    );
}

/// A package with one shared file only.
fn plain_recipe(recipes: &Path, name: &str) {
    package_recipe(
        recipes,
        name,
        &format!(
            r#"    mkdir(join_path(out, "share/{name}"));
    write_file(join_path(out, "share/{name}/data"), "{name} data");"#
        ),
    );
}

/// A program under lib/tool with links to it and to its folders.
const LINKED: &str = r##"    mkdir(join_path(out, "lib/tool/bin"));
    mkdir(join_path(out, "lib/tool/doc"));
    write_file(join_path(out, "lib/tool/bin/tool"), "#!/bin/sh\necho linked tool\n");
    chmod(join_path(out, "lib/tool/bin/tool"), 0o755);
    write_file(join_path(out, "lib/tool/doc/readme"), "the tool's readme");
    mkdir(join_path(out, "bin"));
    ln("../lib/tool/bin/tool", join_path(out, "bin/tool"));
    mkdir(join_path(out, "share"));
    ln("../lib/tool/doc", join_path(out, "share/tooldoc"));
    ln("bin", join_path(out, "lib/tool/current"));"##;

fn recipe(recipes: &Path, args: &[&str]) -> std::process::Output {
    host_command(recipes)
        .args(args)
        .arg("--recipes-path")
        .arg(recipes)
        .output()
        .expect("the recipe binary runs")
}

fn stderr_of(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn profile(recipes: &Path) -> PathBuf {
    recipes.parent().unwrap().join("data/recipe/profile")
}

fn receipt(recipes: &Path) -> serde_json::Value {
    let text = std::fs::read_to_string(profile(recipes).join(".installed.json"))
        .expect("the store has a receipt");
    serde_json::from_str(&text).unwrap()
}

fn write_receipt(recipes: &Path, value: &serde_json::Value) {
    std::fs::write(
        profile(recipes).join(".installed.json"),
        serde_json::to_vec(value).unwrap(),
    )
    .unwrap();
}

/// Every file entry of every package in a receipt.
fn file_entries(receipt: &serde_json::Value) -> Vec<serde_json::Value> {
    receipt["packages"]
        .as_object()
        .unwrap()
        .values()
        .flat_map(|package| package["files"].as_array().unwrap().clone())
        .collect()
}

/// Rewrite a schema 1 store's receipt in the schema 2 form the next release
/// writes: every file a `{"path": ...}` object.
fn make_schema_2(recipes: &Path) {
    let mut value = receipt(recipes);
    assert_eq!(value["schema_version"], 1, "{value}");
    for package in value["packages"].as_object_mut().unwrap().values_mut() {
        for file in package["files"].as_array_mut().unwrap() {
            *file = serde_json::json!({ "path": file.as_str().unwrap() });
        }
    }
    value["schema_version"] = 2.into();
    write_receipt(recipes, &value);
}

fn install(recipes: &Path, name: &str) -> std::process::Output {
    recipe(recipes, &["install", name])
}

#[test]
fn schema_1_store_refuses_links_and_stays_schema_1() {
    let (_dir, recipes) = create_test_env();
    plain_recipe(&recipes, "base");
    plain_recipe(&recipes, "other");
    package_recipe(&recipes, "linked", LINKED);

    // A new store is written in schema 1: every file a string.
    assert_success(&install(&recipes, "base"));
    let first = receipt(&recipes);
    assert_eq!(first["schema_version"], 1, "{first}");
    assert!(
        file_entries(&first)
            .iter()
            .all(serde_json::Value::is_string),
        "{first}"
    );

    // Links are refused in it, with the link named and the way forward.
    let refused = install(&recipes, "linked");
    assert!(!refused.status.success());
    let stderr = stderr_of(&refused);
    assert!(
        stderr.contains("package symlink bin/tool -> ../lib/tool/bin/tool"),
        "{stderr}"
    );
    assert!(stderr.contains("receipt is schema 1"), "{stderr}");
    assert!(stderr.contains("launcher script in bin/"), "{stderr}");
    assert!(
        stderr.contains("the next Recipe release allows relative links inside packages"),
        "{stderr}"
    );
    assert_eq!(
        receipt(&recipes),
        first,
        "a refused install changes nothing"
    );

    // A change keeps it schema 1.
    assert_success(&install(&recipes, "other"));
    let second = receipt(&recipes);
    assert_eq!(second["schema_version"], 1, "{second}");
    assert!(
        file_entries(&second)
            .iter()
            .all(serde_json::Value::is_string),
        "{second}"
    );
    assert!(second["packages"]["base"].is_object() && second["packages"]["other"].is_object());

    // Read, it is the schema 2 model: `installed --json` shows each file as
    // {"path": ...} (the migration on read); the file is not rewritten.
    let listed = recipe(&recipes, &["installed", "--json"]);
    assert_success(&listed);
    let listed: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    let base = listed["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "base")
        .unwrap()
        .clone();
    assert_eq!(
        base["files"],
        serde_json::json!([{ "path": "share/base/data" }]),
        "{listed}"
    );
    assert_eq!(receipt(&recipes), second);

    // Removal works on it and keeps the schema.
    assert_success(&recipe(&recipes, &["remove", "other"]));
    let third = receipt(&recipes);
    assert_eq!(third["schema_version"], 1, "{third}");
    assert!(third["packages"]["other"].is_null());
}

#[test]
fn schema_2_store_takes_links_and_stays_schema_2() {
    let (_dir, recipes) = create_test_env();
    plain_recipe(&recipes, "base");
    plain_recipe(&recipes, "other");
    package_recipe(&recipes, "linked", LINKED);
    assert_success(&install(&recipes, "base"));
    make_schema_2(&recipes);

    assert_success(&install(&recipes, "linked"));
    let value = receipt(&recipes);
    assert_eq!(value["schema_version"], 2, "{value}");
    let files = &value["packages"]["linked"]["files"];
    assert_eq!(
        files,
        &serde_json::json!([
            { "path": "bin/tool", "link": "../lib/tool/bin/tool" },
            { "path": "lib/tool/bin/tool" },
            { "path": "lib/tool/current", "link": "bin" },
            { "path": "lib/tool/doc/readme" },
            { "path": "share/tooldoc", "link": "../lib/tool/doc" },
        ]),
        "{value}"
    );
    assert_eq!(
        value["packages"]["base"]["files"],
        serde_json::json!([{ "path": "share/base/data" }])
    );

    // The profile's links resolve through the package's own links.
    let profile = profile(&recipes);
    let ran = Command::new(profile.join("bin/tool")).output().unwrap();
    assert_success(&ran);
    assert_eq!(String::from_utf8_lossy(&ran.stdout), "linked tool\n");
    assert_eq!(
        std::fs::read_to_string(profile.join("share/tooldoc/readme")).unwrap(),
        "the tool's readme"
    );
    let package = profile.join(".packages/linked");
    assert_eq!(
        std::fs::read_link(package.join("bin/tool")).unwrap(),
        Path::new("../lib/tool/bin/tool")
    );

    // Another change copies the links into the next generation (made
    // again, not hard-linked) and writes schema 2 back.
    assert_success(&install(&recipes, "other"));
    let after = receipt(&recipes);
    assert_eq!(after["schema_version"], 2, "{after}");
    assert_eq!(&after["packages"]["linked"]["files"], files);
    assert!(
        std::fs::symlink_metadata(package.join("lib/tool/current"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let ran = Command::new(profile.join("bin/tool")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&ran.stdout), "linked tool\n");

    // Removing the package with links keeps the store at schema 2.
    assert_success(&recipe(&recipes, &["remove", "linked"]));
    let removed = receipt(&recipes);
    assert_eq!(removed["schema_version"], 2, "{removed}");
    assert!(removed["packages"]["linked"].is_null());
    assert!(!profile.join("bin/tool").exists());
}

#[test]
fn schema_2_store_refuses_links_that_break_the_rules() {
    let (_dir, recipes) = create_test_env();
    plain_recipe(&recipes, "base");
    assert_success(&install(&recipes, "base"));
    make_schema_2(&recipes);
    let before = receipt(&recipes);

    let target = |path: &str| format!("join_path(out, \"{path}\")");
    let cases: Vec<(&str, String, &str)> = vec![
        (
            "absolute",
            format!(
                "    mkdir({});\n    ln(\"/etc/passwd\", {});",
                target("share"),
                target("share/abs")
            ),
            "package symlink share/abs -> /etc/passwd is absolute",
        ),
        (
            "escaping",
            format!(
                "    mkdir({});\n    ln(\"../../outside\", {});",
                target("share"),
                target("share/out")
            ),
            "package symlink share/out -> ../../outside leads out of the package",
        ),
        (
            // `lib/up -> ..` is the package folder itself (allowed); a path
            // through it climbs above the package, which the kernel refuses
            // though the text names `etc` inside the package.
            "chain",
            format!(
                "    mkdir({});\n    mkdir({});\n    ln(\"..\", {});\n    ln(\"../lib/up/../../../etc\", {});",
                target("lib"),
                target("share"),
                target("lib/up"),
                target("share/x")
            ),
            "package symlink share/x -> ../lib/up/../../../etc leads out of the package",
        ),
        (
            "dangling",
            format!(
                "    mkdir({});\n    ln(\"missing\", {});",
                target("share"),
                target("share/gone")
            ),
            "package symlink share/gone -> missing is dangling",
        ),
        (
            "looping",
            format!(
                "    mkdir({});\n    ln(\"b\", {});\n    ln(\"a\", {});",
                target("share"),
                target("share/a"),
                target("share/b")
            ),
            "package symlink share/a -> b loops",
        ),
        (
            "command-to-data",
            format!(
                "    mkdir({});\n    write_file({}, \"data\");\n    mkdir({});\n    ln(\"../share/data\", {});",
                target("share"),
                target("share/data"),
                target("bin"),
                target("bin/tool")
            ),
            "package command bin/tool -> ../share/data does not lead to an executable regular file",
        ),
        (
            "other-folder",
            format!(
                "    mkdir({});\n    write_file({}, \"x\");",
                target("etc"),
                target("etc/conf")
            ),
            "unsupported package directory: etc",
        ),
        (
            "libexec",
            format!(
                "    mkdir({});\n    write_file({}, \"x\");\n    chmod({}, 0o755);",
                target("libexec"),
                target("libexec/helper"),
                target("libexec/helper")
            ),
            "unsupported package directory: libexec",
        ),
    ];
    for (name, body, message) in cases {
        let name = format!("refused-{name}");
        package_recipe(&recipes, &name, &body);
        let output = install(&recipes, &name);
        let stderr = stderr_of(&output);
        assert!(!output.status.success(), "{name} was installed: {stderr}");
        assert!(stderr.contains(message), "{name}: {stderr}");
        assert_eq!(receipt(&recipes), before, "{name} changed the store");
    }
}

#[test]
fn newer_store_receipt_is_refused_with_the_way_forward() {
    let (_dir, recipes) = create_test_env();
    plain_recipe(&recipes, "base");
    assert_success(&install(&recipes, "base"));
    let mut value = receipt(&recipes);
    value["schema_version"] = 3.into();
    write_receipt(&recipes, &value);
    let output = recipe(&recipes, &["installed", "--json"]);
    assert!(!output.status.success());
    let stderr = stderr_of(&output);
    assert!(
        stderr.contains("installed package receipt is schema 3, written by a newer Recipe; this Recipe reads up to 2"),
        "{stderr}"
    );
    assert!(stderr.contains("recab copy"), "{stderr}");
}

#[test]
fn hidden_command_is_told_and_listed() {
    // PRECONDITION: the host has /usr/bin/ls (every supported host does).
    assert!(
        Path::new("/usr/bin/ls").is_file(),
        "this case needs /usr/bin/ls on the host"
    );
    let (_dir, recipes) = create_test_env();
    package_recipe(
        &recipes,
        "lsdemo",
        r##"    mkdir(join_path(out, "bin"));
    write_file(join_path(out, "bin/ls"), "#!/bin/sh\necho not ls\n");
    chmod(join_path(out, "bin/ls"), 0o755);"##,
    );
    let output = recipe(&recipes, &["install", "lsdemo", "--json"]);
    assert_success(&output);
    let stderr = stderr_of(&output);
    let event = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|value| value["event"] == "shadows")
        .unwrap_or_else(|| panic!("no shadows event: {stderr}"));
    assert_eq!(
        event,
        serde_json::json!({"event": "shadows", "package": "lsdemo", "command": "ls", "hidden": "/usr/bin/ls"})
    );
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        result["activation"]["hidden"],
        serde_json::json!([{"package": "lsdemo", "command": "ls", "hidden": "/usr/bin/ls"}]),
        "{result}"
    );

    let listed = recipe(&recipes, &["list", "--json"]);
    assert_success(&listed);
    let listed: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    let entry = listed["recipes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "lsdemo")
        .unwrap()
        .clone();
    assert_eq!(
        entry["hidden"],
        serde_json::json!([{"command": "ls", "hidden": "/usr/bin/ls"}]),
        "{entry}"
    );
    let installed = recipe(&recipes, &["installed", "--json"]);
    assert_success(&installed);
    let installed: serde_json::Value = serde_json::from_slice(&installed.stdout).unwrap();
    assert_eq!(
        installed["packages"][0]["hidden"],
        serde_json::json!([{"command": "ls", "hidden": "/usr/bin/ls"}]),
        "{installed}"
    );
}

/// What a program writes into its own package folder is not the package: the
/// next change of the store leaves it out, says so and succeeds. A recorded
/// file that is gone does not stop it either: the warning names the repair and
/// the record stays.
#[test]
fn files_a_program_wrote_into_its_package_do_not_stop_a_change() {
    let (_dir, recipes) = create_test_env();
    package_recipe(
        &recipes,
        "tool",
        r##"    mkdir(join_path(out, "bin"));
    write_file(join_path(out, "bin/tool"), "#!/bin/sh\necho tool\n");
    chmod(join_path(out, "bin/tool"), 0o755);
    mkdir(join_path(out, "lib/tool/empty"));"##,
    );
    plain_recipe(&recipes, "base");
    plain_recipe(&recipes, "other");
    assert_success(&install(&recipes, "tool"));

    let package = || profile(&recipes).join(".packages/tool");
    let recorded = receipt(&recipes)["packages"]["tool"].clone();
    std::fs::write(package().join("bin/tool.stamp"), "created today").unwrap();
    std::fs::create_dir(package().join("cache")).unwrap();
    std::fs::write(package().join("cache/data"), "cached").unwrap();
    std::os::unix::fs::symlink("/etc/hostname", package().join("lib/tool/host")).unwrap();

    let output = install(&recipes, "base");
    assert_success(&output);
    let said = stderr_of(&output);
    for name in [
        "tool did not install it",
        "bin/tool.stamp",
        "cache/data",
        "lib/tool/host",
    ] {
        assert!(said.contains(name), "{name} is not named: {said}");
    }
    assert!(package().join("bin/tool").is_file());
    assert!(package().join("lib/tool/empty").is_dir());
    for left in ["bin/tool.stamp", "cache", "lib/tool/host"] {
        assert!(
            std::fs::symlink_metadata(package().join(left)).is_err(),
            "{left} was carried over"
        );
    }
    assert_eq!(receipt(&recipes)["packages"]["tool"], recorded);

    // Removal works with such a file too.
    std::fs::write(package().join("bin/tool.stamp"), "created again").unwrap();
    assert_success(&recipe(&recipes, &["remove", "base"]));

    std::fs::remove_file(package().join("bin/tool")).unwrap();
    let output = install(&recipes, "other");
    assert_success(&output);
    let said = stderr_of(&output);
    for part in ["tool is damaged", "'recipe install tool'"] {
        assert!(said.contains(part), "{part} is not said: {said}");
    }
    assert_eq!(receipt(&recipes)["packages"]["tool"], recorded);
}
