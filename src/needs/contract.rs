//! Compile Recipe declarations through the selected Ginux catalog, without
//! starting a workload or resolving a network hostname.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The Ginux runtime Recipe runs its workers on. Each kind has its own pins
/// ([`Pins`]); [`RUNTIME`] is the one in use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeKind {
    /// Upstream's public instance lifecycle (`ginux import`, `inject`,
    /// `start --wait`, `status`, `extract`, `delete`; `crate::launch`), the
    /// native configured runtime under catalog 1002.
    PublicLifecycle,
}

/// The runtime kind Recipe uses.
pub const RUNTIME: RuntimeKind = RuntimeKind::PublicLifecycle;

/// What Recipe pins about a runtime: the catalog it must select and the
/// build-base digests it must report for the derived contract, with and
/// without an outbound grant. All three are part of
/// `crate::identity::Declared`.
#[derive(Debug)]
pub struct Pins {
    pub catalog: u32,
    pub base_digest_network: &'static str,
    pub base_digest_offline: &'static str,
}

impl Pins {
    /// The build-base digest for a contract with (`network`) or without an
    /// outbound grant.
    pub fn base_digest(&self, network: bool) -> &'static str {
        if network {
            self.base_digest_network
        } else {
            self.base_digest_offline
        }
    }
}

impl RuntimeKind {
    /// The pins table: one row per runtime kind, the only place the values
    /// are written. Every reader goes through it.
    pub const fn pins(self) -> &'static Pins {
        match self {
            // The build-base digests Ginux must report for the derived contract, with and
            // without an outbound grant, under catalog 1002. Each change is reviewed: for every
            // `allow`/`deny` selector, `ginux inspect` and `ginux explain` on the two
            // declaration-only configs ([`inspection_config`]); the review is recorded here.
            // Catalog 1002 is Ginux's configured namespace: the base catalog 2 plus
            // `CONFIGURED_OPERATIONS` (`ginux_contract::CONFIGURED_CATALOG_VERSION`). The base
            // catalog lacks `execveat` (322), `sigaltstack` (131) and `sched_getaffinity` (204),
            // which a `syscall.*` allow must admit for a Rust toolchain to run its worker; 1002
            // adds them without changing the base catalog 2 or any selector.
            // Derived for catalog 1002 against LevitateOS/ginux 223de663, twice and independently
            // with the same results: Recipe's `inspect` on a recipe without and one with
            // `NEEDS.network`, whose "build-base digest changed" error reported the offline and
            // network digests, and a by-hand render of `inspection_config` validated with
            // `ginux validate`. Port lists do not change the digest.
            RuntimeKind::PublicLifecycle => &Pins {
                catalog: 1002,
                base_digest_network: "650aff8b0729d2222043e8a77fe0e4267ee3340ef95efe1a7a4cbb74a93c901e",
                base_digest_offline: "4a89d21e5b8311440351d9ad392b31a85914664733ce254cb6d5a541890985b0",
            },
        }
    }
}

/// The pins of the runtime in use ([`RUNTIME`]).
pub const fn pins() -> &'static Pins {
    RUNTIME.pins()
}

/// The Ginux operation a `NEEDS.network` endpoint grants.
pub(crate) const TCP_CONNECT: &str = "network.inet.tcp.connect";

/// The Ginux name of an operation a caller asks about; `network.connect` is
/// Recipe's short spelling of [`TCP_CONNECT`].
pub(crate) fn operation(name: &str) -> &str {
    if name == "network.connect" {
        TCP_CONNECT
    } else {
        name
    }
}

/// Whether an audit line is a network refusal that `network.connect` stands
/// for. Without a grant the instance has `network.backend = "none"`: Ginux has
/// nothing to mediate `socket()` through and denies it before any connect, and
/// a connect is denied by name, both under `syscall.*` operation names rather
/// than [`TCP_CONNECT`]. Only denied lines count: an allowed `syscall.socket`
/// or `syscall.connect` is other socket use (AF_UNIX, say), and the audit line
/// carries no address family to tell a denied one apart, so every denied
/// `socket`/`connect` of the run is reported.
pub(crate) fn is_network_refusal(fields: &BTreeMap<&str, &str>) -> bool {
    matches!(
        fields.get("operation").copied(),
        Some("syscall.socket" | "syscall.connect")
    ) && fields.get("action") == Some(&"deny")
}

