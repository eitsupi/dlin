use anyhow::Result;
use petgraph::stable_graph::NodeIndex;
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use std::path::PathBuf;

use path_slash::PathExt as _;

use crate::graph::dependency::{
    DependencyAnalysis, DependencyReason, ExtractionSite, InputFailure, InputKind, InputLocation,
    InputStage, NodeCallSite, NodeDependencyReason, NotAssessedScope, ProjectGap,
    relative_display_path,
};
use crate::graph::types::{ExposureInfo, OwnerInfo};
use crate::parser::columns::extract_select_columns;
use crate::parser::discovery::{DiscoveredFiles, SkippedInput};
use crate::parser::jinja::interp::SqlEnabled;
use crate::parser::jinja::interp::{DependencyExtraction, MacroLibrary, PackageLibrary};
use crate::parser::project::{ModelConfigs, sql_file_stem};
use crate::parser::sql::recovery::literal_calls;
use crate::parser::sql::{RefCall, SourceCall};
use crate::parser::yaml_schema::{
    ExposureDefinition, MetricDefinition, ModelDefinition, SavedQueryDefinition, SchemaFile,
    SemanticModelDefinition, SnapshotDefinition, TestDefinition, parse_schema_file,
};

/// Parse the project's macro files, recording the files
/// that cannot be read or parsed.
fn load_macro_library(
    files: &DiscoveredFiles,
    skipped: &mut Vec<SkippedInput>,
    offset: usize,
) -> MacroLibrary {
    let mut sources: Vec<(PathBuf, String)> = Vec::new();
    for path in &files.macro_sql_files {
        let content = std::fs::read(path)
            .map_err(|e| InputFailure::from_io_error(&e))
            .and_then(|bytes| String::from_utf8(bytes).map_err(|_| InputFailure::InvalidUtf8));
        match content {
            Ok(content) => sources.push((path.clone(), content)),
            Err(failure) => skipped.push(SkippedInput {
                path: path.clone(),
                kind: InputKind::Macro,
                stage: InputStage::Read,
                failure,
            }),
        }
    }
    let library = MacroLibrary::parse(&sources, offset);
    skipped.extend(library.unparsed.iter().map(|path| SkippedInput {
        path: path.clone(),
        kind: InputKind::Macro,
        stage: InputStage::Parse,
        failure: InputFailure::ParseError,
    }));
    library
}

/// Extract the dependencies and config of one SQL file.
fn extract_sql(
    content: &str,
    library: &MacroLibrary,
    vars: &HashMap<String, serde_json::Value>,
) -> DependencyExtraction {
    crate::parser::jinja::interp::extract_dependencies(content, library, vars)
}

use super::types::*;

/// Shared state threaded through the build_graph helper functions
struct GraphBuilder<'a> {
    graph: LineageGraph,
    node_map: HashMap<String, NodeIndex>,
    /// The project's name, which a `ref()` may name as its package.
    project_name: String,
    /// The project directory that reported paths are relative to, as
    /// given and normalised. Discovered paths are normalised, while the
    /// directory may be given as is.
    project_dirs: [PathBuf; 2],
    /// The project's macros and vars, for the Jinja written in YAML.
    library: &'a MacroLibrary,
    vars: &'a HashMap<String, serde_json::Value>,
    /// Models known to be disabled, by unique_id, with their file. They are
    /// not in the graph; a `ref()` that selects one is told apart from one
    /// that matches nothing.
    disabled: HashMap<String, PathBuf>,
    /// Unversioned model IDs whose latest version is disabled, with that
    /// version's ID. dbt does not fall back to an earlier version.
    disabled_aliases: HashMap<String, String>,
    /// The files of the models known to be disabled, relative to the
    /// project, with their unique_id. A disabled file can share its ID with
    /// an enabled one, which dbt allows.
    disabled_files: BTreeMap<PathBuf, String>,
}

impl<'a> GraphBuilder<'a> {
    fn new(
        project_dir: &Path,
        project_name: &str,
        library: &'a MacroLibrary,
        vars: &'a HashMap<String, serde_json::Value>,
    ) -> Self {
        Self {
            library,
            vars,
            disabled: HashMap::new(),
            disabled_aliases: HashMap::new(),
            disabled_files: BTreeMap::new(),
            graph: LineageGraph::new(),
            node_map: HashMap::new(),
            project_name: project_name.to_string(),
            project_dirs: [
                project_dir.to_path_buf(),
                crate::input::normalize_path(project_dir),
            ],
        }
    }

    /// `path` relative to the project directory, with `/` separators, as in
    /// the nodes' `file_path`. A path that is already relative is kept.
    fn display_path(&self, path: &Path) -> String {
        self.project_dirs
            .iter()
            .find_map(|dir| path.strip_prefix(dir).ok())
            .unwrap_or(path)
            .to_slash_lossy()
            .into_owned()
    }

    /// Interpret Jinja written in YAML for the node `unique_id` defined in
    /// `yaml_path`, as SQL is interpreted. The returned reasons and call
    /// sites are located at `text`, the YAML value, since YAML values have no
    /// line of their own here.
    fn evaluate_yaml(
        &self,
        template: &str,
        text: &str,
        unique_id: &str,
        yaml_path: &Path,
    ) -> YamlDependencies {
        let extraction = extract_sql(template, self.library, self.vars);
        let path = self.display_path(yaml_path);
        let at = |site: &ExtractionSite| NodeCallSite {
            unique_id: unique_id.to_string(),
            path: path.clone(),
            line: None,
            expr: site
                .expr
                .clone()
                .or_else(|| site.var_template.is_none().then(|| text.trim().to_string())),
            var_template: site.var_template.clone(),
        };
        YamlDependencies {
            unconditional_refs: extraction.unconditional_refs,
            refs: extraction
                .refs
                .into_iter()
                .zip(extraction.ref_sites.iter().map(&at))
                .collect(),
            sources: extraction
                .sources
                .into_iter()
                .zip(extraction.source_sites.iter().map(&at))
                .collect(),
            reasons: extraction
                .reasons
                .into_iter()
                .map(|reason| reason.map_site(|site| at(&site)))
                .collect(),
            fallback_site: at(&ExtractionSite::default()),
        }
    }

    /// Add the dependencies interpreted from YAML to the node at `owner`,
    /// creating phantoms for missing targets as for SQL.
    fn link_yaml(&mut self, owner: NodeIndex, deps: YamlDependencies) {
        let (ref_edge, source_edge) = match self.graph[owner].node_type {
            NodeType::Test => (EdgeType::Test, EdgeType::Test),
            _ => (EdgeType::Ref, EdgeType::Source),
        };
        let mut reasons = deps.reasons;
        for (call, at) in &deps.refs {
            self.link_ref(owner, call, at.clone(), ref_edge, &mut reasons);
        }
        for (call, at) in &deps.sources {
            self.link_source(owner, call, at.clone(), source_edge, &mut reasons);
        }
        self.add_reasons(owner, reasons);
    }

