//! The mirror fallback of pinned downloads (`src/mirrors.rs`): the real CLI
//! against HTTP fixtures on loopback, one for the pinned URL and one per
//! mirror. Preconditions: header of `tests/e2e.rs`.
//!
//! Every fixture command sets `RECIPE_MIRRORS` empty (`host_command`); these
//! cases name their own mirrors, `http://127.0.0.1:PORT/m`, so a file lives
//! at `/m/sha256-<first two hex digits>/<hex>`.
use super::*;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What a fixture answers for one path.
#[derive(Clone)]
enum Answer {
    /// `200 OK` with this body.
    Body(Vec<u8>),
    /// `200 OK` announcing 64 MiB, then one byte every 100 ms until the
    /// fixture stops: a download that is still running.
    Slow,
}

/// An HTTP fixture: answers each path it knows, 404 for any other, and
/// records every request path, until it is dropped.
struct Fixture {
    origin: String,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    task: Option<std::thread::JoinHandle<()>>,
}

impl Fixture {
    fn serve(routes: BTreeMap<String, Answer>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let task = {
            let requests = requests.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let routes = routes.clone();
                            let requests = requests.clone();
                            let stop = stop.clone();
                            std::thread::spawn(move || answer(stream, &routes, &requests, &stop));
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(error) => panic!("mirror fixture accept failed: {error}"),
                    }
                }
            })
        };
        Self {
            origin,
            requests,
            stop,
            task: Some(task),
        }
    }

    /// `host:port` of the fixture.
    fn authority(&self) -> String {
        self.origin.strip_prefix("http://").unwrap().to_owned()
    }

    /// The mirror base this fixture serves.
    fn mirror_base(&self) -> String {
        format!("{}/m", self.origin)
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(task) = self.task.take() {
            task.join().ok();
        }
    }
}

fn answer(
    mut stream: TcpStream,
    routes: &BTreeMap<String, Answer>,
    requests: &Mutex<Vec<String>>,
    stop: &AtomicBool,
) {
    stream.set_nonblocking(false).ok();
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let mut reader = BufReader::new(&mut stream);
    let mut first = String::new();
    if reader.read_line(&mut first).unwrap_or(0) == 0 {
        return;
    }
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
            break;
        }
    }
    let path = first.split_whitespace().nth(1).unwrap_or("").to_owned();
    requests.lock().unwrap().push(path.clone());
    match routes.get(&path) {
        Some(Answer::Body(body)) => {
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(body);
        }
        Some(Answer::Slow) => {
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                64 * 1024 * 1024
            );
            while !stop.load(Ordering::Relaxed) {
                if stream.write_all(b"x").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        None => {
            let _ = write!(
                stream,
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
    }
}

const PAYLOAD: &[u8] = b"the pinned payload of the mirror cases";

fn digest() -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(PAYLOAD))
}

/// The mirror path of [`PAYLOAD`] under `/m`.
fn mirror_path() -> String {
    let hex = digest();
    format!("/m/sha256-{}/{hex}", &hex[..2])
}

/// A fixture that serves [`PAYLOAD`] as a mirror.
fn mirror_with(body: &[u8]) -> Fixture {
    Fixture::serve(BTreeMap::from([(
        mirror_path(),
        Answer::Body(body.to_vec()),
    )]))
}

/// A fixture for the pinned URL `/payload`; None answers 404.
fn upstream(answer: Option<Answer>) -> Fixture {
    Fixture::serve(answer.map_or_else(BTreeMap::new, |answer| {
        BTreeMap::from([("/payload".to_owned(), answer)])
    }))
}

/// A grant on another loopback host for the TCP port of `fixture`: a Ginux
/// run uses a mirror only when `NEEDS.network` declares its port (real
/// mirrors share 443 with the upstream), and the fixtures have random ports.
fn port_of(fixture: &Fixture) -> String {
    let port = fixture.authority().rsplit_once(':').unwrap().1.to_owned();
    format!("127.0.0.2:{port}")
}

