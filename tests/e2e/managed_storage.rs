//! Real source-tree copy, kept-result restart and named artifact publication
//! on the public Ginux lifecycle. Preconditions: header of `tests/e2e.rs`.
//!
//! The instance root is an overlay whose writable layer is the run's work
//! space, `NEEDS.work_max_bytes` (default 16 GiB, `--work-max-bytes` for one
//! run); a run that fills it fails with the storage message. On the way out
//! `ginux extract --max-bytes` refuses outputs over `storage_max_bytes`.
//! Inputs are injected sealed (root's, no write bits). Inputs and outputs travel
//! as tars of directories, regular files and symlinks, so hard links do not
//! survive: a file linked twice arrives as two independent files.
use super::*;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

#[test]
fn managed_storage_preserves_source_modes_links_and_restart_identity() {
    let (dir, recipes) = create_test_env();
    let source = dir.path().join("rootfs input");
    let bin = source.join("usr/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("tool"), "original").unwrap();
    std::fs::set_permissions(bin.join("tool"), std::fs::Permissions::from_mode(0o600)).unwrap();
    // Staged inputs have no hard links (the injector accepts none): this
    // arrives as a second regular file with the same bytes.
    std::fs::hard_link(bin.join("tool"), bin.join("tool-alias")).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::os::unix::fs::symlink("/usr/bin/tool", source.join("absolute-link")).unwrap();
    write_recipe(
        &recipes,
        "check",
        r#"
const RECIPE_API = 1;
const NEEDS = #{ inputs: #{ rootfs: "directory" }, outputs: #{ rootfs: "directory" } };
fn build(src, out) {
    print("BUILD-RAN");
    copy_tree_contents(INPUTS.rootfs, out);
    exec_checked("/usr/bin/touch",["-d","@1234567890", join_path(out, "usr/bin/tool")]);
    exec_checked("/usr/bin/touch",["-h","-d","@1234567891", join_path(out, "absolute-link")]);
    exec_checked("/usr/bin/touch",["-d","@1234567892", join_path(out, "usr/bin")]);
}
fn verify(out) {
    if read_file(join_path(out, "usr/bin/tool")) != "original" { throw "copy changed source bytes"; }
}
"#,
    );
    let invoke = || {
        let output = recipe_command(&recipes)
            .args(["install", "check", "--keep", "--recipes-path"])
            .arg(&recipes)
            .arg("--build-dir")
            .arg(dir.path().join("destination"))
            .arg("--state-dir")
            .arg(dir.path().join("retained"))
            .arg("--input")
            .arg(format!("rootfs={}", source.display()))
            .output()
            .unwrap();
        assert_success(&output);
        let built = String::from_utf8_lossy(&output.stderr).contains("BUILD-RAN");
        (
            serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
            built,
        )
    };
    // The first run builds; the second publishes the kept result, restored
    // from its snapshot, and must show the same files.
    let mut roots = Vec::new();
    for builds in [true, false] {
        let (result, built) = invoke();
        assert_eq!(built, builds);
        let root = std::path::PathBuf::from(result["outputs"]["rootfs"].as_str().unwrap());
        let file = root.join("usr/bin/tool");
        assert_eq!(
            std::fs::read(&file).unwrap(),
            std::fs::read(root.join("usr/bin/tool-alias")).unwrap()
        );
        assert_ne!(
            std::fs::metadata(&file).unwrap().ino(),
            std::fs::metadata(root.join("usr/bin/tool-alias"))
                .unwrap()
                .ino(),
            "hard links are not carried through the instance"
        );
        assert_eq!(std::fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
        assert_eq!(
            std::fs::metadata(root.join("usr/bin")).unwrap().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::read_link(root.join("absolute-link")).unwrap(),
            Path::new("/usr/bin/tool")
        );
        assert_eq!(std::fs::metadata(&file).unwrap().mtime(), 1234567890);
        assert_eq!(
            std::fs::symlink_metadata(root.join("absolute-link"))
                .unwrap()
                .mtime(),
            1234567891
        );
        assert_eq!(
            std::fs::metadata(root.join("usr/bin")).unwrap().mtime(),
            1234567892
        );
        roots.push(root);
    }
    assert_ne!(roots[0], roots[1]);
    assert_eq!(
        std::fs::read_to_string(roots[0].join("usr/bin/tool")).unwrap(),
        "original"
    );
    assert_eq!(
        std::fs::read_to_string(bin.join("tool")).unwrap(),
        "original"
    );
    assert_eq!(
        std::fs::metadata(bin.join("tool")).unwrap().mode() & 0o777,
        0o600
    );
}

#[test]
fn managed_storage_restores_and_publishes_more_than_4096_entries() {
    let (dir, recipes) = create_test_env();
    let target = dir.path().join("selected-tree");
    std::fs::create_dir(&target).unwrap();
    for index in 0..5000 {
        std::fs::write(target.join(format!("item-{index:04}")), index.to_string()).unwrap();
    }
    write_recipe(
        &recipes,
        "check",
        r#"
const RECIPE_API = 1;
const NEEDS = #{ inputs: #{ target: "directory" }, outputs: #{ tree: "directory" } };
fn build(src, out) {
    if read_file(join_path(out, "item-0000")) != "0" || read_file(join_path(out, "item-4999")) != "4999" { throw "target lost selected entries"; }
}
"#,
    );
    let output = recipe_command(&recipes)
        .args(["install", "check", "--recipes-path"])
        .arg(&recipes)
        .arg("--build-dir")
        .arg(dir.path().join("destination"))
        .arg("--state-dir")
        .arg(dir.path().join("state"))
        .arg("--input")
        .arg(format!("target={}", target.display()))
        .output()
        .unwrap();
    assert_success(&output);
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let published = Path::new(result["outputs"]["tree"].as_str().unwrap());
    assert_eq!(std::fs::read_dir(published).unwrap().count(), 5000);
    for index in 0..5000 {
        assert_eq!(
            std::fs::read_to_string(published.join(format!("item-{index:04}"))).unwrap(),
            index.to_string()
        );
    }
    assert_eq!(std::fs::read_dir(target).unwrap().count(), 5000);
}

#[test]
fn managed_storage_publishes_actual_payload_larger_than_two_gib_under_explicit_bounds() {
    use std::io::{Read, Seek, SeekFrom};
    let (dir, recipes) = create_test_env();
    write_recipe(
        &recipes,
        "check",
        r##"
const RECIPE_API = 1;
const NEEDS = #{ outputs: #{ payload: "file" }, memory_mib: 4096, storage_max_bytes: 3221225472 };
fn build(src, out) {
    let source = join_path(WORK, "payload.c");
    write_file(source, "#include <unistd.h>\n#include <fcntl.h>\n#include <stdio.h>\nint main(int c,char**v){long long n=2147487744LL;int f=open(v[1],O_RDWR|O_CREAT|O_EXCL,0600);if(f<0||ftruncate(f,n)||pwrite(f,\"tailproof\",9,n-9)!=9){perror(\"bounded payload\");return 1;}return close(f)!=0;}\n");
    exec_checked("/usr/bin/gcc",[source,"-o",join_path(WORK, "payload")]);
    exec_checked(join_path(WORK, "payload"),[out]);
}
"##,
    );
    let output = recipe_command(&recipes)
        .args(["install", "check", "--recipes-path"])
        .arg(&recipes)
        .arg("--build-dir")
        .arg(dir.path().join("destination"))
        .arg("--state-dir")
        .arg(dir.path().join("state"))
        .args([
            "--no-persist-state",
            "--memory-mib",
            "4096",
            "--storage-max-bytes",
            "3221225472",
        ])
        .output()
        .unwrap();
    assert_success(&output);
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let mut file = std::fs::File::open(result["outputs"]["payload"].as_str().unwrap()).unwrap();
    assert_eq!(file.metadata().unwrap().len(), 2147487744);
    let mut first = [1; 16];
    file.read_exact(&mut first).unwrap();
    assert_eq!(first, [0; 16]);
    file.seek(SeekFrom::End(-9)).unwrap();
    let mut tail = [0; 9];
    file.read_exact(&mut tail).unwrap();
    assert_eq!(&tail, b"tailproof");
    file.seek(SeekFrom::Start(0)).unwrap();
    let mut remaining = 2147487744u64 - 9;
    let mut chunk = vec![0; 1024 * 1024];
    while remaining != 0 {
        let count = remaining.min(chunk.len() as u64) as usize;
        file.read_exact(&mut chunk[..count]).unwrap();
        assert!(
            chunk[..count].iter().all(|byte| *byte == 0),
            "large payload changed before its tail"
        );
        remaining -= count as u64;
    }
    file.read_exact(&mut tail).unwrap();
    assert_eq!(&tail, b"tailproof");
}

#[test]
fn managed_storage_refuses_outputs_over_the_declared_bound_at_extract() {
    // Within its work space the run is not limited. The archive of `/work` and `/out` is
    // bounded by `storage_max_bytes` (plus tar overhead per object): a sparse
    // 256 MiB file under a 16 MiB bound is refused when the outputs are taken
    // out, with the storage message, and nothing is published.
    let (dir, recipes) = create_test_env();
    write_recipe(
        &recipes,
        "check",
        r#"
const RECIPE_API = 1;
const NEEDS = #{ outputs: #{ payload: "file" } };
fn build(src, out) { exec_checked("/usr/bin/truncate", ["-s", "268435456", out]); }
"#,
    );
    let output = recipe_command(&recipes)
        .args(["install", "check", "--no-persist-state", "--recipes-path"])
        .arg(&recipes)
        .arg("--build-dir")
        .arg(dir.path().join("destination"))
        .arg("--state-dir")
        .arg(dir.path().join("state"))
        .args([
            "--storage-max-bytes",
            "16777216",
            "--storage-max-objects",
            "100",
        ])
        .output()
        .unwrap();
    assert_failure_result(&output, "install");
    let diagnostics = String::from_utf8_lossy(&output.stderr);
    assert!(diagnostics.contains("exceed"), "{diagnostics}");
    assert!(!dir.path().join("state/recipe/exports").exists());
    assert!(leaked_instances().is_empty());
}

/// A recipe whose build writes `megabytes` MiB of real (not sparse) data into
/// `WORK`, through a small C program, so the blocks are taken from the run's
/// work space.
fn work_filler(megabytes: u64, work_max_bytes: Option<u64>) -> String {
    let declared = work_max_bytes
        .map(|bytes| format!(", work_max_bytes: {bytes}"))
        .unwrap_or_default();
    format!(
        r##"
const RECIPE_API = 1;
const NEEDS = #{{ outputs: #{{ payload: "file" }}{declared} }};
fn build(src, out) {{
    let source = join_path(WORK, "fill.c");
    write_file(source, "#include <stdio.h>\n#include <string.h>\n#include <unistd.h>\n#include <fcntl.h>\nint main(int c,char**v){{static char b[1<<20];memset(b,'x',sizeof b);int f=open(v[1],O_WRONLY|O_CREAT|O_TRUNC,0600);if(f<0){{perror(\"fill\");return 1;}}for(int i=0;i<{megabytes};i++){{if(write(f,b,sizeof b)!=(ssize_t)sizeof b){{perror(\"fill\");return 1;}}}}return fsync(f)||close(f);}}\n");
    exec_checked("/usr/bin/gcc", [source, "-o", join_path(WORK, "fill")]);
    exec_checked(join_path(WORK, "fill"), [join_path(WORK, "filled")]);
    write_file(out, "filled");
}}
"##
    )
}

#[test]
fn managed_storage_work_space_full_fails_with_the_storage_message() {
    // 512 MiB of data in a 256 MiB work space: the write fails with ENOSPC in
    // the run, and Recipe names the work space, the field and the flag.
    let (dir, recipes) = create_test_env();
    write_recipe(&recipes, "check", &work_filler(512, Some(268435456)));
    let output = recipe_command(&recipes)
        .args(["install", "check", "--no-persist-state", "--recipes-path"])
        .arg(&recipes)
        .arg("--build-dir")
        .arg(dir.path().join("destination"))
        .arg("--state-dir")
        .arg(dir.path().join("state"))
        .output()
        .unwrap();
    assert_failure_result(&output, "install");
    let diagnostics = String::from_utf8_lossy(&output.stderr);
    assert!(
        diagnostics.contains(
            "backend storage failure: the run's work space (256 MiB) is full. Raise \
             NEEDS.work_max_bytes in the recipe, or run again with --work-max-bytes 512M."
        ),
        "{diagnostics}"
    );
    assert!(!dir.path().join("state/recipe/exports").exists());
    assert!(leaked_instances().is_empty());
}

#[test]
fn managed_storage_work_max_bytes_flag_raises_the_declared_work_space() {
    // The same recipe passes when the caller gives the run 1 GiB.
    let (dir, recipes) = create_test_env();
    write_recipe(&recipes, "check", &work_filler(512, Some(268435456)));
    let output = recipe_command_with_work(&recipes, "1G")
        .args(["install", "check", "--no-persist-state", "--recipes-path"])
        .arg(&recipes)
        .arg("--build-dir")
        .arg(dir.path().join("destination"))
        .arg("--state-dir")
        .arg(dir.path().join("state"))
        .output()
        .unwrap();
    assert_success(&output);
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        std::fs::read_to_string(result["outputs"]["payload"].as_str().unwrap()).unwrap(),
        "filled"
    );
    assert!(leaked_instances().is_empty());
}

#[test]
fn managed_storage_inputs_are_sealed_against_proc_fd_paths() {
    // `/inputs` is injected with `--seal`: root's, without write bits. The
    // path deny on `/inputs` is avoided by going through `/proc/self/fd`, so
    // the attempts must still fail: a write open with EPERM or EACCES, chmod
    // and rename with those, ENOENT (Ginux refuses `/proc/self/fd` paths that
    // way) or EROFS (the kernel backend mounts `/inputs` read-only). An errno
    // proves nothing alone, so the program then checks that the content and
    // the mode are unchanged, the file is still under its name and no `moved`
    // exists.
    let (dir, recipes) = create_test_env();
    let note = dir.path().join("note.txt");
    std::fs::write(&note, "sealed").unwrap();
    std::fs::set_permissions(&note, std::fs::Permissions::from_mode(0o644)).unwrap();
    write_recipe(
        &recipes,
        "check",
        r##"
const RECIPE_API = 1;
const NEEDS = #{ inputs: #{ note: "file" }, outputs: #{ report: "file" } };
fn build(src, out) {
    let source = join_path(WORK, "seal.c");
    write_file(source, "#include <stdio.h>\n#include <errno.h>\n#include <fcntl.h>\n#include <string.h>\n#include <sys/stat.h>\n#include <unistd.h>\nstatic int refused(int e,int enoent){return e==EPERM||e==EACCES||(enoent&&(e==ENOENT||e==EROFS));}\nint main(int c,char**v){int f=open(v[1],O_RDONLY);int d=open(v[2],O_RDONLY|O_DIRECTORY);if(f<0||d<0){perror(\"open\");return 1;}\nstruct stat before,after,named,moved;if(fstat(f,&before)){perror(\"fstat\");return 1;}\nchar p[64],a[96],b[96];snprintf(p,sizeof p,\"/proc/self/fd/%d\",f);snprintf(a,sizeof a,\"/proc/self/fd/%d/%s\",d,v[3]);snprintf(b,sizeof b,\"/proc/self/fd/%d/moved\",d);\nint m=chmod(p,0666);int me=errno;int r=rename(a,b);int re=errno;int w=open(p,O_WRONLY);int we=errno;\nprintf(\"chmod=%d:%s rename=%d:%s write=%d:%s\",m,m?strerror(me):\"ok\",r,r?strerror(re):\"ok\",w,w<0?strerror(we):\"ok\");\nint same=!fstat(f,&after)&&(after.st_mode&07777)==(before.st_mode&07777);\nint there=!fstatat(d,v[3],&named,AT_SYMLINK_NOFOLLOW)&&named.st_ino==before.st_ino;\nchar text[16]={0};int kept=pread(f,text,sizeof text-1,0)==6&&!strcmp(text,\"sealed\");\nint gone=fstatat(d,\"moved\",&moved,AT_SYMLINK_NOFOLLOW)&&errno==ENOENT;\nprintf(\" mode_same=%d named=%d moved_absent=%d kept=%d\\n\",same,there,gone,kept);\nreturn !(m&&refused(me,1)&&r&&refused(re,1)&&w<0&&refused(we,0)&&same&&there&&gone&&kept);}\n");
    exec_checked("/usr/bin/gcc", [source, "-o", join_path(WORK, "seal")]);
    let name = INPUTS.note.split("/").pop();
    let report = exec_output(join_path(WORK, "seal"), [INPUTS.note, INPUTS.note.sub_string(0, INPUTS.note.len() - name.len() - 1), name]);
    write_file(out, report);
}
"##,
    );
    let output = recipe_command(&recipes)
        .args(["install", "check", "--no-persist-state", "--recipes-path"])
        .arg(&recipes)
        .arg("--build-dir")
        .arg(dir.path().join("destination"))
        .arg("--state-dir")
        .arg(dir.path().join("state"))
        .arg("--input")
        .arg(format!("note={}", note.display()))
        .output()
        .unwrap();
    assert_success(&output);
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let report = std::fs::read_to_string(result["outputs"]["report"].as_str().unwrap()).unwrap();
    assert!(
        report.starts_with("chmod=-1:")
            && report.contains(" rename=-1:")
            && report.contains(" write=-1:")
            && report.contains(" mode_same=1 named=1 moved_absent=1 kept=1"),
        "{report}"
    );
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "sealed");
    assert!(leaked_instances().is_empty());
}