    /// Add reasons to a node's dependency analysis.
    fn add_reasons(
        &mut self,
        idx: NodeIndex,
        reasons: impl IntoIterator<Item = NodeDependencyReason>,
    ) {
        self.graph[idx].dependency_analysis.extend(reasons);
    }

    /// Resolve a `ref()` of the node at `owner` and add its edge, adding to
    /// `reasons` why the target is uncertain. A target that does not exist
    /// becomes a phantom node, as before. The caller adds the reasons of a
    /// node at once, since adding them sorts all of them.
    fn link_ref(
        &mut self,
        owner: NodeIndex,
        call: &RefCall,
        at: NodeCallSite,
        edge_type: EdgeType,
        reasons: &mut Vec<NodeDependencyReason>,
    ) {
        if let Some(package) = &call.package
            && *package != self.project_name
        {
            reasons.push(DependencyReason::UnsupportedRefPackage {
                package: package.clone(),
                name: call.name.clone(),
                at,
            });
            return;
        }
        if call.version.is_none() {
            let candidates = ref_candidates(&call.name, &self.node_map, &self.graph);
            if candidates.len() > 1 {
                reasons.push(DependencyReason::AmbiguousRef {
                    name: call.name.clone(),
                    candidates,
                    at: at.clone(),
                });
            }
        }
        let disabled = self.disabled_target(call);
        let dep_idx = self.get_or_create_phantom_ref(&call.name, call.version.clone());
        if self.graph[dep_idx].node_type == NodeType::Phantom {
            reasons.push(match disabled {
                Some(target) => DependencyReason::DisabledRef {
                    name: call.name.clone(),
                    package: call.package.clone(),
                    version: call.version.clone(),
                    target,
                    at,
                },
                None => DependencyReason::UnresolvedRef {
                    name: call.name.clone(),
                    package: call.package.clone(),
                    version: call.version.clone(),
                    at,
                },
            });
        }
        self.graph
            .add_edge(dep_idx, owner, EdgeData::direct(edge_type));
    }

    /// The disabled model a `ref()` of the project selects, when it selects
    /// no node of the graph. A phantom standing for it does not count.
    fn disabled_target(&self, call: &RefCall) -> Option<String> {
        if call
            .package
            .as_ref()
            .is_some_and(|package| *package != self.project_name)
        {
            return None;
        }
        let id = match &call.version {
            Some(version) => format!("model.{}.v{}", call.name, version),
            None => resolve_ref(&call.name, &self.node_map),
        };
        self.disabled_id(&id)
    }

    /// The disabled model `id` stands for, when no node of the graph does.
    fn disabled_id(&self, id: &str) -> Option<String> {
        if self
            .node_map
            .get(id)
            .is_some_and(|&idx| self.graph[idx].node_type != NodeType::Phantom)
        {
            return None;
        }
        if self.disabled.contains_key(id) {
            return Some(id.to_string());
        }
        self.disabled_aliases.get(id).cloned()
    }

    /// Resolve a `source()` of the node at `owner` and add its edge, like
    /// [`Self::link_ref`].
    fn link_source(
        &mut self,
        owner: NodeIndex,
        call: &SourceCall,
        at: NodeCallSite,
        edge_type: EdgeType,
        reasons: &mut Vec<NodeDependencyReason>,
    ) {
        let dep_idx = self.get_or_create_phantom_source(&call.source_name, &call.table_name);
        if self.graph[dep_idx].node_type == NodeType::Phantom {
            reasons.push(DependencyReason::UnresolvedSource {
                source: call.source_name.clone(),
                table: call.table_name.clone(),
                at,
            });
        }
        self.graph
            .add_edge(dep_idx, owner, EdgeData::direct(edge_type));
    }

    /// Add a node and register it in the node map
    fn add_node(&mut self, data: NodeData) -> NodeIndex {
        let idx = self.graph.add_node(data);
        let unique_id = self.graph[idx].unique_id.clone();
        self.node_map.insert(unique_id, idx);
        idx
    }

    /// Register a node_map alias: `from` → same NodeIndex as `to`.
    /// When `to` is not yet in the map (e.g. its SQL file is missing), a Phantom
    /// node is created for `to` so that unversioned lookups still resolve to the
    /// intended versioned unique_id rather than falling back to a generic phantom.
    /// Also records `from` in the target node's `aliases` list so that the alias
    /// survives after `build_graph` discards the node_map.
    fn add_alias(&mut self, from: String, to: &str) {
        if !self.node_map.contains_key(to) && self.disabled.contains_key(to) {
            self.disabled_aliases.insert(from, to.to_string());
            return;
        }
        let idx = if let Some(&existing) = self.node_map.get(to) {
            existing
        } else {
            let label = to.strip_prefix("model.").unwrap_or(to).to_string();
            self.add_node(NodeData {
                unique_id: to.to_string(),
                label,
                node_type: NodeType::Phantom,
                file_path: None,
                description: None,
                materialization: None,
                tags: vec![],
                columns: vec![],
                exposure: None,
                aliases: vec![],
                dependency_analysis: DependencyAnalysis::not_assessed(
                    NotAssessedScope::PhantomDependencies,
                ),
                enablement: None,
            })
        };
        if let std::collections::hash_map::Entry::Vacant(e) = self.node_map.entry(from.clone()) {
            e.insert(idx);
            self.graph[idx].aliases.push(from);
        }
    }

    /// Get or create a phantom ref node, returning its index.
    /// When `version` is `Some(N)`, resolves only `model.{name}.v{N}` — never
    /// falls back to the unversioned alias so that version-pinned refs don't
    /// silently link to the wrong version.
    fn get_or_create_phantom_ref(&mut self, ref_name: &str, version: Option<String>) -> NodeIndex {
        let dep_id = if let Some(ref v) = version {
            format!("model.{}.v{}", ref_name, v)
        } else {
            resolve_ref(ref_name, &self.node_map)
        };
        if let Some(&idx) = self.node_map.get(&dep_id) {
            return idx;
        }
        let display_name = match version.as_deref() {
            Some(v) => format!("{}.v{}", ref_name, v),
            None => ref_name.to_string(),
        };
        let phantom_id = match version.as_deref() {
            Some(v) => format!("model.{}.v{}", ref_name, v),
            None => format!("model.{}", ref_name),
        };
        self.add_node(NodeData {
            unique_id: phantom_id,
            label: display_name,
            node_type: NodeType::Phantom,
            file_path: None,
            description: None,
            materialization: None,
            tags: vec![],
            columns: vec![],
            exposure: None,
            aliases: vec![],
            dependency_analysis: DependencyAnalysis::not_assessed(
                NotAssessedScope::PhantomDependencies,
            ),
            enablement: None,
        })
    }