/// The distinct TCP ports of the endpoints `options` declare, sorted. Known
/// without resolving a host, so it is empty exactly when `options` declare no
/// endpoint (an entry that does not parse is refused where the grant is
/// resolved, `crate::inputs`). A run grants only the ports that kept a pinned
/// address (`crate::inputs::network::NetworkPolicy::outbound`).
pub(crate) fn outbound_ports(options: &crate::ExecutionOptions) -> Vec<u16> {
    options
        .network_hosts
        .iter()
        .filter_map(|grant| match grant.parse::<std::net::SocketAddr>() {
            Ok(address) => Some(address.port()),
            Err(_) => grant.rsplit_once(':')?.1.parse().ok(),
        })
        .filter(|port| *port != 0)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The outbound side of a Ginux config: the TCP ports `[contract.network]
/// outbound` grants, the `[network]` backend they need and the contract they
/// select. The one place this is decided, for the declaration-only config
/// ([`Outbound::declared`], [`inspection_config`]) and for a run's config
/// (`crate::inputs::network::NetworkPolicy::outbound`, the ports that kept a
/// pinned address). Ginux refuses an outbound list on any backend but
/// `shared`, so no ports means backend `none` and the offline contract.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Outbound {
    ports: Vec<u16>,
}

impl Outbound {
    /// The grant of `ports`: distinct, sorted, port 0 dropped.
    pub(crate) fn of(ports: impl IntoIterator<Item = u16>) -> Self {
        Self {
            ports: ports
                .into_iter()
                .filter(|port| *port != 0)
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect(),
        }
    }

    /// The ports `options` declare, unresolved: what `recipe inspect` and the
    /// per-node check validate.
    pub(crate) fn declared(options: &crate::ExecutionOptions) -> Self {
        Self::of(outbound_ports(options))
    }

    /// The granted ports (`[contract.network] outbound`).
    pub(crate) fn ports(&self) -> &[u16] {
        &self.ports
    }

    /// Whether any port is granted: selects the contract and its digest.
    pub(crate) fn network(&self) -> bool {
        !self.ports.is_empty()
    }

    /// The `[network] backend`: `shared` with granted ports, else `none`.
    pub(crate) fn backend(&self) -> &'static str {
        if self.network() { "shared" } else { "none" }
    }

    /// The contract this grant selects.
    pub(crate) fn contract(&self) -> Contract {
        Contract::derived(self.network())
    }

    /// The `[network]` section of a config.
    pub(crate) fn network_section(&self) -> String {
        format!("\n[network]\nbackend = \"{}\"\n", self.backend())
    }
}

/// Finite, version-pinned build base in upstream's hierarchical format.
/// Assignments and endpoint/resource owners still constrain every admitted call.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Contract {
    pub catalog: u32,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
}

impl Contract {
    pub fn derived(network: bool) -> Self {
        let mut allow = vec![
            "syscall.*",
            "filesystem.path.read",
            "filesystem.path.write",
            "device.console.read",
            "device.console.write",
            "time.clock.read",
            "signal.virtual.deliver",
            "credential.virtual.set",
            "memory.virtual.manage",
        ];
        if network {
            allow.push(TCP_CONNECT);
        }
        // The catalog is pinned. These exclusions preserve the old base's
        // admitted operation set; upstream's explicit denials return EPERM.
        let mut deny = vec![
            "device.mmio.direct",
            "device.dma.direct",
            "network.packet.raw",
            "syscall.accept*",
            "syscall.bind",
            "syscall.listen",
        ];
        if !network {
            deny.extend([
                "syscall.connect",
                "syscall.*msg",
                "syscall.shutdown",
                "syscall.getsockname",
                "syscall.getpeername",
                "syscall.*sockopt",
            ]);
        }
        Self {
            catalog: pins().catalog,
            allow: allow.into_iter().map(str::to_owned).collect(),
            deny: deny.into_iter().map(str::to_owned).collect(),
        }
    }

    pub fn render(&self) -> String {
        format!(
            "\n[contract]\nversion = 1\ncatalog = {}\ndefault = \"deny\"\nallow = {}\ndeny = {}\n",
            self.catalog,
            serde_json::to_string(&self.allow).expect("string array"),
            serde_json::to_string(&self.deny).expect("string array"),
        )
    }

