//! Whether the audited effect of a `dbt` macro in the catalog holds in the
//! project.
//!
//! The audit of the bundled implementations covers what they do themselves.
//! The calls a reviewed implementation makes resolve in the project, so the
//! effect holds only when each of them reaches what was reviewed. Since the
//! adapter is unknown, every implementation of the macro is checked, not
//! only one that the analysis can select.

use super::{AValue, Builtin, HeapObj, Interp, MAX_DEPTH, MAX_ITEMS, State, Value, ValueKind};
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
fn data_only(st: &State, value: &AValue, depth: usize, budget: &mut usize) -> bool {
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
    pub(super) fn bundled_calls_resolve(&self, st: &State, name: &str, args: &[AValue]) -> bool {
        self.check_bundled_calls(st, name, args, &mut HashMap::new())
    }

    fn check_bundled_calls(
        &self,
        st: &State,
        name: &str,
        args: &[AValue],
        visits: &mut HashMap<&'static str, Visit>,
    ) -> bool {
        if let Some(visit) = visits.get(name) {
            return matches!(visit, Visit::Verified);
        }
        let Some(entry) = audit_entry(name) else {
            return false;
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
                    let mut budget = MAX_ITEMS;
                    if !entry
                        .params
                        .iter()
                        .position(|p| p == param)
                        .and_then(|i| args.get(i))
                        .is_some_and(|v| data_only(st, v, 0, &mut budget))
                    {
                        return false;
                    }
                }
                BundledCall::Helper(name) | BundledCall::Undefined(name) => {
                    if !self.library.root_leaves_unbound(name) {
                        return false;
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
                    ) || !self.check_bundled_calls(st, target, &[], visits)
                    {
                        return false;
                    }
                }
            }
        }
        if !visits.is_empty() {
            visits.insert(entry.name, Visit::Verified);
        }
        true
    }
}