    /// Get or create a phantom source node, returning its index
    fn get_or_create_phantom_source(&mut self, source_name: &str, table_name: &str) -> NodeIndex {
        let source_id = format!("source.{}.{}", source_name, table_name);
        if let Some(&idx) = self.node_map.get(&source_id) {
            return idx;
        }
        let label = format!("{}.{}", source_name, table_name);
        self.add_node(NodeData {
            unique_id: source_id,
            label,
            node_type: NodeType::Phantom,
            file_path: None,
            description: None,
            materialization: None,
            tags: vec![],
            columns: vec![],
            exposure: None,
            aliases: vec![],
            dependency_analysis: DependencyAnalysis::not_assessed(
                NotAssessedScope::PhantomDependencies,
            ),
            enablement: None,
        })
    }
}

/// Read a file with a descriptive error
fn read_file(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).map_err(|e| {
        crate::error::DbtLineageError::FileReadError {
            path: path.to_path_buf(),
            source: e,
        }
        .into()
    })
}

mod enabled;
mod project_yaml;

/// Extract the file stem as a string, defaulting to "unknown"
fn file_stem_str(path: &Path) -> String {
    sql_file_stem(path)
}

/// Dependencies already extracted from model SQL files, so that
/// `process_sql_edges` does not extract them again.
type ModelDependencies = HashMap<PathBuf, DependencyExtraction>;

/// Result of parallel extraction for a single model or analysis SQL file
struct ModelExtraction {
    sql_path: PathBuf,
    model_name: String,
    /// Whether the file is under `analysis-paths`.
    analysis: bool,
    extraction: Option<DependencyExtraction>,
    columns: Vec<String>,
}

/// Create nodes for model and analysis SQL files (with duplicate detection).
/// Returns the extracted refs/sources (for `process_sql_edges`).
///
/// An analysis gets an `analysis.` unique_id, as in a manifest, so that
/// `ref()` does not resolve to it, and takes no metadata from `models:`
/// YAML.
///
/// `stem_to_versioned` maps SQL file stems to `(versioned_unique_id, base_model_name)`.
/// When a file stem is present in this map, the node is registered under the
/// versioned unique_id (e.g. `model.my_model.v2`) and model metadata is looked up
/// under the base name.
#[allow(clippy::too_many_arguments)]
fn process_model_files(
    gb: &mut GraphBuilder,
    files: &DiscoveredFiles,
    project_dir: &Path,
    model_meta: &HashMap<String, project_yaml::YamlModelMeta>,
    vars: &HashMap<String, serde_json::Value>,
    stem_to_versioned: &HashMap<String, (String, String)>,
    library: &MacroLibrary,
    model_configs: &ModelConfigs,
) -> ModelDependencies {
    // The `enabled` of a model before its SQL is rendered. An analysis's is
    // not evaluated.
    let enabled_base = |sql_path: &Path| {
        let stem = file_stem_str(sql_path);
        let (name, version) = match stem_to_versioned.get(&stem) {
            Some((versioned_id, base_name)) => (
                base_name.as_str(),
                versioned_id
                    .strip_prefix(&format!("model.{base_name}.v"))
                    .map(str::to_string),
            ),
            None => (stem.as_str(), None),
        };
        let meta = model_meta.get(name);
        let fqn = model_configs.fqn(sql_path, name, version.as_deref());
        let yaml = |value: Option<&serde_json::Value>| {
            value.and_then(|value| enabled::yaml_bool(value, library, vars))
        };
        enabled::merge(
            enabled::project_layers(model_configs, &fqn)
                .into_iter()
                .chain([
                    yaml(meta.and_then(|meta| meta.enabled.as_ref())),
                    yaml(meta.and_then(|meta| {
                        version
                            .as_ref()
                            .and_then(|version| meta.version_enabled.get(version))
                    })),
                ]),
        )
    };
    // Parallel phase: read and extract the files concurrently.
    let extractions: Vec<ModelExtraction> = files
        .model_sql_files
        .iter()
        .map(|path| (path, false))
        .chain(files.analysis_sql_files.iter().map(|path| (path, true)))
        .collect::<Vec<_>>()
        .par_iter()
        .map(|&(sql_path, analysis)| {
            let sql_bytes = std::fs::read(sql_path).ok();
            let sql_content = sql_bytes
                .as_deref()
                .and_then(|bytes| std::str::from_utf8(bytes).ok());
            ModelExtraction {
                sql_path: sql_path.clone(),
                model_name: file_stem_str(sql_path),
                analysis,
                extraction: sql_content.map(|content| {
                    crate::parser::jinja::interp::extract_model_dependencies(
                        content,
                        library,
                        vars,
                        (!analysis).then(|| enabled_base(sql_path)),
                    )
                }),
                columns: sql_content.map(extract_select_columns).unwrap_or_default(),
            }
        })
        .collect();

    // Sequential phase: insert nodes into the graph
    let mut model_name_paths: HashMap<(bool, String), std::path::PathBuf> = HashMap::new();
    let mut dependencies: ModelDependencies = HashMap::new();

    for me in extractions {
        let enabled = me.extraction.as_ref().and_then(|ext| ext.enabled.clone());
        let sql_config = me
            .extraction
            .as_ref()
            .map(|ext| ext.config.clone())
            .unwrap_or_default();

        // Resolve versioned unique_id and base model name for YAML metadata lookup.
        let (unique_id, label, meta_key) = if me.analysis {
            (
                format!("analysis.{}", me.model_name),
                me.model_name.clone(),
                None,
            )
        } else if let Some((versioned_id, base_name)) = stem_to_versioned.get(&me.model_name) {
            (
                versioned_id.clone(),
                // label: e.g. "my_model.v2"
                versioned_id
                    .strip_prefix("model.")
                    .unwrap_or(versioned_id)
                    .to_string(),
                Some(base_name.as_str()),
            )
        } else {
            let uid = format!("model.{}", me.model_name);
            (uid, me.model_name.clone(), Some(me.model_name.as_str()))
        };

        let relative_path = me
            .sql_path
            .strip_prefix(project_dir)
            .unwrap_or(&me.sql_path)
            .to_path_buf();
        // A disabled model is not built, so it is left out of the graph and
        // its own dependencies are not recorded.
        let enablement = match enabled {
            Some(SqlEnabled::Disabled) => {
                gb.disabled_files
                    .insert(relative_path.clone(), unique_id.clone());
                gb.disabled.entry(unique_id).or_insert(relative_path);
                continue;
            }
            Some(SqlEnabled::Unknown(reasons)) => {
                let path = gb.display_path(&me.sql_path);
                Some(Enablement::Unknown {
                    reasons: reasons
                        .into_iter()
                        .map(|reason| {
                            reason.map_site(|site| site.at_node(unique_id.clone(), path.clone()))
                        })
                        .collect(),
                })
            }
            Some(SqlEnabled::Enabled) | None => None,
        };
        // dbt allows a disabled model to share its name with another.
        let key = (me.analysis, me.model_name.clone());
        if let Some(existing_path) = model_name_paths.get(&key) {
            crate::warn!(
                "duplicate {} name '{}' in {} and {}",
                if me.analysis { "analysis" } else { "model" },
                me.model_name,
                existing_path.display(),
                me.sql_path.display()
            );
        }
        model_name_paths.insert(key, me.sql_path.clone());

        if let Some(ext) = me.extraction {
            dependencies.insert(me.sql_path.clone(), ext);
        }

        let yaml_meta = meta_key.and_then(|key| model_meta.get(key));

        let materialization = sql_config
            .materialized
            .or_else(|| yaml_meta.and_then(|m| m.materialization.clone()));

        let mut tags = sql_config.tags;
        if let Some(meta) = yaml_meta {
            tags.extend(meta.tags.clone());
        }
        tags.sort();
        tags.dedup();

        // Prefer YAML-defined columns; fall back to SQL extraction (best-effort)
        let columns = match yaml_meta {
            Some(m) if !m.columns.is_empty() => m.columns.clone(),
            _ => me.columns,
        };

        gb.add_node(NodeData {
            unique_id,
            label,
            node_type: if me.analysis {
                NodeType::Analysis
            } else {
                NodeType::Model
            },
            file_path: Some(relative_path),
            description: yaml_meta.and_then(|m| m.description.clone()),
            materialization,
            tags,
            columns,
            exposure: None,
            aliases: vec![],
            // Filled in by `process_sql_edges` once its dependencies are
            // resolved.
            dependency_analysis: DependencyAnalysis::new([]),
            enablement,
        });
    }

    dependencies
}