/// The recipe `mirrored`: downloads `url` pinned to [`PAYLOAD`] and
/// publishes it; `network` is its `NEEDS.network`.
fn mirrored_recipe(recipes: &Path, url: &str, network: &[String]) {
    write_recipe(
        recipes,
        "mirrored",
        &format!(
            r#"
const RECIPE_API = 1;
const NEEDS = #{{ outputs: #{{ product: "file" }}, network: {network:?} }};
fn build(src, out) {{
    log("BUILD-RAN");
    let file = join_path(WORK, "payload.dat");
    download({url:?}, file, {digest:?});
    copy_file(file, out);
}}
"#,
            digest = digest()
        ),
    );
}

fn install(recipes: &Path, mirrors: &str) -> Command {
    let mut command = recipe_command(recipes);
    command
        .env("RECIPE_MIRRORS", mirrors)
        .args([
            "install",
            "mirrored",
            "--no-persist-state",
            "--recipes-path",
        ])
        .arg(recipes);
    command
}

fn installed(output: &std::process::Output) -> String {
    assert_success(output);
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["state"], "installed");
    std::fs::read_to_string(result["outputs"]["product"].as_str().unwrap()).unwrap()
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Every `authority.json` under `root`.
fn receipts(root: &Path) -> Vec<serde_json::Value> {
    walkdir::WalkDir::new(root)
        .into_iter()
        .map(Result::unwrap)
        .filter(|entry| entry.file_name() == "authority.json")
        .map(|entry| serde_json::from_slice(&std::fs::read(entry.path()).unwrap()).unwrap())
        .collect()
}

#[test]
fn managed_mirror_serves_a_pin_whose_url_answers_404() {
    let (dir, recipes) = create_test_env();
    let upstream = upstream(None);
    let mirror = mirror_with(PAYLOAD);
    mirrored_recipe(
        &recipes,
        &format!("{}/payload", upstream.origin),
        &[upstream.authority(), port_of(&mirror)],
    );
    let output = install(&recipes, &mirror.mirror_base()).output().unwrap();
    assert_eq!(installed(&output), String::from_utf8_lossy(PAYLOAD));
    let text = stderr(&output);
    // The reason keeps what failed and the URL, then who answered what.
    assert!(
        text.contains(&format!(
            "payload.dat from the mirror 127.0.0.1 (download failed: {}/payload: status code 404 (127.0.0.1 answered 404 Not Found))",
            upstream.origin
        )),
        "{text}"
    );
    assert_eq!(upstream.requests(), ["/payload"]);
    assert_eq!(mirror.requests(), [mirror_path()]);
    // The mirror's endpoint is Recipe's own: recorded beside the declared
    // ones, never among them.
    let receipt = receipts(dir.path())
        .pop()
        .expect("the run's authority receipt");
    assert_eq!(
        receipt["mirrors"],
        serde_json::json!([mirror.mirror_base()])
    );
    assert!(
        receipt["mirror_endpoints"]
            .as_object()
            .unwrap()
            .contains_key(&mirror.authority()),
        "{receipt}"
    );
    assert!(
        !receipt["host_endpoints"]
            .as_object()
            .unwrap()
            .contains_key(&mirror.authority()),
        "{receipt}"
    );
}

#[test]
fn managed_mirror_replaces_bytes_upstream_changed_under_the_pinned_url() {
    let (_dir, recipes) = create_test_env();
    let upstream = upstream(Some(Answer::Body(
        b"a newer build under the same name".to_vec(),
    )));
    let mirror = mirror_with(PAYLOAD);
    mirrored_recipe(
        &recipes,
        &format!("{}/payload", upstream.origin),
        &[upstream.authority(), port_of(&mirror)],
    );
    let output = install(&recipes, &mirror.mirror_base()).output().unwrap();
    assert_eq!(installed(&output), String::from_utf8_lossy(PAYLOAD));
    let text = stderr(&output);
    assert!(
        text.contains("payload.dat from the mirror 127.0.0.1"),
        "{text}"
    );
    assert!(text.contains("integrity check failed"), "{text}");
    assert_eq!(mirror.requests(), [mirror_path()]);
}

