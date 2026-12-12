//! Whether the audited effect of a `dbt` macro in the catalog holds in the
//! project.
//!
//! The audit of the bundled implementations covers what they do themselves.
//! The calls a reviewed implementation makes resolve in the project, so the
//! effect holds only when each of them reaches what was reviewed. Since the
//! adapter is unknown, every implementation of the macro is checked, not
//! only one that the analysis can select.

use super::Interp;
use crate::parser::jinja::interp::builtin_macros::{BundledCall, lookup};

impl Interp<'_> {
    /// Whether every call made by the reviewed implementations of the `dbt`
    /// macro `name` reaches what the review assumed.
    pub(super) fn bundled_calls_resolve(&self, name: &str) -> bool {
        lookup(name).is_some_and(|entry| {
            entry
                .reviewed
                .iter()
                .flat_map(|reviewed| reviewed.calls)
                .all(|call| match call {
                    // Resolved in the bundled `dbt` package, which the
                    // project cannot override.
                    BundledCall::Dbt(_) => true,
                    // A project macro of that name would take the call.
                    BundledCall::Undefined(name) => self.library.root_leaves_unbound(name),
                })
        })
    }
}