/// Create nodes for simple file-based resources (seeds, snapshots)
fn process_simple_nodes(
    gb: &mut GraphBuilder,
    paths: &[std::path::PathBuf],
    project_dir: &Path,
    prefix: &str,
    node_type: NodeType,
) {
    for path in paths {
        let name = file_stem_str(path);
        let unique_id = format!("{}.{}", prefix, name);
        let relative_path = path.strip_prefix(project_dir).unwrap_or(path).to_path_buf();

        gb.add_node(NodeData {
            unique_id,
            label: name,
            node_type,
            file_path: Some(relative_path),
            description: None,
            materialization: None,
            tags: vec![],
            columns: vec![],
            exposure: None,
            aliases: vec![],
            // A seed has no dependencies. A snapshot's are added by
            // `process_sql_edges`.
            dependency_analysis: DependencyAnalysis::new([]),
            enablement: None,
        });
    }
}

/// Parse SQL files for ref()/source() calls and add edges.
/// `model_dependencies` contains the refs/sources already extracted from
/// model files (by `process_model_files`).
/// `stem_to_versioned` is used to locate versioned model nodes by SQL file
/// stem without relying on node_map aliases (which may point to a different
/// version when `defined_in` uses a base-model name).
#[allow(clippy::too_many_arguments)]
fn process_sql_edges(
    gb: &mut GraphBuilder,
    files: &DiscoveredFiles,
    project_dir: &Path,
    model_dependencies: &ModelDependencies,
    vars: &HashMap<String, serde_json::Value>,
    stem_to_versioned: &HashMap<String, (String, String)>,
    library: &MacroLibrary,
) -> Result<()> {
    let all_sql_files: Vec<(&std::path::PathBuf, &str)> = files
        .model_sql_files
        .iter()
        .map(|p| (p, "model"))
        .chain(files.analysis_sql_files.iter().map(|p| (p, "analysis")))
        .chain(files.snapshot_sql_files.iter().map(|p| (p, "snapshot")))
        .chain(files.test_sql_files.iter().map(|p| (p, "test")))
        .collect();

    // Read and extract the snapshots and singular tests concurrently, as
    // the models were; the loop below records them in order and reports a
    // read error where it reaches that file. A snapshot without a node is
    // skipped there, so it is not read here either.
    let pending: Vec<&std::path::PathBuf> = all_sql_files
        .iter()
        .filter(|(path, file_type)| match *file_type {
            "model" | "analysis" => false,
            "test" => true,
            _ => gb
                .node_map
                .contains_key(&format!("{}.{}", file_type, file_stem_str(path))),
        })
        .map(|(path, _)| *path)
        .collect();
    let mut extracted: HashMap<std::path::PathBuf, Result<DependencyExtraction>> = pending
        .par_iter()
        .map(|path| {
            let extraction = read_file(path).map(|content| extract_sql(&content, library, vars));
            ((*path).clone(), extraction)
        })
        .collect();

    for (sql_path, file_type) in &all_sql_files {
        let node_name = file_stem_str(sql_path);
        let node_unique_id = format!("{}.{}", file_type, node_name);

        // For model files, resolve via stem_to_versioned to get the exact versioned
        // node ID. This avoids the collision where node_map["model.my_model"] already
        // points to the latest-version alias rather than the file being processed.
        let lookup_id = if *file_type == "model" {
            stem_to_versioned
                .get(&node_name)
                .map(|(versioned_id, _)| versioned_id.as_str())
                .unwrap_or(&node_unique_id)
        } else {
            &node_unique_id
        };
        let is_test = *file_type == "test";
        // A disabled model has no node, though a phantom may stand for it.
        if (*file_type == "model"
            && gb
                .disabled_files
                .contains_key(sql_path.strip_prefix(project_dir).unwrap_or(sql_path)))
            || (!is_test && !gb.node_map.contains_key(lookup_id))
        {
            continue;
        }

        // Model files were extracted already, and the others above.
        let owned;
        let extraction = match model_dependencies.get(*sql_path) {
            Some(extraction) => extraction,
            None => {
                owned = match extracted.remove(*sql_path) {
                    Some(extraction) => extraction?,
                    None => extract_sql(&read_file(sql_path)?, library, vars),
                };
                &owned
            }
        };

        // Create test nodes on the fly. dbt disables a test that references
        // a disabled model. A reference under a condition that is not known
        // keeps the test, and the reference has a `disabled_ref` reason.
        if is_test {
            if extraction
                .unconditional_refs
                .iter()
                .any(|call| gb.disabled_target(call).is_some())
            {
                continue;
            }
            let relative_path = sql_path
                .strip_prefix(project_dir)
                .unwrap_or(sql_path)
                .to_path_buf();
            gb.add_node(NodeData {
                unique_id: node_unique_id.clone(),
                label: node_name.clone(),
                node_type: NodeType::Test,
                file_path: Some(relative_path),
                description: None,
                materialization: None,
                tags: vec![],
                columns: vec![],
                exposure: None,
                aliases: vec![],
                // Filled in below once its dependencies are resolved.
                dependency_analysis: DependencyAnalysis::new([]),
                enablement: None,
            });
        }
        let current_idx = gb.node_map[lookup_id];

        let owner_id = gb.graph[current_idx].unique_id.clone();
        let path = gb.display_path(sql_path);
        let at = |site: &ExtractionSite| site.clone().at_node(owner_id.clone(), path.clone());
        let mut reasons: Vec<_> = extraction
            .reasons
            .iter()
            .map(|reason| reason.clone().map_site(|site| at(&site)))
            .collect();

        // Use EdgeType::Test when the target node is a test, so all test
        // relationships render with consistent edge labels/styles.
        let (ref_edge, source_edge) = if is_test {
            (EdgeType::Test, EdgeType::Test)
        } else {
            (EdgeType::Ref, EdgeType::Source)
        };
        for (call, site) in extraction.refs.iter().zip(&extraction.ref_sites) {
            gb.link_ref(current_idx, call, at(site), ref_edge, &mut reasons);
        }
        for (call, site) in extraction.sources.iter().zip(&extraction.source_sites) {
            gb.link_source(current_idx, call, at(site), source_edge, &mut reasons);
        }
        gb.add_reasons(current_idx, reasons);
    }

    Ok(())
}