    /// The contract's filesystem and network lists: everything readable, only
    /// the writable trees written, writes under the inputs refused, and
    /// outbound TCP to `ports` (none: no network section). Ginux derives
    /// grants from whether the read, write, create and outbound lists are
    /// present, not from their entries, and `deny` grants nothing, so these
    /// sections enter the contract digest only by being there;
    /// [`inspection_config`] renders them as an invocation config does.
    ///
    /// The native runtime checks paths only against `deny` (write opens,
    /// creation, renames, links, unlinks and mode changes under it fail with
    /// EPERM); `write` and `create` are not enforced by path. The injected
    /// inputs belong to the workload's own host uid: they are kept unchanged
    /// by their injected modes (no write bits) together with this deny, which
    /// is a check of the path strings the workload passes, not a complete
    /// barrier against a workload set on defeating it (docs/runtime-limits.md).
    ///
    /// The kernel backend enforces `write` and `create` by path, so the
    /// places every program may write have to be named for it. The lists'
    /// entries do not change the digest.
    pub fn render_lists(ports: &[u16], backend: crate::options::GinuxBackend) -> String {
        let mut writable = vec![crate::domain::WORK, crate::domain::OUT];
        if backend == crate::options::GinuxBackend::Kernel {
            writable.extend(crate::domain::SHARED_WRITABLE);
        }
        let writable = serde_json::to_string(&writable).expect("string array");
        let mut out = format!(
            "\n[contract.filesystem]\ndefault = \"deny\"\nread = [\"/\"]\nwrite = {writable}\ncreate = {writable}\ndeny = [\"{inputs}\"]\n",
            inputs = crate::domain::INPUTS,
        );
        if !ports.is_empty() {
            let outbound = ports
                .iter()
                .map(|port| format!("tcp:{port}"))
                .collect::<Vec<_>>();
            out.push_str(&format!(
                "\n[contract.network]\ndefault = \"deny\"\noutbound = {}\n",
                serde_json::to_string(&outbound).expect("string array")
            ));
        }
        out
    }

    /// Whether the contract admits outbound TCP, i.e. the run had a network
    /// grant and Ginux a network backend.
    pub fn grants_network(&self) -> bool {
        self.allow.iter().any(|rule| rule == TCP_CONNECT)
    }

