//! What an install, update or remove did with each recipe it was given: the
//! `outcomes` of the result, the same for a person's own store and for a
//! system root, and how the command ends when one of them failed
//! (docs/recipe-format.md, section 8.6).
use anyhow::{Context, Result, anyhow};
use levitate_recipe::bin_support;

pub(super) struct Outcomes {
    /// `install`, `update`, `remove` or `replay`.
    operation: &'static str,
    /// One recipe was asked for, so its failure is the command's.
    single: bool,
    count: usize,
    list: Vec<serde_json::Value>,
    failed: Vec<(String, anyhow::Error)>,
    stopped: bool,
}

/// `installed`, `updated`, `carried over`, `removed`.
pub(super) fn past(operation: &str) -> &'static str {
    match operation {
        "install" => "installed",
        "update" => "updated",
        "replay" => "carried over",
        _ => "removed",
    }
}

impl Outcomes {
    pub(super) fn new(operation: &'static str, single: bool) -> Self {
        Outcomes {
            operation,
            single,
            count: 0,
            list: Vec::new(),
            failed: Vec::new(),
            stopped: false,
        }
    }

    pub(super) fn done(
        &mut self,
        recipe: &str,
        package: &str,
        changed: bool,
        version: Option<&str>,
    ) {
        self.list
            .push(serde_json::json!({"recipe": recipe, "name": package,
                "ok": true, "changed": changed, "version": version}));
    }

    /// A package its root's release no longer carries: it stays as it is.
    pub(super) fn not_in_release(&mut self, recipe: &str, package: &str, version: &str, why: &str) {
        self.list
            .push(serde_json::json!({"recipe": recipe, "name": package,
                "ok": true, "changed": false, "version": version,
                "not_in_release": true, "reason": why}));
    }

    /// `recipe` was not made, because of `error`; when a stop was asked, that
    /// is why.
    pub(super) fn failed(&mut self, recipe: &str, error: anyhow::Error) {
        let mut entry = serde_json::json!({"recipe": recipe, "name": recipe,
            "ok": false, "error": format!("{error:#}")});
        if bin_support::signal() != 0 {
            self.stopped = true;
            entry["stopped"] = true.into();
        }
        self.list.push(entry);
        self.failed.push((recipe.to_owned(), error));
    }

    /// `recipe` was not begun, because the run was stopped before it.
    pub(super) fn not_begun(&mut self, recipe: &str) {
        let why = format!(
            "{recipe} was not {}: the run was stopped before it",
            past(self.operation)
        );
        self.failed(recipe, anyhow!(why));
    }

    pub(super) fn all_ok(&self) -> bool {
        self.failed.is_empty()
    }

    pub(super) fn changed(&self) -> usize {
        self.list
            .iter()
            .filter(|entry| entry["changed"] == true)
            .count()
    }

    /// One line for each recipe that was not made, for a terminal.
    pub(super) fn failures(&self) -> Vec<String> {
        self.failed
            .iter()
            .map(|(recipe, error)| format!("{recipe} was not {}: {error:#}", past(self.operation)))
            .collect()
    }

    /// Add `outcomes`, and `stopped` when the run was, to `value`.
    pub(super) fn fill(&mut self, value: &mut serde_json::Value) {
        value["schema_version"] = levitate_recipe::catalog::SCHEMA_VERSION.into();
        value["operation"] = self.operation.into();
        self.count = self.list.len();
        value["outcomes"] = std::mem::take(&mut self.list).into();
        if self.stopped {
            value["stopped"] = true.into();
        }
    }

    /// How the command ends: the failure itself for the one recipe asked for,
    /// the count and the names for several. It is recab's refusal (exit 21)
    /// only when every failure is.
    pub(super) fn result(mut self) -> Result<()> {
        if self.failed.is_empty() {
            return Ok(());
        }
        if self.single {
            return Err(self.failed.remove(0).1);
        }
        let summary = format!(
            "{} of {} recipes were not {}: {}",
            self.failed.len(),
            self.count,
            past(self.operation),
            self.failed
                .iter()
                .map(|(recipe, _)| recipe.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        let mut refusals = self
            .failed
            .iter()
            .map(|(_, error)| super::recab_lock::refusal_of(error));
        match refusals.next().flatten() {
            Some(refusal) if refusals.all(|refusal| refusal.is_some()) => {
                Err(refusal).context(summary)
            }
            _ => Err(anyhow!(summary)),
        }
    }
}

/// Tell a front end how one recipe of a run of several ended.
pub(super) fn recipe_ended(recipe: &str, result: Result<(), &anyhow::Error>) {
    use std::io::Write;
    let event = match result {
        Ok(()) => serde_json::json!({"event": "done", "recipe": recipe}),
        Err(error) => serde_json::json!({"event": "failed", "recipe": recipe,
            "step": levitate_recipe::bin_support::failed_step(error),
            "reason": format!("{error:#}")}),
    };
    let _ = writeln!(std::io::stderr(), "{event}");
}

/// Tell a front end which step of `recipe` failed.
pub(super) fn failed_step(recipe: &str, step: &str, error: &anyhow::Error) {
    use std::io::Write;
    let _ = writeln!(
        std::io::stderr(),
        "{}",
        serde_json::json!({"event": "step", "recipe": recipe,
            "step": step, "status": "failed",
            "msg": format!("{error:#}")})
    );
}