/// The dependencies interpreted from a Jinja value written in YAML.
struct YamlDependencies {
    refs: Vec<(RefCall, NodeCallSite)>,
    /// The `refs` called on every path.
    unconditional_refs: Vec<RefCall>,
    sources: Vec<(SourceCall, NodeCallSite)>,
    reasons: Vec<NodeDependencyReason>,
    /// The YAML value itself, for reasons about the value as a whole.
    fallback_site: NodeCallSite,
}

/// Create exposure nodes and edges to their dependencies. Each `depends_on`
/// entry is a Jinja expression, as dbt evaluates it. An exposure does not
/// create phantom nodes: a target that does not exist is a reason.
fn process_exposures(gb: &mut GraphBuilder, exposures: &[(ExposureDefinition, PathBuf)]) {
    for (exposure, yaml_path) in exposures {
        let unique_id = format!("exposure.{}", exposure.name);
        let idx = gb.add_node(NodeData {
            unique_id: unique_id.clone(),
            label: exposure.name.clone(),
            node_type: NodeType::Exposure,
            file_path: Some(yaml_path.clone()),
            description: exposure.description.clone(),
            materialization: None,
            tags: vec![],
            columns: vec![],
            exposure: Some(ExposureInfo {
                label: exposure.label.clone(),
                exposure_type: exposure.exposure_type.clone(),
                url: exposure.url.clone(),
                maturity: exposure.maturity.clone(),
                owner: exposure.owner.as_ref().map(|o| OwnerInfo {
                    name: o.name.as_ref().filter(|s| !s.trim().is_empty()).cloned(),
                    email: o.email.as_ref().filter(|s| !s.trim().is_empty()).cloned(),
                }),
            }),
            aliases: vec![],
            // Filled in below once its dependencies are resolved.
            dependency_analysis: DependencyAnalysis::new([]),
            enablement: None,
        });

        for dep in &exposure.depends_on {
            let deps = gb.evaluate_yaml(&format!("{{{{ {dep} }}}}"), dep, &unique_id, yaml_path);
            let mut reasons = deps.reasons;
            if deps.refs.is_empty() && deps.sources.is_empty() && reasons.is_empty() {
                // Nothing a dependency can come from, such as `metric(...)`
                // or a bare name.
                let function = dep
                    .trim()
                    .split_once('(')
                    .map(|(name, _)| name.trim().to_string())
                    .filter(|name| !name.is_empty());
                reasons.push(DependencyReason::UnsupportedDependencyExpression {
                    function,
                    at: deps.fallback_site.clone(),
                });
            }
            let mut targets = Vec::new();
            for (call, at) in deps.refs {
                if let Some(package) = &call.package
                    && *package != gb.project_name
                {
                    reasons.push(DependencyReason::UnsupportedRefPackage {
                        package: package.clone(),
                        name: call.name.clone(),
                        at,
                    });
                    continue;
                }
                match &call.version {
                    Some(v) => targets.push((
                        format!("model.{}.v{}", call.name, v),
                        format!("{}.v{}", call.name, v),
                        at,
                    )),
                    None => {
                        let candidates = ref_candidates(&call.name, &gb.node_map, &gb.graph);
                        if candidates.len() > 1 {
                            reasons.push(DependencyReason::AmbiguousRef {
                                name: call.name.clone(),
                                candidates,
                                at: at.clone(),
                            });
                        }
                        targets.push((resolve_ref(&call.name, &gb.node_map), call.name, at));
                    }
                }
            }
            for (call, at) in deps.sources {
                targets.push((
                    format!("source.{}.{}", call.source_name, call.table_name),
                    format!("{}.{}", call.source_name, call.table_name),
                    at,
                ));
            }
            for (dep_id, name, at) in targets {
                match gb.node_map.get(&dep_id).copied() {
                    Some(dep_idx) => {
                        // An edge to a phantom node is kept, as for SQL
                        // references, but it is not a known dependency.
                        if gb.graph[dep_idx].node_type == NodeType::Phantom {
                            reasons.push(DependencyReason::DependencyTargetMissing { name, at });
                        }
                        gb.graph
                            .add_edge(dep_idx, idx, EdgeData::direct(EdgeType::Exposure));
                    }
                    None => reasons.push(DependencyReason::DependencyTargetMissing { name, at }),
                }
            }
            gb.add_reasons(idx, reasons);
        }
    }
}

/// Deduplicate a candidate unique_id by appending `_2`, `_3`, … if it already
/// exists in the node map.  Returns `(unique_id, suffix)` where `suffix` is
/// `None` when no deduplication was needed, or `Some("_2")` etc. when it was.
/// Callers can append the suffix to labels so they stay distinct too.
fn dedup_unique_id(
    candidate: &str,
    node_map: &HashMap<String, NodeIndex>,
) -> (String, Option<String>) {
    if !node_map.contains_key(candidate) {
        return (candidate.to_string(), None);
    }
    let mut n = 2u32;
    loop {
        let suffix = format!("_{}", n);
        let suffixed = format!("{}{}", candidate, suffix);
        if !node_map.contains_key(&suffixed) {
            return (suffixed, Some(suffix));
        }
        n += 1;
    }
}

