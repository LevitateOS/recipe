//! The one place a failed acquisition is tried again.
//!
//! Every download (the `download` helpers and the built-in `SOURCES` and pin
//! fetch, which calls them) and the metadata fetches run their attempt through
//! [`retrying`]. A failure that is transient by nature is tried again after a
//! short, growing pause; an answer (a 404, a wrong checksum, a refused host, a
//! size limit, an interruption) ends the attempt at once.
//!
//! A pinned download (`download`, `download_exact`) then asks why it failed
//! ([`retrying_download`]): a failure that means the file is no longer where
//! the pin says ([`Failure::Moved`]: an HTTP error answer, a connection, TLS
//! or name failure after the retries, a declared host that did not resolve,
//! a redirect to a host the recipe did not declare, bytes that do not match
//! the pin) falls over to the mirrors (`crate::mirrors`); anything else (an
//! interruption, a local write error, the run's byte cap, a URL whose own
//! host the recipe did not declare) ends the run.
//!
//! Transient: a name lookup that failed, a connection refused, reset or timed
//! out, a TLS handshake or a body cut off, HTTP 408, 425, 429, 500, 502, 503
//! and 504. A body cut off after it brought new bytes of the file is continued
//! by the next attempt (`super::download`), so the attempts are counted anew
//! ([`Fail::Cut`]), up to [`MOST_ATTEMPTS`]. Each attempt builds its own HTTP client, so it looks the name up
//! again (inside a Ginux domain the worker resolves names itself; in a host
//! run the resolver answers from the coordinator's pinned addresses, which
//! cannot fail transiently, and a refusal there is a permission error that is
//! never retried).

use crate::core::output;
use rhai::EvalAltResult;
use std::io::ErrorKind;
use std::time::{Duration, Instant};

/// Attempts per acquisition, the first included.
const ATTEMPTS: usize = 4;
/// The pause before attempt 2, 3 and 4, in seconds.
const PAUSES: [u64; ATTEMPTS - 1] = [1, 3, 9];
/// Attempts in all when connections keep being cut after new bytes arrived: a
/// server that cuts every few bytes must end too.
const MOST_ATTEMPTS: usize = 100;

/// Why one attempt failed.
pub(super) enum Fail {
    /// Worth another attempt; the message is the reason.
    Transient(String),
    /// As `Transient`, but the attempt brought new bytes, which the next one
    /// continues from: the attempts are counted anew.
    Cut(String),
    /// An answer: the run fails now with this error.
    Fatal(Box<EvalAltResult>),
    /// An answer that means the file is not where the URL says (gone,
    /// moved or replaced); the reason, as one line.
    Moved(String),
}

/// Why a pinned download failed, after the retries.
pub(super) enum Failure {
    /// The file is not where the URL says: a mirror may still have it.
    Moved(String),
    /// Anything else: the run fails with this error.
    Fatal(Box<EvalAltResult>),
}

impl From<Box<EvalAltResult>> for Fail {
    fn from(error: Box<EvalAltResult>) -> Self {
        Self::Fatal(error)
    }
}

impl From<String> for Fail {
    fn from(message: String) -> Self {
        Self::Fatal(message.into())
    }
}

impl From<&str> for Fail {
    fn from(message: &str) -> Self {
        Self::Fatal(message.into())
    }
}

/// Classify the failure of sending a request; `prefix` starts the message.
pub(super) fn call_failure(prefix: &str, error: ureq::Error) -> Fail {
    let message = format!("{prefix}: {error}");
    if source_io(&error).is_some_and(super::net::is_limit) {
        return Fail::Fatal(super::net::limit_reached(&message).into());
    }
    // The resolver's refusals: a redirect to an undeclared host or a
    // declared host that did not resolve means the file moved; a URL whose
    // own host is undeclared is the recipe's error.
    if let Some(moved) = source_io(&error).and_then(super::net::refusal) {
        return if moved {
            Fail::Moved(message)
        } else {
            Fail::Fatal(message.into())
        };
    }
    let transient = match &error {
        ureq::Error::Status(code, _) => matches!(code, 408 | 425 | 429 | 500 | 502 | 503 | 504),
        ureq::Error::Transport(transport) => match transport.kind() {
            // A lookup or connect failure is retried unless the resolver
            // refused the host (not in the grant).
            ureq::ErrorKind::Dns | ureq::ErrorKind::ConnectionFailed => {
                source_io_kind(&error) != Some(ErrorKind::PermissionDenied)
            }
            // A failure on an open connection: only the interrupted kinds
            // (a TLS certificate error is `InvalidData`, an answer).
            ureq::ErrorKind::Io => source_io_kind(&error).is_none_or(transient_io),
            ureq::ErrorKind::BadStatus => true,
            _ => false,
        },
    };
    if transient {
        return Fail::Transient(message);
    }
    match &error {
        // Any other HTTP error answer: the file is not served there.
        ureq::Error::Status(code, response) => Fail::Moved(format!(
            "{message} ({} answered {code} {})",
            describe_host(response.get_url()),
            response.status_text()
        )),
        // A malformed URL is the recipe's error.
        ureq::Error::Transport(transport)
            if matches!(
                transport.kind(),
                ureq::ErrorKind::InvalidUrl | ureq::ErrorKind::UnknownScheme
            ) =>
        {
            Fail::Fatal(message.into())
        }
        // A TLS failure, a refused plain-http redirect, too many redirects:
        // the upstream no longer serves the file as pinned.
        ureq::Error::Transport(_) => Fail::Moved(message),
    }
}

