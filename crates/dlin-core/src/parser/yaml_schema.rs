use serde::Deserialize;

/// A list that may be left empty, as in `seeds:` with nothing under it.
pub(super) fn null_as_empty<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

/// One string, or a list of them.
#[derive(Deserialize)]
#[serde(untagged)]
enum StringOrList {
    String(String),
    List(Vec<String>),
}

/// A list of strings that may be written as one string, or left empty.
pub(super) fn string_or_list<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match Option::deserialize(deserializer)? {
        None => Vec::new(),
        Some(StringOrList::String(text)) => vec![text],
        Some(StringOrList::List(list)) => list,
    })
}

/// One string, or a list of strings, which is joined with commas.
pub(super) fn joined_strings<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let strings = string_or_list(deserializer)?;
    Ok((!strings.is_empty()).then(|| strings.join(", ")))
}

/// The tests of an entry, under the current name of the key or the former
/// one.
#[derive(Deserialize)]
struct Tests {
    data_tests: Option<Vec<TestDefinition>>,
    tests: Option<Vec<TestDefinition>>,
}

impl Tests {
    /// dbt rejects an entry with both keys.
    fn into_list<E: serde::de::Error>(self) -> Result<Vec<TestDefinition>, E> {
        match (self.data_tests, self.tests) {
            (Some(_), Some(_)) => Err(E::custom("cannot have both `tests` and `data_tests`")),
            (data_tests, tests) => Ok(data_tests.or(tests).unwrap_or_default()),
        }
    }
}

fn column_tests<'de, D>(deserializer: D) -> Result<Vec<TestDefinition>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Tests::deserialize(deserializer)?.into_list()
}

/// Like [`column_tests`], but an empty `tests:` list of a model counts as
/// absent, as in dbt.
fn model_tests<'de, D>(deserializer: D) -> Result<Vec<TestDefinition>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let mut tests = Tests::deserialize(deserializer)?;
    tests.tests = tests.tests.filter(|tests| !tests.is_empty());
    tests.into_list()
}

/// Top-level schema YAML file
#[derive(Debug, Deserialize, Default)]
pub struct SchemaFile {
    #[serde(default, deserialize_with = "null_as_empty")]
    pub sources: Vec<SourceDefinition>,

    #[serde(default, deserialize_with = "null_as_empty")]
    pub models: Vec<ModelDefinition>,

    #[serde(default, deserialize_with = "null_as_empty")]
    pub seeds: Vec<PropertiesEntry>,

    #[serde(default, deserialize_with = "null_as_empty")]
    pub snapshots: Vec<SnapshotDefinition>,

    #[serde(default, deserialize_with = "null_as_empty")]
    pub analyses: Vec<PropertiesEntry>,

    /// Properties of singular tests.
    #[serde(default, deserialize_with = "null_as_empty")]
    pub data_tests: Vec<PropertiesEntry>,

    /// The former name of `data_tests`. dbt reads both.
    #[serde(default, deserialize_with = "null_as_empty")]
    pub tests: Vec<PropertiesEntry>,

    #[serde(default, deserialize_with = "null_as_empty")]
    pub exposures: Vec<ExposureDefinition>,

    #[serde(default, deserialize_with = "null_as_empty")]
    pub semantic_models: Vec<SemanticModelDefinition>,

    #[serde(default, deserialize_with = "null_as_empty")]
    pub metrics: Vec<MetricDefinition>,

    #[serde(default, deserialize_with = "null_as_empty")]
    pub saved_queries: Vec<SavedQueryDefinition>,
}

/// An entry giving properties to a resource that a file defines.
#[derive(Debug, Deserialize, Clone)]
pub struct PropertiesEntry {
    pub name: String,
    #[serde(default)]
    pub config: Option<EnabledConfig>,
}

/// The `config:` of an entry, of which only `enabled` is read.
#[derive(Debug, Deserialize, Clone)]
pub struct EnabledConfig {
    /// As written: a boolean, or a string that may hold Jinja.
    #[serde(default)]
    pub enabled: Option<serde_json::Value>,
}

