//! The lock recab and Recipe share on an A/B system (`/run/lock/recab.lock`),
//! and the marks around Recipe's writes into the other root.
//!
//! Every writer of the other root holds the lock: `recab copy` and `recab
//! update`, and Recipe's system route on A/B. The order is always this lock
//! first, then Recipe's own change lock. A holder passes the lock to a child
//! by descriptor: `dup2` to fd 9 in the child and `RECAB_LOCK_FD=9` (so
//! `recab update` passes it to the Recipe it runs, and Recipe to the `recab`
//! commands it runs). The holder writes `<pid> <started-at> <command>` into
//! the file, which a waiting process prints.
//!
//! Recipe brackets its writes into the other root with `recab other-check`
//! (before the first) and `recab other-written` (after the last, also when a
//! write failed part way), so recab knows the other root changed and by whom.
//!
//! Before a change reads the other root's receipt, `recab other-prepare` may
//! make that root a copy of the running one first ([`other_prepare`]), and
//! `recab changes` reads both roots when a pause would rest on a record that
//! did not look at files changed by hand ([`changes`]).
//!
//! The lock file lies under the running root (`RECIPE_BOOTED_ROOT`, `/` by
//! default; tests name another directory).
use anyhow::{Context, Result};
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Mutex, OnceLock};

/// The descriptor number a holder passes the lock on as.
const PASSED_FD: RawFd = 9;
const ENV: &str = "RECAB_LOCK_FD";

/// The lock a parent passed down, adopted at start.
static INHERITED: OnceLock<RawFd> = OnceLock::new();
/// The lock this process took itself.
static OWN: Mutex<Option<File>> = Mutex::new(None);
/// The marks around writes into the other root.
static MARKS: Mutex<Marks> = Mutex::new(Marks {
    active: false,
    begun: false,
});

struct Marks {
    /// This run writes into the other root of an A/B system.
    active: bool,
    /// `recab other-check` ran; `recab other-written` is due.
    begun: bool,
}

fn path() -> PathBuf {
    std::env::var_os("RECIPE_BOOTED_ROOT")
        .map_or_else(|| "/".into(), PathBuf::from)
        .join("run/lock/recab.lock")
}

/// Adopt a lock the parent passed through `RECAB_LOCK_FD`: kept when that
/// descriptor is the lock file (same device and inode) and holds the lock.
/// Then it is closed on exec again, so only the `recab` commands Recipe
/// runs get it ([`recab`]), and it is never unlocked here: the parent's lock
/// is the same open file. The variable leaves the environment either way.
/// Called first thing in `main`, before any thread or child exists.
pub(crate) fn adopt() {
    let Some(value) = std::env::var_os(ENV) else {
        return;
    };
    // SAFETY: called first in main, while the process has one thread, so
    // nothing reads the environment at the same time.
    unsafe { std::env::remove_var(ENV) };
    let Some(fd) = value.to_str().and_then(|v| v.parse::<RawFd>().ok()) else {
        return;
    };
    if fd < 0 {
        return;
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return;
    }
    let Ok(file) = std::fs::metadata(path()) else {
        return;
    };
    if st.st_dev != file.dev() || st.st_ino != file.ino() {
        return;
    }
    // The parent's open file holds the lock, so this succeeds at once.
    if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return;
    }
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
    let _ = INHERITED.set(fd);
}

/// The descriptor of the lock this process holds, inherited or its own.
fn held() -> Option<RawFd> {
    if let Some(fd) = INHERITED.get() {
        return Some(*fd);
    }
    OWN.lock()
        .ok()
        .and_then(|own| own.as_ref().map(AsRawFd::as_raw_fd))
}

/// Hold recab's lock for the rest of the run: the inherited one, or the file
/// locked here. True when held; false when another process holds it and
/// `wait` is not given. With `wait`, prints who holds it and waits.
pub(super) fn recab_lock(wait: bool) -> Result<bool> {
    if held().is_some() {
        return Ok(true);
    }
    let path = path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        if !wait {
            return Ok(false);
        }
        let mut holder = String::new();
        let _ = file.read_to_string(&mut holder);
        eprintln!(
            "Waiting for recab (copy or update) to finish: {}",
            holder.trim()
        );
        wait_for(&file)
            .context("waiting for recab (copy or update) to finish; nothing was changed")?;
    }
    let command = std::env::args().collect::<Vec<_>>().join(" ");
    let line = format!(
        "{} {} {command}\n",
        std::process::id(),
        rfc3339(std::time::SystemTime::now())
    );
    file.set_len(0)?;
    file.rewind()?;
    file.write_all(line.as_bytes())?;
    *OWN.lock().unwrap_or_else(|e| e.into_inner()) = Some(file);
    Ok(true)
}

