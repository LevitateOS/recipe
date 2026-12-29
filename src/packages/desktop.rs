//! What a desktop needs of a profile, beyond links to the package's files.
//!
//! A desktop finds a profile's `share` through `XDG_DATA_DIRS`
//! (`data/profile.sh`, `data/environment.conf`). Three things a link alone
//! does not give it are made here:
//!
//! - **Full paths in menu entries and D-Bus services.** They name their
//!   command as `Exec=prog`, which works only for a caller whose `PATH` has
//!   the profile. A program may start others with a `PATH` of its own (one
//!   that opens the browser, which then opens a link in it), and D-Bus starts
//!   before the login profile is read. The profile holds a copy of such an
//!   entry with the command's full path; the package keeps what it shipped.
//!   A menu entry that starts an AI agent also sets `RECAGENT_WINDOW=1`, so
//!   that recagent asks in a window.
//! - **The databases** programs look file types and settings up in. Each is
//!   of a whole folder, so it is the generation's, made new with each one,
//!   and never one that a package shipped.
//! - **What is not connected**: files that work only at a system path. The
//!   person is told, because nothing else would say why they do nothing.

use anyhow::{Context, Result};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const APPLICATIONS: &str = "share/applications/";
const SERVICES: &str = "share/dbus-1/services/";
const MIME: &str = "share/mime/";
const MIME_SOURCES: &str = "share/mime/packages/";
const SCHEMAS: &str = "share/glib-2.0/schemas/";
const MIMEINFO: &str = "share/applications/mimeinfo.cache";
const COMPILED_SCHEMAS: &str = "share/glib-2.0/schemas/gschemas.compiled";
/// An entry is a few kilobytes; a larger file is linked as it is.
const MAX_ENTRY: u64 = 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A menu entry: `Exec` and `TryExec`, in every group.
    Menu,
    /// A D-Bus session service: `Exec`.
    Service,
}

fn kind(file: &str) -> Option<Kind> {
    if file.starts_with(APPLICATIONS) && file.ends_with(".desktop") {
        Some(Kind::Menu)
    } else if file.starts_with(SERVICES) && file.ends_with(".service") {
        Some(Kind::Service)
    } else {
        None
    }
}

/// Whether `file` is a database of a whole folder. The profile has its own
/// (or none), so two packages that ship one do not conflict over it.
pub(super) fn database(file: &str) -> bool {
    file == MIMEINFO
        || file == COMPILED_SCHEMAS
        || (file.starts_with(MIME) && !file.starts_with(MIME_SOURCES))
        || (file.starts_with("share/icons/") && file.ends_with("/icon-theme.cache"))
}

/// The commands an entry may mean: those of its own package, and those of
/// every package in the profile.
pub(super) struct Commands<'a> {
    pub bin: &'a Path,
    pub own: &'a BTreeSet<&'a str>,
    pub all: &'a BTreeSet<&'a str>,
    /// The commands of the profile that are AI agents.
    pub agents: &'a BTreeSet<String>,
}

impl Commands<'_> {
    /// The full path of the command `word` names. A bare name is the
    /// package's own command, else another package's. A path in a system
    /// folder (`/usr/bin/prog`, where upstream's own package puts it) is the
    /// package's own command of that name.
    fn resolve(&self, word: &str) -> Option<PathBuf> {
        let name = match word.rsplit_once('/') {
            None if self.own.contains(word) || self.all.contains(word) => word,
            Some((folder, name))
                if self.own.contains(name)
                    && super::SYSTEM_BIN
                        .iter()
                        .any(|system| folder.strip_prefix('/') == Some(system)) =>
            {
                name
            }
            _ => return None,
        };
        Some(self.bin.join(name))
    }
}

