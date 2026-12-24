//! The pause before a system change goes into an other root that lacks
//! changes of the running one, and no copy is made by itself: recab is set to
//! wait some days, both roots have changes of their own, or recab cannot
//! tell. Everything said comes from `recab status --json` (`relation`,
//! `changes`). A pause recab would call for without having looked at files
//! changed by hand is decided by `recab changes` instead. Recipe looks before
//! anything is locked, where it can ask, and again under the locks, after
//! `recab other-prepare`.
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{IsTerminal, Write};

use super::cli::Cli;

/// The most entries a list in the text shows.
const SHOWN: usize = 10;

/// What Recipe reads of one change in `recab status`.
#[derive(Deserialize)]
struct Change {
    root: String,
    kind: String,
    name: String,
    action: String,
    from: Option<String>,
    to: Option<String>,
    #[serde(default)]
    by_hand: bool,
    #[serde(default)]
    count: u64,
}

#[derive(Serialize)]
struct Facts {
    other_root: String,
    running_root: String,
    relation: String,
    by_hand_checked: bool,
    /// recab's change entries of the running root.
    missing: Vec<Value>,
    /// recab's change entries of the other root.
    only_other: Vec<Value>,
    copy: Option<&'static str>,
    combine: Option<&'static str>,
    go_on: &'static str,
}

/// The pause as the error that ends the command (exit 21).
pub(crate) struct Behind {
    facts: Facts,
    /// What differs, without the ways on.
    text: String,
    message: String,
    /// The person was shown the message and did not say yes.
    declined: bool,
}

impl Behind {
    /// The machine-readable record of this failure.
    pub(crate) fn json(&self) -> Value {
        serde_json::json!({
            "kind": "other_root_behind",
            "class": "other_root_behind",
            "code": super::recab_lock::REFUSED_EXIT,
            "message": self.message,
            "other_root_behind": self.facts,
        })
    }
}

impl std::fmt::Debug for Behind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl std::fmt::Display for Behind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.declined {
            f.write_str("Nothing was changed.")
        } else {
            f.write_str(&self.message)
        }
    }
}

impl std::error::Error for Behind {}

/// `change` as the text names it. `beside` is what the other side has of the
/// same program, `beside_root` that side's name.
fn entry(change: &Change, beside: Option<&Change>, beside_root: &str) -> String {
    let Change {
        root, name, action, ..
    } = change;
    let hand = if change.by_hand { " by hand" } else { "" };
    match change.kind.as_str() {
        "file" => format!("{name}, {action}{hand}"),
        "files" => format!("{} files in {name}, {action}{hand}", change.count),
        kind => {
            let name = if kind == "release" { "release" } else { name };
            if action == "removed" {
                return format!("{name}, removed in {root}");
            }
            let version = change.to.as_deref().unwrap_or_default();
            let held = match beside {
                Some(beside) if beside.action == "removed" => {
                    return format!("{name} {version} (removed in {beside_root})");
                }
                Some(beside) => beside.to.as_deref(),
                None => change.from.as_deref(),
            };
            match held {
                Some(held) if held != version => {
                    format!("{name} {version} ({beside_root} has {held})")
                }
                _ => format!("{name} {version}"),
            }
        }
    }
}

/// `a; b; and 3 more`.
fn shown(entries: &[String]) -> String {
    let mut text = entries[..entries.len().min(SHOWN)].join("; ");
    if entries.len() > SHOWN {
        text.push_str(&format!("; and {} more", entries.len() - SHOWN));
    }
    text
}