/// Wait for another process to give up the lock on `file`, and take it. A
/// stop (a signal, or the closed standard input) ends the wait.
pub(super) fn wait_for(file: &File) -> Result<()> {
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::WouldBlock
            && error.kind() != std::io::ErrorKind::Interrupted
        {
            return Err(error).context("cannot lock it");
        }
        levitate_recipe::bin_support::check_stop()?;
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Give up the lock this process took itself (a report that found the
/// change lock busy). An inherited lock stays: it is the parent's.
pub(super) fn release() {
    OWN.lock().unwrap_or_else(|e| e.into_inner()).take();
}

/// A `recab` command (`RECIPE_RECAB_BIN` names another program) that gets
/// the lock this process holds, as fd 9 with `RECAB_LOCK_FD=9`.
pub(super) fn recab() -> Command {
    let bin = std::env::var_os("RECIPE_RECAB_BIN").unwrap_or_else(|| "recab".into());
    let mut command = Command::new(bin);
    if let Some(fd) = held() {
        command.env(ENV, PASSED_FD.to_string());
        // SAFETY: dup2 and fcntl are async-signal-safe, as pre_exec needs.
        unsafe {
            command.pre_exec(move || {
                if fd != PASSED_FD && libc::dup2(fd, PASSED_FD) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // dup2 leaves the copy open across exec; the same number
                // (fd is 9 already) keeps its close-on-exec flag, cleared here.
                let flags = libc::fcntl(PASSED_FD, libc::F_GETFD);
                if flags < 0 || libc::fcntl(PASSED_FD, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    command
}

/// recab's own words from a finished command: stderr, else stdout.
fn words(out: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    if stderr.is_empty() {
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    } else {
        stderr
    }
}

/// Run `recab VERB --json` to its end, with the lock this process holds, in a
/// process group of its own. A stop is passed on to it and then ends the
/// command.
fn run(verb: &str) -> Result<std::process::Output> {
    levitate_recipe::bin_support::check_stop()?;
    let child = recab()
        .args([verb, "--json"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // A Ctrl-C reaches it once, through this process.
        .process_group(0)
        .spawn()
        .with_context(|| {
            format!("cannot run recab {verb} before the change; nothing was changed")
        })?;
    let pid = child.id() as libc::pid_t;
    let finished = std::thread::spawn(move || child.wait_with_output());
    let mut told = false;
    while !finished.is_finished() {
        let signal = levitate_recipe::bin_support::signal();
        if signal != 0 && !told {
            told = true;
            unsafe { libc::kill(pid, signal) };
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let out = finished
        .join()
        .map_err(|_| anyhow::anyhow!("lost recab {verb}"))?
        .with_context(|| format!("waiting for recab {verb}"))?;
    levitate_recipe::bin_support::check_stop()
        .context("stopped before the system change; it was not begun")?;
    Ok(out)
}

/// `recab changes`: both roots read, files changed by hand included. Returns
/// its `status`, which is `recab status --json` after that check. Called with
/// recab's lock held.
pub(super) fn changes() -> Result<serde_json::Value> {
    let out = run("changes")?;
    anyhow::ensure!(
        out.status.success(),
        "recab changes failed: {}",
        words(&out)
    );
    let mut answer: serde_json::Value =
        serde_json::from_slice(&out.stdout).context("recab changes did not print JSON")?;
    let status = answer["status"].take();
    anyhow::ensure!(status.is_object(), "recab changes gave no status");
    Ok(status)
}

/// Before a change of programs reads anything of the other root: `recab
/// other-prepare` makes that root a copy of the running system when it is only
/// behind it; the caller shows its note. Called with recab's lock and the change
/// lock held. After a stop or a failure the change is not begun.
pub(super) fn other_prepare() -> Result<Prepared> {
    let out = run("other-prepare")?;
    if !out.status.success() {
        // With --json recab ends a failure with one JSON line.
        let said = words(&out);
        let message = said
            .lines()
            .last()
            .and_then(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .and_then(|error| error["message"].as_str().map(str::to_owned))
            .unwrap_or(said);
        if out.status.code() == Some(i32::from(REFUSED_EXIT)) {
            return Err(anyhow::Error::new(Refused(message)));
        }
        anyhow::bail!(
            "recab could not prepare the other root, so the system change was not begun: {message}"
        );
    }
    let answer: serde_json::Value =
        serde_json::from_slice(&out.stdout).context("recab other-prepare did not print JSON")?;
    Ok(Prepared {
        copied: answer["copied"].as_bool() == Some(true),
        note: answer["note"]
            .as_str()
            .filter(|note| !note.is_empty())
            .map(str::to_owned),
    })
}

/// What `recab other-prepare` did.
#[derive(Default)]
pub(super) struct Prepared {
    /// The other root is a fresh copy of the running one now.
    pub(super) copied: bool,
    pub(super) note: Option<String>,
}

/// The marks around this run's writes into the other root of an A/B system:
/// `recab other-check` runs at the first write ([`before_write`]), `recab
/// other-written` when this guard ends (or at [`WriteMarks::end`]). A run
/// that writes nothing runs neither (both read the whole root).
pub(super) struct WriteMarks;

impl WriteMarks {
    pub(super) fn new() -> Self {
        MARKS.lock().unwrap_or_else(|e| e.into_inner()).active = true;
        WriteMarks
    }

    /// Run `recab other-written` now when a write began; a failure is a
    /// warning, as the write itself is done.
    pub(super) fn end(&self) {
        let mut marks = MARKS.lock().unwrap_or_else(|e| e.into_inner());
        marks.active = false;
        if !std::mem::take(&mut marks.begun) {
            return;
        }
        drop(marks);
        match recab().arg("other-written").output() {
            Ok(out) if out.status.success() => {}
            Ok(out) => eprintln!("recipe: warning: {}", words(&out)),
            Err(error) => eprintln!("recipe: warning: cannot run recab other-written: {error}"),
        }
    }
}

impl Drop for WriteMarks {
    fn drop(&mut self) {
        self.end();
    }
}

/// The exit status of recab's refusal by the write rule (design 14, section
/// 2): the booted root is not the boot default yet, so the other root is the
/// one that starts if it fails. Recipe exits with it too.
pub(crate) const REFUSED_EXIT: u8 = 21;

/// recab refused the write into the other root by the write rule; the text
/// is recab's own (the facts and `recab keep`).
#[derive(Debug)]
pub(crate) struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// recab's refusal again, for a recipe that was not tried after it: the
/// answer is the same for every write of a run.
pub(super) fn refusal_of(error: &anyhow::Error) -> Option<anyhow::Error> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<Refused>())
        .map(|refused| anyhow::Error::new(Refused(refused.0.clone())))
}

/// Whether `error` is (or wraps) recab's refusal by the write rule.
pub(crate) fn refused(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<Refused>())
}

/// Call before writing into the other root. The first call of a run with
/// [`WriteMarks`] runs `recab other-check`: a line it prints is shown, and
/// its refusal stops the run with recab's message (exit 21 by the write
/// rule is kept as [`Refused`], so Recipe exits 21 too). Without marks (one
/// root, `--root DIR`) it does nothing.
pub(super) fn before_write() -> Result<()> {
    let mut marks = MARKS.lock().unwrap_or_else(|e| e.into_inner());
    if !marks.active || marks.begun {
        return Ok(());
    }
    let out = recab()
        .arg("other-check")
        .output()
        .context("cannot run recab other-check before writing into the other root")?;
    if out.status.code() == Some(i32::from(REFUSED_EXIT)) {
        return Err(anyhow::Error::new(Refused(words(&out))));
    }
    if !out.status.success() {
        anyhow::bail!("{}", words(&out));
    }
    for text in [&out.stdout, &out.stderr] {
        let text = String::from_utf8_lossy(text);
        if !text.trim().is_empty() {
            eprintln!("{}", text.trim_end());
        }
    }
    marks.begun = true;
    Ok(())
}

/// `2026-11-11T09:30:00Z`.
fn rfc3339(time: std::time::SystemTime) -> String {
    let secs = time
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs()) as i64;
    let (days, rest) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}
