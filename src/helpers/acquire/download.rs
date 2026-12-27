//! Download helpers for acquiring files
//!
//! File downloads with explicit destinations and atomic publication.
//! All functions take explicit inputs and return explicit outputs.
//!
//! ## Example
//!
//! ```rhai
//! fn build(src, out) {
//!     let archive = download(URL, join_path(WORK, "foo.tar.gz"), SHA256);
//! }
//! ```

use crate::core::output;
use rhai::EvalAltResult;
use sha2::Digest;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use super::super::confine;
use super::super::internal::fs_utils;
use super::super::internal::hash::{self, HashAlgorithm};
use super::super::internal::progress::Spinner;
use super::retry::{Fail, Failure, call_failure, read_failure, retrying, retrying_download};

/// Acquire a complete payload at an explicit path, checking SHA256 before
/// atomically replacing any existing file. Resume preserves the old prefix on
/// every failure and verifies the complete file, including size-only 416 replies.
/// A prefix whose completed file fails its hash is followed by one download
/// from zero (staged, so the old bytes survive if that fails too).
pub fn download(
    url: &str,
    dest: &str,
    sha256: &str,
    resume: bool,
) -> Result<String, Box<EvalAltResult>> {
    super::verify::validate_sha256(sha256)?;
    super::validate_http_url(url)?;
    let path = Path::new(dest);
    if path.file_name().is_none() {
        return Err("download destination must name a regular file".into());
    }
    match confine::lstat(path) {
        Ok(metadata) if !metadata.is_file() => {
            return Err("download destination must be a regular file".into());
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot inspect download destination: {error}").into()),
    }
    if from_cache(path, sha256)? {
        return Ok(dest.to_owned());
    }
    // Set once a resume over an existing prefix ended in a hash failure: the
    // prefix will never match by resuming, so every later attempt of this
    // call downloads from zero. The destination is never removed;
    // `download_impl` replaces it only when the hash matches.
    let mut restarted = false;
    let upstream = retrying_download(url, || {
        if !resume || restarted {
            return download_impl(url, dest, sha256);
        }
        let had_prefix = confine::lstat(path).is_ok_and(|metadata| metadata.len() > 0);
        match resume_impl(url, dest, sha256) {
            Err(fail) if had_prefix && is_hash_failure(&fail) => {
                restarted = true;
                download_impl(url, dest, sha256)
            }
            other => other,
        }
    });
    from_mirrors(url, dest, sha256, None, upstream)
}

/// Whether an attempt failed because the bytes did not match the pinned
/// SHA-256 (the wording of `hash::verify_file_hash` and `save_response`).
fn is_hash_failure(fail: &Fail) -> bool {
    const WORDING: &str = "SHA256 integrity check failed for";
    match fail {
        Fail::Moved(reason) => reason.contains(WORDING),
        Fail::Fatal(error) => error.to_string().contains(WORDING),
        Fail::Transient(_) => false,
    }
}

/// After the pinned URL failed: when the failure means the file moved
/// (`super::retry::Failure::Moved`), try each mirror (`crate::mirrors`) in
/// order, with the same staged write, SHA-256 check and retries. Bytes a
/// mirror serves that do not match are discarded and the next mirror is
/// tried. When every source fails, the error lists each attempt and the way
/// forward.
fn from_mirrors(
    url: &str,
    dest: &str,
    sha256: &str,
    size: Option<i64>,
    upstream: Result<String, Failure>,
) -> Result<String, Box<EvalAltResult>> {
    let upstream_reason = match upstream {
        Ok(value) => return Ok(value),
        Err(Failure::Fatal(error)) => return Err(error),
        Err(Failure::Moved(reason)) => reason,
    };
    let mut tried = vec![(url.to_owned(), upstream_reason.clone())];
    for base in crate::mirrors::worker() {
        let address = crate::mirrors::object_url(base, sha256);
        let attempt = retrying_download(&address, || mirror_impl(&address, dest, sha256, size));
        match attempt {
            Ok(_) => {
                let named = if crate::mirrors::DEFAULT.contains(&base.as_str()) {
                    "the LevitateOS mirror"
                } else {
                    "the mirror"
                };
                output::detail(&format!(
                    "{} from {named} {} ({upstream_reason})",
                    Path::new(dest)
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy(),
                    crate::mirrors::host_of(base),
                ));
                return Ok(dest.to_owned());
            }
            Err(Failure::Fatal(error)) => return Err(error),
            Err(Failure::Moved(reason)) => tried.push((address, reason)),
        }
    }
    Err(all_failed(dest, sha256, &tried).into())
}

/// The error of a pinned download no source could serve: what was tried,
/// what happened, and the way forward.
fn all_failed(dest: &str, sha256: &str, tried: &[(String, String)]) -> String {
    let hex = sha256.to_ascii_lowercase();
    let name = Path::new(dest)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let mut text = format!("downloading the pinned file {name} failed.\n");
    for (index, (address, reason)) in tried.iter().enumerate() {
        let label = if index == 0 { "Tried: " } else { "       " };
        text.push_str(&format!("{label}{address} -> {reason}\n"));
    }
    let mirrors = if tried.len() > 1 {
        "and no mirror holds it"
    } else if crate::mirrors::worker().is_empty() {
        "and this run had no mirror to try (RECIPE_MIRRORS is empty, or the mirror's name did \
         not resolve)"
    } else {
        "and no mirror holds it"
    };
    // A declared host that did not resolve when the run started was never
    // asked: its upstream could not be reached, which says nothing about
    // whether it still serves the file.
    let first = tried.first().map_or("", |(_, reason)| reason.as_str());
    // What the upstream answered, when it answered that the file is not there
    // or gave other bytes than the pinned ones.
    let replaced = [
        " answered 404",
        " answered 410",
        "SHA256 integrity check failed",
        "differs from signed size",
        "exceeds declared length",
    ];
    let upstream = if first.contains(super::net::UNRESOLVED) {
        "was not fetched: the upstream host could not be reached"
    } else if first.contains("is not declared in NEEDS.network") {
        "was not fetched: its upstream redirects to a host the recipe does not declare"
    } else if replaced.iter().any(|sign| first.contains(sign)) {
        "is no longer served by its upstream as pinned"
    } else {
        "could not be fetched from its upstream"
    };
    text.push_str(&format!(
        "The file with SHA-256 {hex} {upstream}, {mirrors}. \
         The way forward: `recipe refresh` and try again (a newer recipe may pin a current \
         build); on a system release, the next release re-pins its groups; or put the file in a \
         folder as sha256/{hex} and run with RECIPE_CACHE_DIR=<folder>. Report it at \
         https://github.com/LevitateOS/LevitateOS/issues with this text."
    ));
    text
}

thread_local! {
    static MIRROR_AGENTS: std::cell::RefCell<Vec<(bool, ureq::Agent)>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn pooled_mirror_agent(https_only: bool) -> Option<ureq::Agent> {
    MIRROR_AGENTS.with(|pool| {
        let mut pool = pool.borrow_mut();
        if let Some((_, agent)) = pool.iter().find(|(k, _)| *k == https_only) {
            return Some(agent.clone());
        }
        let builder = ureq::AgentBuilder::new()
            .try_proxy_from_env(false)
            .https_only(https_only)
            .redirects(5)
            .max_idle_connections_per_host(2)
            .max_idle_connections(8)
            .timeout_connect(super::net::CONNECT_TIMEOUT)
            .timeout_read(Duration::from_secs(300))
            .timeout_write(Duration::from_secs(300));
        let builder = super::net::mirror_agent(builder)?;
        let agent = builder.build();
        pool.push((https_only, agent.clone()));
        Some(agent)
    })
}

/// One attempt at a mirror: a complete download, through the mirror
/// endpoints only (a redirect may reach only the mirrors' hosts).
fn mirror_impl(address: &str, dest: &str, sha256: &str, size: Option<i64>) -> Result<u64, Fail> {
    let Some(agent) = pooled_mirror_agent(address.starts_with("https://")) else {
        return Err(Fail::Moved(
            "no network rule is installed for the mirror".into(),
        ));
    };
    let response = super::net::call(agent.get(address).set("Accept-Encoding", "identity"), None)
        .map_err(|e| call_failure("mirror download failed", e))?;
    let path = Path::new(dest);
    let filename = path.file_name().unwrap_or_default().to_string_lossy();
    match size {
        Some(size) => {
            exact_response(response, dest, sha256, size)?;
            Ok(size as u64)
        }
        None => save_response(response, path, &filename, sha256),
    }
}

/// Note the digest of a download just published, so a recipe's check of it
/// (`verify_sha256`) does not read it again.
fn remember_digest(dest: &Path, sha256: &str) {
    if let Ok(file) = confine::open_read(dest) {
        hash::remember(&file, HashAlgorithm::Sha256, sha256);
    }
}

/// Place the offline cache's copy of the payload pinned by `sha256` at `dest`
/// (`crate::offline_cache`), with no network. False when the cache does not
/// hold it, or holds bytes that do not match (the network is used then).
fn from_cache(dest: &Path, sha256: &str) -> Result<bool, Box<EvalAltResult>> {
    let Some(dir) = crate::offline_cache::worker() else {
        return Ok(false);
    };
    let Some(mut cached) = crate::offline_cache::open(dir, sha256) else {
        return Ok(false);
    };
    fs_utils::ensure_parent_dir(dest)?;
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut file = confine::Staged::new(parent, ".recipe-download.").map_err(|e| {
        format!(
            "cannot create partial download in {}: {}",
            parent.display(),
            e
        )
    })?;
    // Stream-copy with a 1 MiB buffer while tee-hashing SHA-256 in one pass
    // so we never re-read the copied file from disk to verify it.
    let mut hasher = sha2::Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let mut bytes = 0u64;
    loop {
        let n = cached
            .read(&mut buf)
            .map_err(|e| format!("cannot read from the offline cache: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        file.file()
            .write_all(&buf[..n])
            .map_err(|e| format!("cannot copy from the offline cache: {e}"))?;
        bytes += n as u64;
    }
    let actual = hex::encode(hasher.finalize());
    if !actual.eq_ignore_ascii_case(sha256) {
        output::detail(&format!(
            "the offline cache's {} does not match its name; using the network",
            sha256.to_ascii_lowercase()
        ));
        return Ok(false);
    }
    // No flush: the cache still holds the bytes, and a run's files are made
    // durable when Recipe keeps them.
    file.persist(dest)
        .map_err(|e| format!("cannot publish download to {}: {}", dest.display(), e))?;
    remember_digest(dest, sha256);
    output::detail(&format!(
        "{} from the offline cache ({bytes} bytes)",
        dest.file_name().unwrap_or_default().to_string_lossy()
    ));
    Ok(true)
}

fn download_impl(url: &str, dest: &str, sha256: &str) -> Result<String, Fail> {
    let dest_path = Path::new(dest);

    let filename = dest_path
        .file_name()
        .expect("download() rejects destinations without a file name")
        .to_string_lossy()
        .to_string();

    let response = request(url)?
        .call()
        .map_err(|e| call_failure("download failed", e))?;
    let total_bytes = save_response(response, dest_path, &filename, sha256)?;
    output::detail(&format!("downloaded {} ({} bytes)", filename, total_bytes));

    Ok(dest.to_string())
}

// ============================================================================
// Internal helpers
// ============================================================================

fn request(url: &str) -> Result<super::Fetch, Box<EvalAltResult>> {
    Ok(super::download_request(url, Duration::from_secs(300))?.set("Accept-Encoding", "identity"))
}

/// [`request`] for metadata, which is small and bounded as a whole too.
fn metadata_request(url: &str) -> Result<super::Fetch, Box<EvalAltResult>> {
    Ok(super::http_request(url, Duration::from_secs(300))?.set("Accept-Encoding", "identity"))
}

fn identity_encoding(response: &ureq::Response) -> Result<(), Box<EvalAltResult>> {
    if response
        .header("content-encoding")
        .is_some_and(|value| !value.eq_ignore_ascii_case("identity"))
    {
        return Err("download requires identity Content-Encoding".into());
    }
    Ok(())
}

fn content_length(response: &ureq::Response) -> Result<Option<u64>, Box<EvalAltResult>> {
    response
        .header("content-length")
        .map(|value| {
            value
                .parse()
                .map_err(|_| "invalid download Content-Length".into())
        })
        .transpose()
}

fn resume_impl(url: &str, dest: &str, sha256: &str) -> Result<String, Fail> {
    let dest_path = Path::new(dest);
    let prefix = match confine::open_read(dest_path) {
        Ok(file) => {
            let metadata = file
                .metadata()
                .map_err(|e| format!("cannot inspect resume prefix: {e}"))?;
            if !metadata.is_file() {
                return Err("resume destination must be a regular file".into());
            }
            Some((file, metadata.len()))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("cannot open resume prefix: {error}").into()),
    };
    let existing_len = prefix.as_ref().map_or(0, |(_, len)| *len);
    let mut req = request(url)?;
    if existing_len > 0 {
        req = req.set("Range", &format!("bytes={existing_len}-"));
    }
    // ureq returns HTTP error statuses as Error::Status, including 416.
    let response = match req.call() {
        Ok(response) => response,
        Err(ureq::Error::Status(416, response)) if existing_len > 0 => response,
        Err(error) => return Err(call_failure("download failed", error)),
    };
    let filename = dest_path.file_name().unwrap_or_default().to_string_lossy();
    if existing_len == 0 {
        save_response(response, dest_path, &filename, sha256)?;
        return Ok(dest.to_owned());
    }
    match response.status() {
        416 => {
            let total = response.header("content-range")
                .and_then(|range| range.strip_prefix("bytes */"))
                .and_then(|value| value.parse::<u64>().ok())
                .ok_or("resume returned 416 without a valid Content-Range")?;
            if total != existing_len {
                return Err(format!("resume prefix size {existing_len} does not match remote size {total}").into());
            }
            hash::verify_file_hash(dest_path, sha256, HashAlgorithm::Sha256)?;
        }
        206 => {
            identity_encoding(&response)?;
            let (bounds, total) = response.header("content-range")
                .and_then(|range| range.strip_prefix("bytes "))
                .and_then(|range| range.split_once('/'))
                .ok_or("resume requires a valid Content-Range")?;
            let (start, end) = bounds.split_once('-').ok_or("invalid resume Content-Range bounds")?;
            let start = start.parse::<u64>().map_err(|_| "invalid resume range start")?;
            let end = end.parse::<u64>().map_err(|_| "invalid resume range end")?;
            let total = total.parse::<u64>().map_err(|_| "invalid resume range total")?;
            if start != existing_len || end < start || end.checked_add(1) != Some(total) {
                return Err("resume Content-Range does not cover the requested remainder".into());
            }
            if content_length(&response)?.is_some_and(|len| len != total - start) {
                return Err("resume Content-Length does not match Content-Range".into());
            }
            save_response_with_prefix(response, dest_path, &filename, prefix, Some(total), sha256)?;
        }
        200 => return Err("resume requested but server did not honor Range (returned 200); use download to restart explicitly".into()),
        status => return Err(format!("unexpected HTTP status {status} while resuming").into()),
    }
    Ok(dest.to_owned())
}

/// Write a response beside its destination, then publish the completed file.
fn save_response(
    response: ureq::Response,
    dest: &Path,
    filename: &str,
    sha256: &str,
) -> Result<u64, Fail> {
    if response.status() != 200 {
        return Err(Fail::Moved(format!(
            "expected complete HTTP response (200), received {}",
            response.status()
        )));
    }
    identity_encoding(&response)?;
    let total = content_length(&response)?;
    save_response_with_prefix(response, dest, filename, None, total, sha256)
}

fn save_response_with_prefix(
    response: ureq::Response,
    dest: &Path,
    filename: &str,
    prefix: Option<(File, u64)>,
    expected_total: Option<u64>,
    sha256: &str,
) -> Result<u64, Fail> {
    let pb = Spinner::new(&format!("downloading {}", filename));
    if let Some(len) = expected_total {
        pb.bytes(len);
    }

    let result = (|| -> Result<u64, Fail> {
        fs_utils::ensure_parent_dir(dest)?;
        let parent = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut file = confine::Staged::new(parent, ".recipe-download.").map_err(|e| {
            format!(
                "cannot create partial download in {}: {}",
                parent.display(),
                e
            )
        })?;

        let mut total_bytes = 0u64;
        // Hashed while writing (resume prefix included), so the staged
        // file is not read back for verification below.
        let mut hasher = sha2::Sha256::new();
        // On the heap: a download can run on a thread with a small stack.
        let mut buffer = vec![0u8; 1024 * 1024];
        if let Some((mut prefix, length)) = prefix {
            while total_bytes < length {
                let want = buffer.len().min((length - total_bytes) as usize);
                let read = prefix
                    .read(&mut buffer[..want])
                    .map_err(|e| format!("cannot stage resume prefix: {e}"))?;
                if read == 0 {
                    break;
                }
                hasher.update(&buffer[..read]);
                file.file()
                    .write_all(&buffer[..read])
                    .map_err(|e| format!("cannot stage resume prefix: {e}"))?;
                total_bytes += read as u64;
            }
            if total_bytes != length {
                return Err("resume prefix changed while staging".into());
            }
        }
        pb.set_position(total_bytes);
        // A front end is told at the start, a few times a second, and at the end.
        crate::core::output::fetch_event(filename, total_bytes, expected_total);
        let mut told = std::time::Instant::now();
        let mut reader = super::net::body(response);
        loop {
            let bytes_read = reader
                .read(&mut buffer)
                .map_err(|e| read_failure("read error", e))?;
            if bytes_read == 0 {
                break;
            }
            total_bytes = total_bytes
                .checked_add(bytes_read as u64)
                .ok_or("download length overflow")?;
            if expected_total.is_some_and(|total| total_bytes > total) {
                return Err(Fail::Moved("download exceeds declared length".into()));
            }
            file.file()
                .write_all(&buffer[..bytes_read])
                .map_err(|e| format!("write error: {}", e))?;
            hasher.update(&buffer[..bytes_read]);
            pb.set_position(total_bytes);
            if told.elapsed() >= std::time::Duration::from_millis(250) {
                crate::core::output::fetch_event(filename, total_bytes, expected_total);
                told = std::time::Instant::now();
            }
        }
        crate::core::output::fetch_event(filename, total_bytes, expected_total);
        if expected_total.is_some_and(|total| total_bytes != total) {
            return Err(Fail::Transient(
                "download ended before the declared length".into(),
            ));
        }
        // Bytes that do not match the pin: the server replaced the file.
        // The wording matches hash::verify_file_hash's, which callers
        // (and the e2e suite) match on.
        let expected = hash::expected_digest(sha256, HashAlgorithm::Sha256)
            .map_err(|error| Fail::Moved(error.to_string()))?;
        let got = hex::encode(hasher.finalize());
        if got != expected {
            return Err(Fail::Moved(format!(
                "SHA256 integrity check failed for '{}'\n  expected: {}\n  got:      {}",
                dest.display(),
                expected,
                got
            )));
        }
        // No flush: whoever takes this file again checks its SHA-256 first
        // and downloads it once more when a power loss damaged it (a resumed
        // download over a prefix that fails its hash starts from zero once),
        // and a flush per file slows an install of several hundred files.
        file.persist(dest)
            .map_err(|e| format!("cannot publish download to {}: {}", dest.display(), e))?;
        remember_digest(dest, sha256);
        Ok(total_bytes)
    })();
    drop(pb);
    result
}

/// Bounded, exact-byte metadata acquisition. Authenticity is established by the
/// caller's signed metadata protocol; an unbounded text/UTF-8 conversion cannot
/// represent detached binary signatures.
pub fn fetch_bounded(url: &str, dest: &str, limit: i64) -> Result<String, Box<EvalAltResult>> {
    if !(1..=1024 * 1024).contains(&limit) {
        return Err("metadata acquisition bound must be 1..1048576 bytes".into());
    }
    retrying(url, || {
        fetch_response(
            metadata_request(url)?
                .call()
                .map_err(|e| call_failure("metadata acquisition failed", e))?,
            dest,
            limit,
        )
    })
}
pub fn fetch_bounded_scoped(
    url: &str,
    dest: &str,
    limit: i64,
    prefixes: rhai::Array,
) -> Result<String, Box<EvalAltResult>> {
    if !(1..=1024 * 1024).contains(&limit) {
        return Err("metadata acquisition bound must be 1..1048576 bytes".into());
    }
    retrying(url, || {
        let total = Some(Duration::from_secs(300));
        fetch_response(scoped_response(url, prefixes.clone(), total)?, dest, limit)
    })
}
fn fetch_response(response: ureq::Response, dest: &str, limit: i64) -> Result<String, Fail> {
    if !(1..=1024 * 1024).contains(&limit) {
        return Err("metadata acquisition bound must be 1..1048576 bytes".into());
    }
    if response.status() != 200 {
        return Err("metadata acquisition requires HTTP 200".into());
    }
    identity_encoding(&response)?;
    let declared = content_length(&response)?;
    if declared.is_some_and(|n| n > limit as u64) {
        return Err("metadata exceeds acquisition bound".into());
    }
    let path = Path::new(dest);
    fs_utils::ensure_parent_dir(path)?;
    let parent = path.parent().ok_or("metadata destination needs a parent")?;
    let mut output = confine::Staged::new(parent, ".recipe-fetch.")
        .map_err(|e| format!("metadata staging: {e}"))?;
    let mut input = super::net::body(response).take(limit as u64 + 1);
    let size =
        std::io::copy(&mut input, output.file()).map_err(|e| read_failure("metadata read", e))?;
    if size > limit as u64 || declared.is_some_and(|n| n != size) {
        return Err("metadata length differs from acquisition bound/Content-Length".into());
    }
    // Flushed: no pinned hash would show that a power loss cut it short.
    output
        .file()
        .sync_all()
        .map_err(|e| format!("metadata flush: {e}"))?;
    output
        .persist(path)
        .map_err(|e| format!("metadata publication: {e}"))?;
    Ok(dest.into())
}
/// A signed release's length is authority, not a response header chosen by the
/// server. Publication remains atomic and SHA256-verified by the existing writer.
pub fn download_exact(
    url: &str,
    dest: &str,
    sha256: &str,
    size: i64,
) -> Result<String, Box<EvalAltResult>> {
    if size <= 0 {
        return Err("download length must be positive".into());
    }
    super::verify::validate_sha256(sha256)?;
    if from_cache(Path::new(dest), sha256)? {
        return Ok(dest.to_owned());
    }
    let upstream = retrying_download(url, || {
        exact_response(
            request(url)?
                .call()
                .map_err(|e| call_failure("download failed", e))?,
            dest,
            sha256,
            size,
        )
    });
    from_mirrors(url, dest, sha256, Some(size), upstream)
}
/// The project's own prebuilt artifacts (`LevitateOS/prebuilt`, the
/// builder's `prebuilt-fetch.rhai`), restricted to granted URL prefixes on
/// purpose. It gets no mirror (`crate::mirrors`): these artifacts are not
/// pinned inputs and the mirror does not hold them.
pub fn download_exact_scoped(
    url: &str,
    dest: &str,
    sha256: &str,
    size: i64,
    prefixes: rhai::Array,
) -> Result<String, Box<EvalAltResult>> {
    if size <= 0 {
        return Err("download length must be positive".into());
    }
    super::verify::validate_sha256(sha256)?;
    if from_cache(Path::new(dest), sha256)? {
        return Ok(dest.to_owned());
    }
    retrying(url, || {
        exact_response(
            scoped_response(url, prefixes.clone(), None)?,
            dest,
            sha256,
            size,
        )
    })
}
fn exact_response(
    response: ureq::Response,
    dest: &str,
    sha256: &str,
    size: i64,
) -> Result<String, Fail> {
    if size <= 0 {
        return Err("download length must be positive".into());
    }
    super::verify::validate_sha256(sha256)?;
    if response.status() != 200 {
        return Err(Fail::Moved(format!(
            "complete download requires HTTP 200, received {}",
            response.status()
        )));
    }
    identity_encoding(&response)?;
    if content_length(&response)?.is_some_and(|n| n != size as u64) {
        return Err(Fail::Moved(
            "download Content-Length differs from signed size".into(),
        ));
    }
    let path = Path::new(dest);
    save_response_with_prefix(
        response,
        path,
        &path.file_name().unwrap_or_default().to_string_lossy(),
        None,
        Some(size as u64),
        sha256,
    )?;
    Ok(dest.into())
}

/// Follow only explicitly granted HTTPS prefixes, validating before each request.
/// Numeric Ginux grants remain enforced independently; no proxy/DNS bypass.
/// `total` bounds each whole request; silence is bounded either way.
fn scoped_response(
    initial: &str,
    prefixes: rhai::Array,
    total: Option<Duration>,
) -> Result<ureq::Response, Fail> {
    let failure = |message: String| -> Fail { message.into() };
    if prefixes.is_empty() || prefixes.len() > 5 {
        return Err("invalid acquisition prefix count".into());
    }
    let mut grants = Vec::new();
    for prefix in prefixes {
        let prefix = prefix
            .into_string()
            .map_err(|_| "acquisition prefixes must be strings")?;
        let u = url::Url::parse(&prefix).map_err(|e| failure(e.to_string()))?;
        if u.scheme() != "https"
            || u.host_str().is_none()
            || !u.username().is_empty()
            || u.password().is_some()
            || u.query().is_some()
            || u.fragment().is_some()
            || !u.path().ends_with('/')
        {
            return Err(
                "acquisition grant must be an HTTPS prefix without credentials/query/fragment"
                    .into(),
            );
        }
        grants.push(u);
    }
    let mut builder = ureq::AgentBuilder::new()
        .try_proxy_from_env(false)
        .https_only(true)
        .redirects(0)
        .timeout_connect(super::net::CONNECT_TIMEOUT)
        .timeout_read(Duration::from_secs(300))
        .timeout_write(Duration::from_secs(300));
    if let Some(total) = total {
        builder = builder.timeout(total);
    }
    let (agent, record) = super::net::agent(builder);
    let agent = agent.build();
    let mut address = url::Url::parse(initial).map_err(|e| failure(e.to_string()))?;
    let mut redirects = 0;
    loop {
        if address.scheme() != "https"
            || !address.username().is_empty()
            || address.password().is_some()
            || address.fragment().is_some()
            || !grants
                .iter()
                .any(|g| g.origin() == address.origin() && address.path().starts_with(g.path()))
        {
            return Err(
                "acquisition URL/redirect leaves installed HTTPS delivery authority".into(),
            );
        }
        let response = match super::net::call(
            agent
                .get(address.as_str())
                .set("Accept-Encoding", "identity"),
            record.as_ref(),
        ) {
            Ok(r) => r,
            Err(e) => return Err(call_failure("scoped acquisition failed", e)),
        };
        if matches!(response.status(), 301 | 302 | 303 | 307 | 308) {
            if redirects == 5 {
                return Err("too many update redirects".into());
            }
            address = address
                .join(
                    response
                        .header("location")
                        .ok_or("update redirect has no Location")?,
                )
                .map_err(|e| failure(e.to_string()))?;
            redirects += 1;
            continue;
        }
        return Ok(response);
    }
}
