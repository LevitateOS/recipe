//! What a desktop finds of a program installed for one account: menu entries,
//! links, file types, settings, D-Bus services, and what cannot be connected.
//!
//! The recipes start no program, so they run as host processes: no Ginux, no
//! root and no sudo. The host has `gio` and `gsettings` (glib2),
//! `glib-compile-schemas` and `update-mime-database`. The store's path has a
//! space in it (the fixture's), so every full path here is a quoted one.

use super::*;
use std::path::PathBuf;

/// The PATH a program such as Claude Desktop starts the browser with.
const SHORT_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

/// A program with one of everything a desktop reads.
const PROBE: &str = r##"    mkdir(join_path(out, "bin"));
    write_file(join_path(out, "bin/desk-probe"), "#!/bin/sh\necho \"$*\" >> \"$PROBE_LOG\"\n");
    chmod(join_path(out, "bin/desk-probe"), 0o755);
    let apps = join_path(out, "share/applications");
    mkdir(apps);
    write_file(join_path(apps, "desk-probe.desktop"), "[Desktop Entry]\nType=Application\nName=Probe\nTryExec=desk-probe\nExec=desk-probe --open %u\nMimeType=x-scheme-handler/desk-probe;application/x-desk-probe;\nActions=new;\n\n[Desktop Action new]\nName=New\nExec=env A=1 /usr/bin/desk-probe \"new window\"\n");
    write_file(join_path(apps, "desk-other.desktop"), "[Desktop Entry]\nType=Application\nName=Other\nExec=/opt/other/desk-probe %u\n");
    write_file(join_path(apps, "mimeinfo.cache"), "[MIME Cache]\ntext/shipped=shipped.desktop;\n");
    let services = join_path(out, "share/dbus-1/services");
    mkdir(services);
    write_file(join_path(services, "org.probe.Desk.service"), "[D-BUS Service]\nName=org.probe.Desk\nExec=desk-probe --service\n");
    let mime = join_path(out, "share/mime/packages");
    mkdir(mime);
    write_file(join_path(mime, "desk-probe.xml"), "<?xml version=\"1.0\"?>\n<mime-info xmlns=\"http://www.freedesktop.org/standards/shared-mime-info\"><mime-type type=\"application/x-desk-probe\"><comment>Probe</comment><glob pattern=\"*.deskprobe\"/></mime-type></mime-info>\n");
    let schemas = join_path(out, "share/glib-2.0/schemas");
    mkdir(schemas);
    write_file(join_path(schemas, "org.probe.desk.gschema.xml"), "<schemalist><schema id=\"org.probe.desk\" path=\"/org/probe/desk/\"><key name=\"answer\" type=\"i\"><default>42</default></key></schema></schemalist>\n");
    mkdir(join_path(out, "share/xdg/autostart"));
    write_file(join_path(out, "share/xdg/autostart/desk-probe.desktop"), "[Desktop Entry]\nType=Application\nName=Probe\nExec=desk-probe\n");
    mkdir(join_path(out, "lib/systemd/user"));
    write_file(join_path(out, "lib/systemd/user/desk-probe.service"), "[Service]\nExecStart=desk-probe\n");"##;

fn probe_recipe(recipes: &Path, name: &str, body: &str) {
    write_recipe(
        recipes,
        name,
        &format!(
            r#"const RECIPE_API = 1;
const NEEDS = #{{ outputs: #{{ "package": "directory" }} }};
const PACKAGE = #{{ version: "1.0.0", description: "Desktop case {name}" }};
fn build(src, out) {{
{body}
}}
"#
        ),
    );
}

fn recipe(recipes: &Path, args: &[&str]) -> std::process::Output {
    host_command(recipes)
        .args(args)
        .arg("--recipes-path")
        .arg(recipes)
        .output()
        .expect("the recipe binary runs")
}

fn profile(recipes: &Path) -> PathBuf {
    let root = recipes.parent().unwrap().canonicalize().unwrap();
    root.join("data/recipe/profile")
}

fn read(profile: &Path, file: &str) -> String {
    std::fs::read_to_string(profile.join(file)).unwrap_or_else(|e| panic!("{file}: {e}"))
}