#[test]
fn managed_mirror_serves_a_pin_whose_upstream_host_does_not_resolve() {
    // Fail-before: without the mirror, an unresolvable declared host fails
    // the run before any download ("cannot resolve network host").
    let (_dir, recipes) = create_test_env();
    let mirror = mirror_with(PAYLOAD);
    mirrored_recipe(
        &recipes,
        "http://retired-upstream.invalid/payload",
        &["retired-upstream.invalid:80".to_owned(), port_of(&mirror)],
    );
    let output = install(&recipes, &mirror.mirror_base()).output().unwrap();
    assert_eq!(installed(&output), String::from_utf8_lossy(PAYLOAD));
    let text = stderr(&output);
    assert!(
        text.contains("network grant retired-upstream.invalid:80 is not available"),
        "{text}"
    );
    assert!(
        text.contains("payload.dat from the mirror 127.0.0.1"),
        "{text}"
    );
    assert_eq!(mirror.requests(), [mirror_path()]);

    let unmirrored = install(&recipes, "").output().unwrap();
    assert!(!unmirrored.status.success());
    assert!(
        stderr(&unmirrored).contains("cannot resolve network host retired-upstream.invalid"),
        "{}",
        stderr(&unmirrored)
    );
}

#[test]
fn managed_unresolvable_mirror_is_left_out_and_upstream_serves() {
    let (_dir, recipes) = create_test_env();
    let upstream = upstream(Some(Answer::Body(PAYLOAD.to_vec())));
    mirrored_recipe(
        &recipes,
        &format!("{}/payload", upstream.origin),
        &[upstream.authority(), "127.0.0.2:443".to_owned()],
    );
    let output = install(&recipes, "https://mirror.invalid/m")
        .output()
        .unwrap();
    assert_eq!(installed(&output), String::from_utf8_lossy(PAYLOAD));
    let text = stderr(&output);
    assert!(
        text.contains("mirror mirror.invalid is not available")
            && text.contains("downloads use upstream only"),
        "{text}"
    );
    assert_eq!(upstream.requests(), ["/payload"]);
}

#[test]
fn managed_mirror_with_wrong_bytes_is_skipped_for_the_next() {
    let (_dir, recipes) = create_test_env();
    let upstream = upstream(None);
    let wrong = mirror_with(b"bytes that are not the pinned payload");
    let right = mirror_with(PAYLOAD);
    mirrored_recipe(
        &recipes,
        &format!("{}/payload", upstream.origin),
        &[upstream.authority(), port_of(&wrong), port_of(&right)],
    );
    let output = install(
        &recipes,
        &format!("{} {}", wrong.mirror_base(), right.mirror_base()),
    )
    .output()
    .unwrap();
    assert_eq!(installed(&output), String::from_utf8_lossy(PAYLOAD));
    assert_eq!(wrong.requests(), [mirror_path()]);
    assert_eq!(right.requests(), [mirror_path()]);
}

