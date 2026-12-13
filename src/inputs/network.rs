//! Coordinator-owned outbound grants: each `NEEDS.network` endpoint resolved
//! once, by the coordinator, to pinned addresses. A Ginux run gets the ports
//! that kept a pinned address (`[contract.network] outbound`, shared network,
//! [`NetworkPolicy::outbound`]), an `/etc/hosts` naming the pins, and the pins
//! themselves as the worker's network rule ([`NetworkPolicy::grant`]); a host
//! run gets the rule.
use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

#[derive(Debug, Clone, Default)]
pub(crate) struct NetworkPolicy {
    pub endpoints: Vec<String>,
    pub max_bytes: u64,
    hosts: String,
    pub host_endpoints: BTreeMap<String, Vec<String>>,
    /// Whether `NEEDS.network` declares any endpoint, resolved or not.
    declared: bool,
    /// The mirrors whose own host resolved (`crate::mirrors`), in order.
    pub mirror_bases: Vec<String>,
    /// Each mirror `host:port` (the mirror hosts and GitHub's asset hosts)
    /// to its one pinned address, in slots of their own outside the
    /// recipe's [`crate::domain::MAX_NETWORK_ENDPOINTS`].
    pub mirror_endpoints: BTreeMap<String, Vec<String>>,
    /// Declared grants dropped because their name did not resolve.
    unavailable: Vec<String>,
}

