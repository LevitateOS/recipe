//! HTTP: one request with its redirects, and small bounded downloads, with ureq.

use anyhow::{Context, Result, anyhow, ensure};
use std::io::Read;
use std::time::Duration;

const MAX_REDIRECTS: usize = 5;

fn agent() -> ureq::Agent {
    // One agent for the process: its connection pool is shared, so the
    // small fetches of a check (channel, signature, revocation list)
    // reuse connections instead of a fresh TLS session each.
    // Redirects are handled manually so we can block https:// -> http://
    // downgrades and reject non-http(s) schemes.
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT
        .get_or_init(|| {
            ureq::AgentBuilder::new()
                .redirects(0)
                .timeout_connect(Duration::from_secs(30))
                .timeout_read(Duration::from_secs(60))
                .user_agent(crate::program())
                .build()
        })
        .clone()
}

fn url_scheme(url: &str) -> Option<&str> {
    let colon = url.find(':')?;
    let scheme = &url[..colon];
    if scheme.is_empty()
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return None;
    }
    Some(scheme)
}

fn validate_http_scheme(url: &str) -> std::result::Result<bool, anyhow::Error> {
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("https://") {
        Ok(true)
    } else if lower.starts_with("http://") {
        Ok(false)
    } else {
        Err(anyhow::Error::new(NetError::Transport {
            url: url.to_owned(),
            text: "unsupported URL scheme (expected https:// or http://)".to_owned(),
        }))
    }
}

fn resolve_redirect(base: &str, location: &str) -> std::result::Result<String, anyhow::Error> {
    let loc = location.trim();
    if loc.is_empty() {
        return Err(anyhow::Error::new(NetError::Transport {
            url: base.to_owned(),
            text: "empty redirect Location header".to_owned(),
        }));
    }
    if loc.starts_with("//") {
        let scheme = url_scheme(base).unwrap_or("https");
        return Ok(format!("{scheme}:{loc}"));
    }
    // Check if `loc` already has an explicit scheme (before any '/', '?', '#').
    let before_delim = loc.split(['/', '?', '#']).next().unwrap_or("");
    if before_delim.contains(':') {
        return Ok(loc.to_owned());
    }
    let Some(scheme_end) = base.find("://") else {
        return Err(anyhow::Error::new(NetError::Transport {
            url: base.to_owned(),
            text: "invalid base URL for redirect".to_owned(),
        }));
    };
    let after_scheme = &base[scheme_end + 3..];
    let (authority, path_part) = match after_scheme.find('/') {
        Some(idx) => (&after_scheme[..idx], &after_scheme[idx..]),
        None => (after_scheme, "/"),
    };
    let origin = format!("{}://{authority}", &base[..scheme_end]);
    if loc.starts_with('/') {
        return Ok(format!("{origin}{loc}"));
    }
    let clean_path = path_part.split(['?', '#']).next().unwrap_or("/");
    let dir = match clean_path.rfind('/') {
        Some(idx) => &clean_path[..=idx],
        None => "/",
    };
    Ok(format!("{origin}{dir}{loc}"))
}

/// Why [`request`] has no answer.
pub enum CallError {
    /// The server's error status, and the address that gave it.
    Status(u16, String),
    /// The server could not be reached.
    Transport(anyhow::Error),
    /// An address or a redirect that is not followed.
    Refused(anyhow::Error),
}

/// Ask for `url`, or the bytes `range` of it, following at most [`MAX_REDIRECTS`] redirects and
/// none from https to http.
pub fn request(url: &str, range: Option<&str>) -> std::result::Result<ureq::Response, CallError> {
    request_with_etag(url, range, None)
}

/// Like [`request`], optionally sending `If-None-Match`.
pub fn request_with_etag(
    url: &str,
    range: Option<&str>,
    if_none_match: Option<&str>,
) -> std::result::Result<ureq::Response, CallError> {
    let mut require_https = validate_http_scheme(url).map_err(CallError::Refused)?;
    let mut current = url.to_owned();
    let agent = agent();

    for hops in 0..=MAX_REDIRECTS {
        let mut req = agent.get(&current);
        if let Some(r) = range {
            req = req.set("Range", r);
        }
        if let Some(etag) = if_none_match {
            req = req.set("If-None-Match", etag);
        }
        let response = match req.call() {
            Ok(r) => r,
            Err(ureq::Error::Status(code, _)) => return Err(CallError::Status(code, current)),
            Err(other) => return Err(CallError::Transport(describe(other, &current))),
        };
        let status = response.status();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if hops == MAX_REDIRECTS {
                return Err(CallError::Refused(anyhow::Error::new(
                    NetError::Transport {
                        url: current,
                        text: format!("too many redirects (limit {MAX_REDIRECTS})"),
                    },
                )));
            }
            let Some(location) = response.header("Location") else {
                return Err(CallError::Status(status, current));
            };
            let next = resolve_redirect(&current, location).map_err(CallError::Refused)?;
            let next_is_https = validate_http_scheme(&next).map_err(CallError::Refused)?;
            if require_https && !next_is_https {
                return Err(CallError::Refused(anyhow::Error::new(
                    NetError::Transport {
                        url: next,
                        text: "refused redirect downgrade from https:// to http://".to_owned(),
                    },
                )));
            }
            if next_is_https {
                require_https = true;
            }
            current = next;
            continue;
        }
        return Ok(response);
    }
    unreachable!()
}

