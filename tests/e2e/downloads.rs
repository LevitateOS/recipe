use super::*;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

pub(super) fn serve_download(
    body: impl AsRef<[u8]>,
    advertised_length: usize,
) -> (String, std::thread::JoinHandle<String>) {
    serve_response(
        "200 OK",
        &format!("Content-Length: {advertised_length}\r\n"),
        body,
    )
}

fn serve_response(
    status: &'static str,
    headers: &str,
    body: impl AsRef<[u8]>,
) -> (String, std::thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/payload", listener.local_addr().unwrap());
    let headers = headers.to_owned();
    let body = body.as_ref().to_vec();
    let server = std::thread::spawn(move || {
        let (mut stream, received) = accept_request(&listener);
        write!(
            stream,
            "HTTP/1.1 {status}\r\n{headers}Connection: close\r\n\r\n"
        )
        .unwrap();
        stream.write_all(&body).unwrap();
        received
    });
    (url, server)
}

pub(super) fn accept_request(listener: &TcpListener) -> (TcpStream, String) {
    // This includes coordinator image/input preparation before a workload
    // can connect. It is a fixture startup allowance, not the HTTP read or
    // production download timeout; concurrent full-image checks can exceed
    // the former two-minute window before any network operation begins.
    let deadline = Instant::now() + Duration::from_secs(600);
    let (mut stream, _) = loop {
        match listener.accept() {
            Ok(connection) => break connection,
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("download CLI did not connect to its HTTP fixture: {error}"),
        }
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut request = BufReader::new(&mut stream);
    let mut line = String::new();
    let mut received = String::new();
    loop {
        line.clear();
        if request.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
            break;
        }
        received.push_str(&line);
    }
    (stream, received)
}

/// Serve one bounded set of normal package requests on a shared origin.
pub(super) fn serve_files(files: Vec<(String, Vec<u8>)>) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/payload/", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let mut files: std::collections::BTreeMap<_, _> = files
            .into_iter()
            .map(|(name, body)| (format!("/payload/{name}"), body))
            .collect();
        while !files.is_empty() {
            let (mut stream, request) = accept_request(&listener);
            let path = request
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();
            let body = files
                .remove(path)
                .expect("unexpected or repeated package request");
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            stream.write_all(&body).unwrap();
        }
    });
    (url, server)
}

fn download_recipe(recipes: &Path, url: &str, digest: &str, prefix: Option<&str>, resume: bool) {
    let endpoints: Vec<&str> = url
        .strip_prefix("http://")
        .filter(|url| !url.chars().any(char::is_control))
        .map(|url| vec![url.split('/').next().unwrap()])
        .unwrap_or_default();
    write_recipe(
        recipes,
        "download-payload",
        &format!(
            r#"
const RECIPE_API = 1;
const NEEDS = #{{ outputs: #{{ product: "file" }}, network: {endpoints:?} }};
const URL = {url:?};
const DIGEST = {digest:?};
const PREVIOUS = {prefix:?};
fn payload() {{ join_path(WORK, "cache/payload.dat") }}
fn build(src, out) {{
    mkdir(dirname(payload()));
    if {existing} {{ write_file(payload(), PREVIOUS); }}
    download(URL, payload(), DIGEST, {resume});
    verify_sha256(payload(), DIGEST);
    copy_file(payload(), out);
}}
fn cleanup(reason) {{
    if reason == "auto.build.failure" {{
        if {existing} {{
            if read_file(payload()) != PREVIOUS {{ throw "previous payload changed"; }}
        }} else if is_file(payload()) {{ throw "failed transfer was published"; }}
        if glob_list(join_path(dirname(payload()), ".recipe-download.*")).len != 0 {{
            throw "download staging leaked";
        }}
        log("DOWNLOAD_CACHE_PRESERVED");
    }}
}}
"#,
            existing = prefix.is_some(),
            prefix = prefix.unwrap_or("")
        ),
    );
}

fn download_command(recipes: &Path, url: Option<&str>) -> Command {
    let mut command = recipe_command(recipes);
    command
        .args([
            "install",
            "download-payload",
            "--no-persist-state",
            "--recipes-path",
        ])
        .arg(recipes);
    if let Some(url) = url {
        let authority = url
            .strip_prefix("http://")
            .unwrap()
            .split('/')
            .next()
            .unwrap();
        command.args(["--network-host", authority]);
    } else {
        command.arg("--no-network");
    }
    command
}

