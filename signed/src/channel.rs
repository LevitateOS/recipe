//! A signed file of the release channel: downloaded with its `.sig`, or read from a folder, and
//! believed only when a trusted key that is not withdrawn signed its exact bytes.

use anyhow::{Context, Result, ensure};
use std::fs;
use std::path::Path;

use crate::trust::Trust;

/// The most a channel file, a manifest, a list of withdrawn keys or a signature may hold.
pub const CHANNEL_FILE_LIMIT: u64 = 64 * 1024;

/// The most the list of program updates may hold. It is a file of its own, and larger, because
/// the recupdate of 1.3 refuses a channel file above [`CHANNEL_FILE_LIMIT`].
pub const PROGRAMS_LIMIT: u64 = 1024 * 1024;

/// Marks the error of a release key file that exists but cannot be used: a fault of this
/// machine, unlike a missing key folder or channel.
#[derive(Debug)]
pub struct KeyFileFault;

impl std::fmt::Display for KeyFileFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "a release key file is damaged")
    }
}

/// Marks a channel that was downloaded and refused: its signature, a withdrawn signer, its
/// schema, its OS or its serial. `notice` reports it; being offline is not this.
#[derive(Debug)]
pub struct ChannelRejected;

impl std::fmt::Display for ChannelRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the channel was refused")
    }
}

/// Whether no release key fits the signature.
pub fn is_mismatch(error: &anyhow::Error) -> bool {
    error.downcast_ref::<crate::trust::NoKeyFits>().is_some()
}

pub fn is_rejected(error: &anyhow::Error) -> bool {
    error.downcast_ref::<ChannelRejected>().is_some()
}

/// A file whose signature was checked. What it says was not: the caller parses it.
pub struct Signed {
    pub bytes: Vec<u8>,
    pub sig: Vec<u8>,
    /// The name of the key that signed it.
    pub signer: String,
}

/// Outcome of a conditional channel fetch.
pub enum ConditionalSigned {
    /// Server reported the channel file is unchanged (`HTTP 304`).
    NotModified { url: String },
    /// A freshly fetched and signature-verified file, with optional `ETag`.
    Signed {
        signed: Signed,
        url: String,
        etag: Option<String>,
    },
}

/// Download `url` and its `.sig`, and check the signature over the exact bytes. A file that
/// arrives and is not signed well is [`ChannelRejected`]; one that does not arrive is not.
pub fn fetch(trust: &Trust, url: &str) -> Result<Signed> {
    fetch_within(trust, url, CHANNEL_FILE_LIMIT)
}

/// [`fetch`] of a file that may hold `limit` bytes.
pub fn fetch_within(trust: &Trust, url: &str, limit: u64) -> Result<Signed> {
    match fetch_conditional(trust, &[url.to_owned()], limit, None)? {
        ConditionalSigned::Signed { signed, .. } => Ok(signed),
        ConditionalSigned::NotModified { .. } => unreachable!("no etag was sent"),
    }
}

/// [`fetch_within`] trying mirror URLs in order on transport/404/429/5xx failures.
pub fn fetch_within_mirrors(trust: &Trust, urls: &[String], limit: u64) -> Result<Signed> {
    match fetch_conditional(trust, urls, limit, None)? {
        ConditionalSigned::Signed { signed, .. } => Ok(signed),
        ConditionalSigned::NotModified { .. } => unreachable!("no etag was sent"),
    }
}

/// Fetch a signed channel file trying `urls` in order, optionally passing
/// `If-None-Match` (`etag`) to the primary URL (or matching URL). Returns
/// [`ConditionalSigned::NotModified`] on HTTP `304`.
pub fn fetch_conditional(
    trust: &Trust,
    urls: &[String],
    limit: u64,
    etag: Option<(&str, &str)>,
) -> Result<ConditionalSigned> {
    crate::net::try_mirrors(urls, |url| {
        let sig_url = format!("{url}.sig");
        let send_etag = etag.and_then(|(etag_url, val)| (etag_url == url).then_some(val));
        let (mut bytes, got_etag) =
            match crate::net::get_bounded_conditional(url, limit, send_etag)? {
                crate::net::ConditionalBytes::NotModified => {
                    return Ok(ConditionalSigned::NotModified {
                        url: url.to_owned(),
                    });
                }
                crate::net::ConditionalBytes::Ok { bytes, etag } => (bytes, etag),
            };
        let mut sig = crate::net::get_bounded(&sig_url, CHANNEL_FILE_LIMIT)?;
        // The two files are served from a cache of their own each: right after a release is
        // published one can be new and the other still old. Both once more then.
        let mut signer = trust.verify(&bytes, &sig, url, &sig_url);
        if signer.as_ref().is_err_and(is_mismatch) {
            bytes = crate::net::get_bounded(url, limit)?;
            sig = crate::net::get_bounded(&sig_url, CHANNEL_FILE_LIMIT)?;
            signer = trust.verify(&bytes, &sig, url, &sig_url);
        }
        let signer = signer
            .map_err(|error| {
                if is_mismatch(&error) {
                    error.context(
                        "a release published in the last few minutes can cause this, so try again shortly",
                    )
                } else {
                    error
                }
            })
            .context(ChannelRejected)?;
        Ok(ConditionalSigned::Signed {
            signed: Signed { bytes, sig, signer },
            url: url.to_owned(),
            etag: got_etag,
        })
    })
}

/// A release's manifest or signature from a folder: `name`'s file, read only up to
/// [`CHANNEL_FILE_LIMIT`].
pub fn read_local(path: &Path, name: &str) -> Result<Vec<u8>> {
    let meta = fs::metadata(path).with_context(|| {
        format!(
            "cannot read {} (the folder must hold {name})",
            path.display()
        )
    })?;
    ensure!(
        meta.is_file() && meta.len() <= CHANNEL_FILE_LIMIT,
        "{} is not a file of at most {CHANNEL_FILE_LIMIT} bytes",
        path.display()
    );
    fs::read(path).with_context(|| format!("reading {}", path.display()))
}