/// Add a generic test node to the graph and connect it to the parent and to
/// the `ref()`/`source()` calls in its arguments, such as the `to` of a
/// `relationships` test. The body of the test macro is not analysed, which
/// the node's analysis records: even a built-in test name can reach another
/// implementation through a project override or `adapter.dispatch()`. Arguments are read as dbt evaluates them: a string
/// that looks like a call to `ref`, `source`, `var`, `env_var` or `doc` is
/// an expression, one holding Jinja is a template, and any other string is
/// data. Both are interpreted like SQL.
fn add_generic_test_node(
    gb: &mut GraphBuilder,
    parent_idx: NodeIndex,
    unique_id: String,
    label: String,
    yaml_path: &Path,
    test_def: &TestDefinition,
) {
    let mut arguments = Vec::new();
    if let TestDefinition::Complex(value) = test_def {
        let mut strings = Vec::new();
        collect_test_strings(test_def, value, &mut strings);
        for text in strings {
            // dbt evaluates a string that looks like a call to one of a few
            // functions as an expression and renders any other string as a
            // template; a string without Jinja renders as itself.
            let template = if RENDERED_TEST_ARGUMENT.is_match(text) {
                format!("{{{{ {text} }}}}")
            } else if text.contains("{{") || text.contains("{%") {
                text.to_string()
            } else {
                continue;
            };
            arguments.push(gb.evaluate_yaml(&template, text, &unique_id, yaml_path));
        }
    }
    // dbt disables a test that references a disabled model, such as the
    // `to` of a `relationships` test, unless under a condition that is not
    // known.
    if arguments
        .iter()
        .flat_map(|deps| &deps.unconditional_refs)
        .any(|call| gb.disabled_target(call).is_some())
    {
        return;
    }

    let idx = gb.add_node(NodeData {
        unique_id: unique_id.clone(),
        label,
        node_type: NodeType::Test,
        file_path: Some(yaml_path.to_path_buf()),
        description: None,
        materialization: None,
        tags: vec![],
        columns: vec![],
        exposure: None,
        aliases: vec![],
        // The argument reasons are added below once they are resolved.
        dependency_analysis: DependencyAnalysis::new([
            DependencyReason::GenericTestBodyNotAnalyzed {
                test_name: test_def.test_name().map(str::to_string),
                at: NodeCallSite {
                    unique_id: unique_id.clone(),
                    path: gb.display_path(yaml_path),
                    line: None,
                    expr: None,
                    var_template: None,
                },
            },
        ]),
        enablement: None,
    });
    gb.graph
        .add_edge(parent_idx, idx, EdgeData::direct(EdgeType::Test));
    for deps in arguments {
        gb.link_yaml(idx, deps);
    }
}

/// A generic test argument string that dbt evaluates as an expression rather
/// than as a template, as in dbt's `looks_like_func`. It does not check that
/// the string is a single call: the expression is interpreted.
static RENDERED_TEST_ARGUMENT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"^\s*(env_var|ref|var|source|doc)\s*\(.+\)\s*$").unwrap()
});

/// The strings of a generic test definition that dbt renders: its arguments
/// and config. The test's own name, description and top-level `column_name`
/// are metadata and are not read; keys with these names inside the
/// arguments are ordinary values.
fn collect_test_strings<'v>(
    test_def: &TestDefinition,
    value: &'v serde_json::Value,
    strings: &mut Vec<&'v str>,
) {
    let Some(definition) = value.as_object() else {
        return;
    };
    // `{test_name: {arguments, config, ...}}`, or the flat form with
    // `test_name:` beside the arguments.
    let body = match test_def.test_name() {
        Some(name) if !definition.contains_key("test_name") => {
            match definition.get(name).and_then(serde_json::Value::as_object) {
                Some(body) => body,
                None => return,
            }
        }
        _ => definition,
    };
    for (key, item) in body {
        if !matches!(
            key.as_str(),
            "name" | "test_name" | "description" | "column_name"
        ) {
            collect_strings(item, strings);
        }
    }
}

/// Every string in a YAML value, depth first.
fn collect_strings<'v>(value: &'v serde_json::Value, strings: &mut Vec<&'v str>) {
    match value {
        serde_json::Value::String(text) => strings.push(text),
        serde_json::Value::Array(items) => {
            for item in items {
                collect_strings(item, strings);
            }
        }
        serde_json::Value::Object(map) => {
            for item in map.values() {
                collect_strings(item, strings);
            }
        }
        _ => {}
    }
}

/// Create test nodes for YAML-declared generic tests (not_null, unique, etc.)
/// and connect them to their parent model/source nodes.
fn process_generic_tests(gb: &mut GraphBuilder, schemas: &[(SchemaFile, PathBuf)]) {
    for (schema, yaml_path) in schemas {
        // Model-level generic tests.
        // For versioned models, `model.{name}` is an alias to the latest version node,
        // so the lookup still works without special-casing.
        for model_def in &schema.models {
            let parent_id = format!("model.{}", model_def.name);
            // The tests of a disabled model are disabled, even where a
            // phantom stands for it.
            if gb.disabled_id(&parent_id).is_some() {
                continue;
            }
            let parent_idx = match gb.node_map.get(&parent_id) {
                Some(&idx) => idx,
                None => continue,
            };

            // Model-level tests (not attached to a column)
            for test_def in &model_def.tests {
                let test_name = match test_def.test_name() {
                    Some(name) => name,
                    None => continue,
                };
                let candidate = format!("test.{}.{}", test_name, model_def.name);
                let (unique_id, suffix) = dedup_unique_id(&candidate, &gb.node_map);
                let mut label = format!("{}_{}", test_name, model_def.name);
                if let Some(s) = suffix {
                    label.push_str(&s);
                }
                add_generic_test_node(gb, parent_idx, unique_id, label, yaml_path, test_def);
            }

            // Column-level tests
            for col in &model_def.columns {
                for test_def in &col.tests {
                    let test_name = match test_def.test_name() {
                        Some(name) => name,
                        None => continue,
                    };
                    let candidate = format!("test.{}.{}.{}", test_name, model_def.name, col.name);
                    let (unique_id, suffix) = dedup_unique_id(&candidate, &gb.node_map);
                    let mut label = format!("{}_{}_{}", test_name, model_def.name, col.name);
                    if let Some(s) = suffix {
                        label.push_str(&s);
                    }
                    add_generic_test_node(gb, parent_idx, unique_id, label, yaml_path, test_def);
                }
            }
        }

        // Source-level generic tests (column-level only)
        for source_def in &schema.sources {
            for table in &source_def.tables {
                let parent_id = format!("source.{}.{}", source_def.name, table.name);
                let parent_idx = match gb.node_map.get(&parent_id) {
                    Some(&idx) => idx,
                    None => continue,
                };
                for col in &table.columns {
                    for test_def in &col.tests {
                        let test_name = match test_def.test_name() {
                            Some(name) => name,
                            None => continue,
                        };
                        let candidate = format!(
                            "test.{}.{}.{}.{}",
                            test_name, source_def.name, table.name, col.name
                        );
                        let (unique_id, suffix) = dedup_unique_id(&candidate, &gb.node_map);
                        let mut label = format!(
                            "{}_{}_{}_{}",
                            test_name, source_def.name, table.name, col.name
                        );
                        if let Some(s) = suffix {
                            label.push_str(&s);
                        }
                        add_generic_test_node(
                            gb, parent_idx, unique_id, label, yaml_path, test_def,
                        );
                    }
                }
            }
        }
    }
}

