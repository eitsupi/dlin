//! dbt's internal macros whose dependency effects are known.
//!
//! dbt Fusion bundles the macros of dbt-adapters (the `dbt` package) and of
//! each adapter. dlin has no copy of them; `data/fusion/macro_index.tsv`
//! lists their names and a digest of each definition, generated from a fixed
//! revision of dbt Fusion (see `data/fusion/generate_macro_index.py`).
//!
//! Each entry of [`CATALOG`] is a `dbt` macro whose wrapper only calls
//! `adapter.dispatch(name, 'dbt')`, and whose bundled implementations, for
//! every adapter, were audited at that revision: they read no `ref()`,
//! `source()`, `var()` or warehouse state, call no macro outside the
//! catalog, and only render their arguments into a SQL fragment. A call that
//! resolves to them evaluates its arguments as usual and returns an unknown
//! SQL fragment, which is not a reason while it is only rendered.
//!
//! The tests compare the audited definitions with the index, so updating the
//! index fails them until each changed definition is audited again. The
//! index is found by scanning the bundled files: it does not record which
//! packages dbt Fusion loads for an adapter, nor their order, so it cannot
//! show that a name is absent for an adapter.

/// A `dbt` macro whose bundled implementations were audited.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BuiltinMacro {
    pub(crate) name: &'static str,
    /// The parameters of the wrapper and of every implementation, all
    /// required.
    pub(crate) params: &'static [&'static str],
    /// The audited definitions, as `(package, name, digest)` rows of the
    /// index: the wrapper, every `<prefix>__<name>` implementation, and the
    /// macros they call.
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

/// The index of the macros dbt Fusion bundles.
const INDEX: &str = include_str!("../../../../data/fusion/macro_index.tsv");

/// The rows of the index: `(package, name, digest)`.
fn index_rows() -> impl Iterator<Item = (&'static str, &'static str, &'static str)> {
    INDEX
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let mut fields = line.split('\t');
            Some((fields.next()?, fields.next()?, fields.next()?))
        })
}

/// Whether dbt Fusion bundles a package of this name, such as `dbt` or
/// `dbt_bigquery`. Which of them it loads depends on the adapter.
pub(crate) fn is_bundled_package(name: &str) -> bool {
    static PACKAGES: std::sync::OnceLock<std::collections::BTreeSet<&'static str>> =
        std::sync::OnceLock::new();
    PACKAGES
        .get_or_init(|| index_rows().map(|(package, _, _)| package).collect())
        .contains(name)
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
    use std::collections::BTreeSet;

    use super::*;

    fn index() -> Vec<(&'static str, &'static str, &'static str)> {
        let rows: Vec<_> = index_rows().collect();
        let lines = INDEX.lines().filter(|line| !line.starts_with('#')).count();
        assert_eq!(rows.len(), lines);
        rows
    }

    /// Every bundled definition a catalog entry can select is audited, with
    /// the digest it had when audited.
    #[test]
    fn catalog_covers_every_bundled_candidate() {
        let index = index();
        for entry in CATALOG {
            let suffix = format!("__{}", entry.name);
            let candidates: BTreeSet<_> = index
                .iter()
                .copied()
                .filter(|(_, name, _)| *name == entry.name || name.ends_with(&suffix))
                .collect();
            let audited: BTreeSet<_> = entry.audited.iter().copied().collect();
            assert!(
                candidates.is_subset(&audited),
                "{}: not audited: {:?}",
                entry.name,
                candidates.difference(&audited).collect::<Vec<_>>()
            );
            // Audited helpers are still in the index unchanged.
            let rows: BTreeSet<_> = index.iter().copied().collect();
            assert!(
                audited.is_subset(&rows),
                "{}: changed or removed: {:?}",
                entry.name,
                audited.difference(&rows).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn index_names_its_revision_and_bundled_packages() {
        assert!(INDEX.starts_with(
            "# dbt Fusion bundled macros, generated from dbt-labs/dbt-core \
             ef3cbabc4e408a64b99de83278be4ae5543b4d4f\n"
        ));
        let packages: BTreeSet<_> = index().into_iter().map(|(package, _, _)| package).collect();
        assert!(packages.contains("dbt"));
        assert!(packages.contains("dbt_bigquery"));
        assert!(is_bundled_package("dbt_postgres"));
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
