//! The retained per-invocation diagnostics store: `<state>/logs/<invocation>/`.
//!
//! This module owns the directory layout, the `result.json` status vocabulary,
//! retention and reading a finished invocation back, so nothing else needs to
//! know the file names or their bounds.
//!
//! Diagnostics are kept across invocations but never fsynced: nothing resumes
//! from them, and a barrier per record cost seconds each on a busy disk. While
//! the system runs, `result.json` is always whole (it is replaced by rename);
//! after a crash a directory, record or log may be missing, empty or short,
//! which `prune` and [`Recorded::read`] already treat as an unreadable record.

use anyhow::Result;
use std::path::{Path, PathBuf};

/// Directory under the state root holding one directory per invocation.
const LOGS: &str = "logs";
const LEASE: &str = "lease";
const RESULT: &str = "result.json";
/// Prefix of the temporary file `result.json` is written through.
const RESULT_STAGING_PREFIX: &str = ".result.json.";
/// Worker diagnostic stream, as the coordinator received it.
pub(crate) const WORKER_LOG: &str = "worker.log";
/// The instance's `audit.log` (the worker's standard error and the runtime's
/// audit lines), kept after the run. The CLI's own stderr is `ginux-cli.log`.
pub(crate) const SUPERVISOR_LOG: &str = "supervisor-stderr.log";
/// The standard error of `ginux start --wait --stream-console --full-audit`,
/// without the audit log (`crate::launch::worker_io::split_cli_log`).
pub(crate) const CLI_LOG: &str = "ginux-cli.log";
/// The name of the Ginux instance the invocation ran in.
pub(crate) const INSTANCE_RECORD: &str = "instance.json";
/// The declaration, effective constraints and contract the invocation ran under.
const AUTHORITY: &str = "authority.json";
/// Format version of [`AUTHORITY`].
const AUTHORITY_VERSION: u64 = 1;
/// Files an invocation directory may contain.
const FILES: [&str; 7] = [
    LEASE,
    RESULT,
    WORKER_LOG,
    SUPERVISOR_LOG,
    CLI_LOG,
    INSTANCE_RECORD,
    AUTHORITY,
];
/// Inactive invocation directories kept, including the one being created.
const RETAINED_INVOCATIONS: usize = 32;
/// Largest `result.json` or `authority.json`.
const MAX_RESULT_BYTES: u64 = 4 * 1024 * 1024;
/// Largest retained [`SUPERVISOR_LOG`]; the instance's audit log beyond it is
/// not kept.
pub(crate) const MAX_LOG_BYTES: u64 = 16 * 1024 * 1024;

/// `result.json` status of an invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    /// Started; the lease tells a live invocation from a crashed one.
    Running,
    Succeeded,
    WorkloadFailed,
    Cancelled,
    Failed,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::WorkloadFailed => "workload-failed",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }
}

/// One invocation's diagnostics directory, leased while the invocation runs.
pub(crate) struct InvocationLog {
    directory: PathBuf,
    invocation: String,
    // Held (locked) while the invocation runs; pruning skips a leased directory.
    _lease: std::fs::File,
}

impl InvocationLog {
    pub fn new(state_root: &Path, invocation: &str) -> Result<Self> {
        use fs2::FileExt;
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::create_dir_all(state_root)?;
        let logs = state_root.join(LOGS);
        crate::fsx::private_dir(&logs, false)?;
        anyhow::ensure!(
            std::fs::symlink_metadata(&logs)?.permissions().mode() & 0o077 == 0,
            "diagnostics directory must be a private real directory"
        );
        let pool = crate::fsx::open_lease(&logs.join("prune.lock"), true)?;
        pool.lock_exclusive()?;
        // Removing old logs is housekeeping; it never fails this invocation.
        // One slot is for the invocation being created.
        if let Err(error) = prune(&logs, RETAINED_INVOCATIONS - 1) {
            crate::diagnostics::diag!("recipe: warning: cannot prune old diagnostics: {error:#}");
        }
        let directory = logs.join(invocation);
        std::fs::DirBuilder::new().mode(0o700).create(&directory)?;
        let lease = crate::fsx::open_lease(&directory.join(LEASE), true)?;
        lease.lock_exclusive()?;
        let log = Self {
            directory,
            invocation: invocation.to_owned(),
            _lease: lease,
        };
        log.record(Status::Running, serde_json::json!({}))?;
        crate::diagnostics::diag!("recipe: diagnostics: {}", log.directory.display());
        Ok(log)
    }

