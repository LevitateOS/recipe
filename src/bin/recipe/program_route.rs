//! Signed updates of the system's programs, as commands: `recipe refresh
//! system`, the look before `recipe --system update`, the first start of a new
//! version and the notice at login. The rules are
//! `levitate_recipe::program_updates`.

use super::cli::{Cli, Commands};
use super::system_route::{Site, booted_root, finish, immutable, release_of, roots_to_read};
use anyhow::{Context, Result, bail, ensure};
use levitate_recipe::program_updates::{self, Looked, Offer, Unreached};
use levitate_recipe::sources::{self, Release};
use levitate_recipe::system::{self, Payload, Receipt};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The exit status of a look for updates nothing answered (`EX_TEMPFAIL`):
/// `recupdate notice` passes it on, so the daily job tries again soon.
pub(crate) const UNREACHED_EXIT: u8 = 75;

pub(crate) fn unreached(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Unreached>().is_some()
}

/// The roots a look for updates is about, the one updates are written into
/// first, and the root whose `/var` keeps the lists.
fn roots(cli: &Cli) -> Result<(Vec<PathBuf>, PathBuf)> {
    if let Some(dir) = &cli.root {
        let root = std::fs::canonicalize(dir)
            .with_context(|| format!("the root {} does not exist", dir.display()))?;
        return Ok((vec![root.clone()], root));
    }
    let booted = booted_root();
    let mut roots = vec![booted.clone()];
    if immutable() {
        match roots_to_read() {
            Ok(both) => roots.insert(0, both.other),
            Err(error) => eprintln!(
                "recipe: warning: {error:#}; looking for updates of the running system's programs only"
            ),
        }
    }
    Ok((roots, booted))
}

/// `recipe refresh system`: fetch the signed list of program updates and say
/// what waits. The change lock is held. `answer`: print the command's result.
pub(crate) fn refresh(cli: &Cli, answer: bool) -> Result<()> {
    let (roots, state_root) = roots(cli)?;
    let looked = program_updates::refresh(&state_root, &roots)?;
    let release = release_of(cli.root.is_some(), &roots[0]);
    let receipt = system::read_receipt(&roots[0])?;
    let list = release.as_ref().and_then(Release::updates);
    let waiting = match (&release, &looked) {
        (Some(release), Looked::List { .. }) => release.waiting(&receipt),
        _ => Vec::new(),
    };
    let mut text = match &looked {
        Looked::NoChannel => "This system has no channel of program updates.".to_owned(),
        Looked::NoList => "There are no program updates.".to_owned(),
        Looked::List { .. } if waiting.is_empty() => {
            "Every program of the system is at its newest version.".to_owned()
        }
        Looked::List { .. } => "Newer programs of the system:".to_owned(),
    };
    for (name, from, offer) in &waiting {
        text.push_str(&format!("\n  {name} {from} -> {}", offer.version));
        if !release.as_ref().is_some_and(|release| release.takes(offer)) {
            text.push_str(" (needs a newer system release)");
        }
    }
    if !waiting.is_empty() {
        text.push_str("\n`recipe --system update NAME` installs one.");
    }
    if !answer {
        levitate_recipe::bin_support::info(&format!("{}: {text}", sources::RELEASE));
        return Ok(());
    }
    finish(
        cli,
        serde_json::json!({
            "schema_version": 1,
            "channel": !matches!(looked, Looked::NoChannel),
            "number": match looked { Looked::List { number, .. } => Some(number), _ => None },
            "new": matches!(looked, Looked::List { new: true, .. }),
            "issued": list.map(|list| &list.issued),
            "expires": list.map(|list| &list.expires),
            "stale": list.is_some_and(|list| list.stale),
            "updates": waiting.iter().map(|(name, from, offer)| serde_json::json!({
                "name": name,
                "from": from,
                "to": offer.version,
                "date": offer.date,
                "notes": offer.notes,
                "needs_release": !release.as_ref().is_some_and(|release| release.takes(offer)),
            })).collect::<Vec<_>>(),
        }),
        text,
    )
}

/// Before `recipe --system update`: look for the newest list when one of
/// `names` is a program it can name. What fails is said, and the list kept here
/// is used.
pub(crate) fn look_first(cli: &Cli, site: &Site<'_>, names: &[String], held: &Receipt) {
    let release = Release::of(site.root);
    let in_base = release
        .as_ref()
        .map(in_base_of_1_3)
        .unwrap_or_default();
    let listed = |name: &String| {
        held.own_program(name).is_some()
            || in_base.contains(name)
            || held.packages.contains_key(name)
                && release
                    .as_ref()
                    .is_some_and(|release| release.own(name).is_some())
    };
    if !names.iter().any(listed) {
        return;
    }
    let looked =
        roots(cli).and_then(|(roots, state_root)| program_updates::refresh(&state_root, &roots));
    if let Err(error) = looked {
        eprintln!("recipe: warning: {error:#}; going on with what is known here");
    }
}