impl NetworkPolicy {
    /// `ginux_run`: the run is a Ginux instance, whose shared network admits
    /// any address on a granted port; its mirrors are limited to the
    /// declared ports (`resolve_mirrors`).
    pub fn resolve(options: &crate::ExecutionOptions, ginux_run: bool) -> Result<Self> {
        if options.network_hosts.is_empty() {
            return Ok(Self {
                max_bytes: options.network_max_bytes,
                ..Self::default()
            });
        }
        let declared_ports = crate::needs::contract::outbound_ports(options);
        let (mirror_bases, mirror_endpoints, mirror_hosts) = resolve_mirrors(
            &options.mirrors,
            ginux_run.then_some(declared_ports.as_slice()),
        )?;
        // A declared host that does not resolve is dropped when the download
        // has somewhere else to come from: the offline cache, or a mirror.
        let fallback = if matches!(crate::offline_cache::dir(), Ok(Some(_))) {
            Some("downloads come from the offline cache only")
        } else if !mirror_bases.is_empty() {
            Some("its downloads fall over to the mirror")
        } else {
            None
        };
        let mut endpoints = BTreeSet::new();
        let mut candidates = BTreeMap::new();
        let mut names = BTreeMap::new();
        let mut unavailable = Vec::new();
        for grant in &options.network_hosts {
            let mut resolved = BTreeSet::new();
            if let Ok(endpoint) = grant.parse::<SocketAddr>() {
                validate_endpoint(endpoint)?;
                // An explicit numeric grant must never be displaced by DNS.
                endpoints.insert(endpoint);
                resolved.insert(endpoint);
            } else {
                let (host, port) = grant
                    .rsplit_once(':')
                    .context("network host requires HOST:PORT")?;
                let port: u16 = port
                    .parse()
                    .context("network port must be between 1 and 65535")?;
                if host.len() > 253
                    || host.is_empty()
                    || !host.split('.').all(|label| {
                        !label.is_empty()
                            && label.len() <= 63
                            && !label.starts_with('-')
                            && !label.ends_with('-')
                            && label
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    })
                {
                    bail!("invalid network hostname {host:?}");
                }
                let addresses = match resolve_host(host) {
                    Ok(addresses) => addresses,
                    // With an offline cache or a mirror, a host that cannot be
                    // resolved (no network, or a retired domain) gets no
                    // address: a pinned download from it comes from the cache
                    // or falls over to the mirror, and one neither holds fails
                    // naming the host.
                    Err(error) if fallback.is_some() => {
                        crate::diagnostics::diag!(
                            "recipe: network grant {grant} is not available ({error:#}); {}",
                            fallback.unwrap_or_default()
                        );
                        unavailable.push(grant.clone());
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                for address in addresses {
                    let endpoint = SocketAddr::new(address, port);
                    validate_endpoint(endpoint)?;
                    resolved.insert(endpoint);
                }
                names.insert(grant.clone(), host.to_ascii_lowercase());
            }
            candidates.insert(grant.clone(), resolved);
        }
        let limit = crate::domain::MAX_NETWORK_ENDPOINTS;
        if endpoints.len() > limit {
            bail!("network grants require more than {limit} numeric endpoints");
        }
        // Reserve at least one address per declared grant, then distribute the
        // remaining slots round-robin. Sorted grants/addresses make selection
        // independent of NSS output order; SocketAddr orders IPv4 before IPv6.
        for (grant, resolved) in &candidates {
            if !resolved.iter().any(|endpoint| endpoints.contains(endpoint)) {
                if endpoints.len() == limit {
                    bail!(
                        "network grants cannot fit one address per host in {limit} endpoints; select fewer hosts (at {grant})"
                    );
                }
                endpoints.insert(*resolved.first().context("network grant has no addresses")?);
            }
        }
        while endpoints.len() < limit {
            let mut changed = false;
            for resolved in candidates.values() {
                if let Some(endpoint) = resolved
                    .iter()
                    .find(|endpoint| !endpoints.contains(endpoint))
                {
                    endpoints.insert(*endpoint);
                    changed = true;
                    if endpoints.len() == limit {
                        break;
                    }
                }
            }
            if !changed {
                break;
            }
        }
        let mut hosts = BTreeSet::new();
        let mut host_endpoints = BTreeMap::new();
        for (grant, resolved) in &candidates {
            let selected = resolved
                .intersection(&endpoints)
                .copied()
                .collect::<Vec<_>>();
            if selected.len() < resolved.len() {
                crate::diagnostics::diag!(
                    "recipe: network grant {grant}: selected {} of {} resolved addresses (endpoint limit {limit}); exact pins are recorded in authority.json",
                    selected.len(),
                    resolved.len()
                );
            }
            if let Some(host) = names.get(grant) {
                for endpoint in &selected {
                    hosts.insert(format!("{} {host}\n", endpoint.ip()));
                }
            }
            host_endpoints.insert(
                grant.clone(),
                selected.iter().map(ToString::to_string).collect(),
            );
        }
        for line in mirror_hosts {
            hosts.insert(line);
        }
        let mut all = endpoints
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        for pins in mirror_endpoints.values() {
            for pin in pins {
                if !all.contains(pin) {
                    all.push(pin.clone());
                }
            }
        }
        Ok(Self {
            endpoints: all,
            max_bytes: options.network_max_bytes,
            host_endpoints,
            hosts: hosts.into_iter().collect(),
            declared: true,
            mirror_bases,
            mirror_endpoints,
            unavailable,
        })
    }
}

/// Resolve the mirror hosts (`crate::mirrors`): one address each, IPv4
/// first. A mirror whose own host does not resolve is dropped, and so is an
/// asset host that does not (a redirect to it then fails, and the next
/// mirror is tried). With `ports` (a Ginux run: its shared network admits any
/// address on a granted port), a mirror that needs a port outside `ports` is
/// left out of the run, so the mirror never widens what recipe code can
/// reach. Returns the mirrors that stay, each `host:port` to its address, and
/// the `/etc/hosts` lines of the named hosts.
#[allow(clippy::type_complexity)]
fn resolve_mirrors(
    list: &[String],
    ports: Option<&[u16]>,
) -> Result<(Vec<String>, BTreeMap<String, Vec<String>>, Vec<String>)> {
    let mut mirrors = crate::mirrors::parse(list)?;
    if let Some(ports) = ports {
        mirrors.retain(|mirror| {
            let outside = mirror
                .endpoints()
                .into_iter()
                .map(|(_, port)| port)
                .filter(|port| !ports.contains(port))
                .collect::<BTreeSet<_>>();
            if outside.is_empty() {
                return true;
            }
            crate::diagnostics::diag!(
                "recipe: mirror {} is not used in this run: it needs TCP port {}, which NEEDS.network does not declare, and a Ginux run opens no port for the mirror alone; downloads use upstream only",
                mirror.base,
                outside
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            false
        });
    }
    let mut bases = Vec::new();
    let mut pins: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut lines = Vec::new();
    let mut failed = BTreeSet::new();
    for mirror in &mirrors {
        for (index, (host, port)) in mirror.endpoints().into_iter().enumerate() {
            let key = match host.parse::<IpAddr>() {
                Ok(address) => SocketAddr::new(address, port).to_string(),
                Err(_) => format!("{host}:{port}"),
            };
            if pins.contains_key(&key) {
                continue;
            }
            if failed.contains(&key) {
                if index == 0 {
                    break;
                }
                continue;
            }
            let address = match host.parse::<IpAddr>() {
                Ok(address) => Ok(address),
                Err(_) => resolve_host(&host).and_then(|addresses| {
                    addresses
                        .into_iter()
                        .next()
                        .context("mirror host has no addresses")
                }),
            };
            let address = match address.and_then(|address| {
                let endpoint = SocketAddr::new(address, port);
                validate_endpoint(endpoint)?;
                Ok(endpoint)
            }) {
                Ok(endpoint) => endpoint,
                Err(error) => {
                    crate::diagnostics::diag!(
                        "recipe: mirror {host} is not available ({error:#}); downloads use upstream only{}",
                        if index == 0 {
                            ""
                        } else {
                            " when this mirror redirects there"
                        }
                    );
                    failed.insert(key);
                    if index == 0 {
                        break;
                    }
                    continue;
                }
            };
            if pins.len() == crate::mirrors::MAX_MIRROR_ENDPOINTS {
                bail!(
                    "the mirrors need more than {} endpoints",
                    crate::mirrors::MAX_MIRROR_ENDPOINTS
                );
            }
            if host.parse::<IpAddr>().is_err() {
                lines.push(format!("{} {host}\n", address.ip()));
            }
            pins.insert(key, vec![address.to_string()]);
        }
        let own = match mirror.host.parse::<IpAddr>() {
            Ok(address) => SocketAddr::new(address, mirror.port).to_string(),
            Err(_) => format!("{}:{}", mirror.host, mirror.port),
        };
        if pins.contains_key(&own) {
            bases.push(mirror.base.clone());
        }
    }
    // Asset hosts of a mirror that did not stay are not needed.
    let needed = mirrors
        .iter()
        .filter(|mirror| bases.contains(&mirror.base))
        .flat_map(|mirror| mirror.endpoints())
        .map(|(host, port)| match host.parse::<IpAddr>() {
            Ok(address) => SocketAddr::new(address, port).to_string(),
            Err(_) => format!("{host}:{port}"),
        })
        .collect::<BTreeSet<_>>();
    pins.retain(|key, _| needed.contains(key));
    lines.retain(|line| {
        let host = line.split_whitespace().nth(1).unwrap_or_default();
        pins.keys()
            .any(|key| key.rsplit_once(':').is_some_and(|(name, _)| name == host))
    });
    Ok((bases, pins, lines))
}

fn validate_endpoint(endpoint: SocketAddr) -> Result<()> {
    if endpoint.port() == 0
        || endpoint.ip().is_unspecified()
        || endpoint.ip().is_multicast()
        || endpoint.ip() == IpAddr::V4(std::net::Ipv4Addr::BROADCAST)
    {
        bail!("invalid outbound network endpoint {endpoint}");
    }
    Ok(())
}

/// Hosts this process has resolved, and when: DNS runs once per host, not
/// once per graph node that names it. An answer is used for [`RESOLVED_FOR`]
/// only: a build runs for hours, and a download server's addresses change in
/// that time, as they do when a VPN or another network comes up.
static RESOLVED: Mutex<BTreeMap<String, (Instant, BTreeSet<IpAddr>)>> = Mutex::new(BTreeMap::new());
const RESOLVED_FOR: Duration = Duration::from_secs(60);

/// NSS runs in a killable subprocess: an unavailable resolver cannot block
/// coordinator startup indefinitely. Output goes to a private bounded-size
/// result, avoiding pipe capacity deadlocks while the parent waits.
fn resolve_host(host: &str) -> Result<BTreeSet<IpAddr>> {
    // DNS names are case-insensitive and the hosts file/worker rule
    // canonicalise to lowercase: key the cache the same way, or
    // "EXAMPLE.com" and "example.com" each pay a resolver run.
    let key = host.to_ascii_lowercase();
    if let Ok(known) = RESOLVED.lock()
        && let Some((asked, addresses)) = known.get(&key)
        && asked.elapsed() < RESOLVED_FOR
    {
        return Ok(addresses.clone());
    }
    let mut command = Command::new("/usr/bin/getent");
    command
        .args(["ahosts", host])
        .env_clear()
        .env("LC_ALL", "C");
    let finished = crate::process::Run::new(command)
        .keep(crate::process::Keep::Limit(64 * 1024))
        .deadline(Duration::from_secs(10))
        .run();
    crate::cancellation::check()?;
    let finished = match finished {
        Ok(finished) => finished,
        Err(crate::process::Error::Spawn(error)) => {
            bail!("cannot start bounded hostname resolver: {error}")
        }
        Err(crate::process::Error::Failed(_)) => {
            bail!("network hostname resolution exceeded its time or output bound: {host}")
        }
    };
    if !finished.exit.success() {
        bail!("cannot resolve network host {host}");
    }
    let text =
        String::from_utf8(finished.stdout).context("hostname resolver output is not UTF-8")?;
    let addresses = text
        .lines()
        .map(|line| {
            line.split_whitespace()
                .next()
                .context("empty resolver row")?
                .parse::<IpAddr>()
                .context("resolver returned invalid address")
        })
        .collect::<Result<BTreeSet<_>>>()?;
    if addresses.is_empty() {
        bail!("network host {host} has no addresses");
    }
    if let Ok(mut known) = RESOLVED.lock() {
        known.insert(key, (Instant::now(), addresses.clone()));
    }
    Ok(addresses)
}

impl NetworkPolicy {
    /// The worker's network rule (`crate::worker::records::WorkerRequest`):
    /// each resolved endpoint to its pinned addresses, and the byte cap. Sent
    /// whenever `NEEDS.network` declares an endpoint, even when none resolved
    /// (an offline cache), so the worker always installs its rule; none
    /// without a network need.
    pub(crate) fn grant(&self) -> Option<crate::worker::records::NetworkGrant> {
        self.declared.then(|| crate::worker::records::NetworkGrant {
            pins: self.host_endpoints.clone(),
            max_bytes: self.max_bytes,
            unavailable: self.unavailable.clone(),
            mirror: (!self.mirror_bases.is_empty()).then(|| crate::worker::records::MirrorGrant {
                bases: self.mirror_bases.clone(),
                pins: self.mirror_endpoints.clone(),
            }),
        })
    }

    /// The outbound grant of a Ginux run's config: the ports of the endpoints
    /// that kept at least one pinned address. The mirrors' pins add no port:
    /// a Ginux run keeps only mirrors on declared ports (`resolve_mirrors`). A grant that did not resolve
    /// (an offline cache) opens no port; none resolved means backend `none`
    /// and the offline contract.
    pub(crate) fn outbound(&self) -> crate::needs::contract::Outbound {
        crate::needs::contract::Outbound::of(
            self.host_endpoints
                .values()
                .chain(self.mirror_endpoints.values())
                .flatten()
                .filter_map(|pin| pin.parse::<SocketAddr>().ok())
                .map(|pin| pin.port()),
        )
    }

    /// The `/etc/hosts` of a Ginux run: localhost, then each pinned address
    /// with the hostname it was resolved for. Every Ginux run gets it.
    pub(crate) fn hosts_file(&self) -> String {
        format!("127.0.0.1 localhost\n::1 localhost\n{}", self.hosts)
    }

    /// Refuse a host run whose pinned addresses reach this machine or its
    /// private networks: loopback, link-local, private, CGNAT and
    /// unique-local addresses (and their IPv4-mapped forms), unless the
    /// `NEEDS.network` entry is that address itself. A Ginux run keeps its
    /// own rules.
    pub(crate) fn check_host_reachable(&self) -> Result<()> {
        for (grant, pins) in &self.host_endpoints {
            let literal = grant.parse::<SocketAddr>().ok();
            for pin in pins {
                let address: SocketAddr = pin
                    .parse()
                    .with_context(|| format!("invalid pinned address {pin} for {grant}"))?;
                if literal == Some(address) {
                    continue;
                }
                if let Some(rule) = internal_address(address.ip()) {
                    bail!(
                        "network endpoint {grant} resolves to {}, which is {rule}; a recipe running \
                         on the host may reach such an address only when NEEDS.network names it \
                         as that address itself (e.g. \"{address}\")",
                        address.ip()
                    );
                }
            }
        }
        Ok(())
    }
}

/// Which internal or special range `address` lies in, if any. IPv6 forms
/// that carry an IPv4 address (mapped, compatible, NAT64, 6to4) are judged by
/// that address.
fn internal_address(address: IpAddr) -> Option<&'static str> {
    let v4 = |ip: std::net::Ipv4Addr| -> Option<&'static str> {
        let [a, b, c, _] = ip.octets();
        if a == 0 {
            Some("a \"this network\" address (0.0.0.0/8)")
        } else if ip.is_loopback() {
            Some("a loopback address (127.0.0.0/8)")
        } else if ip.is_link_local() {
            Some("a link-local address (169.254.0.0/16)")
        } else if a == 10 {
            Some("a private address (10.0.0.0/8)")
        } else if a == 172 && (16..32).contains(&b) {
            Some("a private address (172.16.0.0/12)")
        } else if a == 192 && b == 168 {
            Some("a private address (192.168.0.0/16)")
        } else if a == 100 && (64..128).contains(&b) {
            Some("a carrier-grade NAT address (100.64.0.0/10)")
        } else if a == 198 && (b == 18 || b == 19) {
            Some("a benchmarking address (198.18.0.0/15)")
        } else if a == 192 && b == 0 && c == 0 {
            Some("an IETF protocol assignment (192.0.0.0/24)")
        } else if a >= 240 {
            Some("a reserved address (240.0.0.0/4)")
        } else {
            None
        }
    };
    let embedded = |ip: std::net::Ipv4Addr, form: &'static str| -> Option<&'static str> {
        v4(ip).map(|_| form)
    };
    match address {
        IpAddr::V4(ip) => v4(ip),
        IpAddr::V6(ip) => {
            let s = ip.segments();
            let low = std::net::Ipv4Addr::new(
                (s[6] >> 8) as u8,
                s[6] as u8,
                (s[7] >> 8) as u8,
                s[7] as u8,
            );
            if let Some(mapped) = ip.to_ipv4_mapped() {
                return embedded(
                    mapped,
                    "an IPv4-mapped form of an internal or reserved address",
                );
            }
            if ip.is_loopback() {
                return Some("the IPv6 loopback address (::1)");
            }
            if s[..6] == [0; 6] {
                // ::a.b.c.d, IPv4-compatible (deprecated); `::` is unspecified.
                return embedded(
                    low,
                    "an IPv4-compatible form of an internal or reserved address",
                );
            }
            if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                return embedded(
                    low,
                    "a NAT64 form (64:ff9b::/96) of an internal or reserved address",
                );
            }
            if s[0] == 0x64 && s[1] == 0xff9b && s[2] == 1 {
                // 64:ff9b:1::/48, local-use NAT64: any embedding is local.
                return Some("a local-use NAT64 address (64:ff9b:1::/48)");
            }
            if s[0] == 0x2002 {
                let inner = std::net::Ipv4Addr::new(
                    (s[1] >> 8) as u8,
                    s[1] as u8,
                    (s[2] >> 8) as u8,
                    s[2] as u8,
                );
                return embedded(
                    inner,
                    "a 6to4 form (2002::/16) of an internal or reserved address",
                );
            }
            if s[0] == 0x2001 && s[1] == 0 {
                Some("a Teredo address (2001::/32)")
            } else if s[0] & 0xffc0 == 0xfe80 {
                Some("a link-local address (fe80::/10)")
            } else if s[0] & 0xffc0 == 0xfec0 {
                Some("a site-local address (fec0::/10)")
            } else if s[0] & 0xfe00 == 0xfc00 {
                Some("a unique-local address (fc00::/7)")
            } else {
                None
            }
        }
    }
}
