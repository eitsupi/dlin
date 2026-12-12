//! dbt's internal macros whose dependency effects are known.
//!
//! dbt Fusion bundles the macros of dbt-adapters (the `dbt` package) and of
//! each adapter. dlin has no copy of them.
//!
//! Each entry of [`CATALOG`] is a `dbt` macro of the dbt Fusion revision
//! `FUSION_REVISION`, audited for every adapter: its wrapper passes its
//! parameters positionally to `adapter.dispatch(name, 'dbt')`, and its
//! bundled implementations add no model dependency. They read no `ref()`,
//! `source()`, `var()` or warehouse state, and only render their arguments
//! into a SQL fragment. A call that resolves to them evaluates its arguments
//! as usual and returns an unknown SQL fragment. It leaves a `bundled_macro`
//! reason, since another version of dbt or another adapter may select an
//! implementation that was not audited; the user can accept it.
//!
//! The catalog covers these few macros only. It is not a proof for internal
//! macros in general.
//!
//! When moving to another revision, run `scripts/check_builtin_catalog.py`
//! on a checkout of it. It guards the assumptions above, and fails on a new,
//! gone or duplicated definition, or one outside the narrow forms the audit
//! accepted, until it is audited again.

/// The revision of https://github.com/dbt-labs/dbt-core the catalog was
/// audited at.
#[cfg(test)]
const FUSION_REVISION: &str = "ef3cbabc4e408a64b99de83278be4ae5543b4d4f";

/// The packages dbt Fusion bundles, by the name in their `dbt_project.yml`.
/// Which of them it loads depends on the adapter.
const BUNDLED_PACKAGES: &[&str] = &[
    "dbt",
    "dbt_bigquery",
    "dbt_clickhouse",
    "dbt_databricks",
    "dbt_duckdb",
    "dbt_exasol",
    "dbt_fabric",
    "dbt_fabricspark",
    "dbt_lakecompute",
    "dbt_postgres",
    "dbt_redshift",
    "dbt_salesforce",
    "dbt_snowflake",
    "dbt_spark",
];

/// A `dbt` macro whose bundled implementations were audited.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BuiltinMacro {
    pub(crate) name: &'static str,
    /// The parameters of the wrapper and of every implementation, all
    /// required.
    pub(crate) params: &'static [&'static str],
    /// The audited definitions, as `(package, name)`: the wrapper and every
    /// `<prefix>__<name>` implementation. The check script reads these rows.
    pub(super) audited: &'static [(&'static str, &'static str)],
}

pub(crate) const CATALOG: &[BuiltinMacro] = &[
    BuiltinMacro {
        name: "concat",
        params: &["fields"],
        audited: &[
            ("dbt", "concat"),
            ("dbt", "default__concat"),
            ("dbt_fabric", "fabric__concat"),
            ("dbt_fabricspark", "fabricspark__concat"),
            ("dbt_spark", "spark__concat"),
        ],
    },
    BuiltinMacro {
        name: "hash",
        params: &["field"],
        audited: &[
            ("dbt", "default__hash"),
            ("dbt", "hash"),
            // Calls dbt.default__hash.
            ("dbt_bigquery", "bigquery__hash"),
            ("dbt_clickhouse", "clickhouse__hash"),
            ("dbt_exasol", "exasol__hash"),
            ("dbt_fabric", "fabric__hash"),
        ],
    },
    BuiltinMacro {
        name: "length",
        params: &["expression"],
        audited: &[
            ("dbt", "default__length"),
            ("dbt", "length"),
            ("dbt_fabric", "fabric__length"),
            ("dbt_redshift", "redshift__length"),
        ],
    },
    BuiltinMacro {
        name: "position",
        params: &["substring_text", "string_text"],
        audited: &[
            ("dbt", "default__position"),
            ("dbt", "position"),
            ("dbt_bigquery", "bigquery__position"),
            ("dbt_fabric", "fabric__position"),
        ],
    },
    BuiltinMacro {
        name: "replace",
        params: &["field", "old_chars", "new_chars"],
        audited: &[
            ("dbt", "default__replace"),
            ("dbt", "replace"),
            ("dbt_clickhouse", "clickhouse__replace"),
        ],
    },
    BuiltinMacro {
        name: "right",
        params: &["string_text", "length_expression"],
        audited: &[
            ("dbt", "default__right"),
            ("dbt", "right"),
            ("dbt_bigquery", "bigquery__right"),
            ("dbt_snowflake", "snowflake__right"),
        ],
    },
    BuiltinMacro {
        name: "type_int",
        params: &[],
        audited: &[("dbt", "default__type_int"), ("dbt", "type_int")],
    },
    BuiltinMacro {
        name: "type_string",
        params: &[],
        audited: &[
            ("dbt", "default__type_string"),
            ("dbt", "type_string"),
            ("dbt_exasol", "exasol__type_string"),
        ],
    },
    BuiltinMacro {
        name: "type_timestamp",
        params: &[],
        audited: &[
            ("dbt", "default__type_timestamp"),
            ("dbt", "type_timestamp"),
        ],
    },
];

