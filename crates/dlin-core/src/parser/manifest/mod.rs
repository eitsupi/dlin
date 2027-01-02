use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use anyhow::Result;
use serde::Deserialize;

use crate::graph::types::*;

/// Metadata section of manifest.json
#[derive(Debug, Default, Deserialize)]
pub struct ManifestMetadata {
    pub project_name: Option<String>,
    /// dbt adapter type (e.g. "postgres", "bigquery", "snowflake") — present in dbt >=1.x manifests.
    pub adapter_type: Option<String>,
    /// The exact schema URI emitted by dbt (for example, `.../manifest/v12/manifest.json`).
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    pub dbt_schema_version: Option<String>,
    /// The exact dbt version string emitted by dbt.
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    pub dbt_version: Option<String>,
    /// Numeric schema version extracted from [`dbt_schema_version`], when possible.
    #[serde(skip)]
    pub dbt_schema_version_number: Option<u32>,
}

fn deserialize_optional_string<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| value.as_str().map(ToOwned::to_owned)))
}

/// Top-level manifest.json structure
#[derive(Debug, Default, Deserialize)]
pub struct Manifest {
    /// Metadata about the manifest (dbt version, project name, etc.)
    #[serde(default)]
    pub metadata: ManifestMetadata,
    /// Nodes keyed by unique_id (models, seeds, snapshots, tests, analyses)
    #[serde(default)]
    pub nodes: HashMap<String, ManifestNode>,
    /// Sources keyed by unique_id
    #[serde(default)]
    pub sources: HashMap<String, ManifestSource>,
    /// Exposures keyed by unique_id
    #[serde(default)]
    pub exposures: HashMap<String, ManifestExposure>,
    /// Semantic models keyed by unique_id (dbt Semantic Layer)
    #[serde(default)]
    pub semantic_models: HashMap<String, ManifestSemanticModel>,
    /// Metrics keyed by unique_id (dbt Semantic Layer)
    #[serde(default)]
    pub metrics: HashMap<String, ManifestMetric>,
    /// Saved queries keyed by unique_id (dbt Semantic Layer)
    #[serde(default)]
    pub saved_queries: HashMap<String, ManifestSavedQuery>,
    /// Additional dbt resource maps retained without requiring a typed model.
    #[serde(default)]
    pub macros: HashMap<String, serde_json::Value>,
    #[serde(default)]
    pub docs: HashMap<String, serde_json::Value>,
    #[serde(default)]
    pub groups: HashMap<String, serde_json::Value>,
    #[serde(default)]
    pub group_map: Option<HashMap<String, Vec<String>>>,
    #[serde(default)]
    pub selectors: HashMap<String, serde_json::Value>,
    #[serde(default)]
    pub parent_map: Option<HashMap<String, Vec<String>>>,
    #[serde(default)]
    pub child_map: Option<HashMap<String, Vec<String>>>,
    #[serde(default)]
    pub unit_tests: HashMap<String, serde_json::Value>,
    #[serde(default)]
    pub functions: HashMap<String, serde_json::Value>,
    /// Disabled nodes are grouped by resource type in dbt manifests.
    #[serde(default)]
    pub disabled: Option<HashMap<String, Vec<serde_json::Value>>>,
    /// Unknown top-level fields, flattened so forward-compatible data is not lost.
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
    /// Capability observations populated by the report loader.
    #[serde(skip)]
    pub capabilities: report::ManifestCapabilities,
}

/// Highest manifest schema version whose graph semantics are understood by
/// this parser.
pub(crate) const CURRENT_SUPPORTED_MANIFEST_SCHEMA_VERSION: u32 = 12;

/// Extract the numeric manifest schema version from dbt's schema URI.
pub(crate) fn parse_schema_number(schema: &str) -> Option<u32> {
    let segments = schema.split('/').collect::<Vec<_>>();
    let (resource, version) = match segments.as_slice() {
        [.., resource, version, filename]
            if *resource == "manifest" && *filename == "manifest.json" =>
        {
            (*resource, *version)
        }
        [.., resource, version_json] if *resource == "manifest" => {
            (*resource, version_json.strip_suffix(".json")?)
        }
        _ => return None,
    };
    if resource != "manifest" {
        return None;
    }
    version
        .strip_prefix('v')
        .filter(|number| {
            !number.is_empty() && number.chars().all(|character| character.is_ascii_digit())
        })
        .and_then(|number| number.parse().ok())
}