    /// Map the effective upstream rule back to its declaration/base owner.
    pub fn provenance(&self, source: &str, index: usize, operation: &str) -> String {
        if operation == TCP_CONNECT {
            return if source == "default-deny" {
                "NEEDS.network has no effective outbound TCP grant (including caller narrowing)"
                    .into()
            } else {
                "NEEDS.network: outbound TCP on the shared host network to the ports of the \
                 declared endpoints (caller narrowing included); only Recipe's own downloads are \
                 held to the pinned addresses"
                    .into()
            };
        }
        if source == "exact-deny" {
            return format!(
                "Recipe fixed exclusion: contract.deny[{index}] = {}; assignments and runtime bounds still apply",
                self.deny
                    .get(index)
                    .map(String::as_str)
                    .unwrap_or("unknown rule")
            );
        }
        if source == "default-deny" {
            return if operation.starts_with("network.") {
                "Recipe fixed exclusion: no inbound or UDP authority is granted by NEEDS".into()
            } else {
                "Ginux capability/build-base question: no NEEDS field grants this operation".into()
            };
        }
        format!(
            "Recipe catalog-{} build base: contract.allow[{index}]; assignments and runtime bounds still apply",
            self.catalog
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Receipt {
    pub catalog: u32,
    pub digest: String,
    pub contract: Contract,
}

/// A declaration-only config: no image opening, DNS, staging or recipe setup.
/// Actual invocation constraints are rendered and validated separately
/// (`crate::inputs::InstanceConfig::render`); the contract sections are the
/// same text, so both give the same digest.
pub fn inspection_config(options: &crate::ExecutionOptions) -> String {
    let outbound = Outbound::declared(options);
    format!(
        "schema_version = 1\n[instance]\nid = \"recipe-contract\"\nroot = \"local/recipe-contract@sha256:{}\"\ninit = \"{}\"\nargs = []\nenvironment = []\n[resources]\nvcpus = {}\nmemory_mib = {}\n[execution]\nprofile = \"balanced\"\nbackend = \"{}\"\n[access]\nuid = {}\ngid = {}\n{}{}\n[storage]\nassignments = []\n[devices]\nassignments = []\n{}\n[audit]\nenabled = true\n[failure]\npolicy = \"stop\"\n",
        "0".repeat(64),
        crate::domain::WORKER,
        options.jobs,
        options.memory_mib,
        options.ginux_backend,
        crate::domain::UID,
        crate::domain::UID,
        outbound.contract().render(),
        Contract::render_lists(outbound.ports(), options.ginux_backend),
        outbound.network_section(),
    )
}

/// Run `ginux validate FILE`, or `ginux explain FILE OPERATION` when
/// `operation` is given, on `config` written to a private file. Both parse
/// the file locally, unprivileged, and start nothing. A non-zero exit is an
/// error carrying Ginux's own text.
pub(crate) fn command(
    ginux: &crate::ginux::Ginux,
    config: &str,
    operation: Option<&str>,
) -> Result<String> {
    use std::io::Write;
    let mut file = tempfile::NamedTempFile::new()?;
    file.write_all(config.as_bytes())?;
    let (verb, call) = match operation {
        None => ("validate", ginux.validate(file.path())?),
        Some(operation) => ("explain", ginux.explain(file.path(), operation)?),
    };
    ensure!(
        call.ok(),
        "ginux {verb} rejected the derived contract: {} {}",
        String::from_utf8_lossy(&call.stdout),
        call.message()
    );
    String::from_utf8(call.stdout).context("ginux contract output is not UTF-8")
}

/// Validate the declaration-only contract of `options` ([`inspection_config`]).
pub(crate) fn inspect(
    ginux: &crate::ginux::Ginux,
    options: &crate::ExecutionOptions,
) -> Result<Receipt> {
    validate(ginux, &inspection_config(options), options)
}

/// Have Ginux validate `config`, a contract Recipe derived for `options`.
///
/// The outbound grant is read from `config` itself (a run grants only the
/// declared ports that kept a pinned address, [`Outbound`]): its ports must be
/// declared by `options`, and its contract and backend must be the ones that
/// grant selects. The catalog is read from `config` too: `ginux validate`
/// prints the catalog compiled into the CLI, whatever the config selects, so
/// only its `digest=` is trusted.
pub(crate) fn validate(
    ginux: &crate::ginux::Ginux,
    config: &str,
    options: &crate::ExecutionOptions,
) -> Result<Receipt> {
    let pins = pins();
    let parsed: toml::Value = toml::from_str(config).context("invalid rendered Ginux config")?;
    let contract = parsed
        .get("contract")
        .context("the rendered Ginux config has no contract")?;
    let catalog = contract
        .get("catalog")
        .and_then(toml::Value::as_integer)
        .context("the rendered Ginux config selects no catalog")?;
    ensure!(
        catalog == i64::from(pins.catalog),
        "the rendered Ginux config selects catalog {catalog}, expected {}",
        pins.catalog
    );
    let ports = match contract
        .get("network")
        .and_then(|network| network.get("outbound"))
    {
        None => Vec::new(),
        Some(list) => list
            .as_array()
            .context("the rendered Ginux config's outbound list is not a list")?
            .iter()
            .map(|entry| {
                entry
                    .as_str()
                    .and_then(|entry| entry.strip_prefix("tcp:"))
                    .and_then(|port| port.parse::<u16>().ok())
                    .with_context(|| {
                        format!("the rendered Ginux config grants {entry}, not a TCP port")
                    })
            })
            .collect::<Result<_>>()?,
    };
    let outbound = Outbound::of(ports);
    let declared = outbound_ports(options);
    ensure!(
        outbound.ports().iter().all(|port| declared.contains(port)),
        "the rendered Ginux config grants outbound ports {:?}, NEEDS.network declares {declared:?}",
        outbound.ports()
    );
    let derived = outbound.contract();
    let list = |key: &str| -> Option<Vec<String>> {
        contract
            .get(key)?
            .as_array()?
            .iter()
            .map(|rule| rule.as_str().map(str::to_owned))
            .collect()
    };
    ensure!(
        list("allow").as_ref() == Some(&derived.allow)
            && list("deny").as_ref() == Some(&derived.deny),
        "the rendered Ginux config's contract is not the one its outbound grant selects"
    );
    let backend = parsed
        .get("network")
        .and_then(|network| network.get("backend"))
        .and_then(toml::Value::as_str);
    ensure!(
        backend == Some(outbound.backend()),
        "the rendered Ginux config selects network backend {backend:?}, its outbound grant needs {:?}",
        outbound.backend()
    );
    let network = outbound.network();
    let text = command(ginux, config, None)?;
    ensure!(
        text.starts_with("Contract valid:"),
        "ginux validate printed no contract: {text}"
    );
    let digest = text
        .split_whitespace()
        .find_map(|word| word.strip_prefix("digest="))
        .context("ginux validate omitted the contract digest")?
        .to_owned();
    ensure!(
        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid Ginux contract digest"
    );
    let expected = pins.base_digest(network);
    ensure!(
        digest == expected,
        "Ginux catalog-{} build-base digest changed: expected {expected}, got {digest}; \
         review the catalog and derived grants explicitly",
        pins.catalog,
    );
    Ok(Receipt {
        catalog: pins.catalog,
        digest,
        contract: derived,
    })
}