#[test]
fn managed_verified_download_checks_digest_before_publication() {
    use sha2::{Digest, Sha256};
    let digest = hex::encode(Sha256::digest(b"hello world"));
    for prefix in [None, Some("previous verified payload")] {
        for payload in ["hello world", "wrong world"] {
            let (_dir, recipes) = create_test_env();
            let (url, server) = serve_download(payload, payload.len());
            download_recipe(&recipes, &url, &digest, prefix, false);
            let source = std::fs::read(recipes.join("download-payload.rhai")).unwrap();
            let output = download_command(&recipes, Some(&url)).output().unwrap();
            server.join().unwrap();
            if payload == "hello world" {
                assert_success(&output);
                let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(result["state"], "installed");
            } else {
                assert!(!output.status.success());
                let diagnostic = String::from_utf8_lossy(&output.stderr);
                assert!(
                    diagnostic.contains("integrity check failed"),
                    "{diagnostic}"
                );
                assert!(
                    diagnostic.contains("DOWNLOAD_CACHE_PRESERVED"),
                    "{diagnostic}"
                );
            }
            assert_eq!(
                std::fs::read(recipes.join("download-payload.rhai")).unwrap(),
                source
            );
        }
    }
}

#[test]
fn managed_resume_validates_ranges_and_complete_digest() {
    use sha2::{Digest, Sha256};
    let digest = hex::encode(Sha256::digest(b"hello world"));
    for (status, headers, body, prefix, valid) in [
        (
            "206 Partial Content",
            "Content-Range: bytes 6-10/11\r\nContent-Length: 5\r\n",
            "world",
            "hello ",
            true,
        ),
        (
            "206 Partial Content",
            "Content-Range: bytes 6-10/11\r\nContent-Length: 5\r\n",
            "other",
            "hello ",
            false,
        ),
        (
            "416 Range Not Satisfiable",
            "Content-Range: bytes */11\r\nContent-Length: 0\r\n",
            "",
            "hello world",
            true,
        ),
        (
            "416 Range Not Satisfiable",
            "Content-Range: bytes */11\r\nContent-Length: 0\r\n",
            "",
            "wrong world",
            false,
        ),
        (
            "416 Range Not Satisfiable",
            "Content-Range: bytes */12\r\nContent-Length: 0\r\n",
            "",
            "hello world",
            false,
        ),
        (
            "206 Partial Content",
            "Content-Range: bytes 5-9/10\r\nContent-Length: 5\r\n",
            "world",
            "hello ",
            false,
        ),
        (
            "206 Partial Content",
            "Content-Length: 5\r\n",
            "world",
            "hello ",
            false,
        ),
        (
            "206 Partial Content",
            "Content-Range: bytes 6-10/11\r\nContent-Length: 5\r\n",
            "wo",
            "hello ",
            false,
        ),
        (
            "200 OK",
            "Content-Length: 11\r\n",
            "hello world",
            "hello ",
            false,
        ),
    ] {
        let (_dir, recipes) = create_test_env();
        let (url, server) = serve_response(status, headers, body);
        download_recipe(&recipes, &url, &digest, Some(prefix), true);
        let output = download_command(&recipes, Some(&url)).output().unwrap();
        let request = server.join().unwrap().to_lowercase();
        assert!(request.contains(&format!("range: bytes={}-", prefix.len())));
        assert!(request.contains("accept-encoding: identity"));
        if valid {
            assert_success(&output);
        } else {
            assert!(
                !output.status.success(),
                "accepted invalid resume {headers}"
            );
            let diagnostic = String::from_utf8_lossy(&output.stderr);
            assert!(
                diagnostic.contains("DOWNLOAD_CACHE_PRESERVED"),
                "{diagnostic}"
            );
        }
    }
}

