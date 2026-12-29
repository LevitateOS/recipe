//! What this computer takes for ours: the release keys, the withdrawn ones, and the files of the
//! signed channel. The one place these rules are written; recupdate uses it for system releases.
//!
//! Design: docs/release-engineering.md section 2 (LevitateOS/LevitateOS). It lives in Recipe's
//! repository because Recipe is also built outside the workspace. The variables and the state
//! folder keep recupdate's names: every program must read the same keys and the same memory.

// std's eprintln! panics when nothing reads the line any more, which would stop an update half
// way. This writes and goes on. Before the modules, so that it holds in all of them.
macro_rules! eprintln {
    ($($line:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($line)*);
    }};
}

pub mod channel;
pub mod net;
pub mod trust;
pub mod util;

use anyhow::{Context, Result};
use std::fs;

static PROGRAM: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

/// The program that uses this library, as its messages name it ([`trust::start`]).
pub fn program() -> &'static str {
    PROGRAM.get().copied().unwrap_or("recipe")
}

pub struct OsRelease {
    pub id: String,
    pub name: String,
    /// The support end of this release line (`SUPPORT_END`, `YYYY-MM-DD`),
    /// when the variant declares one.
    pub support_end: Option<String>,
}

pub fn os_release() -> Result<OsRelease> {
    let text = fs::read_to_string("/etc/os-release")
        .or_else(|_| fs::read_to_string("/usr/lib/os-release"))
        .context("cannot read /etc/os-release or /usr/lib/os-release")?;
    let field = |key: &str| {
        text.lines().find_map(|line| {
            let value = line.strip_prefix(key)?.strip_prefix('=')?;
            Some(
                value
                    .trim()
                    .trim_matches(|c| c == '"' || c == '\'')
                    .to_owned(),
            )
        })
    };
    let id = field("ID").context("os-release has no ID")?;
    let name = field("NAME").unwrap_or_else(|| id.clone());
    let support_end = field("SUPPORT_END").filter(|v| !v.is_empty());
    Ok(OsRelease {
        id,
        name,
        support_end,
    })
}
