//! Versioned records: one reader for every record Recipe keeps with a schema
//! number (the system receipt, the user store receipt, the A/B record, the
//! apply-release record).
//!
//! The rules (REQUIREMENTS.md, "Record schemas"):
//!
//! - A record older than the current schema, down to the oldest supported one,
//!   is migrated on read, one step at a time, by pure JSON functions; the
//!   result is then read strictly.
//! - A release that carries the model of the next schema reads it too (the
//!   two-release rule): `newest` is then `current + 1`. Such a release writes a
//!   record back in the schema it found it in, never a newer one.
//! - A record newer than `newest` is refused with the facts and the way
//!   forward; a read never rewrites anything.
use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde_json::Value;

/// One migration step: the record of schema N (the number) as JSON, to the
/// record of schema N+1.
pub type Migration = (u32, fn(Value) -> Result<Value>);

/// What a reader knows about one kind of record.
pub struct Kind<'a> {
    /// What the record is, for messages ("system receipt").
    pub what: &'a str,
    /// The field that holds the number (`schema_version`, or `schema`).
    pub field: &'a str,
    /// The schema this release writes into a new record.
    pub current: u32,
    /// The newest schema this release reads (`current`, or `current + 1`
    /// when it carries the next schema's model).
    pub newest: u32,
    /// The oldest schema this release still migrates.
    pub oldest: u32,
    /// Steps from N to N+1, for every N from `oldest` up to `current - 1`.
    pub migrations: &'a [Migration],
    /// What to do when the record is newer than `newest`.
    pub newer: &'a str,
    /// What to do when the record is older than `oldest`.
    pub older: &'a str,
}

/// A record and the schema it was found in (to write it back in that schema).
pub struct Read<T> {
    pub value: T,
    pub found: u32,
}

/// The schema number of `value`, as `kind` names its field.
pub fn number(value: &Value, kind: &Kind) -> Result<u32> {
    value
        .get(kind.field)
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .with_context(|| format!("the {} has no {} number", kind.what, kind.field))
}

/// Read `text` as a record of `kind`: migrate an older one, read one this
/// release knows, refuse a newer one. The value read keeps the number it was
/// found with in its own field; a migrated record carries `current`.
pub fn read<T: DeserializeOwned>(text: &str, kind: &Kind) -> Result<Read<T>> {
    let mut value: Value =
        serde_json::from_str(text).with_context(|| format!("the {} is not JSON", kind.what))?;
    let found = number(&value, kind)?;
    if found > kind.newest {
        anyhow::bail!(
            "This {} is schema {found}, written by a newer Recipe; this Recipe reads up to {}. {}",
            kind.what,
            kind.newest,
            kind.newer
        );
    }
    if found < kind.oldest {
        anyhow::bail!(
            "This {} is schema {found}, written by a Recipe older than any this one still reads (it reads {} to {}). {}",
            kind.what,
            kind.oldest,
            kind.newest,
            kind.older
        );
    }
    let mut at = found;
    while at < kind.current {
        let (_, step) = kind
            .migrations
            .iter()
            .find(|(from, _)| *from == at)
            .with_context(|| {
                format!(
                    "this Recipe has no migration of the {} from schema {at}",
                    kind.what
                )
            })?;
        value =
            step(value).with_context(|| format!("migrating the {} from schema {at}", kind.what))?;
        at += 1;
        if let Some(map) = value.as_object_mut() {
            map.insert(kind.field.into(), Value::from(at));
        }
    }
    let parsed = serde_json::from_value(value)
        .with_context(|| format!("the {} (schema {at}) is not usable", kind.what))?;
    Ok(Read {
        value: parsed,
        found,
    })
}