/// A desktop's tool, in an account that has only `profile` and the system's
/// folders, with the short PATH.
fn desktop(recipes: &Path, program: &str, args: &[&str]) -> String {
    let root = recipes.parent().unwrap();
    let home = root.join("desktop home");
    std::fs::create_dir_all(&home).unwrap();
    let share = profile(recipes).join("share");
    let output = Command::new(program)
        .args(args)
        .current_dir(&home)
        .env("PATH", SHORT_PATH)
        .env("HOME", &home)
        .env("LC_ALL", "C.UTF-8")
        .env("GSETTINGS_BACKEND", "memory")
        .env("PROBE_LOG", root.join("probe.log"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env(
            "XDG_DATA_DIRS",
            format!("{}:/usr/local/share:/usr/share", share.display()),
        )
        .env_remove("XDG_CURRENT_DESKTOP")
        .output()
        .unwrap_or_else(|e| panic!("{program}: {e}"));
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Wait for the line the opened program writes.
fn probe_said(recipes: &Path, line: &str) {
    let log = recipes.parent().unwrap().join("probe.log");
    for _ in 0..100 {
        if std::fs::read_to_string(&log).is_ok_and(|text| text.lines().any(|l| l == line)) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("{line:?} is not in {:?}", std::fs::read_to_string(&log));
}

#[test]
fn a_desktop_finds_a_program_with_a_path_that_lacks_the_profile() {
    let (_dir, recipes) = create_test_env();
    probe_recipe(&recipes, "desk-probe", PROBE);
    let installed = recipe(&recipes, &["install", "desk-probe"]);
    assert_success(&installed);
    let profile = profile(&recipes);
    let command = profile.join("bin/desk-probe");
    let command = command.display();

    // Every command of the package has its full path, and nothing else changed.
    let entry = read(&profile, "share/applications/desk-probe.desktop");
    assert_eq!(
        entry,
        format!(
            "[Desktop Entry]\nType=Application\nName=Probe\nTryExec={command}\nExec=\"{command}\" --open %u\nMimeType=x-scheme-handler/desk-probe;application/x-desk-probe;\nActions=new;\n\n[Desktop Action new]\nName=New\nExec=env A=1 \"{command}\" \"new window\"\n"
        )
    );
    assert!(
        read(&profile, "share/dbus-1/services/org.probe.Desk.service")
            .contains(&format!("\nExec=\"{command}\" --service\n"))
    );
    // A path of its own is left alone, and the entry stays a link.
    let other = profile.join("share/applications/desk-other.desktop");
    assert!(other.is_symlink());
    // The package keeps what it shipped.
    assert!(
        read(
            &profile,
            ".packages/desk-probe/share/applications/desk-probe.desktop"
        )
        .contains("\nExec=desk-probe --open %u\n")
    );

    // The link that a browser opens reaches the program.
    let said = desktop(&recipes, "gio", &["mime", "x-scheme-handler/desk-probe"]);
    assert!(said.contains("desk-probe.desktop"), "{said}");
    desktop(&recipes, "gio", &["open", "desk-probe:sign-in"]);
    probe_said(&recipes, "--open desk-probe:sign-in");

    // A file of its type opens in it. The type is known by the name.
    let file = recipes.parent().unwrap().join("a.deskprobe");
    std::fs::write(&file, "x").unwrap();
    let said = desktop(
        &recipes,
        "gio",
        &[
            "info",
            "-a",
            "standard::content-type",
            file.to_str().unwrap(),
        ],
    );
    assert!(said.contains("application/x-desk-probe"), "{said}");
    assert!(
        !read(&profile, "share/applications/mimeinfo.cache").contains("shipped"),
        "the profile shows a database that a package shipped"
    );

    // Its settings are known.
    let said = desktop(&recipes, "gsettings", &["get", "org.probe.desk", "answer"]);
    assert!(said.lines().any(|line| line == "42"), "{said}");

    // What cannot be connected is said, once per folder, and in the result.
    let stderr = String::from_utf8_lossy(&installed.stderr);
    for file in [
        "share/xdg/autostart/desk-probe.desktop",
        "lib/systemd/user/desk-probe.service",
    ] {
        assert!(
            stderr.contains(&format!(
                "desk-probe brings {file}, which has no effect here"
            )),
            "{stderr}"
        );
    }
    let result: serde_json::Value = serde_json::from_slice(&installed.stdout).unwrap();
    assert_eq!(
        result["activation"]["not_connected"]
            .as_array()
            .unwrap()
            .len(),
        2,
        "{result}"
    );

    // Installed again, nothing is missing.
    let again = recipe(&recipes, &["install", "desk-probe"]);
    assert_success(&again);
    let again: serde_json::Value = serde_json::from_slice(&again.stdout).unwrap();
    assert!(
        again["steps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|step| step["step"] == "build" && step["status"] == "already"),
        "{again}"
    );
}

#[test]
fn the_databases_follow_every_change_and_never_conflict() {
    let (_dir, recipes) = create_test_env();
    let app = |name: &str| {
        format!(
            r#"    mkdir(join_path(out, "bin"));
    write_file(join_path(out, "bin/{name}"), "true");
    chmod(join_path(out, "bin/{name}"), 0o755);
    mkdir(join_path(out, "share/applications"));
    write_file(join_path(out, "share/applications/{name}.desktop"), "[Desktop Entry]\nType=Application\nName={name}\nExec={name}\nMimeType=application/x-both;\n");
    write_file(join_path(out, "share/applications/mimeinfo.cache"), "[MIME Cache]\n");"#
        )
    };
    probe_recipe(&recipes, "one", &app("one"));
    probe_recipe(&recipes, "two", &app("two"));
    assert_success(&recipe(&recipes, &["install", "one"]));
    assert_success(&recipe(&recipes, &["install", "two"]));
    let cache = || read(&profile(&recipes), "share/applications/mimeinfo.cache");
    assert_eq!(
        cache(),
        "[MIME Cache]\napplication/x-both=one.desktop;two.desktop;\n"
    );
    assert_success(&recipe(&recipes, &["remove", "one"]));
    assert_eq!(cache(), "[MIME Cache]\napplication/x-both=two.desktop;\n");
    assert_success(&recipe(&recipes, &["remove", "two"]));
    assert!(!profile(&recipes).join("share").exists());
}

#[test]
fn a_profile_of_an_earlier_recipe_gets_its_full_paths() {
    let (_dir, recipes) = create_test_env();
    probe_recipe(&recipes, "desk-probe", PROBE);
    assert_success(&recipe(&recipes, &["install", "desk-probe"]));
    // As Recipe 0.4.1 left it: a link to the package's own entry.
    let entry = profile(&recipes).join("share/applications/desk-probe.desktop");
    std::fs::remove_file(&entry).unwrap();
    std::os::unix::fs::symlink(
        "../../.packages/desk-probe/share/applications/desk-probe.desktop",
        &entry,
    )
    .unwrap();
    assert_success(&recipe(&recipes, &["install", "desk-probe"]));
    assert!(!entry.is_symlink());
}

#[test]
fn the_login_profile_names_the_share_folders_in_the_order_of_path() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("data/profile.sh");
    let run = |dirs: Option<&str>| {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", ". \"$1\"; . \"$1\"; echo \"$XDG_DATA_DIRS\"", "sh"])
            .arg(&script)
            .env("HOME", "/home/me")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_DATA_DIRS");
        if let Some(dirs) = dirs {
            command.env("XDG_DATA_DIRS", dirs);
        }
        String::from_utf8(command.output().unwrap().stdout).unwrap()
    };
    let user = if unsafe { libc::getuid() } == 0 {
        ""
    } else {
        "/home/me/.local/share/recipe/profile/share:"
    };
    let computer = if Path::new("/usr/lib/recab/immutable").exists() {
        ""
    } else {
        "/var/lib/recipe/profile/share:"
    };
    let ours = format!("{user}{computer}/usr/lib/recipe/profile/share");
    assert_eq!(run(None), format!("{ours}:/usr/local/share:/usr/share\n"));
    assert_eq!(run(Some("/opt/share")), format!("{ours}:/opt/share\n"));
}

#[test]
fn an_agent_starts_through_the_script_of_its_profile() {
    // With recagent here the script would start a real AI session.
    assert!(
        !Path::new("/usr/bin/recagent").exists(),
        "precondition: a computer without /usr/bin/recagent"
    );
    let (_dir, recipes) = create_test_env();
    // It finds its package from its own path, as real start scripts do.
    let agent = |version: &str, agents: &str| {
        write_recipe(
            &recipes,
            "agent-probe",
            &format!(
                r##"const RECIPE_API = 1;
const NEEDS = #{{ outputs: #{{ "package": "directory" }} }};
const ABOUT = #{{ agents: {agents} }};
const PACKAGE = #{{ version: "{version}", description: "An agent" }};
fn build(src, out) {{
    mkdir(join_path(out, "bin"));
    write_file(join_path(out, "bin/agent-probe"), "#!/bin/sh\nroot=$(dirname -- \"$(readlink -f -- \"$0\")\")/..\nprintf '%s;' \"$(cat \"$root/lib/version\")\" \"$@\"\n");
    chmod(join_path(out, "bin/agent-probe"), 0o755);
    mkdir(join_path(out, "lib"));
    write_file(join_path(out, "lib/version"), "{version}");
    mkdir(join_path(out, "share/applications"));
    write_file(join_path(out, "share/applications/agent-probe.desktop"), "[Desktop Entry]\nType=Application\nName=Agent\nTryExec=agent-probe\nExec=agent-probe %u\nActions=a;\n\n[Desktop Action a]\nName=A\nExec=env A=1 agent-probe\n");
}}
"##
            ),
        );
    };
    let profile = profile(&recipes);
    let command = profile.join("bin/agent-probe");
    let runs = |expected: &str| {
        let output = Command::new(&command)
            .args(["a b", "it's"])
            .output()
            .unwrap();
        assert_success(&output);
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
    };

    agent("1.0.0", r#"["agent-probe", "absent"]"#);
    let refused = recipe(&recipes, &["install", "agent-probe"]);
    assert!(!refused.status.success());
    let said = String::from_utf8_lossy(&refused.stdout);
    assert!(said.contains("has no bin/absent command"), "{said}");
    assert!(command.symlink_metadata().is_err());

    agent("1.0.0", r#"["agent-probe"]"#);
    assert_success(&recipe(&recipes, &["install", "agent-probe"]));
    assert!(command.symlink_metadata().unwrap().is_file());
    let script = std::fs::read_to_string(&command).unwrap();
    let real = profile.canonicalize().unwrap();
    let real = real.join(".packages/agent-probe/bin/agent-probe");
    assert!(
        script.contains(&format!(
            "if /usr/bin/recagent open --help >/dev/null 2>&1; then exec /usr/bin/recagent open '{}' \"$@\"; fi\n",
            real.display()
        )),
        "{script}"
    );
    runs("1.0.0;a b;it's;");
    let entry = read(&profile, "share/applications/agent-probe.desktop");
    let shown = command.display();
    assert!(
        entry.contains(&format!(
            "TryExec={shown}\nExec=env RECAGENT_WINDOW=1 \"{shown}\" %u\n"
        )) && entry.contains(&format!("\nExec=env RECAGENT_WINDOW=1 A=1 \"{shown}\"\n")),
        "{entry}"
    );
    let info = recipe(&recipes, &["info", "agent-probe"]);
    assert_success(&info);

    // Installed again, the script is found as it was made.
    let again = recipe(&recipes, &["install", "agent-probe"]);
    assert_success(&again);
    assert!(String::from_utf8_lossy(&again.stdout).contains("already"));

    // Another change makes the profile again, without the agent's recipe.
    probe_recipe(
        &recipes,
        "other",
        r#"    mkdir(join_path(out, "share/other"));
    write_file(join_path(out, "share/other/a"), "a");"#,
    );
    assert_success(&recipe(&recipes, &["install", "other"]));
    assert!(command.symlink_metadata().unwrap().is_file());
    runs("1.0.0;a b;it's;");

    agent("2.0.0", r#"["agent-probe"]"#);
    assert_success(&recipe(&recipes, &["update", "agent-probe"]));
    runs("2.0.0;a b;it's;");

    assert_success(&recipe(&recipes, &["remove", "agent-probe"]));
    assert!(command.symlink_metadata().is_err());
    assert!(!profile.join(".packages/agent-probe").exists());
}
