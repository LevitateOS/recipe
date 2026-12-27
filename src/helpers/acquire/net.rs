//! The network rule of Recipe's own downloads: its HTTP client reaches only
//! the `NEEDS.network` endpoints, at the addresses the coordinator pinned.
//!
//! The worker installs [`HostNetwork`] from its request's network rule
//! (`crate::worker::records::NetworkGrant`) in a host run and in a Ginux run
//! alike. A Ginux run's domain admits outbound TCP to any address on a
//! granted port (the shared host network) with no byte cap, so this rule is
//! what holds Recipe's own transfers to the pins and the cap there; programs
//! a recipe starts are held only to the ports. The rule:
//!
//! - every agent gets a resolver that answers only `HOST:PORT` pairs the
//!   recipe declared, with the coordinator's pinned addresses, and refuses
//!   everything else (other hosts, other ports, redirects to either), without
//!   asking the system resolver or `/etc/hosts`;
//! - response bodies are counted against the run's network byte cap (bodies
//!   only; the cap, `crate::needs::Needs::network_budget`, carries an
//!   allowance for handshakes, headers and retries);
//! - each declared endpoint records whether it was attempted (resolved for a
//!   connection) and connected (answered), the shape the coordinator reports
//!   as `network_usage`.

use std::collections::BTreeMap;
use std::io::Read;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// How long any of Recipe's own downloads waits to connect.
pub(crate) const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// How a refusal of a declared host that did not resolve at the start of the
/// run ends; `super::download` words its summary by it.
pub(super) const UNRESOLVED: &str = "its name did not resolve when the run started";

/// What one declared endpoint saw during the run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EndpointUse {
    pub attempted: bool,
    pub connected: bool,
}

pub(crate) struct HostNetwork {
    /// Declared `host:port` (lowercase) → its pinned addresses.
    grants: BTreeMap<String, Vec<SocketAddr>>,
    /// Mirror `host:port` → its pinned address (`crate::mirrors`), reached
    /// only by [`mirror_agent`], never by a recipe's own requests.
    mirror: BTreeMap<String, Vec<SocketAddr>>,
    /// Declared `host:port`s that did not resolve when the run started: a
    /// request to one fails as a file that moved (`super::retry`).
    unavailable: std::collections::BTreeSet<String>,
    max_bytes: u64,
    used: AtomicU64,
    usage: Mutex<BTreeMap<String, EndpointUse>>,
}

static NETWORK: OnceLock<HostNetwork> = OnceLock::new();

/// The run's network byte cap, as the coordinator resolved it; set for every
/// run so a failure on the cap can name it.
static LIMIT: OnceLock<u64> = OnceLock::new();

/// Remember the run's network byte cap ([`limit_reached`] names it).
pub(crate) fn set_limit(max_bytes: u64) {
    let _ = LIMIT.set(max_bytes);
}

/// The error a counted body returns past the cap.
#[derive(Debug)]
struct LimitReached;

impl std::fmt::Display for LimitReached {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("network byte limit reached")
    }
}

impl std::error::Error for LimitReached {}

/// Whether `error` is the run's network byte cap: a counted body returns
/// [`LimitReached`] past it.
pub(crate) fn is_limit(error: &std::io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.downcast_ref::<LimitReached>().is_some())
}

/// The message of a transfer stopped by the run's network byte cap; `what`
/// is the transfer and the error it ended with.
pub(crate) fn limit_reached(what: &str) -> String {
    let limit = LIMIT
        .get()
        .map_or_else(|| "its".to_owned(), |bytes| format!("{bytes} bytes,"));
    format!(
        "{what}: the run's network byte limit was reached ({limit} the most this run may \
         transfer). The limit is NEEDS.network_max_bytes plus, for a recipe with PACKAGES, the \
         pins in use, plus Recipe's allowance for connections and retries \
         (docs/recipe-format.md, section 2.1). If the recipe downloads more than it declares, \
         raise NEEDS.network_max_bytes; a group's pins are counted from its .pins file"
    )
}

