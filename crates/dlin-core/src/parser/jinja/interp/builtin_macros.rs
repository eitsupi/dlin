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
    /// Required wrapper parameters, passed positionally to implementations.
    pub(crate) params: &'static [&'static str],
    /// The audited definitions, as `(package, name)`: the wrapper and every
    /// `<prefix>__<name>` implementation. The check script reads these rows.
    pub(super) audited: &'static [(&'static str, &'static str)],
    /// The audited definitions of `dbt` that implementations call directly,
    /// as `dbt.<name>()`, and no dispatch selects.
    pub(super) internal: &'static [(&'static str, &'static str)],
    /// The audited implementations reviewed by hand, because they do more
    /// than the check script accepts of the others.
    pub(super) reviewed: &'static [Reviewed],
}

/// An implementation reviewed by hand: besides rendering its parameters,
/// it computes with them, sets and returns local values, and makes the
/// calls it declares. None of that reads a dependency.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Reviewed {
    pub(super) definition: (&'static str, &'static str),
    /// The SHA-256 digest of the body that was reviewed.
    pub(super) digest: &'static str,
    /// Nonempty only when the implementation renames wrapper parameters.
    pub(super) params: &'static [&'static str],
    pub(super) calls: &'static [BundledCall],
}

/// A call made by a reviewed implementation.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BundledCall {
    /// `dbt.<name>()` of the `default__` or an internal definition of the
    /// same entry, which calls no macro. dbt Fusion resolves it in the
    /// bundled `dbt` package, whatever the project defines.
    Dbt(&'static str),
    /// An unqualified call of a name the revision defines nowhere, neither
    /// as a bundled macro nor as a function. It resolves to a project macro
    /// of that name if there is one, and fails otherwise.
    Undefined(&'static str),
    /// A bundled wrapper or an explicit dispatch in the dbt namespace.
    Dispatch(&'static str),
    /// A non-dispatching predicate supplied by the adapter.
    Helper(&'static str),
    /// A method may run on this argument or an element of it.
    Method(&'static str),
}

/// Predicate definitions checked by the catalog script, never SQL wrappers.
/// Each row records the package, name, sole parameter and SHA-256 digest.
#[cfg(test)]
const PREDICATES: &[(&str, &str, &str, &str)] = &[
    (
        "dbt_bigquery",
        "cast_from_string_unsupported_for",
        "type",
        "82e155fd4238efae6c4f50e5dda3cc146273069134889ddd40099d9771ed97e5",
    ),
    (
        "dbt_fabricspark",
        "cast_from_string_unsupported_for",
        "type",
        "c3420f11b3117fbc71848b80580512bc52bc6488b82c207c0ec643dc83f6e476",
    ),
    (
        "dbt_spark",
        "cast_from_string_unsupported_for",
        "type",
        "c3420f11b3117fbc71848b80580512bc52bc6488b82c207c0ec643dc83f6e476",
    ),
];

/// Only reachable when checking calls made by audited implementations.
/// Keep these out of public wrapper, global and explicit dispatch lookup.
const AUDIT_ONLY: &[BuiltinMacro] = &[
    BuiltinMacro {
        name: "cast",
        params: &["field", "type"],
        audited: &[
            ("dbt", "cast"),
            ("dbt", "default__cast"),
            ("dbt_snowflake", "snowflake__cast"),
        ],
        internal: &[],
        reviewed: &[Reviewed {
            definition: ("dbt_snowflake", "snowflake__cast"),
            digest: "668ad6ab0635e8ff13c5d687c8e39dcdeeff25cc8aa779ed2372425342ef550e",
            params: &[],
            calls: &[],
        }],
    },
    BuiltinMacro {
        name: "string_literal",
        params: &["value"],
        audited: &[
            ("dbt", "string_literal"),
            ("dbt", "default__string_literal"),
            ("dbt_bigquery", "bigquery__string_literal"),
        ],
        internal: &[],
        reviewed: &[],
    },
];

pub(super) fn audit_entry(name: &str) -> Option<&'static BuiltinMacro> {
    lookup(name).or_else(|| AUDIT_ONLY.iter().find(|entry| entry.name == name))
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
        internal: &[],
        reviewed: &[],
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
        internal: &[],
        reviewed: &[],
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
        internal: &[],
        reviewed: &[],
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
        internal: &[],
        reviewed: &[],
    },
    BuiltinMacro {
        name: "replace",
        params: &["field", "old_chars", "new_chars"],
        audited: &[
            ("dbt", "default__replace"),
            ("dbt", "replace"),
            ("dbt_clickhouse", "clickhouse__replace"),
        ],
        internal: &[],
        reviewed: &[],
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
        internal: &[],
        reviewed: &[],
    },
    BuiltinMacro {
        name: "safe_cast",
        params: &["field", "type"],
        audited: &[
            ("dbt", "default__safe_cast"),
            ("dbt", "safe_cast"),
            ("dbt_bigquery", "bigquery__safe_cast"),
            ("dbt_clickhouse", "clickhouse__safe_cast"),
            ("dbt_exasol", "exasol__safe_cast"),
            ("dbt_fabric", "fabric__safe_cast"),
            ("dbt_fabricspark", "fabricspark__safe_cast"),
            ("dbt_salesforce", "salesforce__safe_cast"),
            ("dbt_snowflake", "snowflake__safe_cast"),
            ("dbt_spark", "spark__safe_cast"),
        ],
        internal: &[],
        reviewed: &[
            Reviewed {
                definition: ("dbt_bigquery", "bigquery__safe_cast"),
                digest: "c2e6b199b25fdcc91f4ca017d97f367f1110b2224f540c651301ad130a02814f",
                params: &[],
                calls: &[
                    BundledCall::Helper("cast_from_string_unsupported_for"),
                    BundledCall::Method("field"),
                    BundledCall::Method("type"),
                    BundledCall::Dispatch("string_literal"),
                ],
            },
            Reviewed {
                definition: ("dbt_clickhouse", "clickhouse__safe_cast"),
                digest: "2a0630641904dd7911f3db250a8b2e11cbd0da60bb9c437e1732e2616e9cc802",
                params: &["field", "dtype"],
                calls: &[],
            },
            Reviewed {
                definition: ("dbt_exasol", "exasol__safe_cast"),
                digest: "395cf631577a1e3f5fdd04707b1c599622b20b9f9e28240b9dfba40a295810bf",
                params: &[],
                calls: &[],
            },
            Reviewed {
                definition: ("dbt_fabricspark", "fabricspark__safe_cast"),
                digest: "084b8df396c512227fc4d667db1a3a900aeb56b7810eb25e37a122e428491a4b",
                params: &[],
                calls: &[
                    BundledCall::Helper("cast_from_string_unsupported_for"),
                    BundledCall::Method("field"),
                    BundledCall::Method("type"),
                ],
            },
            Reviewed {
                definition: ("dbt_snowflake", "snowflake__safe_cast"),
                digest: "ce04ed3d5a86e9d3af1509fe9b40916be987dd50e890b6ff99cbc22328b31d9b",
                params: &[],
                calls: &[
                    BundledCall::Dispatch("string_literal"),
                    BundledCall::Dispatch("cast"),
                ],
            },
            Reviewed {
                definition: ("dbt_spark", "spark__safe_cast"),
                digest: "084b8df396c512227fc4d667db1a3a900aeb56b7810eb25e37a122e428491a4b",
                params: &[],
                calls: &[
                    BundledCall::Helper("cast_from_string_unsupported_for"),
                    BundledCall::Method("field"),
                    BundledCall::Method("type"),
                ],
            },
        ],
    },
    BuiltinMacro {
        name: "split_part",
        params: &["string_text", "delimiter_text", "part_number"],
        audited: &[
            ("dbt", "default__split_part"),
            ("dbt", "split_part"),
            ("dbt_bigquery", "bigquery__split_part"),
            ("dbt_clickhouse", "clickhouse__split_part"),
            ("dbt_databricks", "databricks__split_part"),
            ("dbt_duckdb", "duckdb__split_part"),
            ("dbt_exasol", "exasol__split_part"),
            ("dbt_fabric", "fabric__split_part"),
            ("dbt_fabricspark", "fabricspark__split_part"),
            ("dbt_postgres", "postgres__split_part"),
            ("dbt_redshift", "redshift__split_part"),
            ("dbt_spark", "spark__split_part"),
        ],
        internal: &[("dbt", "_split_part_negative")],
        reviewed: &[
            // Computes the index from the sign of part_number.
            Reviewed {
                definition: ("dbt_bigquery", "bigquery__split_part"),
                digest: "e07aee2c854cdf92c88a9b932a8bf6a64f1bf22a1327b82497aad91ebf9c92a9",
                params: &[],
                calls: &[],
            },
            // Set blocks for the escaped delimiter and the result, which it
            // returns.
            Reviewed {
                definition: ("dbt_databricks", "databricks__split_part"),
                digest: "6a94edf4e96f91160e9ccc8b7d0d1a1b8c0c85892a44ee12eb444dee23a717b4",
                params: &[],
                calls: &[],
            },
            // abs() is only a filter in dbt Fusion, so calling it fails
            // when part_number is not positive.
            Reviewed {
                definition: ("dbt_fabric", "fabric__split_part"),
                digest: "ada2b8e52130f2236899cd58a45ac729673c54772ed432d78f4b6c7e19d660eb",
                params: &[],
                calls: &[BundledCall::Undefined("abs")],
            },
            Reviewed {
                definition: ("dbt_fabricspark", "fabricspark__split_part"),
                digest: "56fa311e7e829a4163f617766ef5fa3e8efb40f49f471aad884d03fa4b6a324c",
                params: &[],
                calls: &[],
            },
            Reviewed {
                definition: ("dbt_postgres", "postgres__split_part"),
                digest: "42c5d113aa3e020d14a632d93651e7010a75211daec0d9c0f4152dc018e2a707",
                params: &[],
                calls: &[
                    BundledCall::Dbt("_split_part_negative"),
                    BundledCall::Dbt("default__split_part"),
                ],
            },
            Reviewed {
                definition: ("dbt_redshift", "redshift__split_part"),
                digest: "42c5d113aa3e020d14a632d93651e7010a75211daec0d9c0f4152dc018e2a707",
                params: &[],
                calls: &[
                    BundledCall::Dbt("_split_part_negative"),
                    BundledCall::Dbt("default__split_part"),
                ],
            },
            Reviewed {
                definition: ("dbt_spark", "spark__split_part"),
                digest: "56fa311e7e829a4163f617766ef5fa3e8efb40f49f471aad884d03fa4b6a324c",
                params: &[],
                calls: &[],
            },
        ],
    },
    BuiltinMacro {
        name: "type_int",
        params: &[],
        audited: &[("dbt", "default__type_int"), ("dbt", "type_int")],
        internal: &[],
        reviewed: &[],
    },
    BuiltinMacro {
        name: "type_string",
        params: &[],
        audited: &[
            ("dbt", "default__type_string"),
            ("dbt", "type_string"),
            ("dbt_exasol", "exasol__type_string"),
        ],
        internal: &[],
        reviewed: &[],
    },
    BuiltinMacro {
        name: "type_timestamp",
        params: &[],
        audited: &[
            ("dbt", "default__type_timestamp"),
            ("dbt", "type_timestamp"),
        ],
        internal: &[],
        reviewed: &[],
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
        Self::binds_params(self.params, positional, keywords)
    }

    pub(super) fn binds_implementations(&self, positional: usize, keywords: &[&str]) -> bool {
        self.binds(positional, keywords)
            && self.reviewed.iter().all(|row| {
                row.params.is_empty() || Self::binds_params(row.params, positional, keywords)
            })
    }

    fn binds_params(params: &[&str], positional: usize, keywords: &[&str]) -> bool {
        positional <= params.len()
            && positional + keywords.len() == params.len()
            && keywords.iter().enumerate().all(|(index, keyword)| {
                params[positional..].contains(keyword) && !keywords[..index].contains(keyword)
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
    fn reviewed_implementations_are_audited_and_call_audited_definitions() {
        for entry in CATALOG.iter().chain(AUDIT_ONLY) {
            for reviewed in entry.reviewed {
                assert!(entry.audited.contains(&reviewed.definition), "{entry:?}");
                assert_eq!(reviewed.digest.len(), 64);
                for call in reviewed.calls {
                    if let BundledCall::Helper(name) = call {
                        assert!(
                            PREDICATES
                                .iter()
                                .any(|(owner, helper, _, _)| *owner == reviewed.definition.0
                                    && helper == name)
                        );
                    }
                    // A direct call reaches a definition that dispatches
                    // nothing, not the wrapper.
                    if let BundledCall::Dbt(name) = call {
                        assert!(
                            *name == format!("default__{}", entry.name)
                                || entry.internal.contains(&("dbt", name)),
                            "{entry:?}"
                        );
                    }
                }
            }
            assert!(entry.internal.iter().all(|(package, _)| *package == "dbt"));
        }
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