/// A download that did not happen: the server answered an error status, or could not be
/// reached at all. Callers tell "offline" from "the file failed to verify" by this type.
#[derive(Debug)]
pub enum NetError {
    Status { url: String, code: u16 },
    Transport { url: String, text: String },
}

impl std::fmt::Display for NetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NetError::Status { url, code } => write!(f, "{url} answered HTTP status {code}"),
            NetError::Transport { url, text } => write!(f, "cannot reach {url}: {text}"),
        }
    }
}

impl std::error::Error for NetError {}

/// The download failure in `error`'s chain, if the error is one.
pub fn net_error(error: &anyhow::Error) -> Option<&NetError> {
    error.chain().find_map(|e| e.downcast_ref::<NetError>())
}

fn describe(error: ureq::Error, url: &str) -> anyhow::Error {
    match error {
        ureq::Error::Status(code, _) => anyhow::Error::new(NetError::Status {
            url: url.to_owned(),
            code,
        }),
        other => anyhow::Error::new(NetError::Transport {
            url: url.to_owned(),
            text: other.to_string(),
        }),
    }
}

/// Transient backoff delays (seconds) for small metadata fetches.
const META_PAUSES: [u64; 3] = [1, 2, 4];

/// Outcome of a conditional bounded GET.
pub enum ConditionalBytes {
    /// Server answered HTTP `304 Not Modified`.
    NotModified,
    /// Server answered with body bytes and optional `ETag` header.
    Ok { bytes: Vec<u8>, etag: Option<String> },
}

fn is_retryable_call(err: &CallError) -> bool {
    matches!(
        err,
        CallError::Transport(_) | CallError::Status(429 | 500..=599, _)
    )
}

fn is_failover_error(err: &anyhow::Error) -> bool {
    matches!(
        net_error(err),
        Some(
            NetError::Transport { .. }
                | NetError::Status { code: 404 | 429 | 500..=599, .. }
        )
    )
}

/// Try each URL in order, falling back only on transport, 404, 429, or 5xx errors.
pub fn try_mirrors<T>(urls: &[String], mut f: impl FnMut(&str) -> Result<T>) -> Result<T> {
    ensure!(!urls.is_empty(), "no URLs provided");
    let mut last_err = None;
    for (idx, url) in urls.iter().enumerate() {
        match f(url) {
            Ok(val) => return Ok(val),
            Err(err) if idx + 1 < urls.len() && is_failover_error(&err) => {
                eprintln!(
                    "{}: warning: {err:#}; trying next mirror",
                    crate::program()
                );
                last_err = Some(err);
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.expect("urls is non-empty"))
}

/// Download a small file into memory; refuse more than `limit` bytes.
/// Retries transient transport, 429, and 5xx failures with short backoff.
pub fn get_bounded(url: &str, limit: u64) -> Result<Vec<u8>> {
    match get_bounded_conditional(url, limit, None)? {
        ConditionalBytes::Ok { bytes, .. } => Ok(bytes),
        ConditionalBytes::NotModified => Err(anyhow::Error::new(NetError::Status {
            url: url.to_owned(),
            code: 304,
        })),
    }
}

/// Like [`get_bounded`], optionally sending `If-None-Match` and returning
/// [`ConditionalBytes::NotModified`] on HTTP `304`.
pub fn get_bounded_conditional(
    url: &str,
    limit: u64,
    if_none_match: Option<&str>,
) -> Result<ConditionalBytes> {
    let take_limit = limit
        .checked_add(1)
        .ok_or_else(|| anyhow!("invalid download limit {limit}"))?;
    let mut tries = 0usize;
    loop {
        let response = match request_with_etag(url, None, if_none_match) {
            Ok(r) => r,
            Err(err) if is_retryable_call(&err) && tries < META_PAUSES.len() => {
                let pause = META_PAUSES[tries];
                tries += 1;
                let msg = match err {
                    CallError::Status(code, req_url) => {
                        NetError::Status { url: req_url, code }.to_string()
                    }
                    CallError::Transport(e) | CallError::Refused(e) => format!("{e:#}"),
                };
                eprintln!("{}: {msg}; retrying in {pause} s", crate::program());
                std::thread::sleep(Duration::from_secs(pause));
                continue;
            }
            Err(CallError::Status(code, req_url)) => {
                return Err(anyhow::Error::new(NetError::Status { url: req_url, code }));
            }
            Err(CallError::Transport(err) | CallError::Refused(err)) => return Err(err),
        };
        if response.status() == 304 && if_none_match.is_some() {
            return Ok(ConditionalBytes::NotModified);
        }
        let etag = response.header("ETag").map(str::to_string);
        let mut bytes = Vec::new();
        match response
            .into_reader()
            .take(take_limit)
            .read_to_end(&mut bytes)
            .with_context(|| format!("reading {url}"))
        {
            Ok(_) => {}
            Err(err) if tries < META_PAUSES.len() => {
                let pause = META_PAUSES[tries];
                tries += 1;
                eprintln!("{}: {err:#}; retrying in {pause} s", crate::program());
                std::thread::sleep(Duration::from_secs(pause));
                continue;
            }
            Err(err) => return Err(err),
        }
        ensure!(
            bytes.len() as u64 <= limit,
            "{url} is larger than the {limit} byte limit"
        );
        return Ok(ConditionalBytes::Ok { bytes, etag });
    }
}
