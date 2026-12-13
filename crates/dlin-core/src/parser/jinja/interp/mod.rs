//! Dependency extraction by abstract interpretation of the Jinja AST.
//!
//! The template is interpreted, not rendered: values that only dbt knows at
//! run time are unknown, with a reason. A `ref()` or `source()` whose
//! arguments are all known is a dependency. When an unknown value selects a
//! dependency (a `ref()` argument, a condition, a loop, a callee), its
//! reasons are recorded; an unknown value that is only rendered is not a
//! reason. Calls whose callee is unknown, unsupported constructs and
//! analysis limits are always recorded, since they may hide dependencies.

use std::collections::HashMap;
use std::hash::Hash;

use indexmap::IndexSet;

mod builtin_macros;
mod convert;
#[cfg(test)]
mod enabled_tests;
mod eval;
mod ir;
mod known;
pub(crate) mod library;
#[cfg(test)]
mod tests;
mod value;

#[allow(unused_imports)]
pub(crate) use eval::{Decision, DecisionOutcome};
pub(crate) use library::{MacroLibrary, PackageLibrary};
pub(crate) use value::{Causes, ConfigBool};

use crate::graph::dependency::{
    AnalysisLimit, DependencyReason, ExtractedDependencyReason, ExtractionSite,
};
use crate::parser::sql::{RefCall, SourceCall, SqlConfig, recovery};
use eval::{Interp, Signal};
use ir::SourceId;

/// The dependencies of one SQL file and why they may be incomplete.
#[derive(Debug, Default)]
pub(crate) struct DependencyExtraction {
    /// Deduplicated, in the order first called.
    pub(crate) refs: Vec<RefCall>,
    /// Where each of `refs` was first called, by index.
    pub(crate) ref_sites: Vec<ExtractionSite>,
    /// The `refs` called on every path of the first rendering, where
    /// `is_incremental()` is false as when dbt parses the project.
    pub(crate) unconditional_refs: Vec<RefCall>,
    /// Deduplicated, in the order first called.
    pub(crate) sources: Vec<SourceCall>,
    /// Where each of `sources` was first called, by index.
    pub(crate) source_sites: Vec<ExtractionSite>,
    pub(crate) config: SqlConfig,
    /// Sorted and deduplicated.
    pub(crate) reasons: Vec<ExtractedDependencyReason>,
    /// Whether the model is enabled, when its `config()` calls were
    /// evaluated for it.
    pub(crate) enabled: Option<SqlEnabled>,
    /// How each ref/source call was treated, checked by the tests.
    #[cfg_attr(not(test), expect(dead_code, reason = "only the tests read it"))]
    pub(crate) decisions: Vec<Decision>,
}

/// Whether a model is enabled, as the `enabled` it has before its SQL is
/// rendered and its `config()` calls tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SqlEnabled {
    Enabled,
    Disabled,
    /// Sorted and deduplicated.
    Unknown(Vec<ExtractedDependencyReason>),
}

/// Extract the dependencies of a SQL file.
pub(crate) fn extract_dependencies(
    sql: &str,
    library: &MacroLibrary,
    vars: &HashMap<String, serde_json::Value>,
) -> DependencyExtraction {
    extract(sql, library, vars, false, None)
}

/// The caller identifies a model whose outer output is SQL. With
/// `enabled`, the model's `enabled` before its SQL is rendered, the
/// `enabled` of its `config()` calls is evaluated as dbt Fusion does: a
/// call whose value is false stops rendering, so the calls after it are not
/// dependencies.
pub(crate) fn extract_model_dependencies(
    sql: &str,
    library: &MacroLibrary,
    vars: &HashMap<String, serde_json::Value>,
    enabled: Option<ConfigBool>,
) -> DependencyExtraction {
    extract(sql, library, vars, true, enabled)
}