#[test]
fn managed_interrupted_download_preserves_previous_bytes() {
    use sha2::{Digest, Sha256};
    let digest = hex::encode(Sha256::digest(b"complete payload"));
    for resume in [false, true] {
        for prefix in [None, Some("previous payload")] {
            let (_dir, recipes) = create_test_env();
            let (url, server) = serve_download("truncated", 1024);
            download_recipe(&recipes, &url, &digest, prefix, resume);
            let output = download_command(&recipes, Some(&url)).output().unwrap();
            let request = server.join().unwrap();
            assert!(
                request.starts_with("GET /payload HTTP/1.1\r\n"),
                "{request}"
            );
            std::fs::write(
                recipes
                    .parent()
                    .unwrap()
                    .join("interrupted-http-request.txt"),
                &request,
            )
            .unwrap();
            assert!(!output.status.success());
            let diagnostic = String::from_utf8_lossy(&output.stderr);
            assert!(
                diagnostic.contains("DOWNLOAD_CACHE_PRESERVED"),
                "{diagnostic}"
            );
        }
    }
}

#[test]
fn managed_download_rejects_invalid_arguments_without_network() {
    for (url, digest, diagnostic) in [
        (
            "https://example.invalid/payload",
            "not-a-sha256".to_owned(),
            "64 hexadecimal",
        ),
        (
            "file:///inputs/source",
            "0".repeat(64),
            "http:// or https://",
        ),
        (
            "https://example.invalid/\npayload",
            "0".repeat(64),
            "http:// or https://",
        ),
    ] {
        let (_dir, recipes) = create_test_env();
        download_recipe(
            &recipes,
            url,
            &digest,
            Some("previous verified payload"),
            false,
        );
        let output = download_command(&recipes, None).output().unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(diagnostic), "{stderr}");
        assert!(stderr.contains("DOWNLOAD_CACHE_PRESERVED"), "{stderr}");
    }
}

#[test]
fn managed_download_rejects_directory_destinations_without_network() {
    let (_dir, recipes) = create_test_env();
    write_recipe(
        &recipes,
        "download-payload",
        &format!(
            r#"
const RECIPE_API = 1;
const NEEDS = #{{ outputs: #{{ product: "file" }} }};
fn build(src, out) {{
    let cache = join_path(WORK, "cache");
    mkdir(cache);
    write_file(join_path(cache, "previous"), "keep verified bytes");
    for destination in [cache, "/"] {{
        let rejected = false;
        try {{ download("https://example.invalid/payload", destination, {digest:?}); }}
        catch (error) {{
            if !error.to_string().contains("regular file") {{ throw error; }}
            rejected = true;
        }}
        if !rejected {{ throw "directory destination accepted"; }}
    }}
    if read_file(join_path(cache, "previous")) != "keep verified bytes" {{ throw "cache was changed"; }}
    write_file(out, "checked");
}}
"#,
            digest = "0".repeat(64)
        ),
    );
    let output = download_command(&recipes, None).output().unwrap();
    assert_success(&output);
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["state"], "installed");
    assert_eq!(
        std::fs::read_to_string(result["outputs"]["product"].as_str().unwrap()).unwrap(),
        "checked"
    );
}