/// The pause `status` (`recab status --json`) calls for, if any.
fn pause(status: &Value) -> Option<Behind> {
    let booted = status["booted"].as_str()?;
    let other = status["other"].as_str()?;
    let relation = status["relation"].as_str()?;
    // While the booted root is not the default, or the other one is not
    // whole, recab's own rules answer.
    if status["booted_is_default"].as_bool() == Some(false) || !status["unfinished"].is_null() {
        return None;
    }
    let mut missing = Vec::new();
    let mut only_other = Vec::new();
    let (mut ours, mut theirs) = (Vec::new(), Vec::new());
    for value in status["changes"].as_array().into_iter().flatten() {
        let Ok(change) = Change::deserialize(value) else {
            continue;
        };
        if change.root == booted {
            missing.push(value.clone());
            ours.push(change);
        } else {
            only_other.push(value.clone());
            theirs.push(change);
        }
    }
    match relation {
        // Else `recab other-prepare` copies.
        "behind" if status["copy_when"]["mode"] == "days" => {}
        "both" => {}
        "unknown" if !ours.is_empty() => {}
        _ => return None,
    }
    let by_hand_checked = status["by_hand_checked"].as_bool() == Some(true);
    let release = |changes: &[Change]| changes.iter().any(|change| change.kind == "release");
    // `recab copy` refuses a root with changes of its own, or one it cannot
    // tell about; `recab combine` cannot put a release back.
    let copy = (relation == "behind").then_some("recab copy");
    let combine = (relation == "both" && !release(&theirs)).then_some("recab combine");

    let same = |a: &Change, b: &Change| a.kind == b.kind && a.name == b.name;
    let not_there: Vec<String> = ours
        .iter()
        .map(|change| {
            let beside = theirs.iter().find(|their| same(their, change));
            entry(change, beside, other)
        })
        .collect();
    let only_there: Vec<String> = theirs
        .iter()
        // Where the running root has another version, the line above says so.
        .filter(|their| {
            !ours
                .iter()
                .any(|own| own.action != "removed" && same(own, their))
        })
        .map(|change| entry(change, None, booted))
        .collect();

    let mut text = if relation == "both" {
        format!("Roots {booted} and {other} each have changes the other lacks.")
    } else {
        format!("Root {other} does not have everything the running root {booted} has.")
    };
    if !not_there.is_empty() {
        text.push_str(&format!("\n  Not in {other}: {}", shown(&not_there)));
    }
    if !only_there.is_empty() {
        text.push_str(&format!("\n  Only in {other}: {}", shown(&only_there)));
    }
    if !by_hand_checked {
        text.push_str(
            "\n  Files changed by hand were not checked; 'sudo recab changes' looks at them.",
        );
    }
    if relation == "unknown"
        && let Some(note) = status["relation_note"].as_str()
    {
        text.push_str(&format!("\n  {note}"));
    }
    text.push_str(&format!(
        "\nIf you change {other} now and start it, you will not have these there."
    ));

    let dropped = format!("sudo recab copy --discard-changes   (what only {other} has is lost)");
    let ways = match relation {
        "behind" => format!(
            "\n  Copy {booted} to {other} first:   sudo recab copy   ({other}'s old system is then gone)"
        ),
        "unknown" => format!(
            "\n  Look first:          sudo recab changes\n  Copy {booted} to {other} anyway:  {dropped}"
        ),
        _ if combine.is_some() => "\n  Bring both together: sudo recab combine".to_string(),
        _ if !release(&ours) => format!(
            "\n  Bring both together: start root {other} with 'sudo recab boot-other --older', then 'sudo recab combine' there"
        ),
        // A release of each: only one of them can stay.
        _ => format!("\n  Copy {booted} to {other} first:   {dropped}"),
    };
    let message = format!("{text}{ways}\n  Go on as it is:      {}", this_command());
    Some(Behind {
        facts: Facts {
            other_root: other.to_owned(),
            running_root: booted.to_owned(),
            relation: relation.to_owned(),
            by_hand_checked,
            missing,
            only_other,
            copy,
            combine,
            go_on: "--without-copy",
        },
        text,
        message,
        declined: false,
    })
}