/// Register YAML-only snapshot nodes (dbt v1.9+) and add their upstream edges.
/// Snapshots already registered from a SQL file are skipped; for those without a
/// matching SQL file the node is created here and linked to the upstream model via
/// the `relation: ref('...')` field.
///
/// Two-pass approach: first register all nodes so that forward references between
/// YAML-only snapshots resolve correctly, then add edges.
fn process_yaml_snapshot_nodes(
    gb: &mut GraphBuilder,
    snapshot_defs: &[(SnapshotDefinition, PathBuf)],
) {
    // Pass 1: register all YAML-only snapshot nodes.
    // `gb.node_map.contains_key` guards against both SQL-registered nodes (already
    // present before this pass) and duplicate YAML definitions (added earlier in
    // this same pass), so each unique_id is added at most once.
    let mut yaml_registered = std::collections::HashSet::<String>::new();
    for (snap_def, yaml_path) in snapshot_defs {
        let unique_id = format!("snapshot.{}", snap_def.name);
        if gb.node_map.contains_key(&unique_id) {
            continue;
        }
        gb.add_node(NodeData {
            unique_id: unique_id.clone(),
            label: snap_def.name.clone(),
            node_type: NodeType::Snapshot,
            file_path: Some(yaml_path.clone()),
            description: snap_def.description.clone(),
            materialization: None,
            tags: vec![],
            columns: vec![],
            exposure: None,
            aliases: vec![],
            // Filled in by pass 2 once its dependencies are resolved.
            dependency_analysis: DependencyAnalysis::new([]),
            enablement: None,
        });
        yaml_registered.insert(unique_id);
    }

    // Pass 2: resolve upstream edges now that all snapshot nodes exist.
    for (snap_def, yaml_path) in snapshot_defs {
        let unique_id = format!("snapshot.{}", snap_def.name);
        if !yaml_registered.remove(&unique_id) {
            continue;
        }
        let Some(&snap_idx) = gb.node_map.get(&unique_id) else {
            continue;
        };
        if let Some(relation) = &snap_def.relation {
            // As dbt does, a relation that starts with a dependency call is
            // an expression; anything else is SQL, possibly with Jinja, that
            // names a relation.
            let trimmed = relation.trim();
            let template = if trimmed.starts_with("ref(") || trimmed.starts_with("source(") {
                format!("{{{{ {trimmed} }}}}")
            } else {
                relation.clone()
            };
            let deps = gb.evaluate_yaml(&template, relation, &unique_id, yaml_path);
            gb.link_yaml(snap_idx, deps);
        }
    }
}

mod semantic_layer;

/// A lineage graph together with the gaps of its dependency analysis that
/// are not attributed to a node.
///
/// Judgements about completeness, such as an impact exploration, need both;
/// keeping them in one value means a caller cannot drop the project gaps
/// and obtain a result that looks complete. A `GraphBuild` is made only by
/// [`build_graph_report`] or [`GraphBuild::from_manifest`].
#[derive(Debug, Clone)]
pub struct GraphBuild {
    graph: LineageGraph,
    /// Sorted and deduplicated.
    project_gaps: Vec<ProjectGap>,
    /// The files of the models known to be disabled, which are not in the
    /// graph, relative to the project with `/` separators, with their IDs.
    disabled_files: BTreeMap<String, String>,
}

impl GraphBuild {
    fn new(graph: LineageGraph, mut project_gaps: Vec<ProjectGap>) -> Self {
        project_gaps.sort();
        project_gaps.dedup();
        Self {
            graph,
            project_gaps,
            disabled_files: BTreeMap::new(),
        }
    }

    /// The files of the models known to be disabled, relative to the
    /// project with `/` separators, with their IDs. Their models are not in
    /// the graph.
    pub fn disabled_files(&self) -> &BTreeMap<String, String> {
        &self.disabled_files
    }

    /// A graph read from a manifest. Its dependencies are taken as they
    /// are, so the build records that they are not assessed.
    pub fn from_manifest(graph: LineageGraph) -> Self {
        Self::new(
            graph,
            vec![ProjectGap::NotAssessed {
                scope: crate::graph::dependency::ProjectScope::ManifestDependencies,
            }],
        )
    }

    /// A build with the given gaps, for tests that make graphs by hand.
    #[cfg(test)]
    pub(crate) fn from_parts(graph: LineageGraph, project_gaps: Vec<ProjectGap>) -> Self {
        Self::new(graph, project_gaps)
    }

    pub fn graph(&self) -> &LineageGraph {
        &self.graph
    }

    /// Gaps that cannot be attributed to a node, sorted and deduplicated.
    pub fn project_gaps(&self) -> &[ProjectGap] {
        &self.project_gaps
    }

    /// The graph alone, for uses that make no completeness judgement.
    pub fn into_graph(self) -> LineageGraph {
        self.graph
    }
}

/// Build the lineage graph from discovered files.
///
/// `project_name` is the `name` in `dbt_project.yml`; a `ref()` naming it as
/// its package refers to the project itself.
pub fn build_graph(
    project_dir: &Path,
    project_name: &str,
    files: &DiscoveredFiles,
    vars: &HashMap<String, serde_json::Value>,
) -> Result<LineageGraph> {
    build_graph_report(project_dir, project_name, files, vars).map(GraphBuild::into_graph)
}

/// Like [`build_graph`], also returning the gaps found while building.
///
/// Use [`build_graph_report_with_macro_resolution`] when project dispatch
/// settings are available. Without those settings, dispatch stays unresolved.
pub fn build_graph_report(
    project_dir: &Path,
    project_name: &str,
    files: &DiscoveredFiles,
    vars: &HashMap<String, serde_json::Value>,
) -> Result<GraphBuild> {
    let resolution = crate::parser::project::MacroResolution {
        root_namespace: project_name.to_owned(),
        install_dir: None,
        dispatch_overrides: crate::parser::project::DispatchOverrides::Unknown,
    };
    build_graph_report_with_macro_resolution(project_dir, files, vars, &resolution)
}

/// Build the SQL graph of a project with all its settings: the macro
/// resolution and the `models:` configs of `dbt_project.yml`.
pub fn build_project_graph_report(
    project_dir: &Path,
    project: &crate::parser::project::DbtProject,
    files: &DiscoveredFiles,
) -> Result<GraphBuild> {
    build(
        project_dir,
        files,
        &project.vars,
        &project.macro_resolution(project_dir),
        &project.model_configs(project_dir),
    )
}

/// Build the SQL graph with the macro settings from
/// [`DbtProject::macro_resolution`](crate::parser::project::DbtProject::macro_resolution),
/// without the `models:` configs of `dbt_project.yml`.
pub fn build_graph_report_with_macro_resolution(
    project_dir: &Path,
    files: &DiscoveredFiles,
    vars: &HashMap<String, serde_json::Value>,
    resolution: &crate::parser::project::MacroResolution,
) -> Result<GraphBuild> {
    let model_configs = ModelConfigs {
        project_name: resolution.root_namespace.clone(),
        ..ModelConfigs::default()
    };
    build(project_dir, files, vars, resolution, &model_configs)
}