pub(crate) fn manifest_has_future_schema(manifest: &Manifest) -> bool {
    manifest
        .metadata
        .dbt_schema_version
        .as_deref()
        .and_then(parse_schema_number)
        .is_some_and(|number| number > CURRENT_SUPPORTED_MANIFEST_SCHEMA_VERSION)
}

/// A node entry in the manifest (model, seed, snapshot, test, analysis)
#[derive(Debug, Deserialize)]
pub struct ManifestNode {
    pub package_name: Option<String>,
    pub unique_id: String,
    pub name: String,
    #[serde(default)]
    pub alias: Option<String>,
    pub resource_type: String,
    #[serde(default)]
    pub depends_on: DependsOn,
    #[serde(default)]
    pub config: ManifestConfig,
    pub description: Option<String>,
    pub path: Option<String>,
    pub original_file_path: Option<String>,
    #[serde(default)]
    pub columns: indexmap::IndexMap<String, ManifestColumn>,
    pub compiled_code: Option<String>,
    #[serde(default)]
    pub database: Option<String>,
    #[serde(default)]
    pub schema: Option<String>,
    /// The relation as the adapter renders it in SQL, such as
    /// `"db"."schema"."orders"`. It has as many parts as the adapter
    /// qualifies relations with, which `database` and `schema` alone do not
    /// tell.
    #[serde(default)]
    pub relation_name: Option<String>,
}

/// A source entry in the manifest
#[derive(Debug, Deserialize)]
pub struct ManifestSource {
    pub package_name: Option<String>,
    pub unique_id: String,
    pub name: String,
    pub source_name: String,
    #[serde(default)]
    pub resource_type: String,
    pub description: Option<String>,
    pub path: Option<String>,
    pub original_file_path: Option<String>,
    #[serde(default)]
    pub columns: indexmap::IndexMap<String, ManifestColumn>,
    #[serde(default)]
    pub database: Option<String>,
    #[serde(default)]
    pub schema: Option<String>,
    #[serde(default)]
    pub identifier: Option<String>,
    /// The relation as the adapter renders it in SQL; see
    /// [`ManifestNode::relation_name`].
    #[serde(default)]
    pub relation_name: Option<String>,
}

/// A column entry in the manifest
#[derive(Debug, Deserialize)]
pub struct ManifestColumn {
    pub name: String,
    /// The `quote` setting from the column's YAML. `None` means it was not
    /// specified, which is distinct from an explicit `false`.
    #[serde(default)]
    pub quote: Option<bool>,
}

/// An exposure entry in the manifest
#[derive(Debug, Deserialize)]
pub struct ManifestExposure {
    pub package_name: Option<String>,
    pub unique_id: String,
    pub name: String,
    #[serde(default)]
    pub depends_on: DependsOn,
    pub description: Option<String>,
    pub label: Option<String>,
    #[serde(rename = "type")]
    pub exposure_type: Option<String>,
    pub url: Option<String>,
    pub maturity: Option<String>,
    pub owner: Option<ManifestExposureOwner>,
    /// The YAML file that defines the exposure, relative to the project.
    /// Unlike other resources, `path` is not read: dbt-core writes it
    /// relative to the directory the file was found in, so it is not a
    /// project path.
    pub original_file_path: Option<String>,
}

/// Owner information in a manifest exposure entry
#[derive(Debug, Deserialize)]
pub struct ManifestExposureOwner {
    pub name: Option<String>,
    /// dbt keeps the list of an owner with several addresses.
    #[serde(
        default,
        deserialize_with = "crate::parser::yaml_schema::joined_strings"
    )]
    pub email: Option<String>,
}