/// The running system's own programs, when `release` is that of an other root
/// which does not say which are its own: one of 1.3, that has them in its base
/// and gets no update of them. Empty for any other root.
pub(crate) fn in_base_of_1_3(release: &Release) -> BTreeSet<String> {
    if release.own_programs().is_some() {
        return BTreeSet::new();
    }
    system::read_receipt(&booted_root())
        .map(|booted| {
            booted
                .packages
                .keys()
                .filter(|name| booted.own_program(name).is_some())
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// Why `offer`, a newer version of `name`, cannot go into the root of `release`
/// yet. `other`: that is the other root of an A/B system, by its name.
pub(crate) fn needs_release(
    name: &str,
    offer: &Offer,
    release: &Release,
    other: Option<&str>,
) -> String {
    let version = &offer.version;
    if let Some(other) = other
        && let Some(booted) = Release::of(&booted_root())
        && booted.takes(offer)
        && booted.own_programs().is_some()
    {
        let needs = if booted.serial == Some(offer.min_serial) {
            booted.title.as_str()
        } else {
            "a newer system release"
        };
        return format!(
            "{name} {version} needs {needs}, and the other root ({other}) has {}. Run recab copy, then this again.",
            release.version.as_deref().unwrap_or("an older one")
        );
    }
    format!(
        "{name} {version} needs a newer system release than {}. Update the system first (`{}`), then run this again.",
        release.title,
        if immutable() {
            "recab update"
        } else {
            "recupdate apply"
        }
    )
}

/// Start each of the system's own programs among `payloads` once, from where it
/// was unpacked, before anything is written into `root`, whose receipt is
/// `old`: Recipe reads that root's records, any other program answers
/// `--version`. Not while a release is applied: its programs run on that
/// release, which may not be the one that runs now.
pub(crate) fn try_programs(
    cli: &Cli,
    root: &Path,
    old: &Receipt,
    payloads: &[Payload],
) -> Result<()> {
    if matches!(cli.command, Commands::ApplyRelease { .. }) {
        return Ok(());
    }
    for payload in payloads {
        let package = &payload.package;
        let command = format!("usr/bin/{}", package.name);
        let Some(file) = payload.paths.get(&command) else {
            continue;
        };
        if old.own_program(&package.name).is_none() {
            continue;
        }
        if let Err(error) = starts(&package.name, &payload.root.join(file), root) {
            bail!(
                "{} {} does not start on this computer. Nothing was changed. ({error:#})",
                package.name,
                package.version
            );
        }
    }
    Ok(())
}

fn starts(name: &str, file: &Path, root: &Path) -> Result<()> {
    const LIMIT: Duration = Duration::from_secs(60);
    let said = tempfile::tempfile()?;
    let mut command = Command::new(file);
    if name == "recipe" {
        command
            .args(["--system", "--root"])
            .arg(root)
            .args(["installed", "--json"]);
    } else {
        command.arg("--version");
    }
    let mut child = command
        // A program with a window shows none.
        .env("QT_QPA_PLATFORM", "offscreen")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(said.try_clone()?)
        .spawn()
        .context("it cannot be started")?;
    let end = Instant::now() + LIMIT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= end {
            let _ = child.kill();
            let _ = child.wait();
            bail!("it did not answer within {} seconds", LIMIT.as_secs());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    if !status.success() {
        use std::io::{Read, Seek};
        let mut text = Vec::new();
        let mut said = said;
        said.rewind()?;
        said.take(4096).read_to_end(&mut text)?;
        let text = String::from_utf8_lossy(&text);
        bail!(
            "it ended with {status}: {}",
            text.trim().lines().next().unwrap_or("it said nothing")
        );
    }
    Ok(())
}

/// Where this user's memory of the notices is.
fn memory() -> Result<PathBuf> {
    Ok(dirs::state_dir()
        .context("cannot tell where this user's state is")?
        .join("recipe/notified.json"))
}

/// `recipe notify-user`: one desktop notice of the program updates that wait,
/// for the person who logs in. A version is told of once. It reads what the
/// last look kept and asks nobody.
pub(crate) fn notify_user(cli: &Cli) -> Result<()> {
    let (roots, _) = roots(cli)?;
    let Some(release) = release_of(cli.root.is_some(), &roots[0]) else {
        return Ok(());
    };
    let receipt = system::read_receipt(&roots[0])?;
    let waiting: BTreeMap<String, String> = release
        .waiting(&receipt)
        .into_iter()
        .filter(|(_, _, offer)| release.takes(offer))
        .map(|(name, _, offer)| (name.to_owned(), offer.version.clone()))
        .collect();
    let memory = memory()?;
    let told: BTreeMap<String, String> = std::fs::read(&memory)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let new: Vec<String> = waiting
        .iter()
        .filter(|(name, version)| told.get(*name) != Some(version))
        .map(|(name, version)| format!("{name} {version}"))
        .collect();
    if new.is_empty() {
        return Ok(());
    }
    send(
        if new.len() == 1 {
            "A program update is available"
        } else {
            "Program updates are available"
        },
        &format!("{}. Open the Recipe app to install.", new.join(", ")),
    )?;
    let folder = memory.parent().context("the memory has no folder")?;
    std::fs::create_dir_all(folder)?;
    std::fs::write(&memory, serde_json::to_vec(&waiting)?)
        .with_context(|| format!("writing {}", memory.display()))
}

/// Show a desktop notice, with `notify-send` or else `gdbus`.
fn send(title: &str, body: &str) -> Result<()> {
    let quoted = |text: &str| format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"));
    // At a login the desktop may not show notices yet: try again for a while.
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        let sent = Command::new("notify-send")
            .args(["-a", "recipe", "-i", "system-software-update", title, body])
            .output();
        let output = match sent {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Command::new("gdbus")
                .args([
                    "call",
                    "--session",
                    "--dest",
                    "org.freedesktop.Notifications",
                    "--object-path",
                    "/org/freedesktop/Notifications",
                    "--method",
                    "org.freedesktop.Notifications.Notify",
                    "recipe",
                    "0",
                    "system-software-update",
                    &quoted(title),
                    &quoted(body),
                    "[]",
                    "{}",
                    "-1",
                ])
                .output()
                .context("neither notify-send nor gdbus can show the notice")?,
            sent => sent.context("running notify-send")?,
        };
        if output.status.success() {
            return Ok(());
        }
        ensure!(
            Instant::now() < end,
            "the notice was not shown ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}