/// Install the run's rule: declared endpoint → pinned addresses, and the cap.
pub(crate) fn install(
    grants: &BTreeMap<String, Vec<String>>,
    unavailable: &[String],
    mirror: Option<&crate::worker::records::MirrorGrant>,
    max_bytes: u64,
) -> anyhow::Result<()> {
    let parse = |grants: &BTreeMap<String, Vec<String>>| -> anyhow::Result<BTreeMap<String, Vec<SocketAddr>>> {
        let mut parsed = BTreeMap::new();
        for (grant, pins) in grants {
            let addresses = pins
                .iter()
                .map(|pin| pin.parse::<SocketAddr>())
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| anyhow::anyhow!("invalid pinned address for {grant}: {error}"))?;
            parsed.insert(normalize(grant), addresses);
        }
        Ok(parsed)
    };
    let parsed = parse(grants)?;
    let mirror = match mirror {
        Some(mirror) => parse(&mirror.pins)?,
        None => BTreeMap::new(),
    };
    let usage = parsed
        .keys()
        .map(|grant| (grant.clone(), EndpointUse::default()))
        .collect();
    NETWORK
        .set(HostNetwork {
            grants: parsed,
            mirror,
            unavailable: unavailable.iter().map(|grant| normalize(grant)).collect(),
            max_bytes,
            used: AtomicU64::new(0),
            usage: Mutex::new(usage),
        })
        .map_err(|_| anyhow::anyhow!("the network rule is already installed"))
}

/// The use each declared endpoint saw, keyed as declared (normalized).
pub(crate) fn usage() -> Option<BTreeMap<String, EndpointUse>> {
    NETWORK.get().map(|network| {
        network
            .usage
            .lock()
            .map(|usage| usage.clone())
            .unwrap_or_default()
    })
}

/// `host:port` with the host lowercased and IPv6 brackets kept, so URL
/// network locations and NEEDS spellings compare equal.
fn normalize(netloc: &str) -> String {
    if let Ok(address) = netloc.parse::<SocketAddr>() {
        return address.to_string();
    }
    netloc.to_ascii_lowercase()
}

/// A refusal of the resolver. `moved` when the file is no longer where its
/// URL says: a redirect to an undeclared endpoint, or a declared endpoint
/// that did not resolve. Not `moved` when the URL's own endpoint is not
/// declared (the recipe's error).
#[derive(Debug)]
struct Refused {
    moved: bool,
    message: String,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for Refused {}

/// Whether `error` is a refusal of the resolver, and if so whether it means
/// the file moved ([`Refused`]).
pub(crate) fn refusal(error: &std::io::Error) -> Option<bool> {
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<Refused>())
        .map(|refused| refused.moved)
}

/// The hops of one request, as the resolver saw them.
#[derive(Default)]
struct Hops {
    initial: Mutex<Option<String>>,
    resolved: Mutex<Vec<String>>,
}

struct GrantResolver(Arc<Hops>);

/// The resolver of a mirror request: only the mirror endpoints, unrecorded
/// (they are Recipe's, not the recipe's declared endpoints).
struct MirrorResolver;

impl ureq::Resolver for MirrorResolver {
    fn resolve(&self, netloc: &str) -> std::io::Result<Vec<SocketAddr>> {
        let network = NETWORK
            .get()
            .expect("resolver exists only with a network rule");
        network
            .mirror
            .get(&normalize(netloc))
            .cloned()
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "{netloc} is not a mirror endpoint (mirror endpoints: {}); a mirror \
                         download is redirected only to the hosts of the mirrors",
                        network
                            .mirror
                            .keys()
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                )
            })
    }
}

/// An agent builder for a mirror download (`crate::mirrors`), or None when
/// no network rule is installed (a mirror is reached only under one).
pub(crate) fn mirror_agent(builder: ureq::AgentBuilder) -> Option<ureq::AgentBuilder> {
    NETWORK.get()?;
    Some(builder.resolver(MirrorResolver))
}

impl ureq::Resolver for GrantResolver {
    fn resolve(&self, netloc: &str) -> std::io::Result<Vec<SocketAddr>> {
        let network = NETWORK
            .get()
            .expect("resolver exists only with a network rule");
        let key = normalize(netloc);
        match network.grants.get(&key) {
            Some(addresses) => {
                if let Ok(mut usage) = network.usage.lock() {
                    usage.entry(key.clone()).or_default().attempted = true;
                }
                if let Ok(mut hops) = self.0.resolved.lock() {
                    hops.push(key);
                }
                Ok(addresses.clone())
            }
            None if network.unavailable.contains(&key) => Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                Refused {
                    moved: true,
                    message: format!("network endpoint {netloc} is declared, but {UNRESOLVED}"),
                },
            )),
            None => {
                // A hop after the first is a redirect: the file moved.
                // When hop 0 reused an existing keep-alive connection, `resolved`
                // may be empty; compare against the request's initial endpoint.
                let redirect = self
                    .0
                    .resolved
                    .lock()
                    .map(|hops| !hops.is_empty())
                    .unwrap_or(false)
                    || self
                        .0
                        .initial
                        .lock()
                        .ok()
                        .and_then(|initial| initial.clone())
                        .is_some_and(|first| first != key);
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    Refused {
                        moved: redirect,
                        message: format!(
                            "network endpoint {netloc} is not declared in NEEDS.network \
                             (declared: {}){}; a recipe reaches only the HOST:PORT pairs it declares",
                            if network.grants.is_empty() {
                                "none".to_owned()
                            } else {
                                network
                                    .grants
                                    .keys()
                                    .cloned()
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            },
                            if redirect {
                                ", and a redirect led there"
                            } else {
                                ""
                            }
                        ),
                    },
                ))
            }
        }
    }
}