/// A semantic model entry in the manifest (dbt Semantic Layer)
#[derive(Debug, Deserialize)]
pub struct ManifestSemanticModel {
    pub package_name: Option<String>,
    pub unique_id: String,
    pub name: String,
    pub label: Option<String>,
    #[serde(default)]
    pub depends_on: DependsOn,
    pub description: Option<String>,
    pub path: Option<String>,
    pub original_file_path: Option<String>,
}

/// A metric entry in the manifest (dbt Semantic Layer)
#[derive(Debug, Deserialize)]
pub struct ManifestMetric {
    pub package_name: Option<String>,
    pub unique_id: String,
    pub name: String,
    pub label: Option<String>,
    #[serde(default)]
    pub depends_on: DependsOn,
    pub description: Option<String>,
    pub path: Option<String>,
    pub original_file_path: Option<String>,
}

/// A saved query entry in the manifest (dbt Semantic Layer)
#[derive(Debug, Deserialize)]
pub struct ManifestSavedQuery {
    pub package_name: Option<String>,
    pub unique_id: String,
    pub name: String,
    pub label: Option<String>,
    #[serde(default)]
    pub depends_on: DependsOn,
    pub description: Option<String>,
    pub path: Option<String>,
    pub original_file_path: Option<String>,
}

/// depends_on section with a list of node unique_ids
#[derive(Debug, Default, Deserialize)]
pub struct DependsOn {
    #[serde(default)]
    pub nodes: Vec<String>,
}

/// Config section for nodes
#[derive(Debug, Default, Deserialize)]
pub struct ManifestConfig {
    #[serde(default)]
    pub alias: Option<String>,
    pub materialized: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub contract: Option<ManifestContractConfig>,
    /// The field delimiter of a seed file, as its config resolves it.
    #[serde(default)]
    pub delimiter: Option<String>,
    /// Whether the seed materialization quotes its column identifiers.
    #[serde(default)]
    pub quote_columns: Option<bool>,
    /// As written. dbt keeps a test of a disabled model in `nodes` with
    /// `enabled: false`; a disabled model goes to `disabled` instead.
    #[serde(default)]
    pub enabled: Option<serde_json::Value>,
}

impl ManifestConfig {
    /// Whether the config disables the node. A missing value does not.
    pub fn disables(&self) -> bool {
        self.enabled == Some(serde_json::Value::Bool(false))
    }
}

/// The `contract` entry of a node config.
#[derive(Debug, Default, Deserialize)]
pub struct ManifestContractConfig {
    #[serde(default)]
    pub enforced: bool,
}

impl ManifestNode {
    /// The identifier of the node's relation: its alias, or else its name.
    pub fn identifier(&self) -> &str {
        self.alias
            .as_deref()
            .filter(|alias| !alias.is_empty())
            .or_else(|| {
                self.config
                    .alias
                    .as_deref()
                    .filter(|alias| !alias.is_empty())
            })
            .unwrap_or(&self.name)
    }
}

/// The classification used while translating dbt resources into graph nodes.
///
/// `NodeType::Model` is not a general fallback here. Unsupported kinds such
/// as operations remain Unknown rather than being presented as models.
/// Unsupported resources are retained by the manifest loader and diagnosed by the
/// report loader, but omitted from the graph. Dependencies whose target is not
/// represented in the graph are skipped, preserving the historical behavior.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ManifestResourceType {
    Known(NodeType),
    Unknown(String),
}

pub(crate) fn classify_resource_type(resource_type: &str) -> ManifestResourceType {
    match resource_type {
        "model" => ManifestResourceType::Known(NodeType::Model),
        // Column lineage separately checks raw resource_type == "model".
        "analysis" => ManifestResourceType::Known(NodeType::Analysis),
        "source" => ManifestResourceType::Known(NodeType::Source),
        "seed" => ManifestResourceType::Known(NodeType::Seed),
        "snapshot" => ManifestResourceType::Known(NodeType::Snapshot),
        "test" => ManifestResourceType::Known(NodeType::Test),
        "exposure" => ManifestResourceType::Known(NodeType::Exposure),
        "semantic_model" => ManifestResourceType::Known(NodeType::SemanticModel),
        "metric" => ManifestResourceType::Known(NodeType::Metric),
        "saved_query" => ManifestResourceType::Known(NodeType::SavedQuery),
        other => ManifestResourceType::Unknown(other.to_string()),
    }
}