    /// Path of one of this invocation's log files ([`WORKER_LOG`], [`SUPERVISOR_LOG`]).
    pub(crate) fn file(&self, name: &str) -> PathBuf {
        debug_assert!(FILES.contains(&name));
        self.directory.join(name)
    }

    /// Save the exact declaration, effective constraints and contract used by
    /// this instance. It survives failure and never re-reads mutable source.
    pub(crate) fn authority(&self, prepared: &crate::inputs::PreparedInvocation) -> Result<()> {
        use std::io::Write;
        let record = serde_json::json!({"version":AUTHORITY_VERSION,"declaration":prepared.declaration,
            "execution":prepared.execution,"contract":prepared.contract,
            "config":match &prepared.contract {
                Some(_) => serde_json::Value::String(std::fs::read_to_string(prepared.config_path())?),
                None => serde_json::Value::Null,
            },
            "execution_mode": if prepared.contract.is_some() { "ginux" } else { "host" },
            "pinned_endpoints":prepared.network.endpoints, "host_endpoints":prepared.network.host_endpoints,
            "mirrors":prepared.network.mirror_bases, "mirror_endpoints":prepared.network.mirror_endpoints});
        let bytes = serde_json::to_vec(&record)?;
        anyhow::ensure!(
            bytes.len() <= MAX_RESULT_BYTES as usize,
            "authority receipt exceeds bound"
        );
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.file(AUTHORITY))?;
        file.write_all(&bytes)?;
        Ok(())
    }

    /// Atomically replace `result.json` with `status` plus `details` fields.
    pub fn record(&self, status: Status, details: serde_json::Value) -> Result<()> {
        use std::io::Write;
        let mut record =
            serde_json::json!({"invocation": self.invocation, "status": status.as_str()});
        if let (Some(record), serde_json::Value::Object(details)) =
            (record.as_object_mut(), details)
        {
            record.extend(details);
        }
        let mut file = tempfile::Builder::new()
            .prefix(RESULT_STAGING_PREFIX)
            .tempfile_in(&self.directory)?;
        serde_json::to_writer(&mut file, &record)?;
        file.write_all(b"\n")?;
        file.persist(self.directory.join(RESULT))?;
        Ok(())
    }
}

/// The diagnostics directory of invocation `id` under `state_dir` (or the
/// per-user application state), if one is retained.
pub fn retained(state_dir: Option<&Path>, id: &Path) -> Option<PathBuf> {
    let root = crate::retained::state_root(state_dir).ok()?;
    Some(root.join(LOGS).join(id)).filter(|directory| directory.is_dir())
}

/// What an invocation recorded, read back from its diagnostics directory.
pub(crate) struct Recorded {
    /// [`InvocationLog::authority`]'s receipt.
    pub authority: serde_json::Value,
    /// The last [`InvocationLog::record`].
    pub result: serde_json::Value,
    /// The retained instance `audit.log`.
    pub supervisor_log: Vec<u8>,
}

impl Recorded {
    pub(crate) fn read(directory: &Path) -> Result<Self> {
        anyhow::ensure!(
            std::fs::symlink_metadata(directory)?.is_dir(),
            "invocation must be a real diagnostics directory"
        );
        let json = |name: &str| -> Result<serde_json::Value> {
            Ok(serde_json::from_slice(&read_bounded(
                &directory.join(name),
                MAX_RESULT_BYTES,
            )?)?)
        };
        let authority = json(AUTHORITY)?;
        anyhow::ensure!(
            authority["version"] == AUTHORITY_VERSION,
            "unsupported authority receipt"
        );
        Ok(Self {
            authority,
            supervisor_log: read_bounded(&directory.join(SUPERVISOR_LOG), MAX_LOG_BYTES)?,
            result: json(RESULT)?,
        })
    }
}

