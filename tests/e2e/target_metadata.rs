use super::*;
use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, PermissionsExt};

/// Real managed extraction, publication/import, image
/// assembly. Actual recstrap deployment runs separately in the retained PRD12
/// libvirt fixture, using this exact image on an EROFS-zstd-capable kernel. No host chown/chmod is used to install
/// package privileges into staging.
///
/// Runs in a real Ginux instance on the public lifecycle (preconditions: the
/// header of `tests/e2e.rs`) and needs `RECIPE_TEST_BUILDER` and
/// `RECIPE_TEST_REPO_ROOT`. Hard link identity crosses the instance boundary
/// as regular files (the injector and `extract` carry no hard links), so the
/// alias check on the final tar holds only if the target metadata manifest
/// records the link; if it fails, that is a regression of the cutover to fix in
/// `target_finalize`/`write_tar`, not a test to weaken.
#[test]
fn cli_target_metadata_survives_publication_reimport_and_erofs_production() {
    let (dir, recipes) = create_test_env();
    let archive = dir.path().join("package.tar");
    let capability = hex::decode("0100000200200000000000000000000000000000").unwrap();
    let mut tar = tar::Builder::new(File::create(&archive).unwrap());
    for (path, mode, kind, link, data) in [
        ("usr", 0o755, tar::EntryType::Directory, None, ""),
        ("usr/bin", 0o755, tar::EntryType::Directory, None, ""),
        (
            "usr/bin/helper",
            0o4750,
            tar::EntryType::Regular,
            None,
            "target payload\n",
        ),
        (
            "usr/bin/alias",
            0o4750,
            tar::EntryType::Link,
            Some("usr/bin/helper"),
            "",
        ),
        (
            "usr/bin/group-helper",
            0o2755,
            tar::EntryType::Regular,
            None,
            "setgid payload\n",
        ),
        ("etc", 0o755, tar::EntryType::Directory, None, ""),
        (
            "etc/os-release",
            0o644,
            tar::EntryType::Regular,
            None,
            "ID=levitate\nREC_PACKAGES=rpm\nREC_INIT=systemd\nREC_LIBC=glibc\nREC_PRIVILEGE=sudo\nREC_DESKTOP=plasma\nREC_KERNEL_LINE=lts\nREC_APPEARANCE=light\n",
        ),
        ("tmp", 0o1777, tar::EntryType::Directory, None, ""),
        ("bin", 0o777, tar::EntryType::Symlink, Some("/usr/bin"), ""),
        (
            "bin/through-alias",
            0o4111,
            tar::EntryType::Regular,
            None,
            "alias payload\n",
        ),
    ] {
        let mut h = tar::Header::new_gnu();
        h.set_mode(mode);
        h.set_uid(74);
        h.set_gid(81);
        h.set_mtime(0);
        h.set_entry_type(kind);
        h.set_size(data.len() as u64);
        if path.starts_with("usr/bin/") {
            tar.append_pax_extensions([(
                "SCHILY.xattr.security.capability",
                capability.as_slice(),
            )])
            .unwrap();
        }
        if let Some(link) = link {
            tar.append_link(&mut h, path, link).unwrap();
        } else {
            tar.append_data(&mut h, path, data.as_bytes()).unwrap();
        }
    }
    tar.finish().unwrap();
    drop(tar);
    write_recipe(
        &recipes,
        "target",
        r#"
const RECIPE_API = 1;
const NEEDS = #{ inputs: #{ "package": "file" }, outputs: #{ rootfs: "directory" } };
fn build(src, out) {
    if trim(exec_output("id", ["-u"], #{uid: 1000, gid: 1000})) != "1000" {
        throw "child virtual identity was not selected";
    }
    // Programs in a Ginux build run as crate::domain::UID (1000), not root.
    if trim(exec_output("id", ["-u"])) != "1000" { throw "child changed worker identity"; }
    target_extract_tar("/inputs/package", out);
    target_mode(out, "bin/through-alias", 0o5111);
    // Package clients can leave execute-only staging inodes.
    chmod(join_path(out, "usr/bin/helper"), 0o111);
    write_file(join_path(out, "finished"), "ready\n");
    target_finalize(out);
}
"#,
    );
    let output_json = dir.path().join("first.json");
    let out = recipe_command(&recipes)
        .args(["install", "target"])
        .arg("--recipes-path")
        .arg(&recipes)
        .arg("--build-dir")
        .arg(dir.path().join("work"))
        .arg("--input")
        .arg(format!("package={}", archive.display()))
        .arg("--json-output")
        .arg(&output_json)
        .output()
        .unwrap();
    assert_success(&out);
    let ctx: serde_json::Value = serde_json::from_slice(&fs::read(output_json).unwrap()).unwrap();
    let published = Path::new(ctx["outputs"]["rootfs"].as_str().unwrap());
    // Staging never acquired the package's host privileges.
    assert_eq!(
        fs::metadata(published.join("usr/bin/helper"))
            .unwrap()
            .mode()
            & 0o7000,
        0
    );
    write_recipe(
        &recipes,
        "import",
        r#"
const RECIPE_API = 1;
const NEEDS = #{ inputs: #{ target: "directory" }, outputs: #{ rootfs: "directory" } };
fn build(src, out) {
    write_file(join_path(out, "roundtrip"), "imported\n");
    target_finalize(out);
}
"#,
    );
    let output_json = dir.path().join("second.json");
    let out = recipe_command(&recipes)
        .args(["install", "import", "--no-persist-state"])
        .arg("--recipes-path")
        .arg(&recipes)
        .arg("--build-dir")
        .arg(dir.path().join("import-work"))
        .arg("--input")
        .arg(format!("target={}", published.display()))
        .arg("--json-output")
        .arg(&output_json)
        .output()
        .unwrap();
    assert_success(&out);
    let ctx: serde_json::Value = serde_json::from_slice(&fs::read(output_json).unwrap()).unwrap();
    let published = Path::new(ctx["outputs"]["rootfs"].as_str().unwrap());
    let prepared = dir.path().join("prepared");
    fs::create_dir(&prepared).unwrap();
    let merged = prepared.join("composed");
    levitate_recipe::target::merge_tree(published, &merged).unwrap();
    fs::create_dir(prepared.join("overlay")).unwrap();
    fs::write(
        prepared.join(".prepared-product.json"),
        serde_json::to_vec(&serde_json::json!({
            "product":"test-base-rootfs", "distro_id":"levitate", "rootfs_source_dir":"composed",
            "overlay_dir":"overlay", "rootfs_erofs":"target.erofs", "overlay_erofs":"overlay.erofs"
        }))
        .unwrap(),
    )
    .unwrap();
    let builder =
        std::env::var_os("RECIPE_TEST_BUILDER").expect("select the actual distro-builder binary");
    let repo = std::env::var_os("RECIPE_TEST_REPO_ROOT").expect("select the builder checkout");
    let image = prepared.join("target.erofs");
    let out = Command::new(builder)
        .arg("--repo-root")
        .arg(repo)
        .args(["transform", "build", "product-erofs"])
        .arg(&prepared)
        .output()
        .unwrap();
    assert_success(&out);
    // Inspect the real target tar owner as well as producing the actual image.
    // Do not use fsck.erofs extraction as capability-preserving deployment:
    // its chown order clears capabilities on this host's erofs-utils version.
    let stream = dir.path().join("target.tar");
    levitate_recipe::target::write_tar(&merged, File::create(&stream).unwrap()).unwrap();
    let mut archive = tar::Archive::new(File::open(&stream).unwrap());
    let mut members = std::collections::BTreeMap::new();
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let name = entry.path().unwrap().to_string_lossy().into_owned();
        let header = entry.header().clone();
        let link = entry.link_name().unwrap().map(|p| p.into_owned());
        let attributes = entry
            .pax_extensions()
            .unwrap()
            .into_iter()
            .flatten()
            .map(|p| {
                let p = p.unwrap();
                (p.key_bytes().to_vec(), p.value_bytes().to_vec())
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        members.insert(name, (header, link, attributes));
    }
    for (name, mode) in [
        ("usr/bin/helper", 0o4750),
        ("usr/bin/group-helper", 0o2755),
        ("usr/bin/through-alias", 0o5111),
        ("tmp", 0o1777),
    ] {
        let (header, _, _) = &members[name];
        assert_eq!(
            (
                header.mode().unwrap(),
                header.uid().unwrap(),
                header.gid().unwrap()
            ),
            (mode, 74, 81)
        );
        assert_eq!(
            header.mtime().unwrap(),
            0,
            "the image producer deliberately normalizes mtimes"
        );
    }
    // The deterministic tar writer chooses one of the aliases as its data member.
    let (first, second) = (&members["usr/bin/alias"], &members["usr/bin/helper"]);
    assert!(first.0.entry_type().is_hard_link() || second.0.entry_type().is_hard_link());
    assert_eq!(members["bin"].1.as_deref(), Some(Path::new("/usr/bin")));
    let attribute = b"SCHILY.xattr.security.capability".as_slice();
    assert!(
        first.2.get(attribute) == Some(&capability) || second.2.get(attribute) == Some(&capability)
    );
    println!("TARGET_METADATA_IMAGE {}", image.display());
    // Replacing a privileged payload without replacing its metadata must fail.
    fs::set_permissions(
        merged.join("usr/bin/helper"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    fs::write(merged.join("usr/bin/helper"), "different binary").unwrap();
    assert!(levitate_recipe::target::write_tar(&merged, std::io::sink()).is_err());
}

/// A hard link recorded in a tree's target metadata survives the tree being
/// copied into a second build (names with an inode of their own there), while
/// a name changed on purpose, and a file that merely has the same bytes, stay
/// files of their own.
#[test]
fn cli_target_metadata_keeps_recorded_hardlinks_across_builds() {
    let (dir, recipes) = create_test_env();
    let archive = dir.path().join("package.tar");
    let mut tar = tar::Builder::new(File::create(&archive).unwrap());
    for (path, kind, link, data) in [
        ("usr", tar::EntryType::Directory, None, ""),
        ("usr/bin", tar::EntryType::Directory, None, ""),
        ("usr/bin/a", tar::EntryType::Regular, None, "same bytes\n"),
        ("usr/bin/b", tar::EntryType::Link, Some("usr/bin/a"), ""),
        ("usr/bin/c", tar::EntryType::Link, Some("usr/bin/a"), ""),
        (
            "usr/bin/copy",
            tar::EntryType::Regular,
            None,
            "same bytes\n",
        ),
        ("usr/bin/d", tar::EntryType::Regular, None, "set two\n"),
        ("usr/bin/e", tar::EntryType::Link, Some("usr/bin/d"), ""),
        ("usr/bin/f", tar::EntryType::Link, Some("usr/bin/d"), ""),
    ] {
        let mut h = tar::Header::new_gnu();
        h.set_mode(0o755);
        h.set_uid(0);
        h.set_gid(0);
        h.set_mtime(0);
        h.set_entry_type(kind);
        h.set_size(data.len() as u64);
        if let Some(link) = link {
            tar.append_link(&mut h, path, link).unwrap();
        } else {
            tar.append_data(&mut h, path, data.as_bytes()).unwrap();
        }
    }
    tar.finish().unwrap();
    drop(tar);
    write_recipe(
        &recipes,
        "first",
        r#"
const RECIPE_API = 1;
const NEEDS = #{ inputs: #{ "package": "file" }, outputs: #{ rootfs: "directory" } };
fn build(src, out) {
    target_extract_tar("/inputs/package", out);
    target_finalize(out);
}
"#,
    );
    write_recipe(
        &recipes,
        "second",
        r#"
const RECIPE_API = 1;
const NEEDS = #{ inputs: #{ target: "directory" }, outputs: #{ rootfs: "directory" } };
fn build(src, out) {
    write_file(join_path(out, "usr/bin/c"), "changed on purpose\n");
    write_file(join_path(out, "usr/bin/d"), "the first name changed\n");
    target_finalize(out);
}
"#,
    );
    let run = |name: &str, input: String| {
        let json = dir.path().join(format!("{name}.json"));
        let out = recipe_command(&recipes)
            .args(["install", name, "--no-persist-state"])
            .arg("--recipes-path")
            .arg(&recipes)
            .arg("--build-dir")
            .arg(dir.path().join(format!("{name}-work")))
            .arg("--input")
            .arg(input)
            .arg("--json-output")
            .arg(&json)
            .output()
            .unwrap();
        assert_success(&out);
        let ctx: serde_json::Value = serde_json::from_slice(&fs::read(json).unwrap()).unwrap();
        std::path::PathBuf::from(ctx["outputs"]["rootfs"].as_str().unwrap())
    };
    let first = run("first", format!("package={}", archive.display()));
    let second = run("second", format!("target={}", first.display()));
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(second.join(".recipe-target-metadata.json")).unwrap())
            .unwrap();
    let entries = &manifest["entries"];
    let kind = |name: &str| entries[format!("usr/bin/{name}")]["kind"].as_str().unwrap();
    let link = |name: &str| entries[format!("usr/bin/{name}")]["link"].as_str();
    // One of a and b is the file, the other a hardlink to it.
    let (file, linked) = if kind("a") == "file" {
        ("a", "b")
    } else {
        ("b", "a")
    };
    assert_eq!(kind(file), "file");
    assert_eq!(kind(linked), "hardlink");
    assert_eq!(link(linked), Some(format!("usr/bin/{file}").as_str()));
    assert_eq!(kind("c"), "file");
    assert_eq!(link("c"), None);
    assert_eq!(kind("copy"), "file");
    assert_eq!(link("copy"), None);
    // The first name of a set changed: it is alone, the others still one file.
    assert_eq!(kind("d"), "file");
    assert_eq!(link("d"), None);
    let (file, linked) = if kind("e") == "file" {
        ("e", "f")
    } else {
        ("f", "e")
    };
    assert_eq!(kind(file), "file");
    assert_eq!(kind(linked), "hardlink");
    assert_eq!(link(linked), Some(format!("usr/bin/{file}").as_str()));
    // The manifest still writes a tar.
    levitate_recipe::target::write_tar(&second, std::io::sink()).unwrap();
}

/// `put_link` and `put` over a member its package shipped as something else:
/// the target metadata describes the new member, and the other names of a
/// replaced file stay right. Runs on the host (the recipes start no program),
/// so it needs no Ginux.
#[test]
fn cli_put_and_put_link_replace_the_metadata_of_what_was_there() {
    use levitate_recipe::target::{Entry, Manifest, save, write_tar, write_tree};
    use std::collections::BTreeMap;

    let (dir, recipes) = create_test_env();
    let base = dir.path();
    let tree = base.join("tree");
    // What a package gives a member beyond its kind: none of it is a link's.
    let packaged = |kind: &str, mode: u32, link: Option<&str>| Entry {
        kind: kind.into(),
        mode,
        uid: 74,
        gid: 81,
        user: None,
        group: None,
        xattrs: BTreeMap::from([(
            "security.capability".into(),
            "0100000200200000000000000000000000000000".into(),
        )]),
        link: link.map(str::to_owned),
        sha256: None,
    };
    let mut manifest = Manifest::default();
    fs::create_dir_all(tree.join("usr/bin")).unwrap();
    fs::create_dir_all(tree.join("etc/folder")).unwrap();
    std::os::unix::fs::symlink("usr/bin", tree.join("bin")).unwrap();
    for path in ["usr/bin/ld", "usr/bin/first", "etc/folder/child"] {
        fs::write(tree.join(path), format!("packaged {path}\n")).unwrap();
        manifest
            .entries
            .insert(path.into(), packaged("file", 0o4755, None));
    }
    for path in ["usr/bin/second", "usr/bin/third"] {
        fs::hard_link(tree.join("usr/bin/first"), tree.join(path)).unwrap();
        manifest.entries.insert(
            path.into(),
            packaged("hardlink", 0o4755, Some("usr/bin/first")),
        );
    }
    std::os::unix::fs::symlink("first", tree.join("usr/bin/link")).unwrap();
    manifest.entries.insert(
        "usr/bin/link".into(),
        packaged("symlink", 0o777, Some("first")),
    );
    manifest
        .entries
        .insert("etc/folder".into(), packaged("dir", 0o750, None));
    save(&tree, &manifest).unwrap();
    let archive = base.join("tree.tar");
    write_tree(&tree, File::create(&archive).unwrap(), false).unwrap();

    let run = |name: &str, body: &str| {
        write_recipe(
            &recipes,
            name,
            &format!(
                r#"
const RECIPE_API = 1;
const NEEDS = #{{ inputs: #{{ "archive": "file" }}, outputs: #{{ rootfs: "directory" }} }};
fn build(src, out) {{
{body}
}}
"#
            ),
        );
        let json = base.join(format!("{name}.json"));
        let out = host_command(&recipes)
            .args(["install", name, "--no-persist-state"])
            .arg("--recipes-path")
            .arg(&recipes)
            .arg("--build-dir")
            .arg(base.join(format!("{name}-work")))
            .arg("--input")
            .arg(format!("archive={}", archive.display()))
            .arg("--json-output")
            .arg(&json)
            .output()
            .unwrap();
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).into_owned());
        }
        let ctx: serde_json::Value = serde_json::from_slice(&fs::read(json).unwrap()).unwrap();
        Ok(std::path::PathBuf::from(
            ctx["outputs"]["rootfs"].as_str().unwrap(),
        ))
    };
    let link = |to: &str| ("symlink", 0o777, 0, Some(to.to_owned()));
    let file = |mode: u32, uid: u32| ("file", mode, uid, None);
    let hard = |to: &str| ("hardlink", 0o4755, 74, Some(to.to_owned()));
    // The call, and then what the metadata says: kind, mode, owner, link.
    let cases = [
        (
            "over_file",
            r#"put_link(out, "usr/bin/ld", "ld.bfd");"#,
            vec![("usr/bin/ld", Some(link("ld.bfd")))],
        ),
        (
            "over_file_through_a_linked_folder",
            r#"put_link(out, "bin/ld", "ld.bfd");"#,
            vec![("usr/bin/ld", Some(link("ld.bfd")))],
        ),
        (
            "over_hardlink",
            r#"put_link(out, "usr/bin/third", "ld");"#,
            vec![
                ("usr/bin/first", Some(file(0o4755, 74))),
                ("usr/bin/second", Some(hard("usr/bin/first"))),
                ("usr/bin/third", Some(link("ld"))),
            ],
        ),
        (
            "over_hardlink_target",
            r#"put_link(out, "usr/bin/first", "ld");"#,
            vec![
                ("usr/bin/first", Some(link("ld"))),
                ("usr/bin/second", Some(file(0o4755, 74))),
                ("usr/bin/third", Some(hard("usr/bin/second"))),
            ],
        ),
        (
            "over_link",
            r#"put_link(out, "usr/bin/link", "ld");"#,
            vec![("usr/bin/link", Some(link("ld")))],
        ),
        (
            "file_over_file",
            r#"put(out, "usr/bin/ld", "new\n", 0o640);"#,
            vec![("usr/bin/ld", Some(file(0o640, 74)))],
        ),
        (
            "file_over_link",
            r#"put(out, "usr/bin/link", "new\n", 0o640);"#,
            vec![
                ("usr/bin/link", Some(file(0o640, 0))),
                ("usr/bin/first", Some(file(0o4755, 74))),
            ],
        ),
        (
            "file_over_hardlink_target",
            r#"put(out, "usr/bin/first", "new\n", 0o640);"#,
            vec![
                ("usr/bin/first", Some(file(0o640, 74))),
                ("usr/bin/second", Some(file(0o4755, 74))),
                ("usr/bin/third", Some(hard("usr/bin/second"))),
            ],
        ),
        (
            "file_over_folder",
            r#"put(out, "etc/folder", "new\n", 0o640);"#,
            vec![
                ("etc/folder", Some(file(0o640, 0))),
                ("etc/folder/child", None),
            ],
        ),
    ];
    let mut wrong = Vec::new();
    for (name, call, expected) in cases {
        let body = format!(
            "    target_unpack_tree(INPUTS.archive, out);\n    {call}\n    target_finalize(out);"
        );
        let root = match run(name, &body) {
            Ok(root) => root,
            Err(error) => {
                wrong.push(format!("{name}: {error}"));
                continue;
            }
        };
        let after = levitate_recipe::target::load(&root).unwrap();
        for (path, expected) in expected {
            let found = after
                .entries
                .get(path)
                .map(|e| (e.kind.as_str(), e.mode, e.uid, e.link.clone()));
            if found != expected {
                wrong.push(format!("{name}: {path} is {found:?}, not {expected:?}"));
            }
            let entry = after.entries.get(path);
            if entry.is_some_and(|e| (e.uid == 0) != (e.gid == 0 && e.xattrs.is_empty())) {
                wrong.push(format!("{name}: {path} keeps metadata of what it replaced"));
            }
        }
        if let Err(error) = write_tar(&root, std::io::sink()) {
            wrong.push(format!("{name}: no image can be written: {error:#}"));
        }
    }
    // A tree without target metadata gets none from a link.
    match run(
        "no_metadata",
        r#"    write_file(join_path(out, "a"), "a\n");
    put_link(out, "a", "b");"#,
    ) {
        Ok(root) => {
            if fs::read_link(root.join("a")).ok() != Some("b".into())
                || root.join(levitate_recipe::target::MANIFEST).exists()
            {
                wrong.push("no_metadata: not the link alone".into());
            }
        }
        Err(error) => wrong.push(format!("no_metadata: {error}")),
    }
    // A folder is not replaced by a link.
    match run(
        "over_folder",
        r#"    target_unpack_tree(INPUTS.archive, out);
    put_link(out, "etc/folder", "b");"#,
    ) {
        Err(error) if error.contains("existing directory") => {}
        other => wrong.push(format!("over_folder: {other:?}")),
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