fn simplify_unique_id(unique_id: &str, resource_type: &str) -> String {
    let parts: Vec<&str> = unique_id.split('.').collect();
    match resource_type {
        "source" => {
            if parts.len() >= 4 {
                format!("{}.{}.{}", parts[0], parts[2], parts[3])
            } else {
                unique_id.to_string()
            }
        }
        "test" => {
            if parts.len() >= 3 {
                format!("{}.{}", parts[0], parts[2])
            } else {
                unique_id.to_string()
            }
        }
        _ => {
            if parts.len() >= 3 {
                format!("{}.{}", parts[0], parts[2..].join("."))
            } else {
                unique_id.to_string()
            }
        }
    }
}

#[derive(Debug)]
struct ManifestGraphIdentity {
    canonical_id: String,
    alias: Option<String>,
}

impl ManifestGraphIdentity {
    fn from_resource(orig_id: &str, resource_type: &str) -> Self {
        let alias = simplify_unique_id(orig_id, resource_type);
        Self {
            canonical_id: orig_id.to_string(),
            alias: (alias != orig_id).then_some(alias),
        }
    }
}

mod report;
pub use report::*;
mod graph;
pub use graph::{
    ManifestGraphReport, build_graph_from_load_report, build_graph_from_manifest,
    build_graph_from_manifest_report, build_graph_from_manifest_strict,
    build_graph_from_parsed_manifest, build_graph_from_parsed_manifest_strict,
};
#[cfg(test)]
pub(crate) use graph::{infer_edge_type, non_empty_string};

/// Load and parse a manifest.json file without building a graph.
pub fn load_manifest(manifest_path: &Path) -> Result<Manifest> {
    let content =
        std::fs::read(manifest_path).map_err(|e| crate::error::DbtLineageError::FileReadError {
            path: manifest_path.to_path_buf(),
            source: e,
        })?;

    load_manifest_from_bytes(&content, manifest_path)
}

pub fn load_manifest_from_bytes(content: &[u8], manifest_path: &Path) -> Result<Manifest> {
    Ok(
        report::load_manifest_compat_from_bytes(content).map_err(|e| {
            crate::error::DbtLineageError::ArtifactParseError {
                path: manifest_path.to_path_buf(),
                source: e,
            }
        })?,
    )
}

/// Load a manifest and reject unsupported resource kinds.
///
/// [`load_manifest`] remains the compatibility/permissive API.  Consumers
/// that need to guarantee a complete graph can opt into this strict wrapper;
/// malformed artifacts and unsupported resource kinds are returned as errors.
pub fn load_manifest_strict(manifest_path: &Path) -> Result<Manifest> {
    let report = load_manifest_report(manifest_path)?;
    report.into_manifest_strict()
}

/// Parse manifest bytes using strict resource validation.
pub fn load_manifest_strict_from_bytes(content: &[u8], manifest_path: &Path) -> Result<Manifest> {
    load_manifest_report_from_bytes(content, manifest_path).into_manifest_strict()
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, Deserialize)]
pub struct ManifestFile {
    pub package: Option<String>,
    pub path: String,
}

pub fn resource_package<'a>(unique_id: &'a str, package: Option<&'a str>) -> Option<&'a str> {
    package.filter(|name| !name.is_empty()).or_else(|| {
        let (_, rest) = unique_id.split_once('.')?;
        let (owner, _) = rest.split_once('.')?;
        (!owner.is_empty()).then_some(owner)
    })
}

fn valid_unit_test(id: &str, value: &serde_json::Value) -> bool {
    let mut parts = id.splitn(3, '.');
    parts.next() == Some("unit_test")
        && parts.filter(|part| !part.is_empty()).count() == 2
        && value
            .get("resource_type")
            .and_then(serde_json::Value::as_str)
            == Some("unit_test")
        && value.get("unique_id").and_then(serde_json::Value::as_str) == Some(id)
}

