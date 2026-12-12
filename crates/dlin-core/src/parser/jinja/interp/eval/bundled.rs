//! Whether the audited effect of a `dbt` macro in the catalog holds in the
//! project.
//!
//! The audit of the bundled implementations covers what they do themselves.
//! The calls a reviewed implementation makes resolve in the project, so the
//! effect holds only when each of them reaches what was reviewed. Since the
//! adapter is unknown, every implementation of the macro is checked, not
//! only one that the analysis can select.

use super::{
    AValue, Builtin, Ev, HeapObj, Interp, MAX_DEPTH, MAX_ITEMS, MAX_STEPS, Span, State, Value,
    ValueKind,
};
use crate::parser::jinja::interp::builtin_macros::{BundledCall, audit_entry};
use std::collections::HashMap;

#[derive(Clone, Copy)]
enum Visit {
    Checking,
    Verified,
}

fn scalar(value: &Value) -> bool {
    matches!(
        value.kind(),
        ValueKind::None
            | ValueKind::Bool
            | ValueKind::Number
            | ValueKind::String
            | ValueKind::Bytes
    )
}

/// Looking up a method on a mapping can invoke a callable stored under
/// that key. Check the live heap, including aliases and iterable elements.
/// Bound both depth and total visits even for cyclic or shared containers.
fn data_only(st: &State, value: &AValue, depth: usize, budget: &mut u64) -> bool {
    if depth > MAX_DEPTH || *budget == 0 {
        return false;
    }
    *budget -= 1;
    let mut nested = |item: &AValue| data_only(st, item, depth + 1, budget);
    match value {
        AValue::Known(v) => scalar(v),
        AValue::UnknownString(_) | AValue::SqlFragment { .. } => true,
        AValue::Heap(id) => match st.heap.get(id) {
            Some(HeapObj::List(items)) => items.iter().all(nested),
            Some(HeapObj::Map(entries)) => entries.iter().all(|(k, v)| scalar(k) && nested(v)),
            _ => false,
        },
        _ => false,
    }
}

impl Interp<'_> {
    pub(super) fn bundled_calls_resolve(
        &mut self,
        st: &State,
        name: &str,
        args: &[AValue],
        span: Span,
    ) -> Ev<bool> {
        self.check_bundled_calls(st, name, args, span, &mut HashMap::new())
    }

    fn check_bundled_calls(
        &mut self,
        st: &State,
        name: &str,
        args: &[AValue],
        span: Span,
        visits: &mut HashMap<&'static str, Visit>,
    ) -> Ev<bool> {
        if let Some(visit) = visits.get(name) {
            return Ok(matches!(visit, Visit::Verified));
        }
        let Some(entry) = audit_entry(name) else {
            return Ok(false);
        };
        let calls = entry.reviewed.iter().flat_map(|row| row.calls);
        #[cfg(test)]
        let calls = calls.chain(
            self.library
                .test_calls
                .iter()
                .filter_map(|(caller, call)| (*caller == name).then_some(call)),
        );

        for call in calls {
            match call {
                BundledCall::Dbt(_) => {}
                BundledCall::Method(param) => {
                    // Charge actual visits, including failed checks. Allow one
                    // visit past the remaining work so charge reports exhaustion
                    // instead of treating it as an unsupported receiver.
                    let allowance =
                        (MAX_ITEMS as u64).min(MAX_STEPS.saturating_sub(self.steps) + 1);
                    let mut budget = allowance;
                    let safe = entry
                        .params
                        .iter()
                        .position(|p| p == param)
                        .and_then(|i| args.get(i))
                        .is_some_and(|v| data_only(st, v, 0, &mut budget));
                    self.charge(allowance - budget, Some(span))?;
                    if !safe {
                        return Ok(false);
                    }
                }
                BundledCall::Helper(name) | BundledCall::Undefined(name) => {
                    if !self.library.root_leaves_unbound(name) {
                        return Ok(false);
                    }
                }
                BundledCall::Dispatch(target) => {
                    // Require a common target even during a proof trial. A
                    // second adapter choice could depend on another prefix.
                    // Nested arguments are not evaluated here. Passing no
                    // values fails closed for targets requiring a receiver.
                    visits.insert(entry.name, Visit::Checking);
                    if matches!(visits.get(target), Some(Visit::Verified)) {
                        continue;
                    }
                    if !matches!(
                        self.library.audit_dispatch(target).map(|r| r.callee),
                        Some(AValue::Builtin(Builtin::DbtMacroImplementation(found))) if found == *target
                    ) || !self.check_bundled_calls(st, target, &[], span, visits)?
                    {
                        return Ok(false);
                    }
                }
            }
        }
        if !visits.is_empty() {
            visits.insert(entry.name, Visit::Verified);
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;

    #[test]
    fn receiver_walk_in_a_trial_only_exhausts_the_proof_budget() {
        let mut library = MacroLibrary::new(&[(
            "macros/choose.sql".into(),
            r#"{% macro default__choose() %}a{% endmacro %}
               {% macro bigquery__choose() %}b{% endmacro %}"#
                .to_owned(),
        )])
        .with_resolution(
            &crate::parser::project::MacroResolution {
                root_namespace: "root".to_owned(),
                install_dir: None,
                dispatch_overrides: Default::default(),
            },
            false,
        );
        library.package_namespaces_complete = true;
        let sql = r#"{% set fields = range(2048) | list %}
            {{ dbt.safe_cast(fields, 'array<string>') ~ adapter.dispatch('choose', 'root')() }}
            {{ ref('after') }}"#;
        let template =
            super::super::super::convert::parse_template(sql, SourceId::Template).unwrap();
        let vars = HashMap::new();
        let mut interp = Interp::new(&library, sql, &vars);
        interp.sql_model = true;
        interp.proof_steps = MAX_STEPS - 1024;
        interp.run_template(&template.body).unwrap();
        assert_eq!(interp.proof_steps, MAX_STEPS + 1);
        assert!(interp.steps < MAX_STEPS);
        assert_eq!(interp.rec.refs[0].name, "after");
        assert!(
            interp
                .rec
                .reasons
                .iter()
                .any(|r| matches!(r, DependencyReason::UnsupportedDispatch { .. }))
        );
    }
}