#[test]
fn managed_every_source_failing_lists_each_attempt_and_the_way_forward() {
    let (_dir, recipes) = create_test_env();
    let upstream = upstream(None);
    let first = Fixture::serve(BTreeMap::new());
    let second = Fixture::serve(BTreeMap::new());
    let url = format!("{}/payload", upstream.origin);
    mirrored_recipe(
        &recipes,
        &url,
        &[upstream.authority(), port_of(&first), port_of(&second)],
    );
    let output = install(
        &recipes,
        &format!("{} {}", first.mirror_base(), second.mirror_base()),
    )
    .output()
    .unwrap();
    assert!(!output.status.success());
    let text = stderr(&output);
    let hex = digest();
    for expected in [
        "downloading the pinned file payload.dat failed.".to_owned(),
        format!(
            "Tried: {url} -> download failed: {url}: status code 404 (127.0.0.1 answered 404 Not Found)"
        ),
        format!(
            "{base}/sha256-{}/{hex} -> mirror download failed: {base}/sha256-{}/{hex}: status code 404 (127.0.0.1 answered 404 Not Found)",
            &hex[..2],
            &hex[..2],
            base = first.mirror_base(),
        ),
        format!(
            "{base}/sha256-{}/{hex} -> mirror download failed: {base}/sha256-{}/{hex}: status code 404 (127.0.0.1 answered 404 Not Found)",
            &hex[..2],
            &hex[..2],
            base = second.mirror_base(),
        ),
        format!("The file with SHA-256 {hex} is no longer served by its upstream"),
        "The way forward: `recipe refresh`".to_owned(),
        format!("sha256/{hex} and run with RECIPE_CACHE_DIR=<folder>"),
    ] {
        assert!(text.contains(&expected), "missing {expected:?} in:\n{text}");
    }
}

#[test]
fn managed_interrupted_download_makes_no_mirror_request() {
    let (_dir, recipes) = create_test_env();
    let upstream = upstream(Some(Answer::Slow));
    let mirror = mirror_with(PAYLOAD);
    mirrored_recipe(
        &recipes,
        &format!("{}/payload", upstream.origin),
        &[upstream.authority()],
    );
    let child = install(&recipes, &mirror.mirror_base())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(600);
    while upstream.requests().is_empty() {
        assert!(Instant::now() < deadline, "the download never started");
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(500));
    unsafe {
        assert_eq!(libc::kill(child.id() as i32, libc::SIGINT), 0);
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(130), "{}", stderr(&output));
    assert!(mirror.requests().is_empty(), "{:?}", mirror.requests());
}

#[test]
fn managed_mirror_list_empty_makes_no_request_and_three_are_refused() {
    let (_dir, recipes) = create_test_env();
    let upstream = upstream(None);
    let mirror = mirror_with(PAYLOAD);
    mirrored_recipe(
        &recipes,
        &format!("{}/payload", upstream.origin),
        &[upstream.authority()],
    );
    let off = install(&recipes, "").output().unwrap();
    assert!(!off.status.success());
    assert!(
        stderr(&off).contains("this run had no mirror to try"),
        "{}",
        stderr(&off)
    );
    assert!(mirror.requests().is_empty());

    let base = mirror.mirror_base();
    let three = install(&recipes, &format!("{base} {base}/a {base}/b"))
        .output()
        .unwrap();
    assert!(!three.status.success());
    assert!(
        stderr(&three).contains("RECIPE_MIRRORS names 3 mirrors; Recipe uses at most 2"),
        "{}",
        stderr(&three)
    );
    assert!(mirror.requests().is_empty());
}

#[test]
fn managed_recipe_without_network_need_gets_no_mirror_endpoint() {
    let (dir, recipes) = create_test_env();
    let mirror = mirror_with(PAYLOAD);
    mirrored_recipe(&recipes, "http://127.0.0.1:9/payload", &[]);
    let output = install(&recipes, &mirror.mirror_base()).output().unwrap();
    assert!(!output.status.success());
    assert!(mirror.requests().is_empty());
    for receipt in receipts(dir.path()) {
        assert_eq!(receipt["mirrors"], serde_json::json!([]), "{receipt}");
        assert_eq!(
            receipt["mirror_endpoints"],
            serde_json::json!({}),
            "{receipt}"
        );
    }
}

