//! A system root as the run of its effects recipe sees it (docs/manual.md, "Root
//! effects").
//!
//! That run starts the root's own programs on the root where it is, nothing
//! copied. The worker is the unprivileged one of every root host run
//! (`super::identity`) and what it starts inherits its uid, its limits and
//! its filter. On top of that it gets a mount namespace of its own, made
//! between `fork` and `exec` and gone with its last process:
//!
//! - everything is read-only, the root (bound, with what is mounted in it, at
//!   the run's `inputs/root`) as well as the running system;
//! - only the run's own folder is writable, and in it only what its user may
//!   write: `work` and `out`.
//!
//! Where the kernel refuses that (a container without the privilege to mount,
//! a `chroot`, whose `/` is no mount), `inputs/root` is a link to the root
//! and the unprivileged uid alone protects it: what root owns stays as it is,
//! a folder everyone may write (`tmp`) does not. Found out by making the
//! namespace in a child first ([`RootView::refused`]).

use std::ffi::{CStr, CString};
use std::io;
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::fsx::{check, cstring};

/// Paths of one view, ready for system calls only.
pub(super) struct RootView {
    run: CString,
    work: CString,
    root: CString,
    point: CString,
}

/// Where the run in the directory `run` sees its system root.
pub(super) fn point(run: &Path) -> PathBuf {
    run.join(crate::domain::INPUTS.trim_start_matches('/'))
        .join(crate::inputs::SYSTEM_ROOT_INPUT)
}

impl RootView {
    /// Make [`point`] in the run directory `run` and the view of `root` to
    /// enter there (both paths canonical); None, with the link in place, where
    /// the kernel refuses the view.
    pub(super) fn prepare(run: &Path, root: &Path) -> Result<Option<Self>> {
        let text = |path: &Path| cstring(path.as_os_str().as_encoded_bytes());
        let point = point(run);
        let view = Self {
            run: text(run)?,
            work: text(&run.join(crate::domain::WORK.trim_start_matches('/')))?,
            root: text(root)?,
            point: text(&point)?,
        };
        std::fs::create_dir(&point)?;
        let Some(error) = view.refused() else {
            return Ok(Some(view));
        };
        crate::diagnostics::diag!(
            "recipe: this system refuses the run a read-only view of {} ({error}); its programs run on the root itself, as a user that owns nothing in it",
            root.display()
        );
        std::fs::remove_dir(&point)?;
        std::os::unix::fs::symlink(root, &point)?;
        Ok(None)
    }

    /// Why this process cannot make the view; None when it can.
    fn refused(&self) -> Option<io::Error> {
        let child = unsafe { libc::fork() };
        if child < 0 {
            return Some(io::Error::last_os_error());
        }
        if child == 0 {
            let code = match self.enter() {
                Ok(()) => 0,
                Err(error) => error.raw_os_error().unwrap_or(libc::EIO),
            };
            unsafe { libc::_exit(code) };
        }
        let mut status = 0;
        while unsafe { libc::waitpid(child, &mut status, 0) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Some(error);
            }
        }
        match (libc::WIFEXITED(status), libc::WEXITSTATUS(status)) {
            (true, 0) => None,
            (true, code) => Some(io::Error::from_raw_os_error(code)),
            _ => Some(io::Error::other("the trial was killed")),
        }
    }

    /// Enter the view. Between `fork` and `exec`, while still root, so system
    /// calls only.
    pub(super) fn enter(&self) -> io::Result<()> {
        const RDONLY: u64 = 1;
        const NOSUID: u64 = 2;
        const NODEV: u64 = 4;
        let nothing = std::ptr::null();
        let mount = |source: *const libc::c_char, target: &CStr, flags| {
            check(unsafe { libc::mount(source, target.as_ptr(), nothing, flags, std::ptr::null()) })
        };
        check(unsafe { libc::unshare(libc::CLONE_NEWNS) })?;
        mount(nothing, c"/", libc::MS_REC | libc::MS_PRIVATE)?;
        let bind = libc::MS_BIND | libc::MS_REC;
        mount(self.run.as_ptr(), &self.run, bind)?;
        mount(self.root.as_ptr(), &self.point, bind)?;
        // The devices of the running system stay usable (/dev/null).
        mount_attributes(c"/", true, RDONLY | NOSUID, 0)?;
        mount_attributes(&self.point, true, RDONLY | NOSUID | NODEV, 0)?;
        mount_attributes(&self.run, false, 0, RDONLY)?;
        // The working directory is still the folder below the first bind.
        check(unsafe { libc::chdir(self.work.as_ptr()) })?;
        Ok(())
    }
}

/// Set the mount attributes `set` and clear `clear` on the mount at `path`,
/// with `below` on every mount under it too: `mount_setattr` (Linux 5.12),
/// the one call that makes a whole tree of mounts read-only.
fn mount_attributes(path: &CStr, below: bool, set: u64, clear: u64) -> io::Result<()> {
    // struct mount_attr: attr_set, attr_clr, propagation, userns_fd.
    let attributes: [u64; 4] = [set, clear, 0, 0];
    let flags = if below { libc::AT_RECURSIVE } else { 0 };
    let result = unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            libc::AT_FDCWD,
            path.as_ptr(),
            flags,
            attributes.as_ptr(),
            std::mem::size_of_val(&attributes),
        )
    };
    check(result as libc::c_int).map(drop)
}