impl EnabledConfig {
    /// The `enabled` that `config` sets, if any.
    pub fn value(config: &Option<Self>) -> Option<&serde_json::Value> {
        config.as_ref()?.enabled.as_ref()
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct SourceDefinition {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub config: Option<EnabledConfig>,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub tables: Vec<SourceTable>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct SourceTable {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// Config of this table, over the source's.
    #[serde(default)]
    pub config: Option<EnabledConfig>,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub columns: Vec<ColumnDefinition>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct ColumnDefinition {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(flatten, deserialize_with = "column_tests")]
    pub tests: Vec<TestDefinition>,
}

/// Tests can be either a string or a map.
/// Complex variants are deserialized into `serde_json::Value` because serde-saphyr
/// has no intermediate Value type. This is safe for dbt schema files which use
/// JSON-compatible YAML.
#[derive(Debug, Deserialize, Clone)]
#[serde(untagged)]
pub enum TestDefinition {
    Simple(String),
    Complex(serde_json::Value),
}

impl TestDefinition {
    /// Extract the test name from either variant.
    ///
    /// - `Simple("not_null")` → `"not_null"`
    /// - `Complex({"unique": {...}})` → `"unique"`
    /// - `Complex({"name": "custom", "test_name": "accepted_values", ...})` → `"accepted_values"`
    pub fn test_name(&self) -> Option<&str> {
        match self {
            TestDefinition::Simple(s) => Some(s.as_str()),
            TestDefinition::Complex(v) => {
                let obj = v.as_object()?;
                // Alternative format: {"name": "...", "test_name": "accepted_values", ...}
                if let Some(tn) = obj.get("test_name").and_then(|v| v.as_str()) {
                    return Some(tn);
                }
                // Standard format: single-key map like {"unique": {...}}
                // Note: serde_json::Map uses BTreeMap, so keys() is alphabetically ordered.
                // Skip objects that only have meta-keys (name/config/arguments).
                for key in obj.keys() {
                    if !matches!(key.as_str(), "config" | "arguments" | "name") {
                        return Some(key.as_str());
                    }
                }
                None
            }
        }
    }

    /// The mapping that holds the arguments and config of a test given as
    /// one: `{test_name: {arguments, config, ...}}`, or the flat form with
    /// `test_name:` beside them.
    pub fn body(&self) -> Option<&serde_json::Map<String, serde_json::Value>> {
        let TestDefinition::Complex(value) = self else {
            return None;
        };
        let definition = value.as_object()?;
        match self.test_name() {
            Some(name) if !definition.contains_key("test_name") => {
                definition.get(name)?.as_object()
            }
            _ => Some(definition),
        }
    }

    /// The `enabled` the test sets, in its `config` or beside it.
    pub fn enabled(&self) -> Option<&serde_json::Value> {
        let body = self.body()?;
        body.get("config")
            .and_then(|config| config.get("enabled"))
            .or_else(|| body.get("enabled"))
    }
}

/// Normalize a serde_json::Value version field to a canonical string.
/// JSON integer and float values are normalized without trailing fractional
/// parts (2.0 → "2"). String values are parsed as i64 when possible (so
/// "2" normalizes to "2" consistently with a YAML integer `2`); otherwise
/// the string is returned as-is. This matches dbt-core's int-or-string
/// version semantics and avoids f64 precision loss on large integers.
fn version_value_to_str(v: &serde_json::Value) -> String {
    if let Some(n) = v.as_i64() {
        return n.to_string();
    }
    if let Some(n) = v.as_u64() {
        return n.to_string();
    }
    if let Some(f) = v.as_f64() {
        // Reached only for JSON floats; serde_json stores integers as i64/u64
        // (handled above), so NaN/Inf cannot arise from valid JSON input.
        // dbt-core uses f32 for version comparison, so f64 is already more
        // precise than the reference implementation.
        return if f.fract() == 0.0 {
            (f as i64).to_string()
        } else {
            f.to_string()
        };
    }
    if let Some(s) = v.as_str() {
        if let Ok(n) = s.parse::<i64>() {
            return n.to_string();
        }
        return s.to_string();
    }
    v.to_string()
}

/// A single entry in the `versions:` list of a model definition.
#[derive(Debug, Deserialize, Clone)]
pub struct VersionSpec {
    pub v: serde_json::Value,
    /// SQL file stem override (defaults to `{model_name}_v{v}`)
    #[serde(default)]
    pub defined_in: Option<String>,
    /// Config of this version, over the model's.
    #[serde(default)]
    pub config: Option<ModelConfig>,
}

impl VersionSpec {
    /// Return the version number formatted as a string (e.g. `"1"`, `"2"`).
    pub fn v_str(&self) -> String {
        version_value_to_str(&self.v)
    }

    /// Return the SQL file stem for this version.
    /// Falls back to `{model_name}_v{v}` when `defined_in` is not set.
    pub fn sql_stem(&self, model_name: &str) -> String {
        self.defined_in
            .clone()
            .unwrap_or_else(|| format!("{}_v{}", model_name, self.v_str()))
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct ModelDefinition {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub columns: Vec<ColumnDefinition>,
    #[serde(default)]
    pub config: Option<ModelConfig>,
    /// dbt Fusion 2.0.15 rejects every `tags` written directly under a model
    /// with `UnusedConfigKey` (dbt1060). It reads `config.tags`, which may
    /// also be one string or empty. dlin still reads a list here, `[]`
    /// included, but not one string or an empty value.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Model-level tests (not attached to a specific column)
    #[serde(flatten, deserialize_with = "model_tests")]
    pub tests: Vec<TestDefinition>,
    /// Versioned model definitions (dbt v1.5+)
    #[serde(default, deserialize_with = "null_as_empty")]
    pub versions: Vec<VersionSpec>,
    /// Latest version used when ref('name') is called without version= kwarg
    #[serde(default)]
    pub latest_version: Option<serde_json::Value>,
}

impl ModelDefinition {
    /// Return the version string used for `latest_version`, or derive it from
    /// the `versions` list when `latest_version` is unset.
    ///
    /// Inference mirrors dbt-core: if all versions parse as numbers, use the
    /// largest; otherwise fall back to the lexicographically greatest string.
    pub fn resolved_latest_version_str(&self) -> Option<String> {
        if let Some(lv) = &self.latest_version {
            return Some(version_value_to_str(lv));
        }
        if self.versions.is_empty() {
            return None;
        }
        let strs: Vec<String> = self.versions.iter().map(|v| v.v_str()).collect();
        let numerics: Vec<i64> = strs.iter().filter_map(|s| s.parse().ok()).collect();
        if numerics.len() == strs.len() {
            // All versions are integers: use the largest. i64 is intentionally
            // used here — dbt-core itself compares via f32 (losing precision
            // above 2^24 ≈ 16.7M), so i64 is already far more robust than the
            // reference implementation.
            numerics.into_iter().max().map(|n| n.to_string())
        } else {
            strs.into_iter().max()
        }
    }
}

#[derive(Debug, Deserialize, Clone, Default)]
pub struct ModelConfig {
    #[serde(default)]
    pub materialized: Option<String>,
    #[serde(default, deserialize_with = "string_or_list")]
    pub tags: Vec<String>,
    /// As written: a boolean, or a string that may hold Jinja.
    #[serde(default)]
    pub enabled: Option<serde_json::Value>,
}

/// YAML-only snapshot definition (dbt v1.9+).
/// When no `.sql` file exists for the snapshot, the graph node is built from this.
#[derive(Debug, Deserialize, Clone)]
pub struct SnapshotDefinition {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// Upstream relation, e.g. `ref('model_name')`.
    #[serde(default)]
    pub relation: Option<String>,
    #[serde(default)]
    pub config: Option<EnabledConfig>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct ExposureDefinition {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(rename = "type", default)]
    pub exposure_type: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub maturity: Option<String>,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub config: Option<EnabledConfig>,
    #[serde(default)]
    pub owner: Option<ExposureOwner>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct ExposureOwner {
    pub name: Option<String>,
    #[serde(default, deserialize_with = "joined_strings")]
    pub email: Option<String>,
}

/// A semantic model definition (dbt Semantic Layer)
#[derive(Debug, Deserialize, Clone)]
pub struct SemanticModelDefinition {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    /// The upstream dbt model as a ref() string, e.g. "ref('orders')"
    #[serde(default)]
    pub model: Option<String>,
    /// Measure names defined by this semantic model (used to resolve metric edges)
    #[serde(default, deserialize_with = "null_as_empty")]
    pub measures: Vec<MeasureDefinition>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct MeasureDefinition {
    pub name: String,
}

/// A metric definition (dbt Semantic Layer)
#[derive(Debug, Deserialize, Clone)]
pub struct MetricDefinition {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    /// Raw type_params blob — used to extract measure/metric references
    /// without needing to model the full metric type hierarchy.
    #[serde(default)]
    pub type_params: Option<serde_json::Value>,
    /// Conversion metric: the base metric to track (top-level field, not inside type_params).
    #[serde(default)]
    pub base_metric: Option<serde_json::Value>,
    /// Conversion metric: the conversion event metric (top-level field, not inside type_params).
    #[serde(default)]
    pub conversion_metric: Option<serde_json::Value>,
    /// Cumulative metric: the input metric to accumulate (top-level field, not inside type_params).
    #[serde(default)]
    pub input_metric: Option<serde_json::Value>,
}

impl MetricDefinition {
    fn name_ref(value: &serde_json::Value) -> Option<&str> {
        value
            .as_str()
            .or_else(|| value.get("name").and_then(|n| n.as_str()))
    }

    /// Extract all measure names this metric references.
    ///
    /// Covers all metric types that reference measures directly:
    /// - Simple: `type_params.measure`
    /// - Conversion: `type_params.base_measure`, `type_params.conversion_measure`
    pub fn measure_refs(&self) -> Vec<&str> {
        let Some(p) = &self.type_params else {
            return vec![];
        };
        let mut refs = vec![];
        for field in &["measure", "base_measure", "conversion_measure"] {
            if let Some(v) = p.get(field)
                && let Some(name) = Self::name_ref(v)
            {
                refs.push(name);
            }
        }
        refs
    }

    /// Extract metric names this metric depends on (Ratio/Derived/Conversion/Cumulative).
    pub fn metric_refs(&self) -> Vec<&str> {
        let mut refs = vec![];
        // Ratio: numerator / denominator are inside type_params
        if let Some(p) = &self.type_params {
            for field in &["numerator", "denominator"] {
                if let Some(v) = p.get(field)
                    && let Some(name) = Self::name_ref(v)
                {
                    refs.push(name);
                }
            }
            // Derived: input_metrics/metrics: [{name: ...}, ...] or strings
            for field in &["input_metrics", "metrics"] {
                if let Some(arr) = p.get(field).and_then(|v| v.as_array()) {
                    for item in arr {
                        if let Some(name) = Self::name_ref(item) {
                            refs.push(name);
                        }
                    }
                }
            }
        }
        // Conversion: base_metric / conversion_metric are top-level metric fields
        for v in [&self.base_metric, &self.conversion_metric]
            .into_iter()
            .flatten()
        {
            if let Some(name) = Self::name_ref(v) {
                refs.push(name);
            }
        }
        // Cumulative: input_metric is a top-level metric field
        if let Some(v) = &self.input_metric
            && let Some(name) = Self::name_ref(v)
        {
            refs.push(name);
        }
        refs
    }
}

/// A saved query definition (dbt Semantic Layer)
#[derive(Debug, Deserialize, Clone)]
pub struct SavedQueryDefinition {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub query_params: Option<SavedQueryQueryParams>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct SavedQueryQueryParams {
    #[serde(default, deserialize_with = "null_as_empty")]
    pub metrics: Vec<String>,
}

/// Parse a schema YAML file
pub fn parse_schema_file(
    content: &str,
    path: Option<&std::path::Path>,
) -> anyhow::Result<SchemaFile> {
    let location = path
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "<input>".to_string());
    super::yaml_from_str(content, &location)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_empty_top_level_lists() {
        let yaml = r#"
seeds:
sources:
models:
  - name: orders
"#;
        let schema = parse_schema_file(yaml, None).unwrap();
        assert!(schema.seeds.is_empty() && schema.sources.is_empty());
        assert_eq!(schema.models[0].name, "orders");
    }

    #[test]
    fn test_parse_empty_lists_of_entries() {
        let yaml = r#"
models:
  - name: a
    columns:
    tests:
    versions:
  - name: b
    data_tests:
    columns:
      - name: id
        tests:
      - name: id2
        data_tests:
sources:
  - name: r
    tables:
  - name: s
    tables:
      - name: t
        columns:
exposures:
  - name: e
    depends_on:
semantic_models:
  - name: m
    measures:
saved_queries:
  - name: q
    query_params:
      metrics:
"#;
        let schema = parse_schema_file(yaml, None).unwrap();
        assert!(schema.models[0].columns.is_empty() && schema.models[0].versions.is_empty());
        assert!(schema.models[0].tests.is_empty() && schema.models[1].tests.is_empty());
        assert!(schema.models[1].columns.iter().all(|c| c.tests.is_empty()));
        assert!(schema.sources[0].tables.is_empty());
        assert!(schema.sources[1].tables[0].columns.is_empty());
        assert!(schema.exposures[0].depends_on.is_empty());
        assert!(schema.semantic_models[0].measures.is_empty());
        let query = schema.saved_queries[0].query_params.as_ref().unwrap();
        assert!(query.metrics.is_empty());
    }

    #[test]
    fn test_parse_config_tags() {
        let tags = |tags: &str| {
            let yaml = format!("models: [{{name: a, config: {{tags: {tags}}}}}]");
            parse_schema_file(&yaml, None).map(|mut schema| {
                let model = schema.models.remove(0);
                model.config.unwrap().tags
            })
        };
        assert_eq!(tags("x").unwrap(), ["x"]);
        assert_eq!(tags("[x, y]").unwrap(), ["x", "y"]);
        assert!(tags("null").unwrap().is_empty());
        // dbt rejects these.
        for invalid in ["1", "true", "[1]", "[null]", "{a: b}"] {
            assert!(tags(invalid).is_err(), "{invalid}");
        }

        let yaml = "models: [{name: a, versions: [{v: 1, config: {tags: x}}]}]";
        let schema = parse_schema_file(yaml, None).unwrap();
        let config = schema.models[0].versions[0].config.as_ref().unwrap();
        assert_eq!(config.tags, ["x"]);
    }

    /// dbt rejects an entry with both names of the key, except that an empty
    /// `tests:` list of a model counts as absent.
    #[test]
    fn test_parse_tests_and_data_tests_of_one_entry() {
        let model = |tests: &str| {
            parse_schema_file(&format!("models: [{{name: a, {tests}}}]"), None)
                .map(|schema| schema.models[0].tests.len())
        };
        assert_eq!(model("tests: [], data_tests: [t]").unwrap(), 1);
        assert_eq!(model("tests: null, data_tests: [t]").unwrap(), 1);
        assert_eq!(model("tests: [t], data_tests: null").unwrap(), 1);
        assert!(model("tests: [t], data_tests: []").is_err());

        let column = |tests: &str| {
            parse_schema_file(
                &format!("models: [{{name: a, columns: [{{name: id, {tests}}}]}}]"),
                None,
            )
            .map(|schema| schema.models[0].columns[0].tests.len())
        };
        assert_eq!(column("tests: [t], data_tests: null").unwrap(), 1);
        assert!(column("tests: [], data_tests: [t]").is_err());
        assert!(column("tests: [t], data_tests: [t]").is_err());
    }

    #[test]
    fn test_parse_exposure_owner_emails() {
        let email = |email: &str| {
            let yaml = format!("exposures: [{{name: e, owner: {{name: x, email: {email}}}}}]");
            let mut schema = parse_schema_file(&yaml, None).unwrap();
            schema.exposures.remove(0).owner.unwrap().email
        };
        assert_eq!(email("a@example.com").as_deref(), Some("a@example.com"));
        assert_eq!(
            email("[a@example.com, b@example.com]").as_deref(),
            Some("a@example.com, b@example.com")
        );
        assert_eq!(email("null"), None);
    }

    #[test]
    fn test_parse_sources() {
        let yaml = r#"
sources:
  - name: raw
    description: Raw data from the warehouse
    tables:
      - name: orders
        description: Raw orders table
      - name: customers
"#;
        let schema = parse_schema_file(yaml, None).unwrap();
        assert_eq!(schema.sources.len(), 1);
        assert_eq!(schema.sources[0].name, "raw");
        assert_eq!(schema.sources[0].tables.len(), 2);
        assert_eq!(schema.sources[0].tables[0].name, "orders");
    }

    #[test]
    fn test_parse_models_with_data_tests() {
        let yaml = r#"
models:
  - name: stg_orders
    description: Staged orders
    columns:
      - name: order_id
        data_tests:
          - not_null
          - unique
"#;
        let schema = parse_schema_file(yaml, None).unwrap();
        assert_eq!(schema.models.len(), 1);
        assert_eq!(schema.models[0].name, "stg_orders");
        assert_eq!(schema.models[0].columns.len(), 1);
        assert_eq!(schema.models[0].columns[0].tests.len(), 2);
    }

    #[test]
    fn test_parse_models_with_legacy_tests_key() {
        let yaml = r#"
models:
  - name: stg_orders
    columns:
      - name: order_id
        tests:
          - not_null
          - unique
"#;
        let schema = parse_schema_file(yaml, None).unwrap();
        assert_eq!(schema.models[0].columns[0].tests.len(), 2);
    }

    #[test]
    fn test_parse_data_tests_all_formats() {
        let yaml = r#"
models:
  - name: orders
    columns:
      - name: order_id
        data_tests:
          - not_null
          - unique:
              config:
                where: "order_id > 21"
      - name: status
        data_tests:
          - accepted_values:
              arguments:
                values:
                  - placed
                  - shipped
                  - completed
                  - returned
              config:
                severity: warn
      - name: customer_id
        data_tests:
          - relationships:
              arguments:
                to: ref('customers')
                field: id
          - name: custom_test_name
            test_name: accepted_values
            arguments:
              values:
                - 1
                - 2
                - 3
            config:
              where: "order_date = current_date"
"#;
        let schema = parse_schema_file(yaml, None).unwrap();
        let model = &schema.models[0];
        assert_eq!(model.columns.len(), 3);

        // Simple + map with config
        assert_eq!(model.columns[0].tests.len(), 2);
        assert!(
            matches!(model.columns[0].tests[0], TestDefinition::Simple(ref s) if s == "not_null")
        );
        assert!(matches!(
            model.columns[0].tests[1],
            TestDefinition::Complex(_)
        ));

        // accepted_values with arguments + config
        assert_eq!(model.columns[1].tests.len(), 1);
        assert!(matches!(
            model.columns[1].tests[0],
            TestDefinition::Complex(_)
        ));

        // relationships + alternative name/test_name format
        assert_eq!(model.columns[2].tests.len(), 2);
        assert!(matches!(
            model.columns[2].tests[0],
            TestDefinition::Complex(_)
        ));
        assert!(matches!(
            model.columns[2].tests[1],
            TestDefinition::Complex(_)
        ));
    }

    #[test]
    fn test_parse_exposures() {
        let yaml = r#"
exposures:
  - name: weekly_report
    description: Weekly business report
    type: dashboard
    depends_on:
      - ref('orders')
      - ref('customers')
    owner:
      name: Data Team
      email: data@example.com
"#;
        let schema = parse_schema_file(yaml, None).unwrap();
        assert_eq!(schema.exposures.len(), 1);
        assert_eq!(schema.exposures[0].name, "weekly_report");
        assert_eq!(schema.exposures[0].depends_on.len(), 2);
    }

    #[test]
    fn test_parse_duplicate_mapping_keys() {
        // Duplicate mapping keys (same key at same level) should be tolerated
        // with last-value-wins, matching PyYAML behavior.
        let yaml = r#"
sources:
  - name: raw
    tables:
      - name: orders
sources:
  - name: other
    tables:
      - name: users
"#;
        let schema = parse_schema_file(yaml, None).unwrap();
        // Last value wins: "other" source replaces "raw"
        assert_eq!(schema.sources.len(), 1);
        assert_eq!(schema.sources[0].name, "other");
    }

    #[test]
    fn test_empty_file() {
        let yaml = "";
        let schema = parse_schema_file(yaml, None).unwrap();
        assert!(schema.sources.is_empty());
        assert!(schema.models.is_empty());
        assert!(schema.snapshots.is_empty());
        assert!(schema.exposures.is_empty());
    }

    #[test]
    fn test_parse_yaml_only_snapshots() {
        let yaml = r#"
snapshots:
  - name: snap_orders
    description: Orders snapshot
    relation: ref('stg_orders')
  - name: snap_customers
    relation: ref('stg_customers', version=2)
  - name: snap_no_relation
    description: Snapshot without upstream relation
"#;
        let schema = parse_schema_file(yaml, None).unwrap();
        assert_eq!(schema.snapshots.len(), 3);
        assert_eq!(schema.snapshots[0].name, "snap_orders");
        assert_eq!(
            schema.snapshots[0].description.as_deref(),
            Some("Orders snapshot")
        );
        assert_eq!(
            schema.snapshots[0].relation.as_deref(),
            Some("ref('stg_orders')")
        );
        assert_eq!(schema.snapshots[1].name, "snap_customers");
        assert_eq!(
            schema.snapshots[1].relation.as_deref(),
            Some("ref('stg_customers', version=2)")
        );
        assert!(schema.snapshots[2].relation.is_none());
    }

    #[test]
    fn test_parse_versioned_model() {
        let yaml = r#"
models:
  - name: my_model
    description: A versioned model
    latest_version: 2
    versions:
      - v: 1
      - v: 2
        defined_in: my_model_custom
"#;
        let schema = parse_schema_file(yaml, None).unwrap();
        assert_eq!(schema.models.len(), 1);
        let m = &schema.models[0];
        assert_eq!(m.name, "my_model");
        assert_eq!(m.versions.len(), 2);
        assert_eq!(m.versions[0].v_str(), "1");
        assert_eq!(m.versions[0].sql_stem("my_model"), "my_model_v1");
        assert_eq!(m.versions[1].v_str(), "2");
        assert_eq!(m.versions[1].sql_stem("my_model"), "my_model_custom");
        assert_eq!(m.resolved_latest_version_str().as_deref(), Some("2"));
    }

    #[test]
    fn test_versioned_model_infers_latest_from_max_v() {
        let yaml = r#"
models:
  - name: orders
    versions:
      - v: 1
      - v: 3
      - v: 2
"#;
        let schema = parse_schema_file(yaml, None).unwrap();
        let m = &schema.models[0];
        assert_eq!(m.resolved_latest_version_str().as_deref(), Some("3"));
    }

    #[test]
    fn test_versioned_model_infers_latest_from_quoted_v() {
        let yaml = r#"
models:
  - name: orders
    versions:
      - v: "1"
      - v: "3"
      - v: "2"
"#;
        let schema = parse_schema_file(yaml, None).unwrap();
        let m = &schema.models[0];
        assert_eq!(m.resolved_latest_version_str().as_deref(), Some("3"));
    }

    #[test]
    fn test_v_str_normalizes_quoted_numeric() {
        // v: "2" (quoted string) must produce the same ID as v: 2 (YAML integer)
        // so that v_str() and resolved_latest_version_str() stay consistent.
        let quoted = VersionSpec {
            v: serde_json::Value::String("2".to_string()),
            defined_in: None,
            config: None,
        };
        assert_eq!(quoted.v_str(), "2");

        // Quoted integer larger than 1 also normalizes correctly
        let quoted_large = VersionSpec {
            v: serde_json::Value::String("10".to_string()),
            defined_in: None,
            config: None,
        };
        assert_eq!(quoted_large.v_str(), "10");

        // Non-numeric string is returned as-is
        let non_numeric = VersionSpec {
            v: serde_json::Value::String("alpha".to_string()),
            defined_in: None,
            config: None,
        };
        assert_eq!(non_numeric.v_str(), "alpha");

        // Large integer string must not lose precision through f64 conversion
        // (9007199254740993 = 2^53 + 1, which f64 cannot represent exactly)
        let large_int = VersionSpec {
            v: serde_json::Value::String("9007199254740993".to_string()),
            defined_in: None,
            config: None,
        };
        assert_eq!(large_int.v_str(), "9007199254740993");

        // JSON Number stored as u64 (> i64::MAX) must not lose precision via f64
        let u64_num = VersionSpec {
            v: serde_json::Value::Number(serde_json::Number::from(i64::MAX as u64 + 1)),
            defined_in: None,
            config: None,
        };
        assert_eq!(u64_num.v_str(), (i64::MAX as u64 + 1).to_string());
    }

    #[test]
    fn test_unversioned_model_has_empty_versions() {
        let yaml = r#"
models:
  - name: plain_model
    description: Not versioned
"#;
        let schema = parse_schema_file(yaml, None).unwrap();
        let m = &schema.models[0];
        assert!(m.versions.is_empty());
        assert!(m.latest_version.is_none());
        assert!(m.resolved_latest_version_str().is_none());
    }

    #[test]
    fn test_test_name_extraction() {
        // Simple string test
        let simple = TestDefinition::Simple("not_null".to_string());
        assert_eq!(simple.test_name(), Some("not_null"));

        // Complex single-key map: {"unique": {"config": ...}}
        let complex_single = TestDefinition::Complex(serde_json::json!({
            "unique": {"config": {"where": "id > 0"}}
        }));
        assert_eq!(complex_single.test_name(), Some("unique"));

        // Complex with test_name field: {"name": "custom", "test_name": "accepted_values", ...}
        let complex_named = TestDefinition::Complex(serde_json::json!({
            "name": "custom_test_name",
            "test_name": "accepted_values",
            "arguments": {"values": [1, 2]}
        }));
        assert_eq!(complex_named.test_name(), Some("accepted_values"));

        // Complex relationships test
        let relationships = TestDefinition::Complex(serde_json::json!({
            "relationships": {"arguments": {"to": "ref('customers')", "field": "id"}}
        }));
        assert_eq!(relationships.test_name(), Some("relationships"));

        // Edge case: {"name": "something"} without test_name should return None
        let name_only = TestDefinition::Complex(serde_json::json!({"name": "something"}));
        assert_eq!(name_only.test_name(), None);
    }

    #[test]
    fn test_parse_semantic_models() {
        let yaml = r#"
semantic_models:
  - name: orders
    description: Order semantic model
    model: ref('orders')
    measures:
      - name: order_total
      - name: order_count
    dimensions:
      - name: ordered_at
        type: time
"#;
        let schema = parse_schema_file(yaml, None).unwrap();
        assert_eq!(schema.semantic_models.len(), 1);
        let sm = &schema.semantic_models[0];
        assert_eq!(sm.name, "orders");
        assert_eq!(sm.description.as_deref(), Some("Order semantic model"));
        assert_eq!(sm.model.as_deref(), Some("ref('orders')"));
        assert_eq!(sm.measures.len(), 2);
        assert_eq!(sm.measures[0].name, "order_total");
        assert_eq!(sm.measures[1].name, "order_count");
    }

    #[test]
    fn test_parse_metrics_simple() {
        let yaml = r#"
metrics:
  - name: order_total
    label: Order Total
    description: Sum of orders
    type: simple
    type_params:
      measure: order_total
"#;
        let schema = parse_schema_file(yaml, None).unwrap();
        assert_eq!(schema.metrics.len(), 1);
        let m = &schema.metrics[0];
        assert_eq!(m.name, "order_total");
        assert_eq!(m.label.as_deref(), Some("Order Total"));
        assert_eq!(m.measure_refs(), vec!["order_total"]);
        assert!(m.metric_refs().is_empty());
    }

    #[test]
    fn test_parse_metrics_simple_with_object_measure() {
        let yaml = r#"
metrics:
  - name: order_total
    type: simple
    type_params:
      measure:
        name: order_total
        fill_nulls_with: 0
"#;
        let schema = parse_schema_file(yaml, None).unwrap();
        let m = &schema.metrics[0];
        assert_eq!(m.measure_refs(), vec!["order_total"]);
        assert!(m.metric_refs().is_empty());
    }

    #[test]
    fn test_parse_metrics_ratio() {
        let yaml = r#"
metrics:
  - name: revenue_per_order
    type: ratio
    type_params:
      numerator: revenue
      denominator: orders
"#;
        let schema = parse_schema_file(yaml, None).unwrap();
        let m = &schema.metrics[0];
        assert!(m.measure_refs().is_empty());
        let refs = m.metric_refs();
        assert!(refs.contains(&"revenue"));
        assert!(refs.contains(&"orders"));
    }

    #[test]
    fn test_parse_metrics_derived_with_input_metrics_and_metrics() {
        let yaml = r#"
metrics:
  - name: pct_change
    type: derived
    type_params:
      input_metrics:
        - name: revenue
        - orders
      metrics:
        - name: margin
        - customer_count
"#;
        let schema = parse_schema_file(yaml, None).unwrap();
        let m = &schema.metrics[0];
        assert!(m.measure_refs().is_empty());
        let refs = m.metric_refs();
        assert!(refs.contains(&"revenue"));
        assert!(refs.contains(&"orders"));
        assert!(refs.contains(&"margin"));
        assert!(refs.contains(&"customer_count"));
    }

    #[test]
    fn test_parse_metrics_conversion_measure() {
        let yaml = r#"
metrics:
  - name: visitors_who_bought
    type: conversion
    type_params:
      base_measure:
        name: visitors
      conversion_measure:
        name: buyers
      entity: user
"#;
        let schema = parse_schema_file(yaml, None).unwrap();
        let m = &schema.metrics[0];
        let refs = m.measure_refs();
        assert!(
            refs.contains(&"visitors"),
            "base_measure should be included"
        );
        assert!(
            refs.contains(&"buyers"),
            "conversion_measure should be included"
        );
        assert!(m.metric_refs().is_empty());
    }

    #[test]
    fn test_parse_metrics_conversion_metric() {
        let yaml = r#"
metrics:
  - name: visit_to_purchase
    type: conversion
    base_metric: visits
    conversion_metric:
      name: purchases
      filter: "{{ Dimension('user__country') }} = 'US'"
    entity: user
    window: 7 days
"#;
        let schema = parse_schema_file(yaml, None).unwrap();
        let m = &schema.metrics[0];
        assert!(m.measure_refs().is_empty());
        let refs = m.metric_refs();
        assert!(
            refs.contains(&"visits"),
            "base_metric (string) should be in metric_refs"
        );
        assert!(
            refs.contains(&"purchases"),
            "conversion_metric (object) should be in metric_refs"
        );
    }

    #[test]
    fn test_parse_metrics_cumulative_input_metric() {
        let yaml = r#"
metrics:
  - name: cumulative_revenue
    type: cumulative
    input_metric: revenue
    window: 1 month
"#;
        let schema = parse_schema_file(yaml, None).unwrap();
        let m = &schema.metrics[0];
        assert!(m.measure_refs().is_empty());
        let refs = m.metric_refs();
        assert!(
            refs.contains(&"revenue"),
            "input_metric should be in metric_refs"
        );
    }

    #[test]
    fn test_parse_saved_queries() {
        let yaml = r#"
saved_queries:
  - name: order_metrics
    description: Key order metrics
    query_params:
      metrics:
        - orders
        - order_total
        - food_orders
"#;
        let schema = parse_schema_file(yaml, None).unwrap();
        assert_eq!(schema.saved_queries.len(), 1);
        let sq = &schema.saved_queries[0];
        assert_eq!(sq.name, "order_metrics");
        assert_eq!(sq.description.as_deref(), Some("Key order metrics"));
        let metrics = sq.query_params.as_ref().unwrap().metrics.as_slice();
        assert_eq!(metrics, &["orders", "order_total", "food_orders"]);
    }

    #[test]
    fn test_parse_full_semantic_layer_yaml() {
        // Simulates a real jaffle-shop style YAML with all three semantic layer blocks
        let yaml = r#"
models:
  - name: orders
    description: Orders table

semantic_models:
  - name: orders
    model: ref('orders')
    measures:
      - name: order_count
      - name: order_total

metrics:
  - name: orders
    type: simple
    type_params:
      measure: order_count
  - name: order_total
    type: simple
    type_params:
      measure: order_total

saved_queries:
  - name: order_kpis
    query_params:
      metrics:
        - orders
        - order_total
"#;
        let schema = parse_schema_file(yaml, None).unwrap();
        assert_eq!(schema.models.len(), 1);
        assert_eq!(schema.semantic_models.len(), 1);
        assert_eq!(schema.metrics.len(), 2);
        assert_eq!(schema.saved_queries.len(), 1);
        assert_eq!(
            schema.saved_queries[0]
                .query_params
                .as_ref()
                .unwrap()
                .metrics
                .len(),
            2
        );
    }
}