#[test]
fn managed_recipe_declaring_eight_hosts_keeps_the_mirror_in_its_own_slot() {
    let (_dir, recipes) = create_test_env();
    let upstream = upstream(None);
    let mirror = mirror_with(PAYLOAD);
    // Six more literal endpoints on ports nothing else takes while the
    // listeners live.
    let reserved = (0..6)
        .map(|_| TcpListener::bind("127.0.0.1:0").unwrap())
        .collect::<Vec<_>>();
    let mut network = vec![upstream.authority()];
    network.extend(
        reserved
            .iter()
            .map(|listener| listener.local_addr().unwrap().to_string()),
    );
    // The eighth grant is the mirror's port, on a host that is not the mirror.
    network.push(port_of(&mirror));
    assert_eq!(network.len(), 8);
    mirrored_recipe(&recipes, &format!("{}/payload", upstream.origin), &network);
    let output = install(&recipes, &mirror.mirror_base()).output().unwrap();
    assert_eq!(installed(&output), String::from_utf8_lossy(PAYLOAD));
    assert_eq!(mirror.requests(), [mirror_path()]);
    drop(reserved);
}

#[test]
fn managed_mirror_list_is_not_part_of_the_saved_result_identity() {
    let (dir, recipes) = create_test_env();
    let upstream = upstream(Some(Answer::Body(PAYLOAD.to_vec())));
    let mirror = mirror_with(PAYLOAD);
    mirrored_recipe(
        &recipes,
        &format!("{}/payload", upstream.origin),
        &[upstream.authority()],
    );
    let build = |mirrors: &str| {
        let mut command = recipe_command(&recipes);
        command
            .env("RECIPE_MIRRORS", mirrors)
            .args(["build", "mirrored", "--keep", "--recipes-path"])
            .arg(&recipes)
            .arg("--build-dir")
            .arg(dir.path().join("destination"))
            .arg("--state-dir")
            .arg(dir.path().join("retained"));
        command.output().unwrap()
    };
    let first = build("");
    assert_success(&first);
    assert!(stderr(&first).contains("BUILD-RAN"), "{}", stderr(&first));
    let second = build(&mirror.mirror_base());
    assert_success(&second);
    let result: serde_json::Value = serde_json::from_slice(&second.stdout).unwrap();
    assert_eq!(result["kept"], true);
    assert!(
        !stderr(&second).contains("BUILD-RAN"),
        "a different RECIPE_MIRRORS rebuilt the result:\n{}",
        stderr(&second)
    );
    assert_eq!(upstream.requests(), ["/payload"]);
}

#[test]
fn managed_ginux_run_leaves_out_a_mirror_on_an_undeclared_port() {
    // A Ginux run's shared network admits any address on a granted port, so
    // a mirror port the recipe did not declare would let the recipe's own
    // programs reach it. Fail-before: when the mirror's port was granted,
    // `curl` here reached the mirror and exited 0.
    let (_dir, recipes) = create_test_env();
    let upstream = upstream(None);
    let mirror = mirror_with(PAYLOAD);
    let object = format!("{}{}", mirror.origin, mirror_path());
    write_recipe(
        &recipes,
        "reach-mirror",
        &format!(
            r#"
const RECIPE_API = 1;
const NEEDS = #{{ outputs: #{{ product: "file" }}, network: [{declared:?}] }};
fn build(src, out) {{
    let status = exec("curl", ["--noproxy", "*", "--max-time", "5", "-fsS", "-o", "/dev/null", {object:?}]);
    write_file(out, status.to_string());
}}
"#,
            declared = upstream.authority(),
        ),
    );
    let output = recipe_command(&recipes)
        .env("RECIPE_MIRRORS", mirror.mirror_base())
        .args([
            "install",
            "reach-mirror",
            "--no-persist-state",
            "--recipes-path",
        ])
        .arg(&recipes)
        .output()
        .unwrap();
    assert_success(&output);
    let text = stderr(&output);
    assert!(
        text.contains(&format!(
            "recipe: mirror {} is not used in this run: it needs TCP port {}",
            mirror.mirror_base(),
            mirror.authority().rsplit_once(':').unwrap().1
        )),
        "{text}"
    );
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_ne!(
        std::fs::read_to_string(result["outputs"]["product"].as_str().unwrap()).unwrap(),
        "0",
        "the recipe's program reached the mirror's port"
    );
    assert!(mirror.requests().is_empty(), "{:?}", mirror.requests());
}