/// Whether dbt Fusion bundles a package of this name, such as `dbt` or
/// `dbt_bigquery`.
pub(crate) fn is_bundled_package(name: &str) -> bool {
    BUNDLED_PACKAGES.contains(&name)
}

pub(super) struct DispatchAdapter {
    pub(super) name: &'static str,
    pub(super) prefixes: &'static [&'static str],
    internal_packages: &'static [&'static str],
}

// Prefixed registrations from the fixed Fusion inventory, independent of
// whether those implementations have been audited for dependency effects.
include!("../../../../data/fusion/dispatch_overrides.rs");

pub(super) fn dispatch_adapters() -> &'static [DispatchAdapter] {
    DISPATCH_ADAPTERS
}

impl DispatchAdapter {
    pub(super) fn internal_registration(&self, name: &str) -> Option<(&'static str, &'static str)> {
        self.internal_packages.iter().find_map(|owner| {
            let index = DISPATCH_REGISTRATIONS.binary_search(&(*owner, name)).ok()?;
            Some(DISPATCH_REGISTRATIONS[index])
        })
    }
}

pub(super) fn is_dispatch_internal_package(package: &str) -> bool {
    // Fusion also treats dbt_<dialect> as internal for dialects whose
    // packages aren't in the bundled assets.
    is_bundled_package(package) || DISPATCH_INTERNAL_PACKAGES.binary_search(&package).is_ok()
}

/// The catalog entry for a `dbt` macro name.
pub(crate) fn lookup(name: &str) -> Option<&'static BuiltinMacro> {
    CATALOG.iter().find(|entry| entry.name == name)
}

impl BuiltinMacro {
    /// Whether the arguments bind every parameter exactly once.
    pub(crate) fn binds(&self, positional: usize, keywords: &[&str]) -> bool {
        positional <= self.params.len()
            && positional + keywords.len() == self.params.len()
            && keywords.iter().enumerate().all(|(index, keyword)| {
                self.params[positional..].contains(keyword) && !keywords[..index].contains(keyword)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_is_a_full_commit_id() {
        assert_eq!(DISPATCH_INDEX_REVISION, FUSION_REVISION);
        assert!(DISPATCH_REGISTRATIONS.is_sorted());
        assert!(DISPATCH_INTERNAL_PACKAGES.is_sorted());
        assert_eq!(FUSION_REVISION.len(), 40);
        assert!(FUSION_REVISION.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn bundled_packages_include_every_adapter_package() {
        assert!(is_bundled_package("dbt"));
        assert!(is_bundled_package("dbt_postgres"));
        assert!(is_bundled_package("dbt_lakecompute"));
        assert!(!is_bundled_package("dbt_utils"));
    }

    #[test]
    fn binds_requires_every_parameter_once() {
        let concat = lookup("concat").unwrap();
        assert!(concat.binds(1, &[]));
        assert!(concat.binds(0, &["fields"]));
        assert!(!concat.binds(0, &[]));
        assert!(!concat.binds(2, &[]));
        assert!(!concat.binds(1, &["fields"]));
        assert!(!concat.binds(0, &["other"]));
        let type_string = lookup("type_string").unwrap();
        assert!(type_string.binds(0, &[]));
        assert!(!type_string.binds(1, &[]));
        assert!(lookup("type_numeric").is_none());
    }
}
