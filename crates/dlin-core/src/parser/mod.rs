pub mod columns;
pub mod discovery;
pub mod jinja;
pub mod manifest;
pub mod manifest_cache;
pub(crate) mod package_macros;
pub mod package_roots;
pub mod project;
pub mod sql;
#[allow(dead_code)]
pub mod yaml_schema;

use anyhow::Result;
use serde::de::DeserializeOwned;
use serde_saphyr::options::{DuplicateKeyPolicy, NonFiniteFloatPolicy};

/// Parse YAML content as dbt Fusion does, tolerating duplicate mapping keys
/// (last value wins).
///
/// If duplicate keys are detected, a warning is emitted (suppressible via `--quiet`)
/// and the content is re-parsed with `DuplicateKeyPolicy::LastWins` to match
/// PyYAML's behavior. The result is deserialized via `serde_json::Value` as an
/// intermediate to avoid serde's struct-level duplicate field rejection.
pub fn yaml_from_str<T: DeserializeOwned>(content: &str, location: &str) -> Result<T> {
    let parse = |duplicate_keys| {
        serde_saphyr::from_str_with_options::<serde_json::Value>(
            content,
            yaml_options(duplicate_keys),
        )
    };
    let value = match parse(DuplicateKeyPolicy::Error) {
        Err(e) if is_duplicate_key_error(&e) => {
            let key = extract_duplicate_key(&e).unwrap_or("unknown");
            crate::warn!(
                "duplicate YAML key '{}' in {} (using last value)",
                key,
                location,
            );
            parse(DuplicateKeyPolicy::LastWins)?
        }
        result => result?,
    };
    if value.is_null() {
        // Empty YAML documents deserialize as null; use Default for the target type.
        return Ok(serde_json::from_value(serde_json::Value::Object(
            Default::default(),
        ))?);
    }
    Ok(serde_json::from_value(value)?)
}

/// Options that read plain scalars with the types dbt Fusion gives them, and
/// accept the documents it accepts.
fn yaml_options(duplicate_keys: DuplicateKeyPolicy) -> serde_saphyr::Options {
    serde_saphyr::options! {
        budget: serde_saphyr::budget! {
            // dbt Fusion reads large generated files and many aliases to one
            // anchor, which the default limits on their counts reject. An
            // ordinary document takes memory in proportion to its size, so
            // these counts are not limited. Two default limits still stop a
            // small document from expanding without bound: `alias_limits`
            // allows a million events replayed from aliases, and
            // `max_total_scalar_bytes` allows 64 MiB of text in the whole
            // document, counting aliased text each time.
            enforce_alias_anchor_ratio: false,
            max_aliases: usize::MAX,
            max_events: usize::MAX,
            max_nodes: usize::MAX,
        },
        duplicate_keys: duplicate_keys,
        // `yes`, `no`, `on`, `off`, `y` and `n` are strings.
        strict_booleans: true,
        // `007` is a string in Fusion, although the YAML 1.2 Core schema reads
        // it as the integer 7. `0X1F` is a string in both: only the lowercase
        // `0x` is a prefix.
        leading_zero_numbers_as_strings: true,
        lowercase_radix_prefixes_only: true,
        // `.nan` and `.inf` have no JSON number, and become null.
        non_finite_float_policy: NonFiniteFloatPolicy::PassThrough,
    }
}

/// Check whether a `serde_saphyr::Error` is a duplicate mapping key error.
fn is_duplicate_key_error(e: &serde_saphyr::Error) -> bool {
    match e {
        serde_saphyr::Error::DuplicateMappingKey { .. } => true,
        serde_saphyr::Error::WithSnippet { error, .. } => is_duplicate_key_error(error),
        _ => false,
    }
}

/// Extract the duplicate key name from a `serde_saphyr::Error`, if available.
fn extract_duplicate_key(e: &serde_saphyr::Error) -> Option<&str> {
    match e {
        serde_saphyr::Error::DuplicateMappingKey { key, .. } => key.as_deref(),
        serde_saphyr::Error::WithSnippet { error, .. } => extract_duplicate_key(error),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn parse(content: &str) -> Result<Value> {
        yaml_from_str(content, "test.yml")
    }

    #[test]
    fn test_plain_scalars_have_the_types_of_fusion() {
        for text in [
            "y", "n", "Y", "N", "yes", "no", "Yes", "NO", "on", "off", "On", "OFF", "007", "-01",
            "0X1F",
        ] {
            assert_eq!(parse(&format!("k: {text}")).unwrap(), json!({"k": text}));
        }
        assert_eq!(
            parse("[true, False, 10, 0x1F, 1_000, 1.5, 0, .nan, -.inf, null]").unwrap(),
            json!([true, false, 10, 31, 1000, 1.5, 0, null, null, null])
        );
    }

    #[test]
    fn test_duplicate_keys_keep_the_scalar_types() {
        assert_eq!(parse("k: 1\nk: no").unwrap(), json!({"k": "no"}));
    }

    #[test]
    fn test_large_documents_and_many_aliases_of_one_anchor() {
        let aliases = format!("- &a id\n{}", "- *a\n".repeat(60_000));
        let plain = "- id\n".repeat(260_000);
        for (content, count) in [(aliases, 60_001), (plain, 260_000)] {
            let value = parse(&content).unwrap();
            assert_eq!(value.as_array().unwrap().len(), count);
            assert_eq!(value[count - 1], "id");
        }
    }

    #[test]
    fn test_alias_expansion_is_limited() {
        // Ten aliases at each of nine levels: a billion scalars.
        let mut nested = "l0: &l0 [x, x, x, x, x, x, x, x, x, x]\n".to_string();
        for level in 1..9 {
            let items = vec![format!("*l{}", level - 1); 10].join(", ");
            nested.push_str(&format!("l{level}: &l{level} [{items}]\n"));
        }
        // One scalar of 1 MB, a hundred times.
        let long = format!("- &a {}\n{}", "x".repeat(1_000_000), "- *a\n".repeat(100));
        for content in [nested, long] {
            assert!(parse(&content).is_err());
        }
    }

    #[test]
    fn test_nesting_is_limited() {
        let nested = |depth| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        assert!(parse(&nested(50)).is_ok());
        assert!(parse(&nested(100)).is_err());
    }

    #[test]
    fn test_invalid_documents_are_errors() {
        for content in ["a: [", "a: *missing", "a:\n\t- b: 1", "a: 1\n---\nb: 2"] {
            assert!(parse(content).is_err(), "{content:?}");
        }
    }
}
