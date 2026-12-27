//! Accounts a system change needs in the root it is written into.
//!
//! The lines are `sysusers.d` lines: those of the change's own
//! `usr/lib/sysusers.d/*.conf` files (Fedora packages ship them), then those a
//! recipe declares (`target_finalize(root, #{ owners: "apply", accounts: [...] })`,
//! for Alpine packages, whose install scripts never run). They are made the way
//! the OS image builder makes them (`fedora-rpm-package-effects.rhai`, `sysusers`),
//! which is how systemd-sysusers makes them: `g` lines first, then `u` lines; an
//! account already there is kept; an id of `-` is the highest free system id
//! below 1000. A new account takes neither id 0, which is `root`'s, nor an id
//! another account of its kind has. A `u!` line is a `u` line whose account is fully locked, as
//! systemd-sysusers makes it (shadow expiry day 1; there is no `g!`). Other
//! line kinds are ignored, as the builder ignores them.
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// One account a change created.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Account {
    /// `user` or `group`.
    pub kind: String,
    pub name: String,
    pub id: u32,
    /// For a `member` record: the group `name` (a user) was added to; `id` is
    /// that group's id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

/// The four account files of a root, as text.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Files {
    pub passwd: String,
    pub group: String,
    pub shadow: String,
    pub gshadow: String,
}

/// The words of a sysusers.d line; '…' and "…" quote one word.
pub fn words(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut open = false;
    for c in line.chars() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else {
                word.push(c);
            }
        } else if c == '"' || c == '\'' {
            quote = Some(c);
            open = true;
        } else if c == ' ' || c == '\t' {
            if open || !word.is_empty() {
                out.push(std::mem::take(&mut word));
                open = false;
            }
        } else {
            word.push(c);
            open = true;
        }
    }
    if open || !word.is_empty() {
        out.push(word);
    }
    out
}

/// The kind of a sysusers.d line, its first word: `u!` (a fully locked user)
/// is a `u` line.
fn kind(word: &str) -> &str {
    if word == "u!" { "u" } else { word }
}

/// Check a declared account line: a `u`, `u!` or `g` line with a name.
pub fn check_declared(line: &str) -> Result<()> {
    let w = words(line.trim());
    ensure!(
        (w.len() >= 2 && matches!(kind(&w[0]), "u" | "g")) || (w.len() == 3 && w[0] == "m"),
        "account declaration {line:?} is not a sysusers.d `u`, `u!`, `g` or `m` line \
         (for example \"g polkitd -\", \"u polkitd - 'polkit' /var/lib/polkit /sbin/nologin\" \
         or \"m sddm video\")"
    );
    valid_name(&w[1])?;
    if w[0] == "m" {
        valid_name(&w[2])?;
    }
    Ok(())
}

fn valid_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 32
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            && !name.starts_with('-'),
        "invalid account name {name:?}"
    );
    Ok(())
}

/// The ids in a passwd or group file, by name.
pub fn ids(text: &str) -> BTreeMap<String, u32> {
    let mut map = BTreeMap::new();
    for line in text.split('\n') {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() >= 3
            && let Ok(id) = fields[2].parse()
        {
            map.insert(fields[0].to_owned(), id);
        }
    }
    map
}

fn parse_id(text: &str, line: &str) -> Result<u32> {
    text.parse()
        .with_context(|| format!("sysusers.d line {line:?}: {text:?} is not a numeric id"))
}

/// The highest system id that is not in `used` and that no line `declared`.
fn free(used: &BTreeMap<String, u32>, declared: &BTreeSet<u32>) -> Result<u32> {
    let mut id: u32 = 999;
    while declared.contains(&id) || used.values().any(|v| *v == id) {
        id = id
            .checked_sub(1)
            .context("no free system id is left below 1000")?;
    }
    Ok(id)
}

/// A new account takes neither id 0, which is `root`'s, nor the id another
/// account of its kind has in `have`.
fn check_new_id(have: &BTreeMap<String, u32>, name: &str, id: u32, line: &str) -> Result<()> {
    ensure!(
        id != 0 || name == "root",
        "sysusers.d line {line:?}: id 0 is root's; no new account takes it"
    );
    // A name with ':' is no account: it stands for an id to avoid.
    let other = have
        .iter()
        .find(|(other, have)| **have == id && !other.contains(':'));
    if let Some((other, _)) = other {
        bail!("sysusers.d line {line:?}: {other} has the id {id} already");
    }
    Ok(())
}