/// The command that goes on: as it was given, without the flags only a front
/// end sends, so a person can type it.
fn this_command() -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./=:,+@".contains(c);
    let mut words = vec!["sudo".to_owned(), "recipe".to_owned()];
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        let arg = arg.to_string_lossy();
        match arg.as_ref() {
            "--without-copy" | "--machine-events" | "--stop-on-stdin-close" => {}
            "--json-output" => {
                args.next();
            }
            word if word.starts_with("--json-output=") => {}
            word if !word.is_empty() && word.chars().all(plain) => words.push(word.to_owned()),
            word => words.push(format!("'{}'", word.replace('\'', r"'\''"))),
        }
    }
    words.push("--without-copy".to_owned());
    words.join(" ")
}

/// One line of the person's answer. A stop ends the wait.
fn answer() -> Result<String> {
    let reader = std::thread::spawn(|| {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).map(|_| line)
    });
    while !reader.is_finished() {
        levitate_recipe::bin_support::check_stop()?;
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    Ok(reader
        .join()
        .map_err(|_| anyhow::anyhow!("cannot read the answer"))??)
}

/// Where `status` calls for a pause and files changed by hand were not looked
/// at: recab's status after `recab changes`. None otherwise, and when that
/// check fails. Called with recab's lock held.
pub(super) fn compare(status: &Value) -> Result<Option<Value>> {
    let Some(behind) = pause(status).filter(|behind| !behind.facts.by_hand_checked) else {
        return Ok(None);
    };
    eprintln!(
        "Comparing roots {} and {}, files changed by hand included...",
        behind.facts.running_root, behind.facts.other_root
    );
    match super::recab_lock::changes() {
        Ok(checked) => Ok(Some(checked)),
        // A stop is not a failed check.
        Err(_) => {
            levitate_recipe::bin_support::check_stop()?;
            Ok(None)
        }
    }
}

/// Before any question, so a person who answers does not hold up `recab copy`
/// or `recab combine` elsewhere (recab's lock is held for [`compare`] only):
/// whether the change was consented to. On a
/// terminal the person is asked; elsewhere the pause ends the command. False
/// when there is nothing to pause for, or recab's status cannot be read yet:
/// [`check`] looks again under the locks.
pub(super) fn ask(cli: &Cli) -> Result<bool> {
    if cli.command.without_copy() {
        return Ok(true);
    }
    let Ok(status) = super::system_route::recab_status() else {
        return Ok(false);
    };
    let Some(mut behind) = pause(&status) else {
        return Ok(false);
    };
    if !behind.facts.by_hand_checked {
        let checked = match super::recab_lock::recab_lock(true) {
            Ok(_) => compare(&status),
            // Who may not take the lock cannot check either.
            Err(_) => levitate_recipe::bin_support::check_stop().map(|()| None),
        };
        super::recab_lock::release();
        if let Some(checked) = checked? {
            match pause(&checked) {
                Some(found) => behind = found,
                None => return Ok(false),
            }
        }
    }
    let person = std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && !cli.json
        && !cli.machine_events
        && !cli.stop_on_stdin_close
        && cli.json_output.is_none();
    if !person {
        return Err(behind.into());
    }
    let mut out = std::io::stdout();
    write!(out, "{}\nGo on without the copy? [y/N] ", behind.message)?;
    out.flush()?;
    if matches!(answer()?.trim(), "y" | "Y" | "yes") {
        return Ok(true);
    }
    behind.declined = true;
    Err(behind.into())
}

/// Under the locks, before anything is written: a pause nobody consented to
/// ends the command without a question. Returns whether the roots differ in a
/// way the person has consented to; with `--without-copy` it is said here.
pub(super) fn check(cli: &Cli, status: &Value, consented: bool) -> Result<bool> {
    let Some(behind) = pause(status) else {
        return Ok(false);
    };
    if !consented {
        return Err(behind.into());
    }
    if cli.command.without_copy() {
        eprintln!("recipe: warning: {}", behind.text);
    }
    Ok(true)
}