fn build(
    project_dir: &Path,
    files: &DiscoveredFiles,
    vars: &HashMap<String, serde_json::Value>,
    resolution: &crate::parser::project::MacroResolution,
    model_configs: &ModelConfigs,
) -> Result<GraphBuild> {
    let project_name = resolution.root_namespace.as_str();
    let mut skipped = files.skipped_inputs.clone();
    let skipped_before_macros = skipped.len();
    let mut library = load_macro_library(files, &mut skipped, 0).with_resolution(
        resolution,
        files.macro_inventory_incomplete || skipped.len() != skipped_before_macros,
    );
    use crate::parser::package_macros::{PackageMacros, discover};
    let mut offset = files.macro_sql_files.len();
    let mut package_gaps = Vec::new();
    let (packages, namespaces_complete) = discover(
        project_dir,
        resolution.install_dir.as_deref(),
        project_name,
        &mut skipped,
    );
    library.package_namespaces_complete = namespaces_complete;
    for (name, package) in packages {
        let input = match package {
            PackageMacros::Missing => {
                package_gaps.push(ProjectGap::PackageNotInstalled {
                    package: name.clone(),
                });
                PackageLibrary::Missing
            }
            PackageMacros::Incomplete => PackageLibrary::Incomplete,
            PackageMacros::Ambiguous => PackageLibrary::Ambiguous,
            PackageMacros::Installed { path, project } => {
                let mut paths = project.resolve_paths(&path);
                let dynamic = project.macro_paths.iter().any(|path| {
                    ["{{", "{%", "{#"]
                        .iter()
                        .any(|marker| path.contains(marker))
                });
                paths.model_paths.clear();
                paths.seed_paths.clear();
                paths.snapshot_paths.clear();
                paths.test_paths.clear();
                paths.analysis_paths.clear();
                if dynamic {
                    PackageLibrary::Incomplete
                } else {
                    let package_files = crate::parser::discovery::discover_files(&paths)?;
                    let before = skipped.len();
                    skipped.extend(package_files.skipped_inputs.iter().cloned());
                    let mut macros = load_macro_library(&package_files, &mut skipped, offset);
                    offset += package_files.macro_sql_files.len();
                    macros.mark_incomplete(skipped.len() != before);
                    PackageLibrary::Installed(Box::new(macros))
                }
            }
        };
        library.packages.insert(name, input);
    }
    // SQL mode analyses the root project. Its own package-scoped vars
    // override the global entries for all nodes analysed in this scope.
    let scoped_vars = vars
        .get(project_name)
        .and_then(serde_json::Value::as_object)
        .map(|overrides| {
            let mut resolved = vars.clone();
            resolved.extend(
                overrides
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone())),
            );
            resolved
        });
    let vars = scoped_vars.as_ref().unwrap_or(vars);
    let mut gb = GraphBuilder::new(project_dir, project_name, &library, vars);

    let yaml_result = project_yaml::process_yaml_files(&mut gb, files, project_dir, &mut skipped)?;
    let model_dependencies = process_model_files(
        &mut gb,
        files,
        project_dir,
        &yaml_result.model_meta,
        vars,
        &yaml_result.stem_to_versioned,
        &library,
        model_configs,
    );
    for (unversioned_id, latest_versioned_id) in &yaml_result.version_aliases {
        gb.add_alias(unversioned_id.clone(), latest_versioned_id);
    }
    process_simple_nodes(
        &mut gb,
        &files.seed_files,
        project_dir,
        "seed",
        NodeType::Seed,
    );
    process_simple_nodes(
        &mut gb,
        &files.snapshot_sql_files,
        project_dir,
        "snapshot",
        NodeType::Snapshot,
    );
    process_yaml_snapshot_nodes(&mut gb, &yaml_result.snapshot_defs);
    process_sql_edges(
        &mut gb,
        files,
        project_dir,
        &model_dependencies,
        vars,
        &yaml_result.stem_to_versioned,
        &library,
    )?;
    process_exposures(&mut gb, &yaml_result.exposures);
    process_generic_tests(&mut gb, &yaml_result.schemas);
    semantic_layer::process_semantic_layer(
        &mut gb,
        &yaml_result.semantic_models,
        &yaml_result.metrics,
        &yaml_result.saved_queries,
    );

    let mut build = GraphBuild::new(
        gb.graph,
        [project_gaps(skipped, project_dir), package_gaps].concat(),
    );
    build.disabled_files = gb
        .disabled_files
        .into_iter()
        .map(|(path, unique_id)| (path.to_slash_lossy().into_owned(), unique_id))
        .collect();
    Ok(build)
}

/// Turn skipped inputs into project gaps with project-relative paths.
fn project_gaps(skipped: Vec<SkippedInput>, project_dir: &Path) -> Vec<ProjectGap> {
    let base = crate::input::normalize_path(project_dir);
    let mut gaps: Vec<ProjectGap> = skipped
        .into_iter()
        .map(|input| ProjectGap::InputSkipped {
            location: InputLocation {
                path: relative_display_path(&input.path, &base),
                line: None,
            },
            kind: input.kind,
            stage: input.stage,
            failure: input.failure,
        })
        .collect();
    gaps.sort();
    gaps.dedup();
    gaps
}

/// Try to resolve a ref name to a node unique_id
/// The distinct nodes an unversioned `ref(name)` can mean, in the order
/// [`resolve_ref`] prefers them.
fn ref_candidates(
    name: &str,
    node_map: &HashMap<String, NodeIndex>,
    graph: &LineageGraph,
) -> Vec<String> {
    let mut candidates: Vec<String> = Vec::new();
    for prefix in ["model", "seed", "snapshot"] {
        if let Some(&idx) = node_map.get(&format!("{prefix}.{name}")) {
            let node = &graph[idx];
            if node.node_type != NodeType::Phantom && !candidates.contains(&node.unique_id) {
                candidates.push(node.unique_id.clone());
            }
        }
    }
    candidates
}

fn resolve_ref(name: &str, node_map: &HashMap<String, NodeIndex>) -> String {
    let model_id = format!("model.{}", name);
    if node_map.contains_key(&model_id) {
        return model_id;
    }
    let seed_id = format!("seed.{}", name);
    if node_map.contains_key(&seed_id) {
        return seed_id;
    }
    let snapshot_id = format!("snapshot.{}", name);
    if node_map.contains_key(&snapshot_id) {
        return snapshot_id;
    }
    model_id
}

fn parse_exposure_ref(dep: &str) -> Option<(String, Option<String>)> {
    let dep = dep.trim();
    if dep.starts_with("ref(") {
        let wrapped = format!("{{{{ {} }}}}", dep);
        literal_calls(&wrapped)
            .0
            .into_iter()
            .next()
            .filter(|r| r.package.is_none())
            .map(|r| (r.name, r.version))
    } else {
        None
    }
}

#[cfg(test)]
mod tests;
