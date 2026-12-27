//! Public CLI flags/environment cannot select an unconfined in-process recipe
//! executor. A recipe that starts no program runs in a host-mode worker
//! (`--execution auto`), whose helpers refuse paths outside its directories;
//! `--execution ginux` requires the `ginux` CLI (`RECIPE_GINUX`).
//! These cases start no instance: they need no privileges and no Ginux.
use super::*;
#[test]
fn public_cli_worker_environment_never_selects_unconfined_execution() {
    let (dir, recipes) = create_test_env();
    let sentinel = dir.path().join("host-effect");
    let source = format!(
        "const RECIPE_API = 1;
const NEEDS = #{{}}; write_file({:?},\"host effect\"); fn build(src, out) {{}}",
        sentinel.to_str().unwrap()
    );
    write_recipe(&recipes, "check", &source);
    for invocation in [None, Some("spoofed-public-call")] {
        let mut command = host_command(&recipes);
        command
            .env("RECIPE_WORKER", "1")
            .env("RECIPE_GINUX", dir.path().join("missing-ginux"));
        if let Some(id) = invocation {
            command.env("RECIPE_INVOCATION", id);
        } else {
            command.env_remove("RECIPE_INVOCATION");
        }
        // Ginux was asked for and is missing: nothing runs.
        let output = command
            .args(["install", "check", "--execution", "ginux", "--recipes-path"])
            .arg(&recipes)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("backend startup failure"), "{stderr}");
        assert!(
            stderr.contains("RECIPE_GINUX"),
            "the message names the variable: {stderr}"
        );
        assert!(!sentinel.exists());
    }
    // The recipe starts no program, so it runs on the host, where the write
    // outside the run's directories is refused.
    let output = host_command(&recipes)
        .env("RECIPE_GINUX", dir.path().join("missing-ginux"))
        .args(["install", "check", "--recipes-path"])
        .arg(&recipes)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("runs on the host"), "{stderr}");
    assert!(
        stderr.contains("is outside this run's directories"),
        "{stderr}"
    );
    assert!(!sentinel.exists());
    let output = host_command(&recipes)
        .args(["install", "check", "--backend", "host"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unexpected argument '--backend'"));
    assert!(!sentinel.exists());
    assert_eq!(
        std::fs::read_to_string(recipes.join("check.rhai")).unwrap(),
        source
    );
}
#[test]
fn a_system_roots_programs_run_for_no_other_recipe() {
    let (dir, recipes) = create_test_env();
    let root = dir.path().join("root");
    let own = root.join("usr/lib/recipe");
    std::fs::create_dir_all(&own).unwrap();
    let source = "const RECIPE_API = 1;
const NEEDS = #{ inputs: #{ root: \"directory\" }, outputs: #{ system: \"directory\" } };
const PACKAGE = #{ version: \"1\", description: \"check\" };
fn build(src, out) { exec(INPUTS.root + \"/usr/bin/true\"); }";
    std::fs::write(own.join("effects.rhai"), source).unwrap();
    write_recipe(&recipes, "check", source);
    let output = host_command(&recipes)
        .args(["install", "check", "--no-activate", "--effects-root"])
        .arg(&root)
        .arg("--recipes-path")
        .arg(&recipes)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    // An ordinary user gets no such run at all, root only for the root's own recipe.
    assert!(
        stderr.contains("only root can run the effects recipe of a system root")
            || stderr.contains("the only recipe that runs with that root's programs"),
        "{stderr}"
    );
    assert!(!stderr.contains("managed worker started"), "{stderr}");
}
#[test]
fn private_worker_rejects_missing_bootstrap_before_recipe_setup() {
    let (dir, recipes) = create_test_env();
    let sentinel = dir.path().join("host-effect");
    write_recipe(
        &recipes,
        "check",
        &format!(
            "const RECIPE_API = 1;
const NEEDS = #{{}}; write_file({:?},\"unexpected setup\"); fn build(src, out) {{}}",
            sentinel.to_str().unwrap()
        ),
    );
    // The private entry is recognised only as the first argument, so this
    // command carries none of host_command's leading public flags.
    let output = Command::new(recipe_bin())
        .current_dir(dir.path())
        .env_remove("RECIPE_WORKER")
        .env_remove("RECIPE_INVOCATION")
        .arg(levitate_recipe::bin_support::WORKER_ENTRY_ARG)
        .arg(recipes.join("check.rhai"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("private worker entry requires"), "{stderr}");
    assert!(!sentinel.exists());
}

#[test]
fn variables_of_the_replaced_runtime_are_refused_with_their_replacement() {
    // A stale shell once cost a day: the old variables are not translated and
    // not ignored. Recipe stops and names the variable to set instead.
    let (dir, recipes) = create_test_env();
    let sentinel = dir.path().join("host-effect");
    write_recipe(
        &recipes,
        "check",
        &format!(
            "const RECIPE_API = 1;
const NEEDS = #{{}}; write_file({:?},\"unexpected setup\"); fn build(src, out) {{}}",
            sentinel.to_str().unwrap()
        ),
    );
    for (old, new) in [
        ("GINUX_BIN", "RECIPE_GINUX"),
        ("GINUX_ROOT", "RECIPE_IMAGE"),
        ("GINUX_ROOTFS", "RECIPE_IMAGE_LAYOUT"),
        ("GINUX_MINIMAL_ROOT", "RECIPE_MINIMAL_IMAGE"),
        ("GINUX_MINIMAL_ROOTFS", "RECIPE_MINIMAL_IMAGE_LAYOUT"),
    ] {
        let output = host_command(&recipes)
            .env(old, "stale")
            .env("RECIPE_GINUX", dir.path().join("missing-ginux"))
            .args(["install", "check", "--execution", "ginux", "--recipes-path"])
            .arg(&recipes)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!("{old} is gone")) && stderr.contains(new),
            "{old}: {stderr}"
        );
        assert!(!sentinel.exists());
    }
}
