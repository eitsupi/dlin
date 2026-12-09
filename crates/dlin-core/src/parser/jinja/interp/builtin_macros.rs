//! dbt's internal macros whose dependency effects are known.
//!
//! dbt Fusion bundles the macros of dbt-adapters (the `dbt` package) and of
//! each adapter. dlin has no copy of them.
//!
//! Each entry of [`CATALOG`] is a `dbt` macro whose wrapper only calls
//! `adapter.dispatch(name, 'dbt')`, and whose bundled implementations, for
//! every adapter, were audited at `FUSION_REVISION`: they read no `ref()`,
//! `source()`, `var()` or warehouse state, call no macro outside the
//! catalog, and only render their arguments into a SQL fragment. A call that
//! resolves to them evaluates its arguments as usual and returns an unknown
//! SQL fragment, which is not a reason while it is only rendered.
//!
//! To move to another revision, run `scripts/check_builtin_catalog.py`
//! on a checkout of it. It lists the bundled packages and every definition
//! an entry can select, and fails until each new or changed definition is
//! audited and recorded here.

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
    /// The audited definitions, as `(package, name, digest)`, where the
    /// digest is the first 16 hex digits of the SHA-256 of the definition
    /// block as written: the wrapper, every `<prefix>__<name>`
    /// implementation, and the macros they call. The check script reads
    /// these rows.
    #[cfg_attr(not(test), allow(dead_code))]
    audited: &'static [(&'static str, &'static str, &'static str)],
}

pub(crate) const CATALOG: &[BuiltinMacro] = &[
    BuiltinMacro {
        name: "concat",
        params: &["fields"],
        audited: &[
            ("dbt", "concat", "f3ddc39b7d3fe024"),
            ("dbt", "default__concat", "2994d6ea7d1a4f24"),
            ("dbt_fabric", "fabric__concat", "57050272c58b9411"),
            ("dbt_fabricspark", "fabricspark__concat", "27ecee9773b77689"),
            ("dbt_spark", "spark__concat", "bbf5acadb9363529"),
        ],
    },
    BuiltinMacro {
        name: "hash",
        params: &["field"],
        audited: &[
            ("dbt", "default__hash", "25f3af4fb9b55091"),
            ("dbt", "hash", "591e113764ef65c7"),
            // Calls dbt.default__hash.
            ("dbt_bigquery", "bigquery__hash", "48021a9fedbc91e9"),
            ("dbt_clickhouse", "clickhouse__hash", "80c8e8ca7165cc50"),
            ("dbt_exasol", "exasol__hash", "f932e027722565a6"),
            ("dbt_fabric", "fabric__hash", "f4a8f721bf0b2ba2"),
        ],
    },
    BuiltinMacro {
        name: "type_int",
        params: &[],
        audited: &[
            ("dbt", "default__type_int", "322a1158ffa9f6c4"),
            ("dbt", "type_int", "04dd40efec9f9e72"),
        ],
    },
    BuiltinMacro {
        name: "type_string",
        params: &[],
        audited: &[
            ("dbt", "default__type_string", "6b516f179df42cca"),
            ("dbt", "type_string", "4b95329a796c768e"),
            ("dbt_exasol", "exasol__type_string", "20f8dab6933385ed"),
        ],
    },
    BuiltinMacro {
        name: "type_timestamp",
        params: &[],
        audited: &[
            ("dbt", "default__type_timestamp", "99c030c45fefe766"),
            ("dbt", "type_timestamp", "81779b576cf1609e"),
        ],
    },
];

/// Whether dbt Fusion bundles a package of this name, such as `dbt` or
/// `dbt_bigquery`.
pub(crate) fn is_bundled_package(name: &str) -> bool {
    BUNDLED_PACKAGES.contains(&name)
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