/// A shadow line; a `locked` account expired on day 1, as systemd-sysusers
/// writes a `u!` account, so no login works whatever the password.
fn shadow_line(name: &str, password: &str, locked: bool) -> String {
    let expire = if locked { "1" } else { "" };
    format!("{name}:{password}:20000:0:99999:7::{expire}:\n")
}

/// Make the accounts `lines` (each with the index of the package it came
/// from) name in `files`. Returns the new files and, per package index, the
/// accounts it created.
pub fn create(
    files: Files,
    lines: &[(usize, String)],
) -> Result<(Files, BTreeMap<usize, Vec<Account>>)> {
    create_avoiding(files, lines, &BTreeSet::new())
}

/// [`create`], where an id `-` takes none of the ids in `avoid` either (ids
/// another set of account files uses, when the accounts go into both).
pub fn create_avoiding(
    mut files: Files,
    lines: &[(usize, String)],
    avoid: &BTreeSet<u32>,
) -> Result<(Files, BTreeMap<usize, Vec<Account>>)> {
    // `m USER GROUP` creates a user or group it names that nothing else
    // creates (as systemd-sysusers does), with `u USER -` / `g GROUP -`.
    let members: Vec<(usize, String, String)> = lines
        .iter()
        .filter_map(|(owner, line)| {
            let w = words(line.trim());
            (w.len() >= 3 && w[0] == "m").then(|| (*owner, w[1].clone(), w[2].clone()))
        })
        .collect();
    let mut lines = lines.to_vec();
    {
        let declared = |kinds: &[&str], name: &str| {
            lines.iter().any(|(_, l)| {
                let w = words(l.trim());
                w.len() >= 2 && kinds.contains(&kind(&w[0])) && w[1] == name
            })
        };
        let (users, groups) = (ids(&files.passwd), ids(&files.group));
        let mut extra = Vec::new();
        for (owner, user, group) in &members {
            if !groups.contains_key(group) && !declared(&["g", "u"], group) {
                extra.push((*owner, format!("g {group} -")));
            }
            if !users.contains_key(user) && !declared(&["u"], user) {
                extra.push((*owner, format!("u {user} -")));
            }
        }
        extra.dedup();
        lines.extend(extra);
    }
    let lines = &lines;
    for text in [
        &mut files.passwd,
        &mut files.group,
        &mut files.shadow,
        &mut files.gshadow,
    ] {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
    }
    let mut users = ids(&files.passwd);
    let mut groups = ids(&files.group);
    // The ids the lines give new accounts: an id `-` leaves them free.
    let declared: BTreeSet<u32> = lines
        .iter()
        .filter_map(|(_, line)| {
            let w = words(line.trim());
            let have = match kind(w.first()?) {
                "g" => &groups,
                "u" => &users,
                _ => return None,
            };
            if have.contains_key(w.get(1)?) {
                return None;
            }
            w.get(2)?.split(':').next()?.parse().ok()
        })
        .collect();
    // Ids to avoid count as taken, under names no account can have.
    for id in avoid {
        users.insert(format!(":avoid:{id}"), *id);
        groups.insert(format!(":avoid:{id}"), *id);
    }
    let mut created: BTreeMap<usize, Vec<Account>> = BTreeMap::new();
    for pass in ["g", "u"] {
        for (owner, line) in lines {
            let w = words(line.trim());
            if w.len() < 2 || kind(&w[0]) != pass {
                continue;
            }
            let name = &w[1];
            valid_name(name).with_context(|| format!("sysusers.d line {line:?}"))?;
            let id = w.get(2).map_or("-", String::as_str);
            if pass == "g" {
                if groups.contains_key(name) {
                    continue;
                }
                let gid = if id == "-" {
                    free(&groups, &declared)?
                } else {
                    let gid = parse_id(id, line)?;
                    check_new_id(&groups, name, gid, line)?;
                    gid
                };
                groups.insert(name.clone(), gid);
                files.group += &format!("{name}:x:{gid}:\n");
                files.gshadow += &format!("{name}:!::\n");
                created.entry(*owner).or_default().push(Account {
                    kind: "group".into(),
                    name: name.clone(),
                    id: gid,
                    group: None,
                });
                continue;
            }
            if users.contains_key(name) {
                continue;
            }
            let (uid, gid);
            if let Some((u, g)) = id.split_once(':') {
                uid = parse_id(u, line)?;
                check_new_id(&users, name, uid, line)?;
                gid = match groups.get(g) {
                    Some(gid) => *gid,
                    None => parse_id(g, line)?,
                };
            } else {
                uid = if id == "-" {
                    // Every user id and every group id is taken.
                    let mut used: BTreeMap<String, u32> =
                        users.iter().map(|(k, v)| (format!("u:{k}"), *v)).collect();
                    used.extend(groups.iter().map(|(k, v)| (format!("g:{k}"), *v)));
                    free(&used, &declared)?
                } else {
                    let uid = parse_id(id, line)?;
                    check_new_id(&users, name, uid, line)?;
                    uid
                };
                if let Some(g) = groups.get(name) {
                    gid = *g;
                } else {
                    gid = if groups.values().any(|v| *v == uid) {
                        free(&groups, &declared)?
                    } else {
                        uid
                    };
                    groups.insert(name.clone(), gid);
                    files.group += &format!("{name}:x:{gid}:\n");
                    files.gshadow += &format!("{name}:!::\n");
                    created.entry(*owner).or_default().push(Account {
                        kind: "group".into(),
                        name: name.clone(),
                        id: gid,
                        group: None,
                    });
                }
            }
            let field = |i: usize, default: &str| -> String {
                match w.get(i) {
                    Some(v) if v != "-" => v.clone(),
                    _ => default.to_owned(),
                }
            };
            let gecos = field(3, "");
            let home = field(4, "/");
            let shell = field(5, "/usr/sbin/nologin");
            for value in [&gecos, &home, &shell] {
                if value.contains([':', '\n']) {
                    bail!("sysusers.d line {line:?} has a field with ':' or a newline");
                }
            }
            users.insert(name.clone(), uid);
            files.passwd += &format!("{name}:x:{uid}:{gid}:{gecos}:{home}:{shell}\n");
            files.shadow += &shadow_line(name, "!*", w[0] == "u!");
            created.entry(*owner).or_default().push(Account {
                kind: "user".into(),
                name: name.clone(),
                id: uid,
                group: None,
            });
        }
    }
    for (owner, user, group) in &members {
        valid_name(user)?;
        valid_name(group)?;
        let gid = *groups
            .get(group)
            .with_context(|| format!("m {user} {group}: group {group} does not exist"))?;
        let added = add_member(&mut files.group, group, user, 3)?;
        add_member(&mut files.gshadow, group, user, 3)?;
        if added {
            created.entry(*owner).or_default().push(Account {
                kind: "member".into(),
                name: user.clone(),
                id: gid,
                group: Some(group.clone()),
            });
        }
    }
    Ok((files, created))
}

/// Add `user` to the member list (field `field`, 0-based) of `group`'s line in
/// a group or gshadow file. False when it is already a member or the file has
/// no line for the group (gshadow may lack it).
fn add_member(text: &mut String, group: &str, user: &str, field: usize) -> Result<bool> {
    let mut added = false;
    let mut out = String::with_capacity(text.len() + user.len() + 1);
    for line in text.split_inclusive('\n') {
        let body = line.strip_suffix('\n').unwrap_or(line);
        let mut fields: Vec<String> = body.split(':').map(str::to_owned).collect();
        if !added && fields.first().is_some_and(|f| f == group) && fields.len() >= field {
            fields.resize(fields.len().max(field + 1), String::new());
            let members = &mut fields[field];
            if members.split(',').any(|m| m == user) {
                out.push_str(line);
                continue;
            }
            if !members.is_empty() {
                members.push(',');
            }
            members.push_str(user);
            added = true;
            out.push_str(&fields.join(":"));
            out.push('\n');
        } else {
            out.push_str(line);
        }
    }
    *text = out;
    Ok(added)
}