/// The text the profile shows for `file` of the package in `package`, or None
/// when it is linked as it is: not an entry, or one that names no command of
/// the profile.
pub(super) fn entry(package: &Path, file: &str, commands: &Commands) -> Result<Option<String>> {
    let Some(kind) = kind(file) else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    fs::File::open(package.join(file))
        .with_context(|| format!("cannot read {file}"))?
        .take(MAX_ENTRY + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_ENTRY {
        return Ok(None);
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok(None);
    };
    Ok(with_full_paths(&text, kind, commands))
}

fn with_full_paths(text: &str, kind: Kind, commands: &Commands) -> Option<String> {
    let mut changed = false;
    let mut out = String::with_capacity(text.len() + 256);
    for line in text.split_inclusive('\n') {
        let new = line.split_once('=').and_then(|(key, value)| {
            let new = match key.trim_end() {
                "Exec" => command_line(value, kind, commands)?,
                // One path, never quoted.
                "TryExec" if kind == Kind::Menu => {
                    let word = value.trim();
                    let path = commands.resolve(word)?;
                    value.replacen(word, &path.to_str()?.replace('\\', "\\\\"), 1)
                }
                _ => return None,
            };
            Some(format!("{key}={new}"))
        });
        changed |= new.is_some();
        out.push_str(new.as_deref().unwrap_or(line));
    }
    changed.then_some(out)
}

/// `value` with its command's full path. The command is the first word, or
/// after `env` the first that is not `NAME=VALUE`.
fn command_line(value: &str, kind: Kind, commands: &Commands) -> Option<String> {
    let mut words = words(value).into_iter();
    let (mut range, mut word) = words.next()?;
    let mut env = None;
    if matches!(word, "env" | "/usr/bin/env" | "/bin/env") {
        env = Some(range.end);
        (range, word) = words.find(|(_, word)| !word.contains('='))?;
    }
    let path = commands.resolve(word)?;
    let agent = kind == Kind::Menu && commands.agents.contains(path.file_name()?.to_str()?);
    let path = quoted(path.to_str()?, kind)?;
    let mut before = value[..range.start].to_owned();
    if agent {
        match env {
            Some(end) => before.insert_str(end, " RECAGENT_WINDOW=1"),
            None => before.push_str("env RECAGENT_WINDOW=1 "),
        }
    }
    Some(format!("{before}{path}{}", &value[range.end..]))
}

/// The words of a command line, each with its place. A word in double quotes
/// is given without them; what is escaped in it stays so, and then names no
/// command here.
fn words(value: &str) -> Vec<(std::ops::Range<usize>, &str)> {
    let mut found = Vec::new();
    let mut start = None;
    let mut quoted = false;
    let mut escaped = false;
    for (at, c) in value.char_indices().chain([(value.len(), ' ')]) {
        let end = at == value.len();
        if c.is_ascii_whitespace() && (!quoted || end) {
            if let Some(start) = start.take() {
                let word = &value[start..at];
                let inner = word.strip_prefix('"').and_then(|w| w.strip_suffix('"'));
                found.push((start..at, inner.unwrap_or(word)));
            }
            continue;
        }
        start.get_or_insert(at);
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == '"' {
            quoted = !quoted;
        }
    }
    found
}

/// `path` as one word of a command line.
fn quoted(path: &str, kind: Kind) -> Option<String> {
    if path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"/._+-:@,".contains(&b))
    {
        return Some(path.to_owned());
    }
    let special = |c: char| matches!(c, '"' | '`' | '$' | '\\');
    if kind == Kind::Service {
        // The two D-Bus daemons read an escape in a service file differently.
        return (!path.contains(special)).then(|| format!("\"{path}\""));
    }
    let mut out = String::from("\"");
    for c in path.chars() {
        match c {
            // Escaped for the quotes, and that backslash for the file.
            '\\' => out.push_str("\\\\\\\\"),
            c if special(c) => {
                out.push_str("\\\\");
                out.push(c);
            }
            '%' => out.push_str("%%"),
            c => out.push(c),
        }
    }
    out.push('"');
    Some(out)
}