/// The host of a URL, for a reason line.
fn describe_host(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_else(|| "the server".to_owned())
}

/// Classify a failed read of a response body; the byte limit, a full disk
/// and the like (kinds that are not about the connection) are answers.
pub(super) fn read_failure(prefix: &str, error: std::io::Error) -> Fail {
    let message = format!("{prefix}: {error}");
    if super::net::is_limit(&error) {
        Fail::Fatal(super::net::limit_reached(&message).into())
    } else if transient_io(error.kind()) {
        Fail::Transient(message)
    } else {
        Fail::Fatal(message.into())
    }
}

fn transient_io(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::TimedOut
            | ErrorKind::WouldBlock
            | ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::NotConnected
            | ErrorKind::BrokenPipe
            | ErrorKind::UnexpectedEof
            | ErrorKind::Interrupted
    )
}

/// The kind of the first `io::Error` in the error's chain of causes. A
/// resolver refusal (`PermissionDenied`) is found here and is not transient;
/// a lookup failure from the system resolver has no useful kind of its own
/// and is retried.
fn source_io_kind(error: &ureq::Error) -> Option<ErrorKind> {
    source_io(error).map(std::io::Error::kind)
}

/// The first `io::Error` in the error's chain of causes.
fn source_io(error: &ureq::Error) -> Option<&std::io::Error> {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(error);
    while let Some(current) = cause {
        if let Some(io) = current.downcast_ref::<std::io::Error>() {
            return Some(io);
        }
        cause = current.source();
    }
    None
}

/// Run `attempt` up to [`ATTEMPTS`] times while it fails transiently, counted
/// anew after one that brought new bytes ([`Fail::Cut`]). `url`
/// names the transfer in the line printed before each new attempt (host and
/// path only).
pub(super) fn retrying<T>(
    url: &str,
    attempt: impl FnMut() -> Result<T, Fail>,
) -> Result<T, Box<EvalAltResult>> {
    retrying_download(url, attempt).map_err(|failure| match failure {
        Failure::Moved(reason) => reason.into(),
        Failure::Fatal(error) => error,
    })
}

/// [`retrying`], telling a failure that means the file moved (after the
/// retries of a transient one) from one that ends the run.
pub(super) fn retrying_download<T>(
    url: &str,
    mut attempt: impl FnMut() -> Result<T, Fail>,
) -> Result<T, Failure> {
    let target = describe(url);
    let mut number = 1;
    let mut made = 1;
    loop {
        interrupted().map_err(Failure::Fatal)?;
        match attempt() {
            Ok(value) => return Ok(value),
            Err(Fail::Fatal(error)) => return Err(Failure::Fatal(error)),
            Err(Fail::Moved(reason)) => return Err(Failure::Moved(reason)),
            Err(Fail::Cut(reason)) if made < MOST_ATTEMPTS => {
                let pause = PAUSES[0];
                number = 2;
                made += 1;
                output::warning(&format!(
                    "{target}: {reason}; trying to continue in {pause} s"
                ));
                pause_for(Duration::from_secs(pause)).map_err(Failure::Fatal)?;
            }
            Err(Fail::Transient(reason)) if number < ATTEMPTS && made < MOST_ATTEMPTS => {
                let pause = PAUSES[number - 1];
                number += 1;
                made += 1;
                output::warning(&format!(
                    "{target}: {reason}; attempt {number} of {ATTEMPTS} in {pause} s"
                ));
                pause_for(Duration::from_secs(pause)).map_err(Failure::Fatal)?;
            }
            Err(Fail::Transient(reason) | Fail::Cut(reason)) => {
                return Err(Failure::Moved(format!(
                    "{reason} (gave up after {made} attempts)"
                )));
            }
        }
    }
}

/// `host/path` of a URL, without credentials or query.
fn describe(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(parsed) => format!("{}{}", parsed.host_str().unwrap_or("?"), parsed.path()),
        Err(_) => "download".to_owned(),
    }
}

fn interrupted() -> Result<(), Box<EvalAltResult>> {
    crate::cancellation::check().map_err(|error| error.to_string().into())
}

/// Sleep, noticing an interruption within a tenth of a second.
fn pause_for(total: Duration) -> Result<(), Box<EvalAltResult>> {
    let started = Instant::now();
    while started.elapsed() < total {
        interrupted()?;
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}