#[test]
fn managed_redirects_require_destination_grants_and_byte_budget() {
    use sha2::Digest;
    use std::net::TcpListener;

    for allowed in [true, false] {
        let (_dir, recipes) = create_test_env();
        let payload = b"redirected verified payload";
        let digest = hex::encode(sha2::Sha256::digest(payload));
        let denied = TcpListener::bind("127.0.0.1:0").unwrap();
        denied.set_nonblocking(true).unwrap();
        let (target, destination) = if allowed {
            let (url, task) = serve_response(
                "200 OK",
                &format!("Content-Length: {}\r\n", payload.len()),
                payload,
            );
            (url, Some(task))
        } else {
            (
                format!("http://{}/payload", denied.local_addr().unwrap()),
                None,
            )
        };
        let (url, redirect) = serve_response(
            "302 Found",
            &format!("Location: {target}\r\nContent-Length: 0\r\n"),
            b"",
        );
        download_recipe(&recipes, &url, &digest, Some("previous payload"), false);
        let mut command = download_command(&recipes, Some(&url));
        if allowed {
            let path = recipes.join("download-payload.rhai");
            let original = std::fs::read_to_string(&path).unwrap();
            let from = url
                .strip_prefix("http://")
                .unwrap()
                .split('/')
                .next()
                .unwrap();
            let to = target
                .strip_prefix("http://")
                .unwrap()
                .split('/')
                .next()
                .unwrap();
            std::fs::write(
                path,
                original.replace(
                    &format!("network: [{from:?}]"),
                    &format!("network: [{from:?}, {to:?}]"),
                ),
            )
            .unwrap();
            command.args([
                "--network-host",
                target
                    .strip_prefix("http://")
                    .unwrap()
                    .split('/')
                    .next()
                    .unwrap(),
            ]);
        }
        let output = command.output().unwrap();
        redirect.join().unwrap();
        if let Some(destination) = destination {
            destination.join().unwrap();
        }
        if allowed {
            assert_success(&output);
            let context: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(
                std::fs::read(context["outputs"]["product"].as_str().unwrap()).unwrap(),
                payload
            );
        } else {
            assert!(!output.status.success());
            assert!(String::from_utf8_lossy(&output.stderr).contains("DOWNLOAD_CACHE_PRESERVED"));
            assert_eq!(
                denied.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
    }

    let (_dir, recipes) = create_test_env();
    let payload = vec![b'x'; 16 * 1024];
    let digest = hex::encode(sha2::Sha256::digest(&payload));
    let (url, server) = serve_response(
        "200 OK",
        &format!("Content-Length: {}\r\n", payload.len()),
        &payload,
    );
    download_recipe(&recipes, &url, &digest, Some("previous payload"), false);
    let output = download_command(&recipes, Some(&url))
        .args(["--network-max-bytes", "512"])
        .output()
        .unwrap();
    // The peer may observe closure as soon as the supervisor exhausts the grant;
    // that is an I/O result inside the thread, never a panic.
    server.join().expect("download fixture server panicked");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("DOWNLOAD_CACHE_PRESERVED"));
}

#[test]
fn managed_concurrent_download_cache_survives_offline_reinstall() {
    use sha2::Digest;
    use std::process::Stdio;

    let (dir, recipes) = create_test_env();
    let payload = b"single verified acquisition shared by writers";
    let digest = hex::encode(sha2::Sha256::digest(payload));
    let (url, server) = serve_response(
        "200 OK",
        &format!("Content-Length: {}\r\n", payload.len()),
        payload,
    );
    let endpoint = url
        .strip_prefix("http://")
        .unwrap()
        .split('/')
        .next()
        .unwrap();
    write_recipe(
        &recipes,
        "cached",
        &format!(
            r#"
const RECIPE_API = 1;
const NEEDS = #{{ outputs: #{{ product: "file" }}, network: [{endpoint:?}] }};
fn build(src, out) {{
    let source = join_path(WORK, "source");
    download({url:?}, source, {digest:?});
    verify_sha256(source, {digest:?});
    copy_file(source, out);
}}
"#
        ),
    );
    // The same options for every run: the network grant is part of a
    // result's identity, so a run with other grants would not reuse it.
    let command = |operation: &str| {
        let mut command = recipe_command(&recipes);
        command
            .args([operation, "cached", "--keep", "--recipes-path"])
            .arg(&recipes)
            .arg("--build-dir")
            .arg(dir.path().join("destination"))
            .arg("--state-dir")
            .arg(dir.path().join("retained"))
            .args(["--network-host", endpoint])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    };
    // Two builds race for the one destination; the second finds the first's
    // kept result, so the server answers a single request.
    let first = command("build").spawn().unwrap();
    let second = command("build").spawn().unwrap();
    let first = first.wait_with_output().unwrap();
    let second = second.wait_with_output().unwrap();
    assert_success(&first);
    assert_success(&second);
    server.join().unwrap();
    for output in [&first, &second] {
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["state"], "built");
        assert_eq!(result["kept"], true);
    }
    // The server has closed: the kept result is installed without fetching
    // again (a second fetch cannot succeed).
    let offline = command("install").output().unwrap();
    assert_success(&offline);
    let result: serde_json::Value = serde_json::from_slice(&offline.stdout).unwrap();
    assert_eq!(result["state"], "installed");
    assert_eq!(
        std::fs::read(result["outputs"]["product"].as_str().unwrap()).unwrap(),
        payload
    );
}