fn read_bounded(path: &Path, bound: u64) -> Result<Vec<u8>> {
    use std::io::Read;
    let file = crate::fsx::open_regular(path)?;
    anyhow::ensure!(
        file.metadata()?.len() <= bound,
        "invocation diagnostic exceeds bound"
    );
    let mut bytes = Vec::new();
    file.take(bound + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 <= bound,
        "invocation diagnostic grew past bound"
    );
    Ok(bytes)
}

/// The diagnostic logs under the state root `state_root`: where, and their
/// bytes (`recipe storage`).
pub(crate) struct Logs {
    pub path: PathBuf,
    pub bytes: u64,
}

pub(crate) fn bytes(state_root: &Path) -> Logs {
    let path = state_root.join(LOGS);
    Logs {
        bytes: crate::publication::tree_bytes(&path),
        path,
    }
}

/// `recipe cleanup --logs`: delete every invocation directory no invocation
/// holds (a running one keeps its own). Returns the bytes freed.
pub(crate) fn remove_all(state_root: &Path) -> Result<u64> {
    use fs2::FileExt;
    let logs = state_root.join(LOGS);
    if !logs.is_dir() {
        return Ok(0);
    }
    let pool = crate::fsx::open_lease(&logs.join("prune.lock"), true)?;
    pool.lock_exclusive()?;
    prune(&logs, 0)
}

/// The name of the recipe invocation `invocation` ran, from its authority
/// receipt, while its diagnostics are kept.
pub(crate) fn recipe_of(state_root: &Path, invocation: &str) -> Option<String> {
    if !crate::domain::valid_name(invocation) {
        return None;
    }
    let bytes = read_bounded(
        &state_root.join(LOGS).join(invocation).join(AUTHORITY),
        MAX_RESULT_BYTES,
    )
    .ok()?;
    let authority: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let recipe = Path::new(authority["declaration"]["recipe"].as_str()?);
    Some(recipe.file_stem()?.to_string_lossy().into_owned())
}

/// Remove the oldest unleased invocation directories beyond the newest
/// `keep`. A directory is ours when its name is an invocation id, it holds a
/// lease and nothing but our files (or a staging leftover from a crash).
/// Returns the bytes freed.
fn prune(root: &Path, keep: usize) -> Result<u64> {
    use fs2::FileExt;
    use std::io::Read;
    let mut inactive = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !crate::domain::valid_name(name) {
            continue;
        }
        let path = entry.path();
        let files = std::fs::read_dir(&path)?.collect::<std::io::Result<Vec<_>>>()?;
        let ours = |file: &std::fs::DirEntry| {
            let name = file.file_name();
            let name = name.to_string_lossy();
            (FILES.contains(&&*name) || name.starts_with(RESULT_STAGING_PREFIX))
                && file.file_type().is_ok_and(|kind| kind.is_file())
        };
        // Never manufacture ownership markers in foreign directories.
        if !files.iter().all(ours) || !files.iter().any(|file| file.file_name() == LEASE) {
            continue;
        }
        let lease = crate::fsx::open_lease(&path.join(LEASE), false)?;
        match lease.try_lock_exclusive() {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) => return Err(e.into()),
        }
        // A crash can leave the record missing or partial; such a directory
        // is still ours (named, leased, our files only) and ages by its mtime.
        let recorded = std::fs::File::open(path.join(RESULT))
            .ok()
            .and_then(|file| {
                let mut bytes = Vec::new();
                file.take(MAX_RESULT_BYTES + 1)
                    .read_to_end(&mut bytes)
                    .ok()?;
                let record: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
                (record["invocation"].as_str() == Some(name)).then_some(())
            });
        let aged = if recorded.is_some() {
            std::fs::metadata(path.join(RESULT))?.modified()?
        } else {
            std::fs::metadata(&path)?.modified()?
        };
        inactive.push((aged, path, lease, files));
    }
    inactive.sort_by_key(|(time, _, _, _)| std::cmp::Reverse(*time));
    let mut freed = 0;
    for (_, path, _lease, files) in inactive.into_iter().skip(keep) {
        for file in files {
            freed += file.metadata().map_or(0, |metadata| metadata.len());
            std::fs::remove_file(file.path())?;
        }
        std::fs::remove_dir(path)?;
    }
    Ok(freed)
}