/// Give the entries of a package output for a root's own profile, which
/// `bin` is the command folder of, their full paths. The output is Recipe's
/// copy, taken into the root next.
pub fn full_paths_in_output(output: &Path, bin: &Path, agents: &[String]) -> Result<()> {
    let names: Vec<String> = match fs::read_dir(output.join("bin")) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .collect(),
        Err(_) => return Ok(()),
    };
    let own: BTreeSet<&str> = names.iter().map(String::as_str).collect();
    let agents: BTreeSet<String> = agents.iter().cloned().collect();
    let commands = Commands {
        bin,
        own: &own,
        all: &own,
        agents: &agents,
    };
    for folder in [APPLICATIONS, SERVICES] {
        for found in walkdir::WalkDir::new(output.join(folder))
            .follow_links(false)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|found| found.file_type().is_file())
        {
            let Some(file) = found.path().strip_prefix(output)?.to_str() else {
                continue;
            };
            let Some(text) = entry(output, file, &commands)? else {
                continue;
            };
            // A new file in its place: other names of the old one keep theirs.
            let parent = found.path().parent().context("an entry has no folder")?;
            let mut new = tempfile::NamedTempFile::new_in(parent)
                .with_context(|| format!("cannot write the full path into {file}"))?;
            new.write_all(text.as_bytes())?;
            new.as_file()
                .set_permissions(found.metadata()?.permissions())?;
            new.persist(found.path())?;
        }
    }
    Ok(())
}

/// Write `text` as the file `path` of a generation.
pub(super) fn write(path: &Path, text: &str) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

/// Make the databases of the generation in `profile`, whose packages show
/// `files`. One that cannot be made is named and stops nothing: the program
/// itself works without it.
pub(super) fn databases(profile: &Path, files: &BTreeSet<&str>) -> Result<()> {
    let menu: Vec<&str> = files
        .iter()
        .copied()
        .filter(|file| kind(file) == Some(Kind::Menu))
        .collect();
    let has = |folder: &str, end: &str| {
        files
            .iter()
            .any(|file| file.starts_with(folder) && file.ends_with(end))
    };
    // An icon cache that a package shipped lists that package's icons only,
    // and hides those of the others.
    for file in files
        .iter()
        .filter(|file| file.ends_with("/icon-theme.cache"))
    {
        drop_shipped(&profile.join(file))?;
    }
    if !menu.is_empty() {
        let types = file_types(profile, &menu);
        drop_shipped(&profile.join(MIMEINFO))?;
        if !types.is_empty() {
            write(&profile.join(MIMEINFO), &types)?;
        }
    }
    if has(MIME_SOURCES, ".xml") {
        run("update-mime-database", &profile.join(MIME), "file types")?;
    }
    if has(SCHEMAS, ".gschema.xml") {
        run("glib-compile-schemas", &profile.join(SCHEMAS), "settings")?;
    }
    Ok(())
}

