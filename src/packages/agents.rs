//! A package's commands that are AI agents (`ABOUT.agents`).
//!
//! The profile's `bin/NAME` of an agent is not a link but a small script: with
//! a recagent that has `open` on the computer, the program starts as the
//! person's AI; otherwise it is run directly. The script names the program in its package, since
//! start scripts find their package from their own path.

use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// The agents of an installed package, one name per line, kept in the package:
/// a profile is made again from the installed packages alone, also after the
/// recipe changed or is gone.
pub(super) const RECORD: &str = "lib/recipe-agents";

/// Check `ABOUT.agents` of a literal ABOUT map and return the names.
pub fn declared_agents(about: &serde_json::Value) -> Result<Vec<String>> {
    const WHAT: &str = "ABOUT.agents is a list of the names of the package's commands in bin/ that are AI agents, for example agents: [\"claude\"]";
    let Some(value) = about.get("agents") else {
        return Ok(Vec::new());
    };
    let Some(list) = value.as_array() else {
        bail!("{WHAT}; not {value}");
    };
    let mut names = BTreeSet::new();
    for item in list {
        match item.as_str() {
            Some(name)
                if !matches!(name, "" | "." | "..")
                    && !name.contains('/')
                    && !name.chars().any(char::is_control) =>
            {
                names.insert(name.to_owned());
            }
            _ => bail!("{WHAT}; {item} is not a command name"),
        }
    }
    Ok(names.into_iter().collect())
}

/// Every agent has its command in the finished package `output`.
pub(super) fn check(output: &Path, agents: &[String]) -> Result<()> {
    for name in agents {
        ensure!(
            output.join("bin").join(name).is_file(),
            "ABOUT.agents names {name:?}, but the finished package has no bin/{name} command"
        );
    }
    Ok(())
}

/// The agents recorded in the installed package folder `package`, whose
/// receipt lists `recorded` among its files.
pub(super) fn of<'a>(
    package: &Path,
    mut recorded: impl Iterator<Item = &'a str>,
) -> Result<Vec<String>> {
    if !recorded.any(|file| file == RECORD) {
        return Ok(Vec::new());
    }
    match fs::read_to_string(package.join(RECORD)) {
        Ok(text) => Ok(text.lines().map(str::to_owned).collect()),
        // Damage, which the change that left the file out has told.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error).with_context(|| format!("cannot read {RECORD}")),
    }
}

/// The script the profile has for the agent `name`, whose program is at
/// `program`.
pub(super) fn script(name: &str, program: &Path) -> Vec<u8> {
    let mut quoted = vec![b'\''];
    for &byte in program.as_os_str().as_bytes() {
        match byte {
            b'\'' => quoted.extend_from_slice(b"'\\''"),
            byte => quoted.push(byte),
        }
    }
    quoted.push(b'\'');
    [
        b"#!/bin/sh\n# made by Recipe: ",
        name.as_bytes(),
        b" is an AI agent, and starts as the person's AI\nif /usr/bin/recagent open --help >/dev/null 2>&1; then exec /usr/bin/recagent open ",
        &quoted,
        b" \"$@\"; fi\nexec ",
        &quoted,
        b" \"$@\"\n",
    ]
    .concat()
}

/// Write `script` as the executable file `path`, durably.
pub(super) fn write(path: &Path, script: &[u8]) -> Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(script)?;
    file.set_permissions(fs::Permissions::from_mode(0o755))?;
    file.sync_all()?;
    Ok(())
}

/// The same for a package output of a root's own profile at `profile`, whose
/// files go into the root as they are, with no package folder of their own:
/// each agent's program moves to `libexec/NAME`, as deep below the profile as
/// `bin/NAME` was, so a start script still finds the package, and the script
/// takes its place. A second call on the same output changes nothing.
pub fn wrap_agents_in_output(output: &Path, profile: &Path, agents: &[String]) -> Result<()> {
    for name in agents {
        let command = output.join("bin").join(name);
        let program = output.join("libexec").join(name);
        let text = script(name, &profile.join("libexec").join(name));
        if program.symlink_metadata().is_ok() && fs::read(&command).is_ok_and(|now| now == text) {
            continue;
        }
        check(output, std::slice::from_ref(name))?;
        let folder = output.join("libexec");
        fs::create_dir_all(&folder)?;
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755))?;
        fs::rename(&command, &program)
            .with_context(|| format!("cannot move bin/{name} to libexec/{name}"))?;
        write(&command, &text).with_context(|| format!("cannot write bin/{name}"))?;
    }
    Ok(())
}