/// An agent builder with the run's resolver when a rule is installed.
/// Returns the hop record [`finished`] reads.
pub(crate) fn agent(builder: ureq::AgentBuilder) -> (ureq::AgentBuilder, Option<HopRecord>) {
    if NETWORK.get().is_none() {
        return (builder, None);
    }
    let hops = Arc::new(Hops::default());
    (
        builder.resolver(GrantResolver(hops.clone())),
        Some(HopRecord(hops)),
    )
}

/// The endpoints one request resolved, in order.
#[derive(Clone)]
pub(crate) struct HopRecord(Arc<Hops>);

impl HopRecord {
    /// Reset per-request hop tracking before reusing a pooled agent for `url`.
    pub(crate) fn begin(&self, url: &str) {
        if let Ok(mut resolved) = self.0.resolved.lock() {
            resolved.clear();
        }
        let initial = url::Url::parse(url).ok().and_then(|parsed| {
            let port = parsed.port_or_known_default()?;
            let host = match parsed.host()? {
                url::Host::Ipv6(addr) => format!("[{addr}]"),
                other => other.to_string(),
            };
            Some(normalize(&format!("{host}:{port}")))
        });
        if let Ok(mut slot) = self.0.initial.lock() {
            *slot = initial;
        }
    }
}

/// Record which endpoints answered once a request finished: every hop before
/// the last answered (a redirect), and the last one answered unless the
/// request failed in transport.
pub(crate) fn finished(record: Option<&HopRecord>, answered: bool) {
    let (Some(record), Some(network)) = (record, NETWORK.get()) else {
        return;
    };
    let Ok(hops) = record.0.resolved.lock() else {
        return;
    };
    let Ok(mut usage) = network.usage.lock() else {
        return;
    };
    let count = hops.len();
    for (index, hop) in hops.iter().enumerate() {
        if index + 1 < count || answered {
            usage.entry(hop.clone()).or_default().connected = true;
        }
    }
    if count == 0
        && answered
        && let Ok(initial) = record.0.initial.lock()
        && let Some(key) = initial.as_ref()
        && let Some(entry) = usage.get_mut(key)
    {
        entry.attempted = true;
        entry.connected = true;
    }
}

/// Send a request built on [`agent`], recording the endpoints it reached.
/// The error is ureq's own, unchanged, as callers match on it.
#[allow(clippy::result_large_err)]
pub(crate) fn call(
    request: ureq::Request,
    record: Option<&HopRecord>,
) -> Result<ureq::Response, ureq::Error> {
    let result = request.call();
    finished(record, !matches!(result, Err(ureq::Error::Transport(_))));
    result
}

/// A response body, counted against `network_max_bytes` when a rule is
/// installed.
pub(crate) fn body(response: ureq::Response) -> Box<dyn Read + Send + Sync + 'static> {
    let reader = response.into_reader();
    if NETWORK.get().is_none() {
        return reader;
    }
    Box::new(Counted(reader))
}

/// Whether `bytes` more still fit under the run's network byte cap.
pub(super) fn fits(bytes: u64) -> bool {
    NETWORK.get().is_none_or(|network| {
        let used = network.used.load(Ordering::Relaxed);
        used.saturating_add(bytes) <= network.max_bytes
    })
}

struct Counted(Box<dyn Read + Send + Sync + 'static>);

impl Read for Counted {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let count = self.0.read(buffer)?;
        let network = NETWORK
            .get()
            .expect("counted body exists only with a network rule");
        let used = network.used.fetch_add(count as u64, Ordering::Relaxed) + count as u64;
        if used > network.max_bytes {
            return Err(std::io::Error::other(LimitReached));
        }
        Ok(count)
    }
}
