//! Whether the audited effect of a `dbt` macro in the catalog holds in the
//! project.
//!
//! The audit of the bundled implementations covers what they do themselves.
//! The calls a reviewed implementation makes resolve in the project, so the
//! effect holds only when each of them reaches what was reviewed. Since the
//! adapter is unknown, every implementation of the macro is checked, not
//! only one that the analysis can select.

use super::{AValue, Builtin, Interp};
use crate::parser::jinja::interp::builtin_macros::{BundledCall, audit_entry};
use std::collections::HashMap;

#[derive(Clone, Copy)]
enum Visit {
    Checking,
    Verified,
}

impl Interp<'_> {
    pub(super) fn bundled_calls_resolve(&self, name: &str) -> bool {
        self.check_bundled_calls(name, &mut HashMap::new())
    }

    fn check_bundled_calls(&self, name: &str, visits: &mut HashMap<&'static str, Visit>) -> bool {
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
                BundledCall::Undefined(name) => {
                    if !self.library.root_leaves_unbound(name) {
                        return false;
                    }
                }
                BundledCall::Dispatch(target) => {
                    // Require a common target even during a proof trial. A
                    // second adapter choice could depend on another prefix.
                    visits.insert(entry.name, Visit::Checking);
                    if matches!(visits.get(target), Some(Visit::Verified)) {
                        continue;
                    }
                    if !matches!(
                        self.library.audit_dispatch(target).map(|r| r.callee),
                        Some(AValue::Builtin(Builtin::DbtMacroImplementation(found))) if found == *target
                    ) || !self.check_bundled_calls(target, visits)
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
