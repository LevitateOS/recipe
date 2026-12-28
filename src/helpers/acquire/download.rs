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
/// A body cut off is continued from the bytes that arrived ([`Carry`]).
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
    let mut carry = Carry::default();
    let upstream = retrying_download(url, || {
        if !resume || restarted || carry.partial.is_some() {
            return download_impl(url, dest, sha256, &mut carry);
        }
        let had_prefix = confine::lstat(path).is_ok_and(|metadata| metadata.len() > 0);
        match resume_impl(url, dest, sha256, &mut carry) {
            Err(fail) if had_prefix && is_hash_failure(&fail) => {
                restarted = true;
                download_impl(url, dest, sha256, &mut carry)
            }
            other => other,
        }
    });
    from_mirrors(url, dest, sha256, None, upstream, carry)
}

/// What a body cut off left: the staged file and what continuing it needs. It
/// lives only inside the call that downloads the file (dropping it deletes the
/// staged file), so an interrupted step still keeps nothing.
struct Partial {
    file: confine::Staged,
    hasher: sha2::Sha256,
    have: u64,
    total: u64,
    /// The server's strong ETag, else its Last-Modified: the header's name and
    /// value, sent back as `If-Range`.
    validator: Option<(&'static str, String)>,
}

/// See [`Carry::counted_at`].
const PROGRESS_SHARE: u64 = 20;

/// What the attempts at one file hand on to the next.
#[derive(Default)]
struct Carry {
    partial: Option<Partial>,
    /// How far the file was when the attempts were last counted from one.
    /// They are counted anew when a continued file got another
    /// 1/[`PROGRESS_SHARE`] further, so at most that many times.
    counted_at: u64,
    /// Whether to start again was asked before; see [`start_again`].
    started_again: bool,
    /// A continued file failed its hash and was downloaded whole once.
    restarted: bool,
}

/// Whether to start again although `partial` could be continued. Only the
/// SHA-256 of the complete file shows that a continued part was damaged or of
/// another version, and then the whole file is needed as well. When the byte
/// cap has room to start again now, but not for the rest and then the whole
/// file, start again: once, so a connection that keeps being cut is continued.
fn start_again(partial: &Partial, carry: &mut Carry) -> bool {
    let rest = partial.total - partial.have;
    !std::mem::replace(&mut carry.started_again, true)
        && super::net::fits(partial.total)
        && !super::net::fits(rest.saturating_add(partial.total))
}

/// The headers that ask for the rest of `partial`.
fn range_headers(partial: Option<&Partial>) -> Vec<(&'static str, String)> {
    let Some(partial) = partial else {
        return Vec::new();
    };
    let mut headers = vec![("Range", format!("bytes={}-", partial.have))];
    if let Some((_, value)) = &partial.validator {
        headers.push(("If-Range", value.clone()));
    }
    headers
}

/// What tells this version of the file from another one of the same URL. A
/// weak ETag does not promise the same bytes, so it is not used.
fn validator(response: &ureq::Response) -> Option<(&'static str, String)> {
    ["etag", "last-modified"].into_iter().find_map(|name| {
        response
            .header(name)
            .filter(|value| !value.starts_with("W/"))
            .map(|value| (name, value.to_owned()))
    })
}

/// Whether `response` is exactly the rest of `partial`, of the same version of
/// the file as far as the server tells.
fn continues(response: &ureq::Response, partial: &Partial) -> bool {
    let (have, total) = (partial.have, partial.total);
    response.status() == 206
        && identity_encoding(response).is_ok()
        && response.header("content-range") == Some(&format!("bytes {have}-{}/{total}", total - 1))
        && content_length(response).is_ok_and(|length| length.is_none_or(|n| n == total - have))
        && partial
            .validator
            .as_ref()
            .is_none_or(|(name, value)| response.header(name).is_none_or(|now| now == value))
}

/// One attempt at a file: the rest of what an earlier attempt left when there
/// is such a part and the server gives exactly that, else the whole file. The
/// SHA-256 of the complete file decides either way; when a continued file
/// fails it, the file is downloaded whole, once.
///
/// `send` makes the request with the headers it is given, `whole` checks and
/// saves a complete response.
fn attempt(
    carry: &mut Carry,
    dest: &Path,
    sha256: &str,
    send: impl Fn(&[(&'static str, String)]) -> Result<ureq::Response, Fail>,
    whole: impl Fn(ureq::Response, &mut Carry) -> Result<u64, Fail>,
) -> Result<u64, Fail> {
    let partial = carry.partial.take();
    if let Some(partial) = partial.filter(|partial| !start_again(partial, carry)) {
        match send(&range_headers(Some(&partial))) {
            Ok(response) if continues(&response, &partial) => {
                let filename = dest.file_name().unwrap_or_default().to_string_lossy();
                let total = Some(partial.total);
                let start = Start::Partial(partial);
                match save_response_with_prefix(
                    response, dest, &filename, start, total, sha256, carry,
                ) {
                    Err(fail) if is_hash_failure(&fail) && !carry.restarted => {
                        carry.restarted = true;
                        output::warning(&format!(
                            "{filename}: the continued download does not match its SHA-256; \
                             downloading it whole"
                        ));
                    }
                    other => return other,
                }
            }
            // The whole file: the server does not continue, or its file changed.
            Ok(response) if response.status() == 200 => {
                drop(partial);
                return whole(response, carry);
            }
            // Not the rest that was asked for, or a refusal of the range (416):
            // ask for the whole file. The part stays for the next attempt or
            // a mirror when that is not given either.
            Ok(_) | Err(Fail::Moved(_)) => match send(&[]) {
                Ok(response) => {
                    drop(partial);
                    return whole(response, carry);
                }
                Err(fail) => {
                    carry.partial = Some(partial);
                    return Err(fail);
                }
            },
            Err(fail) => {
                carry.partial = Some(partial);
                return Err(fail);
            }
        }
    }
    whole(send(&[])?, carry)
}

/// Whether an attempt failed because the bytes did not match the pinned
/// SHA-256 (the wording of `hash::verify_file_hash` and `save_response`).
fn is_hash_failure(fail: &Fail) -> bool {
    const WORDING: &str = "SHA256 integrity check failed for";
    match fail {
        Fail::Moved(reason) => reason.contains(WORDING),
        Fail::Fatal(error) => error.to_string().contains(WORDING),
        Fail::Transient(_) | Fail::Cut(_) => false,
    }
}

/// After the pinned URL failed: when the failure means the file moved
/// (`super::retry::Failure::Moved`), try each mirror (`crate::mirrors`) in
/// order, with the same staged write, SHA-256 check and retries. Bytes a
/// mirror serves that do not match are discarded and the next mirror is
/// tried. A mirror continues what the source before it left: the pin names the
/// bytes, whoever serves them. When every source fails, the error lists each
/// attempt and the way forward.
fn from_mirrors(
    url: &str,
    dest: &str,
    sha256: &str,
    size: Option<i64>,
    upstream: Result<String, Failure>,
    mut carry: Carry,
) -> Result<String, Box<EvalAltResult>> {
    let upstream_reason = match upstream {
        Ok(value) => return Ok(value),
        Err(Failure::Fatal(error)) => return Err(error),
        Err(Failure::Moved(reason)) => reason,
    };
    let mut tried = vec![(url.to_owned(), upstream_reason.clone())];
    for base in crate::mirrors::worker() {
        let address = crate::mirrors::object_url(base, sha256);
        // Another server: its ETag and dates are its own.
        if let Some(partial) = &mut carry.partial {
            partial.validator = None;
        }
        let attempt = retrying_download(&address, || {
            mirror_impl(&address, dest, sha256, size, &mut carry)
        });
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

pub(super) fn forget_mirror_connections() {
    MIRROR_AGENTS.with(|pool| pool.borrow_mut().clear());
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

/// One attempt at a mirror, through the mirror endpoints only (a redirect may
/// reach only the mirrors' hosts).
fn mirror_impl(
    address: &str,
    dest: &str,
    sha256: &str,
    size: Option<i64>,
    carry: &mut Carry,
) -> Result<u64, Fail> {
    let Some(agent) = pooled_mirror_agent(address.starts_with("https://")) else {
        return Err(Fail::Moved(
            "no network rule is installed for the mirror".into(),
        ));
    };
    let path = Path::new(dest);
    let send = |headers: &[(&'static str, String)]| {
        let mut request = agent.get(address).set("Accept-Encoding", "identity");
        for (name, value) in headers {
            request = request.set(name, value);
        }
        super::net::call(request, None).map_err(|e| call_failure("mirror download failed", e))
    };
    attempt(carry, path, sha256, send, |response, carry| match size {
        Some(size) => exact_response(response, dest, sha256, size, carry),
        None => {
            let filename = path.file_name().unwrap_or_default().to_string_lossy();
            save_response(response, path, &filename, sha256, carry)
        }
    })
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

fn download_impl(url: &str, dest: &str, sha256: &str, carry: &mut Carry) -> Result<String, Fail> {
    let dest_path = Path::new(dest);

    let filename = dest_path
        .file_name()
        .expect("download() rejects destinations without a file name")
        .to_string_lossy()
        .to_string();

    let send = |headers: &[(&'static str, String)]| send(url, headers);
    let total_bytes = attempt(carry, dest_path, sha256, send, |response, carry| {
        save_response(response, dest_path, &filename, sha256, carry)
    })?;
    output::detail(&format!("downloaded {} ({} bytes)", filename, total_bytes));

    Ok(dest.to_string())
}

// ============================================================================
// Internal helpers
// ============================================================================

fn request(url: &str) -> Result<super::Fetch, Box<EvalAltResult>> {
    Ok(super::download_request(url, Duration::from_secs(300))?.set("Accept-Encoding", "identity"))
}

/// Ask for the file at `url` with these headers besides [`request`]'s own.
fn send(url: &str, headers: &[(&'static str, String)]) -> Result<ureq::Response, Fail> {
    let mut request = request(url)?;
    for (name, value) in headers {
        request = request.set(name, value);
    }
    request
        .call()
        .map_err(|e| call_failure("download failed", e))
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

fn resume_impl(url: &str, dest: &str, sha256: &str, carry: &mut Carry) -> Result<String, Fail> {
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
        save_response(response, dest_path, &filename, sha256, carry)?;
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
            let start = prefix.map_or(Start::Empty, |(file, len)| Start::Prefix(file, len));
            save_response_with_prefix(response, dest_path, &filename, start, Some(total), sha256, carry)?;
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
    carry: &mut Carry,
) -> Result<u64, Fail> {
    if response.status() != 200 {
        return Err(Fail::Moved(format!(
            "expected complete HTTP response (200), received {}",
            response.status()
        )));
    }
    identity_encoding(&response)?;
    let total = content_length(&response)?;
    save_response_with_prefix(response, dest, filename, Start::Empty, total, sha256, carry)
}

/// What is there before the response's bytes.
enum Start {
    Empty,
    /// The old file at the destination and its length, copied first.
    Prefix(File, u64),
    /// What an earlier attempt left, continued in place.
    Partial(Partial),
}

/// A body cut off leaves its bytes in `carry` when the file's length is known.
fn save_response_with_prefix(
    response: ureq::Response,
    dest: &Path,
    filename: &str,
    start: Start,
    expected_total: Option<u64>,
    sha256: &str,
    carry: &mut Carry,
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
        let mut validator = validator(&response);
        let continued = matches!(start, Start::Partial(_));
        // Hashed while writing (resume prefix included), so the staged
        // file is not read back for verification below.
        let (mut file, mut hasher, mut total_bytes, prefix) = match start {
            Start::Partial(partial) => {
                validator = validator.or(partial.validator);
                (partial.file, partial.hasher, partial.have, None)
            }
            start => {
                let file = confine::Staged::new(parent, ".recipe-download.").map_err(|e| {
                    format!(
                        "cannot create partial download in {}: {}",
                        parent.display(),
                        e
                    )
                })?;
                let prefix = match start {
                    Start::Prefix(prefix, length) => Some((prefix, length)),
                    _ => None,
                };
                (file, sha2::Sha256::new(), 0, prefix)
            }
        };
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
        let cut = loop {
            let bytes_read = match reader.read(&mut buffer) {
                Ok(0) if expected_total.is_some_and(|total| total_bytes < total) => {
                    break Some(Fail::Transient(
                        "download ended before the declared length".into(),
                    ));
                }
                Ok(0) => break None,
                Ok(count) => count,
                Err(error) => break Some(read_failure("read error", error)),
            };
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
        };
        crate::core::output::fetch_event(filename, total_bytes, expected_total);
        if let Some(fail) = cut {
            let (Fail::Transient(reason), Some(total)) = (&fail, expected_total) else {
                return Err(fail);
            };
            if total_bytes == 0 || total_bytes >= total {
                return Err(fail);
            }
            // A start from zero is never progress: a server that cannot
            // continue would use up the byte cap.
            let further = continued
                && total_bytes
                    >= carry
                        .counted_at
                        .saturating_add(total.div_ceil(PROGRESS_SHARE));
            if further || !continued {
                carry.counted_at = carry.counted_at.max(total_bytes);
            }
            let reason = format!("{reason} after {total_bytes} of {total} bytes");
            carry.partial = Some(Partial {
                file,
                hasher,
                have: total_bytes,
                total,
                validator,
            });
            return Err(if further {
                Fail::Cut(reason)
            } else {
                Fail::Transient(reason)
            });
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
        fetch_response(
            scoped_response(url, prefixes.clone(), total, &[])?,
            dest,
            limit,
        )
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
    let mut carry = Carry::default();
    let upstream = retrying_download(url, || {
        let send = |headers: &[(&'static str, String)]| send(url, headers);
        attempt(
            &mut carry,
            Path::new(dest),
            sha256,
            send,
            |response, carry| exact_response(response, dest, sha256, size, carry),
        )?;
        Ok(dest.to_owned())
    });
    from_mirrors(url, dest, sha256, Some(size), upstream, carry)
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
    let mut carry = Carry::default();
    retrying(url, || {
        let send = |headers: &[(&'static str, String)]| {
            scoped_response(url, prefixes.clone(), None, headers)
        };
        attempt(
            &mut carry,
            Path::new(dest),
            sha256,
            send,
            |response, carry| exact_response(response, dest, sha256, size, carry),
        )?;
        Ok(dest.to_owned())
    })
}
fn exact_response(
    response: ureq::Response,
    dest: &str,
    sha256: &str,
    size: i64,
    carry: &mut Carry,
) -> Result<u64, Fail> {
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
        Start::Empty,
        Some(size as u64),
        sha256,
        carry,
    )
}

/// Follow only explicitly granted HTTPS prefixes, validating before each request.
/// Numeric Ginux grants remain enforced independently; no proxy/DNS bypass.
/// `total` bounds each whole request; silence is bounded either way.
fn scoped_response(
    initial: &str,
    prefixes: rhai::Array,
    total: Option<Duration>,
    headers: &[(&'static str, String)],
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
        let mut request = agent
            .get(address.as_str())
            .set("Accept-Encoding", "identity");
        for (name, value) in headers {
            request = request.set(name, value);
        }
        let response = match super::net::call(request, record.as_ref()) {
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
