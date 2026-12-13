//! Explicit CLI signal ownership; library callers keep their own handlers.
use anyhow::{Result, bail};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
static SIGNAL: AtomicI32 = AtomicI32::new(0);
/// How the stop latch was set when no signal set it: 0 for a signal (or
/// unset), 1 for the closed standard input, 2 for a lost front end. A signal
/// keeps its own message; either note below reads as a stop the window asked for.
static STOP_SOURCE: AtomicU8 = AtomicU8::new(0);
const STOP_STDIN: u8 = 1;
const STOP_FRONT_GONE: u8 = 2;
extern "C" fn interrupt(signal: i32) {
    SIGNAL.store(signal, Ordering::Relaxed);
}

/// Install coordinator interruption handling for the standalone CLI.
#[doc(hidden)]
pub fn install_cli_handlers() -> Result<()> {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = interrupt as *const () as usize;
        unsafe {
            libc::sigemptyset(&mut action.sa_mask);
        }
        if unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(())
}
#[doc(hidden)]
pub fn signal() -> i32 {
    SIGNAL.load(Ordering::Relaxed)
}

/// Note a stop asked without a signal: the closed standard input under
/// `--stop-on-stdin-close`, or a write to the front end that failed. The
/// first note wins; a signal keeps its own message. The latch is the same
/// one the signal handlers set, so every existing check point stops.
fn note_stop(source: u8) {
    if SIGNAL
        .compare_exchange(0, libc::SIGTERM, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
        STOP_SOURCE.store(source, Ordering::Relaxed);
    }
}

/// The closed standard input asked the command to stop
/// (`--stop-on-stdin-close`).
pub(crate) fn note_stdin_closed() {
    note_stop(STOP_STDIN);
}

/// A write to the front end failed: it is gone, so the change stops at its
/// next safe point instead of running unseen.
pub(crate) fn note_front_end_gone() {
    note_stop(STOP_FRONT_GONE);
}

/// Watch the standard input for `--stop-on-stdin-close`: bytes read are
/// reserved and thrown away; end of input (or a read error) asks the command
/// to stop at its next safe point, like SIGTERM. At most one watcher runs per
/// process; the thread ends with the process.
#[doc(hidden)]
pub fn start_stop_on_stdin_close() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::Relaxed) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("stop-on-stdin-close".into())
        .spawn(|| {
            let stdin = std::io::stdin();
            let mut bytes = [0u8; 256];
            loop {
                use std::io::Read;
                match stdin.lock().read(&mut bytes) {
                    Ok(0) => break,
                    Ok(_) => continue,
                    Err(_) => break,
                }
            }
            note_stdin_closed();
        });
}
/// Fails once a stop was asked: by a signal, the closed standard input or a
/// front end that is gone. The CLI asks before each part of a system change.
#[doc(hidden)]
pub fn check() -> Result<()> {
    if signal() != 0 {
        bail!(cancelled());
    }
    Ok(())
}

/// The error for an invocation interrupted by the latched signal, or stopped
/// by the front end: the closed standard input (`--stop-on-stdin-close`) or
/// a write to a front end that is gone.
pub(crate) fn cancelled() -> crate::failure::Failure {
    if STOP_SOURCE.load(Ordering::Relaxed) == 0 {
        crate::failure::Category::Cancelled.error(format!("interrupted by signal {}", signal()))
    } else {
        crate::failure::Category::Cancelled
            .error("stopped: the window that started it asked it to stop")
    }
}
pub(crate) fn check_io() -> std::io::Result<()> {
    check().map_err(std::io::Error::other)
}
