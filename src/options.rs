//! Explicit execution inputs, distinct from recipe-defined package facts.
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

/// What enforces a Ginux run's contract (`--ginux-backend`, `[execution]
/// backend`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GinuxBackend {
    /// Ginux's supervisor stops the workload at each mediated call.
    #[default]
    PtraceNative,
    /// The Linux kernel enforces it by itself (Landlock, seccomp,
    /// namespaces). Needs a Ginux that has this backend, else Ginux refuses
    /// the config.
    Kernel,
}

impl GinuxBackend {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PtraceNative => "ptrace-native",
            Self::Kernel => "kernel",
        }
    }
}

impl std::fmt::Display for GinuxBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for GinuxBackend {
    type Err = anyhow::Error;
    fn from_str(text: &str) -> Result<Self> {
        match text {
            "ptrace-native" => Ok(Self::PtraceNative),
            "kernel" => Ok(Self::Kernel),
            _ => bail!("the Ginux backend must be ptrace-native or kernel (got {text:?})"),
        }
    }
}

/// The work space of a Ginux run when neither `NEEDS.work_max_bytes` nor
/// `--work-max-bytes` names one: the size of the instance's writable layer
/// (`[storage] work_max_bytes`), everything the run writes into its root.
pub const DEFAULT_WORK_MAX_BYTES: u64 = 16 << 30;
/// The range Ginux's helper accepts for a run's work space: 256 MiB to 1 TiB.
pub const WORK_MAX_BYTES: std::ops::RangeInclusive<u64> = (256 << 20)..=(1 << 40);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionOptions {
    pub target_os: String,
    pub target_arch: String,
    pub jobs: u16,
    /// Optional restrictions on the authority declared by the recipe.
    pub narrowing: crate::needs::Narrowing,
    /// Emit step and progress JSON events through the worker diagnostic channel.
    pub machine_events: bool,
    /// Host file the coordinator keeps current with the running recipe's
    /// `progress()` reports. Coordinator only: never sent to the worker.
    #[serde(skip)]
    pub progress_file: Option<std::path::PathBuf>,
    /// Maximum supervised execution time, separate from worker output stalls.
    pub(crate) timeout_secs: u64,
    /// Domain memory and writable filesystem bounds.
    pub(crate) memory_mib: u64,
    pub(crate) storage_max_objects: u64,
    pub(crate) storage_max_bytes: Option<u64>,
    /// Explicit outbound TCP hosts; empty keeps networking disabled.
    pub(crate) network_hosts: Vec<String>,
    /// Cumulative transmitted and received network bytes per invocation.
    pub(crate) network_max_bytes: u64,
    /// The run's work space in Ginux (`[storage] work_max_bytes`):
    /// `--work-max-bytes`, else `NEEDS.work_max_bytes`, else
    /// [`DEFAULT_WORK_MAX_BYTES`]. Set by the caller to override the recipe.
    #[serde(default)]
    pub work_max_bytes: Option<u64>,
    /// `--work-overcommit`: start the run even when the work spaces of the
    /// runs already going leave too little free space for its own. Coordinator
    /// only: never sent to the worker.
    #[serde(skip)]
    pub work_overcommit: bool,
    /// The mirrors a pinned download falls over to (`crate::mirrors`):
    /// base URLs, `RECIPE_MIRRORS` or the built-in LevitateOS mirror. Not
    /// part of `NEEDS.network` and not part of any identity.
    #[serde(default)]
    pub mirrors: Vec<String>,
    /// Name the worker's bytes and those of the Ginux files (CLI, helper,
    /// image tool, runtime) in the retained-result identity, on top of the
    /// declared behaviour versions (`crate::identity`), so only
    /// byte-identical tools reuse a result.
    /// Release builds set it. Applies to dependencies too. Coordinator only:
    /// never sent to the worker.
    #[serde(skip)]
    pub exact_identity: bool,
    /// The folder the package will live in once activated
    /// (`PROFILE/.packages/NAME`, through the profile symlink of the store
    /// installed into), shown to the recipe as `PREFIX`. None
    /// with `--no-activate` and for dependencies, which are never activated.
    /// Part of the saved-state identity when set (`crate::retained`).
    #[serde(default)]
    pub package_prefix: Option<String>,
    /// The C library of the system the package will be installed on
    /// (`crate::clibrary`), shown to the recipe as `HOST_LIBC`. Decided
    /// by the coordinator: the worker runs in an image with a C library of its own.
    #[serde(default = "unknown_libc")]
    pub host_libc: String,
    /// The os-release `ID` of the system the package will be installed on
    /// (`crate::clibrary`), shown to the recipe as `HOST_OS_ID` and used to
    /// pick OS-specific pins sections (`[OS_ID LIBC FORMAT]`).
    #[serde(default)]
    pub host_os_id: Option<String>,
    /// Where each recipe of the graph runs (`crate::execution`): `auto` runs
    /// a recipe that starts no program on the host, `ginux` keeps every
    /// recipe in Ginux, `host` requires the host. Coordinator only: never
    /// sent to the worker, which learns its mode from the request.
    #[serde(skip)]
    pub execution: crate::ExecutionMode,
    /// What enforces the contract of a run in Ginux. Coordinator only: never
    /// sent to the worker.
    #[serde(skip)]
    pub ginux_backend: GinuxBackend,
}
fn unknown_libc() -> String {
    "unknown".into()
}
impl Default for ExecutionOptions {
    fn default() -> Self {
        let host = crate::clibrary::detect();
        Self {
            target_os: std::env::consts::OS.into(),
            target_arch: std::env::consts::ARCH.into(),
            jobs: 1,
            narrowing: crate::needs::Narrowing::default(),
            machine_events: false,
            progress_file: None,
            timeout_secs: 3600,
            memory_mib: 2048,
            storage_max_objects: 16384,
            storage_max_bytes: None,
            network_hosts: Vec::new(),
            network_max_bytes: 8 * 1024 * 1024 * 1024,
            work_max_bytes: None,
            work_overcommit: false,
            mirrors: crate::mirrors::from_env(),
            exact_identity: false,
            package_prefix: None,
            host_libc: host.libc.into(),
            host_os_id: host.os_id,
            execution: crate::ExecutionMode::Auto,
            ginux_backend: GinuxBackend::default(),
        }
    }
}
impl ExecutionOptions {
    pub fn validate(&self) -> Result<()> {
        if self.target_os != "linux"
            || self.target_arch != "x86_64"
            || self.target_os != std::env::consts::OS
            || self.target_arch != std::env::consts::ARCH
        {
            bail!(
                "unsupported target {}/{}: this Ginux worker supports native linux/x86_64",
                self.target_os,
                self.target_arch
            );
        }
        if let Some(prefix) = &self.package_prefix
            && (!prefix.starts_with('/')
                || prefix.len() < 2
                || prefix.len() > 1024
                || prefix.ends_with('/')
                || prefix.contains("//")
                || prefix.split('/').any(|part| part == "." || part == "..")
                || prefix.contains(':')
                || prefix.chars().any(char::is_control))
        {
            bail!(
                "package prefix {prefix:?} must be a normal absolute folder of at most 1024 bytes without ':'"
            );
        }
        if !(1..=16).contains(&self.jobs) {
            bail!("jobs must be between 1 and 16");
        }
        if !(1..=crate::domain::MAX_TIMEOUT_SECS).contains(&self.timeout_secs) {
            bail!(
                "timeout must be between 1 and {} seconds",
                crate::domain::MAX_TIMEOUT_SECS
            );
        }
        if !(16..=1_048_576).contains(&self.memory_mib)
            || !(1..=1_000_000).contains(&self.storage_max_objects)
            || self
                .storage_max_bytes
                .is_some_and(|bytes| bytes == 0 || bytes > self.memory_mib * 1024 * 1024)
        {
            bail!("invalid domain memory or storage bounds");
        }
        if self.network_hosts.len() > crate::domain::MAX_NETWORK_ENDPOINTS
            || self.network_max_bytes == 0
        {
            bail!(
                "network policy requires at most {} hosts and a positive byte limit",
                crate::domain::MAX_NETWORK_ENDPOINTS
            );
        }
        if let Some(bytes) = self.work_max_bytes
            && !WORK_MAX_BYTES.contains(&bytes)
        {
            bail!(
                "the work space must be from 256 MiB to 1 TiB, not {bytes} bytes (NEEDS.work_max_bytes or --work-max-bytes)"
            );
        }
        crate::mirrors::parse(&self.mirrors)?;
        Ok(())
    }
    /// The run's work space in bytes ([`ExecutionOptions::work_max_bytes`]).
    pub(crate) fn work_cap(&self) -> u64 {
        self.work_max_bytes.unwrap_or(DEFAULT_WORK_MAX_BYTES)
    }
    /// Largest export archive: the stored bytes plus tar headers per object.
    pub(crate) fn archive_bound(&self) -> u64 {
        self.storage_byte_bound() + self.storage_max_objects * 3072 + 1024
    }
    pub(crate) fn storage_byte_bound(&self) -> u64 {
        self.storage_max_bytes
            .unwrap_or(self.memory_mib * 1024 * 1024)
    }
    pub(crate) fn for_dependency(&self) -> Self {
        Self {
            package_prefix: None,
            ..self.clone()
        }
    }
}