impl Manifest {
    /// The node `unique_id` of `nodes`, unless its config disables it.
    pub fn enabled_node(&self, unique_id: &str) -> Option<&ManifestNode> {
        self.nodes
            .get(unique_id)
            .filter(|node| !node.config.disables())
    }

    /// Unit tests with valid artifact identities, omitted from the graph.
    pub fn skipped_unit_test_count(&self) -> usize {
        self.unit_tests
            .iter()
            .filter(|(id, value)| valid_unit_test(id, value))
            .count()
    }

    /// Collect `compiled_code` from manifest nodes as a mapping from graph
    /// identity to SQL string. Nodes without `compiled_code` are omitted.
    ///
    /// This is the manifest-mode counterpart of the file-based
    /// `collect_sql_contents` used in SQL-parse mode.  Users must run
    /// `dbt compile` (or `dbt run`) before invoking dlin so that the manifest
    /// contains compiled SQL.
    pub fn collect_sql_contents(&self) -> HashMap<String, String> {
        let mut map = HashMap::new();
        for (orig_id, node) in &self.nodes {
            if let Some(ref code) = node.compiled_code {
                let identity = ManifestGraphIdentity::from_resource(orig_id, &node.resource_type);
                map.insert(identity.canonical_id, code.clone());
            }
        }
        map
    }

    /// Collect the paths of active resources, preserving their owning package.
    pub fn referenced_files(&self) -> BTreeSet<ManifestFile> {
        let mut paths = BTreeSet::new();
        let mut insert = |id: &str, package: Option<&str>, path: Option<&str>| {
            if let Some(path) = path {
                paths.insert(ManifestFile {
                    package: resource_package(id, package).map(str::to_owned),
                    path: path.to_owned(),
                });
            }
        };
        for node in self.nodes.values() {
            insert(
                &node.unique_id,
                node.package_name.as_deref(),
                node.original_file_path.as_deref().or(node.path.as_deref()),
            );
        }
        for node in self.sources.values() {
            insert(
                &node.unique_id,
                node.package_name.as_deref(),
                node.original_file_path.as_deref().or(node.path.as_deref()),
            );
        }
        for node in self.semantic_models.values() {
            insert(
                &node.unique_id,
                node.package_name.as_deref(),
                node.original_file_path.as_deref().or(node.path.as_deref()),
            );
        }
        for node in self.metrics.values() {
            insert(
                &node.unique_id,
                node.package_name.as_deref(),
                node.original_file_path.as_deref().or(node.path.as_deref()),
            );
        }
        for node in self.saved_queries.values() {
            insert(
                &node.unique_id,
                node.package_name.as_deref(),
                node.original_file_path.as_deref().or(node.path.as_deref()),
            );
        }
        for node in self.exposures.values() {
            insert(
                &node.unique_id,
                node.package_name.as_deref(),
                node.original_file_path.as_deref(),
            );
        }
        for (id, value) in &self.macros {
            let owner = resource_package(
                id,
                value
                    .get("package_name")
                    .and_then(serde_json::Value::as_str),
            );
            if owner.is_some_and(|name| self.is_builtin_macro_package(name)) {
                continue;
            }
            insert(
                id,
                owner,
                value
                    .get("original_file_path")
                    .and_then(serde_json::Value::as_str),
            );
        }
        paths
    }

    /// dbt and its active adapter ship macros outside the package install directory.
    fn is_builtin_macro_package(&self, name: &str) -> bool {
        if self.metadata.project_name.as_deref() == Some(name) {
            return false;
        }
        let adapter = self.metadata.adapter_type.as_deref();
        matches!(name, "dbt" | "dbt_compare_macros")
            || adapter.is_some_and(|adapter| name.strip_prefix("dbt_") == Some(adapter))
            || matches!(
                (adapter, name),
                (Some("redshift"), "dbt_postgres") | (Some("databricks"), "dbt_spark")
            )
    }

    /// Collect unique relative paths without package information.
    pub fn collect_file_paths(&self) -> BTreeSet<String> {
        self.referenced_files()
            .into_iter()
            .map(|file| file.path)
            .collect()
    }
}

#[cfg(test)]
mod tests;