#[test]
fn managed_program_reaches_an_undeclared_address_on_a_granted_port() {
    // Documents an accepted regression of the public lifecycle (docs/runtime-limits.md):
    // a grant is a port on the shared host network (`tcp:PORT`), not an
    // address. Recipe's own downloads still reach only the declared
    // `HOST:PORT` (the worker enforces that, see the redirect cases above),
    // but a program the recipe starts can connect to any address on the
    // granted port, with no connection or byte cap. If a later Ginux
    // enforces destination grants, this case is the one to turn around.
    let (_dir, recipes) = create_test_env();
    let granted = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = granted.local_addr().unwrap().port();
    let undeclared = TcpListener::bind(("127.0.0.2", port))
        .expect("the same port on a second loopback address must be free");
    undeclared.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, received) = accept_request(&undeclared);
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nreached"
        )
        .unwrap();
        received
    });
    write_recipe(
        &recipes,
        "reach",
        &format!(
            r#"
const RECIPE_API = 1;
const NEEDS = #{{ outputs: #{{ product: "file" }}, network: ["127.0.0.1:{port}"] }};
fn build(src, out) {{
    let status = exec("curl", ["--noproxy", "*", "--max-time", "5", "-fsS", "http://127.0.0.2:{port}/undeclared"]);
    write_file(out, status.to_string());
}}
"#
        ),
    );
    let output = recipe_command(&recipes)
        .args(["install", "reach", "--no-persist-state", "--recipes-path"])
        .arg(&recipes)
        .output()
        .unwrap();
    assert_success(&output);
    let received = server.join().unwrap();
    assert!(received.starts_with("GET /undeclared"), "{received}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        std::fs::read_to_string(result["outputs"]["product"].as_str().unwrap()).unwrap(),
        "0"
    );
    drop(granted);
}

/// After a failure the next attempt opens a new connection to every host: an
/// idle one may be dead too, and waiting for an answer on it has no limit.
/// The origin that redirects says whether it was asked twice on one.
#[test]
fn a_download_is_tried_again_on_new_connections() {
    use sha2::{Digest, Sha256};
    let body: Vec<u8> = (0..200_000u32).map(|n| (n % 251) as u8).collect();
    let digest = hex::encode(Sha256::digest(&body));
    let origin = TcpListener::bind("127.0.0.1:0").unwrap();
    let files = TcpListener::bind("127.0.0.1:0").unwrap();
    let hosts = [&origin, &files].map(|listener| listener.local_addr().unwrap().to_string());

    let target = format!("http://{}/payload", hosts[1]);
    // How many requests each connection to the origin carried.
    let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let counts = asked.clone();
    std::thread::spawn(move || {
        for (number, stream) in origin.incoming().enumerate() {
            let mut stream = stream.unwrap();
            counts.lock().unwrap().push(0);
            let (counts, target) = (counts.clone(), target.clone());
            std::thread::spawn(move || {
                let request = BufReader::new(stream.try_clone().unwrap());
                for line in request.lines().map_while(Result::ok) {
                    if line.is_empty() {
                        counts.lock().unwrap()[number] += 1;
                        write!(
                            stream,
                            "HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\n\r\n"
                        )
                        .unwrap();
                    }
                }
            });
        }
    });
    let sent = body.clone();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = accept_request(&files);
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            sent.len()
        )
        .unwrap();
        stream.write_all(&sent[..sent.len() / 2]).unwrap();
        drop(stream);
        let (mut stream, request) = accept_request(&files);
        let have = request
            .lines()
            .find_map(|line| line.strip_prefix("Range: bytes=")?.strip_suffix('-'))
            .map_or(0, |have| have.parse::<usize>().unwrap());
        write!(
            stream,
            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {have}-{}/{}\r\n\r\n",
            sent.len() - have,
            sent.len() - 1,
            sent.len()
        )
        .unwrap();
        stream.write_all(&sent[have..]).unwrap();
        have
    });
    let (_dir, recipes) = create_test_env();
    write_recipe(
        &recipes,
        "redirected",
        &format!(
            r#"const RECIPE_API = 1;
const NEEDS = #{{ outputs: #{{ product: "file" }}, network: {hosts:?} }};
fn build(src, out) {{
    let file = join_path(WORK, "payload.dat");
    download("http://{}/payload", file, "{digest}", false);
    copy_file(file, out);
}}
"#,
            hosts[0]
        ),
    );
    let output = host_command(&recipes)
        .args(["install", "redirected", "--no-activate", "--recipes-path"])
        .arg(&recipes)
        .output()
        .unwrap();
    assert_success(&output);
    assert_eq!(server.join().unwrap(), body.len() / 2);
    assert_eq!(*asked.lock().unwrap(), [1, 1]);
}