fn drop_shipped(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// `mimeinfo.cache` as `update-desktop-database` writes it: which entries
/// open a file type or a kind of link. GLib programs (Firefox) read nothing
/// else to find them.
fn file_types(profile: &Path, menu: &[&str]) -> String {
    let mut types: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for file in menu {
        let Ok(text) = fs::read_to_string(profile.join(file)) else {
            continue;
        };
        // An entry in a folder is named with that folder.
        let id = file[APPLICATIONS.len()..].replace('/', "-");
        let mut group = false;
        let mut found = "";
        let mut hidden = false;
        for line in text.lines().map(str::trim) {
            if line.starts_with('[') {
                group = line == "[Desktop Entry]";
            } else if group && let Some((key, value)) = line.split_once('=') {
                match key.trim_end() {
                    "MimeType" => found = value,
                    "Hidden" => hidden = value.trim() == "true",
                    _ => {}
                }
            }
        }
        if hidden {
            continue;
        }
        for kind in found.split(';').map(str::trim) {
            if kind.contains('/') && !kind.contains('=') {
                let entries = types.entry(kind.to_owned()).or_default();
                if !entries.contains(&id) {
                    entries.push(id.clone());
                }
            }
        }
    }
    if types.is_empty() {
        return String::new();
    }
    let mut out = String::from("[MIME Cache]\n");
    for (kind, entries) in types {
        out.push_str(&format!("{kind}={};\n", entries.join(";")));
    }
    out
}

/// This computer's own `tool`, never one that a package brought.
fn tool(name: &str) -> Option<PathBuf> {
    super::SYSTEM_BIN
        .iter()
        .map(|folder| Path::new("/").join(folder).join(name))
        .find(|path| path.is_file())
}

fn run(name: &str, folder: &Path, what: &str) -> Result<()> {
    let Some(tool) = tool(name) else {
        crate::diagnostics::diag!(
            "recipe: note: the {what} of the installed programs are not known to the desktop: this computer has no {name}"
        );
        return Ok(());
    };
    let output = Command::new(&tool)
        .arg(folder)
        // Recipe makes the generation durable itself, below.
        .env("PKGSYSTEM_ENABLE_FSYNC", "0")
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("cannot run {}", tool.display()))?;
    if !output.status.success() {
        crate::diagnostics::diag!(
            "recipe: note: {name} failed, so the desktop may not know the {what} of the installed programs: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let written: Vec<PathBuf> = walkdir::WalkDir::new(folder)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .map(walkdir::DirEntry::into_path)
        .collect();
    let written: Vec<_> = written.iter().map(|path| (path.as_path(), None)).collect();
    crate::fsx::sync_files(&written)
}

/// Tell a running KDE desktop of a change to `files` of `profile`. The other
/// desktops, and KDE itself when Recipe runs outside its session, look at the
/// folders when a menu is opened next.
pub(super) fn tell_desktop<'a>(profile: &Path, mut files: impl Iterator<Item = &'a str>) {
    let lists = |name: &str, item: &Path, separator: char| {
        std::env::var(name).is_ok_and(|value| value.split(separator).any(|v| Path::new(v) == item))
    };
    if !files.any(|file| {
        [APPLICATIONS, MIME, "share/icons/"]
            .iter()
            .any(|f| file.starts_with(f))
    }) || !lists("XDG_CURRENT_DESKTOP", Path::new("KDE"), ':')
        || !lists("XDG_DATA_DIRS", &profile.join("share"), ':')
    {
        return;
    }
    if let Some(tool) = tool("kbuildsycoca6") {
        // Its output is notes about other programs' entries.
        let _ = Command::new(tool)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// A file of a package that does nothing where Recipe puts it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NotConnected {
    pub package: String,
    pub path: String,
    pub why: &'static str,
}

impl NotConnected {
    pub fn notice(&self) -> String {
        format!(
            "{} brings {}, which has no effect here: {}. The rest of the program works. To the recipe's author: leave the file out, or make it a system recipe.",
            self.package, self.path, self.why
        )
    }

    pub fn event(&self) -> serde_json::Value {
        serde_json::json!({"event": "not_connected", "package": self.package,
            "path": self.path, "why": self.why})
    }
}

/// Folders of a package that only work at a system path, with the reason.
const SYSTEM_ONLY: [(&str, &str); 13] = [
    ("share/autostart/", AUTOSTART),
    ("share/xdg/autostart/", AUTOSTART),
    ("lib/systemd/", UNITS),
    ("share/systemd/", UNITS),
    ("etc/init.d/", "OpenRC reads its services from the system /etc/init.d only"),
    ("share/dbus-1/system-services/", SYSTEM_BUS),
    ("share/dbus-1/system.d/", SYSTEM_BUS),
    (
        "share/polkit-1/",
        "polkit reads its rules from the system only",
    ),
    ("lib/udev/", "udev reads its rules from the system only"),
    (
        "lib/tmpfiles.d/",
        "systemd-tmpfiles reads the system's folders only",
    ),
    (
        "lib/sysusers.d/",
        "systemd-sysusers reads the system's folders only",
    ),
    (
        "share/xsessions/",
        "the login screen lists the system's sessions only",
    ),
    (
        "share/wayland-sessions/",
        "the login screen lists the system's sessions only",
    ),
];
const AUTOSTART: &str =
    "a desktop starts programs from /etc/xdg/autostart and ~/.config/autostart only";
const UNITS: &str = "systemd reads its units from the system and ~/.config/systemd only";
const SYSTEM_BUS: &str = "the system bus reads the system's folders only";

/// What of `package`'s `files` is not connected, one per folder.
pub(super) fn not_connected<'a>(
    package: &str,
    files: impl Iterator<Item = &'a str>,
) -> Vec<NotConnected> {
    let mut told = BTreeSet::new();
    files
        .filter_map(|file| {
            let (folder, why) = SYSTEM_ONLY.iter().find(|(f, _)| file.starts_with(f))?;
            told.insert(*folder).then(|| NotConnected {
                package: package.to_owned(),
                path: file.to_owned(),
                why,
            })
        })
        .collect()
}
