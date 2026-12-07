//! The project mirror: pinned downloads by content, tried after the pinned URL.
//!
//! A mirror holds one file per payload, named by the SHA-256 of its bytes, at
//! `<base>/sha256-<first two hex digits>/<hex>`. The built-in mirror is the
//! LevitateOS mirror, GitHub release assets in `LevitateOS/mirror` (256
//! releases `sha256-00` to `sha256-ff`, one asset per file). `download` and
//! `download_exact` try it only when the pinned URL failed in a way that
//! means the file moved or vanished (`crate::helpers::acquire::download`).
//! The digest pins the bytes, so a mirror adds no trust: bytes that do not
//! match are discarded.
//!
//! `RECIPE_MIRRORS` overrides the list: space-separated base URLs, at most
//! [`MAX_MIRRORS`]; an empty value turns the mirror off. A base is an
//! `https://` URL, or an `http://` URL whose host is a loopback address (a
//! mirror on this machine). A base on `github.com` brings GitHub's asset
//! hosts ([`MIRROR_ASSET_HOSTS`]): its downloads redirect there, and a mirror
//! request follows a redirect only to the hosts of the mirrors.
//!
//! The mirror is not part of `NEEDS.network` and enters no identity: where
//! the bytes came from does not change what a saved result means. The
//! coordinator resolves the mirror hosts into slots of their own
//! (`crate::inputs::network`), for a recipe that declares a network need, and
//! names the mirrors that resolved in the worker's network rule
//! (`crate::worker::records::MirrorGrant`). A Ginux run's shared network
//! admits any address on a granted port, so a Ginux run uses a mirror only
//! when every port it needs is already one `NEEDS.network` declares: the
//! mirror never opens a port the recipe's own code could not reach anyway.
use anyhow::{Result, bail};
use std::sync::OnceLock;

/// The LevitateOS mirror.
pub const DEFAULT: [&str; 1] = ["https://github.com/LevitateOS/mirror/releases/download"];
pub const ENV: &str = "RECIPE_MIRRORS";
/// Most mirrors one run may use.
pub const MAX_MIRRORS: usize = 2;
/// Where GitHub's release downloads redirect: the current asset host, then
/// the host older assets use.
pub const MIRROR_ASSET_HOSTS: [&str; 2] = [
    "release-assets.githubusercontent.com",
    "objects.githubusercontent.com",
];
/// Pinned addresses the mirrors may take, outside the recipe's own
/// `crate::domain::MAX_NETWORK_ENDPOINTS`: one per mirror host, plus the
/// asset hosts, which the mirrors share.
pub const MAX_MIRROR_ENDPOINTS: usize = MAX_MIRRORS + MIRROR_ASSET_HOSTS.len();

/// The mirror list of this coordinator, unchecked: `RECIPE_MIRRORS` when it
/// is set, else [`DEFAULT`]. `crate::ExecutionOptions::validate` checks it.
pub fn from_env() -> Vec<String> {
    match std::env::var(ENV) {
        Ok(value) => value.split_whitespace().map(str::to_owned).collect(),
        Err(std::env::VarError::NotPresent) => {
            DEFAULT.iter().map(|base| (*base).to_owned()).collect()
        }
        // Not UTF-8: kept as one entry that validation refuses by name.
        Err(std::env::VarError::NotUnicode(value)) => {
            vec![value.to_string_lossy().into_owned()]
        }
    }
}

/// One mirror base, parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mirror {
    /// The base URL, without a trailing `/`.
    pub base: String,
    /// Its host, lowercase (an IPv6 address without brackets).
    pub host: String,
    pub port: u16,
}

impl Mirror {
    /// The `HOST:PORT` endpoints a download from this mirror may reach: its
    /// own, then the asset hosts of a `github.com` mirror.
    pub fn endpoints(&self) -> Vec<(String, u16)> {
        let mut endpoints = vec![(self.host.clone(), self.port)];
        if self.host == "github.com" {
            endpoints.extend(
                MIRROR_ASSET_HOSTS
                    .iter()
                    .map(|host| ((*host).to_owned(), 443)),
            );
        }
        endpoints
    }

    /// Where this mirror keeps the file with SHA-256 `hex`.
    pub fn object_url(&self, hex: &str) -> String {
        object_url(&self.base, hex)
    }
}

/// `<base>/sha256-<first two hex digits>/<hex>`, the hex lowercased.
pub fn object_url(base: &str, hex: &str) -> String {
    let hex = hex.to_ascii_lowercase();
    format!(
        "{}/sha256-{}/{hex}",
        base.trim_end_matches('/'),
        &hex[..hex.len().min(2)]
    )
}

/// Parse and check a mirror list (`RECIPE_MIRRORS` or [`DEFAULT`]).
pub fn parse(list: &[String]) -> Result<Vec<Mirror>> {
    if list.len() > MAX_MIRRORS {
        bail!(
            "{ENV} names {} mirrors; Recipe uses at most {MAX_MIRRORS}. Name at most \
             {MAX_MIRRORS} base URLs, separated by spaces, or set it empty to use no mirror",
            list.len()
        );
    }
    let mut mirrors: Vec<Mirror> = Vec::new();
    for entry in list {
        let mirror = parse_one(entry)?;
        if mirrors.iter().any(|known| known.base == mirror.base) {
            bail!("{ENV} names the mirror {} twice", mirror.base);
        }
        mirrors.push(mirror);
    }
    Ok(mirrors)
}

fn parse_one(entry: &str) -> Result<Mirror> {
    let refuse = |why: &str| -> anyhow::Error {
        anyhow::anyhow!(
            "{ENV} entry {entry:?} {why}. A mirror is an https:// base URL (or http:// on a \
             loopback address) without credentials, query or fragment; the files are read from \
             <base>/sha256-<first two hex digits>/<hex>"
        )
    };
    let url = url::Url::parse(entry).map_err(|_| refuse("is not a URL"))?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(refuse("carries credentials, a query or a fragment"));
    }
    let host = match url.host() {
        Some(url::Host::Domain(name)) => name.to_ascii_lowercase(),
        Some(url::Host::Ipv4(address)) => address.to_string(),
        Some(url::Host::Ipv6(address)) => address.to_string(),
        None => return Err(refuse("names no host")),
    };
    let loopback = host
        .parse::<std::net::IpAddr>()
        .is_ok_and(|address| address.is_loopback());
    match url.scheme() {
        "https" => {}
        "http" if loopback => {}
        "http" => {
            return Err(refuse(
                "uses http:// on a host that is not a loopback address",
            ));
        }
        _ => return Err(refuse("is neither https:// nor http://")),
    }
    let port = url
        .port_or_known_default()
        .ok_or_else(|| refuse("has no port"))?;
    Ok(Mirror {
        base: url.as_str().trim_end_matches('/').to_owned(),
        host,
        port,
    })
}

static WORKER: OnceLock<Vec<String>> = OnceLock::new();

/// Select this worker's mirrors: the bases whose host the coordinator
/// resolved (its request's network rule names them).
pub(crate) fn set_worker(bases: Vec<String>) -> Result<()> {
    WORKER
        .set(bases)
        .map_err(|_| anyhow::anyhow!("the mirrors are already set"))
}

/// This worker's mirror bases, in the order they are tried.
pub(crate) fn worker() -> &'static [String] {
    WORKER.get().map(Vec::as_slice).unwrap_or(&[])
}

/// The host of a URL, for the lines Recipe prints.
pub(crate) fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_else(|| "?".to_owned())
}