fn extract(
    sql: &str,
    library: &MacroLibrary,
    vars: &HashMap<String, serde_json::Value>,
    sql_model: bool,
    enabled_base: Option<ConfigBool>,
) -> DependencyExtraction {
    let template = match convert::parse_template(sql, SourceId::Template) {
        Ok(template) => template,
        Err(failure) => {
            let mut extraction = recover(sql, failure.line);
            // The template cannot be rendered, so whether a `config()` call
            // disables the model is not known.
            extraction.enabled =
                enabled_base.map(|_| SqlEnabled::Unknown(extraction.reasons.clone()));
            return extraction;
        }
    };
    let mut interp = Interp::new(library, sql, vars);
    interp.sql_model = sql_model;
    interp.enabled_base = enabled_base;
    let mut ends: Option<Result<Option<value::PathEnabled>, Causes>> = None;
    // dbt renders `is_incremental()` as false while parsing; both branches
    // are followed so that incremental-only dependencies are kept.
    for incremental in [false, true] {
        interp.incremental = incremental;
        interp.record_config = !incremental;
        match interp.run_template(&template.body) {
            Err(Signal::Budget) => {
                let at = interp.budget_site.take().unwrap_or_else(|| {
                    interp
                        .current
                        .map(|span| interp.site(span))
                        .unwrap_or_default()
                });
                let reason = DependencyReason::AnalysisLimitReached {
                    limit: AnalysisLimit::WorkBudget,
                    at,
                };
                interp.rec.reasons.insert(reason.clone());
                ends.get_or_insert(Err(Causes::one(reason)));
                break;
            }
            Ok(survivors) if !incremental => ends = Some(Ok(survivors)),
            _ => {}
        }
    }
    let enabled = interp
        .enabled_base
        .is_some()
        .then(|| sql_enabled(ends, interp.rec.enabled_stops.take()));
    let mut rec = interp.rec;
    if rec.materialized_unknown {
        rec.config.materialized = None;
    }
    DependencyExtraction {
        refs: rec.refs.into_iter().collect(),
        ref_sites: rec.ref_sites,
        unconditional_refs: rec.unconditional_refs.into_iter().collect(),
        sources: rec.sources.into_iter().collect(),
        source_sites: rec.source_sites,
        config: rec.config,
        reasons: rec.reasons.into_iter().collect(),
        enabled,
        decisions: rec.decisions.into_iter().collect(),
    }
}

/// Whether a model is enabled, from the `enabled` of the paths that reach
/// the end of the first rendering and the conditions of those a `config()`
/// call stopped. The model is disabled when every path stopped or ended
/// with false, and enabled only when no path may have stopped and every one
/// ended with true.
fn sql_enabled(
    ends: Option<Result<Option<value::PathEnabled>, Causes>>,
    stops: Option<Causes>,
) -> SqlEnabled {
    let unknown = |causes: Causes| SqlEnabled::Unknown(causes.iter().cloned().collect());
    let survivors = match ends {
        Some(Ok(Some(survivors))) => survivors,
        Some(Ok(None)) if stops.is_some() => return SqlEnabled::Disabled,
        // Every path stopped without `config()`, as at an error.
        Some(Ok(None)) | None => return unknown(Causes::default()),
        Some(Err(causes)) => return unknown(causes),
    };
    let stopped = match (stops, survivors.may_stop) {
        (Some(a), Some(b)) => Some(a.union(&b)),
        (a, b) => a.or(b),
    };
    match (survivors.value, stopped) {
        (ConfigBool::Known(false), _) => SqlEnabled::Disabled,
        (ConfigBool::Known(true), None) => SqlEnabled::Enabled,
        (ConfigBool::Known(true), Some(causes)) => unknown(causes),
        (ConfigBool::Unknown(causes), stopped) => {
            unknown(stopped.map_or(causes.clone(), |stopped| causes.union(&stopped)))
        }
    }
}

/// Evaluate a value written in YAML, as dbt renders a config value: a
/// string that is a single `{{ expression }}` keeps the type of the
/// expression's value, and any other string with Jinja renders as a string.
/// Returns why the value is unknown otherwise.
pub(crate) fn evaluate_yaml_value(
    text: &str,
    library: &MacroLibrary,
    vars: &HashMap<String, serde_json::Value>,
) -> Result<minijinja::Value, Causes> {
    let failed = |line: Option<u32>| {
        Causes::one(DependencyReason::JinjaRenderFailed {
            at: ExtractionSite {
                line,
                ..ExtractionSite::default()
            },
        })
    };
    let trimmed = text.trim();
    let template = convert::parse_template(trimmed, SourceId::Template)
        .map_err(|failure| failed(failure.line))?;
    let single = trimmed.starts_with("{{")
        && trimmed.ends_with("}}")
        && matches!(template.body.as_slice(), [ir::Stmt::Emit(_)]);
    Interp::new(library, trimmed, vars)
        .evaluate_value(&template.body, single)
        .map_err(|causes| causes.unwrap_or_else(|| failed(None)))
}

/// A template that cannot be parsed: keep only calls whose arguments are
/// all literals.
fn recover(sql: &str, line: Option<u32>) -> DependencyExtraction {
    let (refs, sources) = recovery::literal_calls(sql);
    let refs = dedup_in_order(refs);
    let sources = dedup_in_order(sources);
    DependencyExtraction {
        ref_sites: vec![ExtractionSite::default(); refs.len()],
        source_sites: vec![ExtractionSite::default(); sources.len()],
        refs,
        sources,
        config: recovery::extract_config_regex(sql),
        reasons: vec![DependencyReason::JinjaRenderFailed {
            at: ExtractionSite {
                line,
                ..ExtractionSite::default()
            },
        }],
        unconditional_refs: Vec::new(),
        enabled: None,
        decisions: Vec::new(),
    }
}

/// Remove repeated items, keeping the first of each.
fn dedup_in_order<T: Eq + Hash>(items: Vec<T>) -> Vec<T> {
    items
        .into_iter()
        .collect::<IndexSet<T>>()
        .into_iter()
        .collect()
}
