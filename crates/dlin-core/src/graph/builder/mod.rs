use anyhow::Result;
use petgraph::stable_graph::NodeIndex;
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet, HashMap};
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
use crate::parser::jinja::interp::{
    DependencyExtraction, MacroLibrary, PackageLibrary, SnapshotBlock,
    extract_resource_dependencies, snapshot_blocks,
};
use crate::parser::project::{ResourceConfigs, is_yaml_file, sql_file_stem};
use crate::parser::sql::recovery::literal_calls;
use crate::parser::sql::{RefCall, SourceCall};
use crate::parser::yaml_schema::{
    EnabledConfig, ExposureDefinition, MetricDefinition, ModelDefinition, SavedQueryDefinition,
    SchemaFile, SemanticModelDefinition, SnapshotDefinition, TestDefinition, parse_schema_file,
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
    /// The project's configs, macros and vars.
    enabled: enabled::Evaluator<'a>,
    /// Whether every node that dbt may know is in the graph or in
    /// `disabled`, so that a target found in neither is missing in dbt too.
    inventory_complete: bool,
    /// The unique_ids of the nodes known to be disabled. They are not in the
    /// graph; a `ref()` or `source()` that selects one is told apart from
    /// one that matches nothing.
    disabled: BTreeSet<String>,
    /// Unversioned model IDs whose latest version is disabled, with that
    /// version's ID. dbt does not fall back to an earlier version.
    disabled_aliases: HashMap<String, String>,
    /// The files, other than YAML, of the nodes known to be disabled, as
    /// [`Self::display_path`] gives them, with their unique_ids. A file of
    /// snapshots can also define enabled ones. A disabled node can share its
    /// ID with an enabled one, which dbt allows.
    disabled_files: BTreeMap<String, BTreeSet<String>>,
}

impl<'a> GraphBuilder<'a> {
    fn new(
        project_dir: &Path,
        project_name: &str,
        enabled: enabled::Evaluator<'a>,
        inventory_complete: bool,
    ) -> Self {
        Self {
            enabled,
            inventory_complete,
            disabled: BTreeSet::new(),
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
        let extraction = crate::parser::jinja::interp::extract_dependencies(
            template,
            self.enabled.library,
            self.enabled.vars,
        );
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
            unconditional_sources: extraction.unconditional_sources,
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
        let disabled = self.disabled_target(&call.name, call.version.as_deref());
        let dep_idx = self.get_or_create_phantom_ref(&call.name, call.version.clone());
        if self.graph[dep_idx].node_type == NodeType::Phantom {
            reasons.push(missing_ref(
                call.name.clone(),
                call.package.clone(),
                call.version.clone(),
                disabled,
                at,
            ));
        }
        self.graph
            .add_edge(dep_idx, owner, EdgeData::direct(edge_type));
    }

    /// The disabled node a `ref()` of the project selects, when it selects
    /// no node of the graph. A phantom standing for it does not count.
    fn disabled_target(&self, name: &str, version: Option<&str>) -> Option<String> {
        if let Some(version) = version {
            return self.disabled_id(&format!("model.{name}.v{version}"));
        }
        let ids = REF_KINDS.map(|kind| format!("{kind}.{name}"));
        if ids.iter().any(|id| self.has_node(id)) {
            return None;
        }
        ids.iter().find_map(|id| self.disabled_id(id))
    }

    /// The disabled node `id` stands for, when no node of the graph does.
    fn disabled_id(&self, id: &str) -> Option<String> {
        if self.has_node(id) {
            return None;
        }
        if self.disabled.contains(id) {
            return Some(id.to_string());
        }
        self.disabled_aliases.get(id).cloned()
    }

    /// Whether the graph has a node `id` that is not a phantom.
    fn has_node(&self, id: &str) -> bool {
        self.node_map
            .get(id)
            .is_some_and(|&idx| self.graph[idx].node_type != NodeType::Phantom)
    }

    /// The first disabled node that the calls a node always makes select.
    /// A `ref()` of another package is not checked.
    fn disabled_call(&self, refs: &[RefCall], sources: &[SourceCall]) -> Option<String> {
        refs.iter()
            .filter(|call| self.is_own_ref(call))
            .find_map(|call| self.disabled_target(&call.name, call.version.as_deref()))
            .or_else(|| {
                sources
                    .iter()
                    .find_map(|call| self.disabled_id(&source_id(call)))
            })
    }

    /// Like [`Self::disabled_call`], for a target that certainly does not
    /// exist.
    fn missing_call(&self, refs: &[RefCall], sources: &[SourceCall]) -> Option<String> {
        if !self.inventory_complete {
            return None;
        }
        refs.iter()
            .filter(|call| self.is_own_ref(call))
            .map(|call| match &call.version {
                Some(version) => format!("model.{}.v{version}", call.name),
                None => resolve_ref(&call.name, &self.node_map),
            })
            .chain(sources.iter().map(source_id))
            .find(|id| !self.has_node(id))
    }

    /// Whether a `ref()` is for a node of the project.
    fn is_own_ref(&self, call: &RefCall) -> bool {
        call.package
            .as_ref()
            .is_none_or(|package| *package == self.project_name)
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
        let disabled = self.disabled_id(&source_id(call)).is_some();
        let dep_idx = self.get_or_create_phantom_source(&call.source_name, &call.table_name);
        if self.graph[dep_idx].node_type == NodeType::Phantom {
            let (source, table) = (call.source_name.clone(), call.table_name.clone());
            reasons.push(if disabled {
                DependencyReason::DisabledSource { source, table, at }
            } else {
                DependencyReason::UnresolvedSource { source, table, at }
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

    /// Add a node defined in `file` unless it is known to be disabled, which
    /// is recorded instead: dbt does not build it, so neither it nor its
    /// dependencies are in the graph. When its `enabled` is unknown, the
    /// node says why.
    fn add_unless_disabled(
        &mut self,
        mut data: NodeData,
        file: &Path,
        enabled: SqlEnabled,
    ) -> Option<NodeIndex> {
        match enabled {
            SqlEnabled::Enabled => {}
            SqlEnabled::Disabled => {
                if !is_yaml_file(file) {
                    self.disabled_files
                        .entry(self.display_path(file))
                        .or_default()
                        .insert(data.unique_id.clone());
                }
                self.disabled.insert(data.unique_id);
                return None;
            }
            SqlEnabled::Unknown(reasons) => {
                let path = self.display_path(file);
                let at = |site: ExtractionSite| site.at_node(data.unique_id.clone(), path.clone());
                data.enablement = Some(Enablement::Unknown {
                    reasons: reasons
                        .into_iter()
                        .map(|reason| reason.map_site(at))
                        .collect(),
                });
            }
        }
        Some(self.add_node(data))
    }

    /// Register a node_map alias: `from` → same NodeIndex as `to`.
    /// When `to` is not yet in the map (e.g. its SQL file is missing), a Phantom
    /// node is created for `to` so that unversioned lookups still resolve to the
    /// intended versioned unique_id rather than falling back to a generic phantom.
    /// Also records `from` in the target node's `aliases` list so that the alias
    /// survives after `build_graph` discards the node_map.
    fn add_alias(&mut self, from: String, to: &str) {
        if !self.node_map.contains_key(to) && self.disabled.contains(to) {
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

/// The prefixes of the unique_ids an unversioned `ref()` can select, in order
/// of preference.
const REF_KINDS: [&str; 3] = ["model", "seed", "snapshot"];

fn source_id(call: &SourceCall) -> String {
    format!("source.{}.{}", call.source_name, call.table_name)
}

/// The reason for a `ref()` that selects no node of the graph, given the
/// disabled one it selects, if any.
fn missing_ref(
    name: String,
    package: Option<String>,
    version: Option<String>,
    disabled: Option<String>,
    at: NodeCallSite,
) -> NodeDependencyReason {
    match disabled {
        Some(target) => DependencyReason::DisabledRef {
            name,
            package,
            version,
            target,
            at,
        },
        None => DependencyReason::UnresolvedRef {
            name,
            package,
            version,
            at,
        },
    }
}

/// The `enabled` of a resource after its SQL is rendered. One whose SQL
/// could not be read is taken as enabled.
fn sql_enabled(extraction: &DependencyExtraction) -> SqlEnabled {
    extraction.enabled.clone().unwrap_or(SqlEnabled::Enabled)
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

/// The node of a SQL file, or of a part of one, with the dependencies
/// extracted from it. [`link_sql_nodes`] adds their edges once every node
/// they can select exists.
struct SqlNode {
    path: PathBuf,
    idx: NodeIndex,
    extraction: DependencyExtraction,
}

/// Result of parallel extraction for a single model or analysis SQL file
struct ModelExtraction {
    sql_path: PathBuf,
    model_name: String,
    /// Whether the file is under `analysis-paths`.
    analysis: bool,
    extraction: DependencyExtraction,
    columns: Vec<String>,
}

/// Create nodes for model and analysis SQL files (with duplicate detection).
/// Returns the nodes with their extracted refs/sources.
///
/// An analysis gets an `analysis.` unique_id, as in a manifest, so that
/// `ref()` does not resolve to it, and takes no metadata from `models:`
/// YAML.
///
/// `yaml.stem_to_versioned` maps SQL file stems to `(versioned_unique_id, base_model_name)`.
/// When a file stem is present in this map, the node is registered under the
/// versioned unique_id (e.g. `model.my_model.v2`) and model metadata is looked up
/// under the base name.
fn process_model_files(
    gb: &mut GraphBuilder,
    files: &DiscoveredFiles,
    project_dir: &Path,
    yaml: &project_yaml::YamlParseResult,
) -> Result<Vec<SqlNode>> {
    let project_yaml::YamlParseResult {
        model_meta,
        stem_to_versioned,
        ..
    } = yaml;
    let evaluator = gb.enabled;
    // The `enabled` of a model before its SQL is rendered.
    let model_enabled = |sql_path: &Path, stem: &str| {
        let (name, version) = match stem_to_versioned.get(stem) {
            Some((versioned_id, base_name)) => (
                base_name.as_str(),
                versioned_id.strip_prefix(&format!("model.{base_name}.v")),
            ),
            None => (stem, None),
        };
        let meta = model_meta.get(name);
        let version_part = version.map(|version| format!("v{version}"));
        let names: Vec<&str> = std::iter::once(name)
            .chain(version_part.as_deref())
            .collect();
        evaluator.evaluate(
            NodeType::Model,
            sql_path,
            &names,
            [
                meta.and_then(|meta| meta.enabled.as_ref()),
                meta.and_then(|meta| meta.version_enabled.get(version?)),
            ],
        )
    };
    let analysis_enabled = |sql_path: &Path, name: &str| {
        evaluator.evaluate(
            NodeType::Analysis,
            sql_path,
            &[name],
            [yaml.enabled.get(&(NodeType::Analysis, name.to_string()))],
        )
    };
    // Parallel phase: read and extract the files concurrently.
    let extractions: Vec<Result<ModelExtraction>> = files
        .model_sql_files
        .iter()
        .map(|path| (path, false))
        .chain(files.analysis_sql_files.iter().map(|path| (path, true)))
        .collect::<Vec<_>>()
        .par_iter()
        .map(|&(sql_path, analysis)| {
            let content = read_file(sql_path)?;
            let model_name = file_stem_str(sql_path);
            let enabled = if analysis {
                analysis_enabled(sql_path, &model_name)
            } else {
                model_enabled(sql_path, &model_name)
            };
            Ok(ModelExtraction {
                sql_path: sql_path.clone(),
                model_name,
                analysis,
                extraction: crate::parser::jinja::interp::extract_model_dependencies(
                    &content,
                    evaluator.library,
                    evaluator.vars,
                    enabled,
                ),
                columns: extract_select_columns(&content),
            })
        })
        .collect();

    // Sequential phase: insert nodes into the graph
    let mut model_name_paths: HashMap<(bool, String), std::path::PathBuf> = HashMap::new();
    let mut nodes = Vec::new();

    for me in extractions {
        let me = me?;
        let sql_config = me.extraction.config.clone();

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

        let node = NodeData {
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
            // Filled in by `link_sql_nodes`.
            dependency_analysis: DependencyAnalysis::new([]),
            enablement: None,
        };
        let enabled = sql_enabled(&me.extraction);
        let Some(idx) = gb.add_unless_disabled(node, &me.sql_path, enabled) else {
            continue;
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
        nodes.push(SqlNode {
            path: me.sql_path,
            idx,
            extraction: me.extraction,
        });
    }

    Ok(nodes)
}

/// Create nodes for seed files.
fn process_seed_files(
    gb: &mut GraphBuilder,
    paths: &[PathBuf],
    project_dir: &Path,
    properties: &project_yaml::EnabledProperties,
) {
    for path in paths {
        let name = file_stem_str(path);
        let enabled = gb.enabled.evaluate(
            NodeType::Seed,
            path,
            &[&name],
            [properties.get(&(NodeType::Seed, name.clone()))],
        );
        let node = NodeData {
            unique_id: format!("seed.{name}"),
            label: name,
            node_type: NodeType::Seed,
            file_path: Some(path.strip_prefix(project_dir).unwrap_or(path).to_path_buf()),
            description: None,
            materialization: None,
            tags: vec![],
            columns: vec![],
            exposure: None,
            aliases: vec![],
            // A seed has no dependencies.
            dependency_analysis: DependencyAnalysis::new([]),
            enablement: None,
        };
        gb.add_unless_disabled(node, path, enabled.into());
    }
}

/// Create a node for each `{% snapshot %}` block of the snapshot files. As in
/// dbt, a file without a block defines no snapshot. A file whose blocks
/// cannot be read keeps one node named after it, since it may define some.
fn process_snapshot_files(
    gb: &mut GraphBuilder,
    paths: &[PathBuf],
    project_dir: &Path,
    properties: &project_yaml::EnabledProperties,
) -> Result<Vec<SqlNode>> {
    let evaluator = gb.enabled;
    let files: Vec<Result<Vec<(String, DependencyExtraction)>>> = paths
        .par_iter()
        .map(|path| {
            let content = read_file(path)?;
            // The name in the configs' path: dbt drops only the last extension.
            let file_name = path.file_stem().unwrap_or_default().to_string_lossy();
            let blocks = snapshot_blocks(&content).unwrap_or_else(|_| {
                vec![SnapshotBlock {
                    name: file_stem_str(path),
                    source: content,
                }]
            });
            Ok(blocks
                .into_iter()
                .map(|block| {
                    let enabled = evaluator.evaluate(
                        NodeType::Snapshot,
                        path,
                        &[&file_name, &block.name],
                        [properties.get(&(NodeType::Snapshot, block.name.clone()))],
                    );
                    let extraction = extract_resource_dependencies(
                        &block.source,
                        evaluator.library,
                        evaluator.vars,
                        enabled,
                    );
                    (block.name, extraction)
                })
                .collect())
        })
        .collect();
    let mut snapshots = Vec::new();
    for (path, file) in paths.iter().zip(files) {
        for (name, extraction) in file? {
            let node = NodeData {
                unique_id: format!("snapshot.{name}"),
                label: name,
                node_type: NodeType::Snapshot,
                file_path: Some(path.strip_prefix(project_dir).unwrap_or(path).to_path_buf()),
                description: None,
                materialization: None,
                tags: vec![],
                columns: vec![],
                exposure: None,
                aliases: vec![],
                // Filled in by `link_sql_nodes`.
                dependency_analysis: DependencyAnalysis::new([]),
                enablement: None,
            };
            let Some(idx) = gb.add_unless_disabled(node, path, sql_enabled(&extraction)) else {
                continue;
            };
            snapshots.push(SqlNode {
                path: path.clone(),
                idx,
                extraction,
            });
        }
    }
    Ok(snapshots)
}

/// Create nodes for the singular tests. Every node they can reference must
/// exist, and the disabled ones be known.
fn process_singular_tests(
    gb: &mut GraphBuilder,
    paths: &[PathBuf],
    project_dir: &Path,
    properties: &project_yaml::EnabledProperties,
) -> Result<Vec<SqlNode>> {
    let evaluator = gb.enabled;
    let extractions: Vec<Result<DependencyExtraction>> = paths
        .par_iter()
        .map(|path| {
            let name = file_stem_str(path);
            let enabled = evaluator.evaluate(
                NodeType::Test,
                path,
                &[&name],
                [properties.get(&(NodeType::Test, name.clone()))],
            );
            Ok(extract_resource_dependencies(
                &read_file(path)?,
                evaluator.library,
                evaluator.vars,
                enabled,
            ))
        })
        .collect();
    let mut nodes = Vec::new();
    for (path, extraction) in paths.iter().zip(extractions) {
        let extraction = extraction?;
        // dbt disables a test that references a disabled node. A reference
        // under a condition that is not known keeps the test, and the
        // reference has a reason.
        let (refs, sources) = (
            &extraction.unconditional_refs,
            &extraction.unconditional_sources,
        );
        let enabled = if gb.disabled_call(refs, sources).is_some() {
            SqlEnabled::Disabled
        } else {
            sql_enabled(&extraction)
        };
        let name = file_stem_str(path);
        let node = NodeData {
            unique_id: format!("test.{name}"),
            label: name,
            node_type: NodeType::Test,
            file_path: Some(path.strip_prefix(project_dir).unwrap_or(path).to_path_buf()),
            description: None,
            materialization: None,
            tags: vec![],
            columns: vec![],
            exposure: None,
            aliases: vec![],
            // Filled in by `link_sql_nodes`.
            dependency_analysis: DependencyAnalysis::new([]),
            enablement: None,
        };
        let Some(idx) = gb.add_unless_disabled(node, path, enabled) else {
            continue;
        };
        nodes.push(SqlNode {
            path: path.clone(),
            idx,
            extraction,
        });
    }
    Ok(nodes)
}

/// Add the edges of the ref()/source() calls in SQL, and the reasons why
/// they may be incomplete.
fn link_sql_nodes(gb: &mut GraphBuilder, nodes: Vec<SqlNode>) {
    for SqlNode {
        path,
        idx,
        extraction,
    } in nodes
    {
        let owner_id = gb.graph[idx].unique_id.clone();
        let path = gb.display_path(&path);
        let at = |site: &ExtractionSite| site.clone().at_node(owner_id.clone(), path.clone());
        let mut reasons: Vec<_> = extraction
            .reasons
            .iter()
            .map(|reason| reason.clone().map_site(|site| at(&site)))
            .collect();

        // Use EdgeType::Test when the target node is a test, so all test
        // relationships render with consistent edge labels/styles.
        let (ref_edge, source_edge) = match gb.graph[idx].node_type {
            NodeType::Test => (EdgeType::Test, EdgeType::Test),
            _ => (EdgeType::Ref, EdgeType::Source),
        };
        for (call, site) in extraction.refs.iter().zip(&extraction.ref_sites) {
            gb.link_ref(idx, call, at(site), ref_edge, &mut reasons);
        }
        for (call, site) in extraction.sources.iter().zip(&extraction.source_sites) {
            gb.link_source(idx, call, at(site), source_edge, &mut reasons);
        }
        gb.add_reasons(idx, reasons);
    }
}

/// The dependencies interpreted from a Jinja value written in YAML.
struct YamlDependencies {
    refs: Vec<(RefCall, NodeCallSite)>,
    /// The `refs` called on every path.
    unconditional_refs: Vec<RefCall>,
    sources: Vec<(SourceCall, NodeCallSite)>,
    /// The `sources` called on every path.
    unconditional_sources: Vec<SourceCall>,
    reasons: Vec<NodeDependencyReason>,
    /// The YAML value itself, for reasons about the value as a whole.
    fallback_site: NodeCallSite,
}

/// Create exposure nodes and edges to their dependencies. Each `depends_on`
/// entry is a Jinja expression, as dbt evaluates it. An exposure does not
/// create phantom nodes: a target that does not exist is a reason.
///
/// As in dbt Fusion, an exposure that references a disabled or missing node
/// is left out with a warning. It is kept when the reference is under a
/// condition that is not known, or when dbt may find the target where dlin
/// does not look.
fn process_exposures(gb: &mut GraphBuilder, exposures: &[(ExposureDefinition, PathBuf)]) {
    for (exposure, yaml_path) in exposures {
        let unique_id = format!("exposure.{}", exposure.name);
        let file = gb.project_dirs[0].join(yaml_path);
        let enabled = SqlEnabled::from(gb.enabled.evaluate(
            NodeType::Exposure,
            &file,
            &[&exposure.name],
            [EnabledConfig::value(&exposure.config)],
        ));
        let dependencies: Vec<(&String, YamlDependencies)> = exposure
            .depends_on
            .iter()
            .map(|dep| {
                let template = format!("{{{{ {dep} }}}}");
                let deps = gb.evaluate_yaml(&template, dep, &unique_id, yaml_path);
                (dep, deps)
            })
            .collect();
        let left_out = dependencies.iter().find_map(|(_, deps)| {
            let (refs, sources) = (&deps.unconditional_refs, &deps.unconditional_sources);
            let disabled = gb.disabled_call(refs, sources);
            disabled
                .map(|target| (target, "is disabled"))
                .or_else(|| Some((gb.missing_call(refs, sources)?, "does not exist")))
        });
        if let Some((target, problem)) = left_out
            && !matches!(enabled, SqlEnabled::Disabled)
        {
            crate::warn!(
                "exposure '{}' in {} is left out, as in dbt: {} {}.",
                exposure.name,
                gb.display_path(yaml_path),
                target,
                problem
            );
            continue;
        }
        let node = NodeData {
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
        };
        let Some(idx) = gb.add_unless_disabled(node, &file, enabled) else {
            continue;
        };

        for (dep, deps) in dependencies {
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
                let (id, name) = match &call.version {
                    Some(v) => (
                        format!("model.{}.v{}", call.name, v),
                        format!("{}.v{}", call.name, v),
                    ),
                    None => {
                        let candidates = ref_candidates(&call.name, &gb.node_map, &gb.graph);
                        if candidates.len() > 1 {
                            reasons.push(DependencyReason::AmbiguousRef {
                                name: call.name.clone(),
                                candidates,
                                at: at.clone(),
                            });
                        }
                        (resolve_ref(&call.name, &gb.node_map), call.name.clone())
                    }
                };
                let disabled = gb.disabled_target(&call.name, call.version.as_deref());
                let missing = if disabled.is_some() {
                    missing_ref(call.name, call.package, call.version, disabled, at)
                } else {
                    DependencyReason::DependencyTargetMissing { name, at }
                };
                targets.push((id, missing));
            }
            for (call, at) in deps.sources {
                let id = source_id(&call);
                let missing = if gb.disabled_id(&id).is_some() {
                    DependencyReason::DisabledSource {
                        source: call.source_name,
                        table: call.table_name,
                        at,
                    }
                } else {
                    DependencyReason::DependencyTargetMissing {
                        name: format!("{}.{}", call.source_name, call.table_name),
                        at,
                    }
                };
                targets.push((id, missing));
            }
            for (dep_id, missing) in targets {
                match gb.node_map.get(&dep_id).copied() {
                    Some(dep_idx) => {
                        // An edge to a phantom node is kept, as for SQL
                        // references, but it is not a known dependency.
                        if gb.graph[dep_idx].node_type == NodeType::Phantom {
                            reasons.push(missing);
                        }
                        gb.graph
                            .add_edge(dep_idx, idx, EdgeData::direct(EdgeType::Exposure));
                    }
                    None => reasons.push(missing),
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
    (candidate, name): (String, String),
    yaml_path: &Path,
    test_def: &TestDefinition,
) {
    let (unique_id, suffix) = dedup_unique_id(&candidate, &gb.node_map);
    let label = format!("{name}{}", suffix.unwrap_or_default());
    // The name dbt gives the test when it has neither arguments nor a name
    // of its own.
    let dbt_name = if gb.graph[parent_idx].node_type == NodeType::Source {
        format!("source_{name}")
    } else {
        name
    };
    let dbt_name = test_def
        .body()
        .and_then(|body| body.get("name")?.as_str())
        .unwrap_or(&dbt_name);
    let file = gb.project_dirs[0].join(yaml_path);
    let mut enabled = SqlEnabled::from(gb.enabled.evaluate(
        NodeType::Test,
        &file,
        &[dbt_name],
        [test_def.enabled()],
    ));

    let mut arguments = Vec::new();
    for text in test_strings(test_def) {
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
    // dbt disables a test that references a disabled node, such as the `to`
    // of a `relationships` test, unless under a condition that is not known.
    if arguments.iter().any(|deps| {
        gb.disabled_call(&deps.unconditional_refs, &deps.unconditional_sources)
            .is_some()
    }) {
        enabled = SqlEnabled::Disabled;
    }

    let node = NodeData {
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
    };
    let Some(idx) = gb.add_unless_disabled(node, &file, enabled) else {
        return;
    };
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
fn test_strings(test_def: &TestDefinition) -> Vec<&str> {
    let mut strings = Vec::new();
    for (key, item) in test_def.body().into_iter().flatten() {
        if !matches!(
            key.as_str(),
            "name" | "test_name" | "description" | "column_name"
        ) {
            collect_strings(item, &mut strings);
        }
    }
    strings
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
                let name = format!("{}_{}", test_name, model_def.name);
                add_generic_test_node(gb, parent_idx, (candidate, name), yaml_path, test_def);
            }

            // Column-level tests
            for col in &model_def.columns {
                for test_def in &col.tests {
                    let test_name = match test_def.test_name() {
                        Some(name) => name,
                        None => continue,
                    };
                    let candidate = format!("test.{}.{}.{}", test_name, model_def.name, col.name);
                    let name = format!("{}_{}_{}", test_name, model_def.name, col.name);
                    add_generic_test_node(gb, parent_idx, (candidate, name), yaml_path, test_def);
                }
            }
        }

        // Source-level generic tests (column-level only)
        for source_def in &schema.sources {
            for table in &source_def.tables {
                let parent_id = format!("source.{}.{}", source_def.name, table.name);
                if gb.disabled_id(&parent_id).is_some() {
                    continue;
                }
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
                        let name = format!(
                            "{}_{}_{}_{}",
                            test_name, source_def.name, table.name, col.name
                        );
                        add_generic_test_node(
                            gb,
                            parent_idx,
                            (candidate, name),
                            yaml_path,
                            test_def,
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
    // The check guards against both snapshots of SQL files (in the graph or
    // known to be disabled before this pass) and duplicate YAML definitions (added earlier in
    // this same pass), so each unique_id is added at most once.
    let mut yaml_registered = std::collections::HashSet::<String>::new();
    for (snap_def, yaml_path) in snapshot_defs {
        let unique_id = format!("snapshot.{}", snap_def.name);
        if gb.node_map.contains_key(&unique_id) || gb.disabled.contains(&unique_id) {
            continue;
        }
        let file = gb.project_dirs[0].join(yaml_path);
        let enabled = gb.enabled.evaluate(
            NodeType::Snapshot,
            &file,
            &[&snap_def.name],
            [EnabledConfig::value(&snap_def.config)],
        );
        let node = NodeData {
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
        };
        if gb
            .add_unless_disabled(node, &file, enabled.into())
            .is_some()
        {
            yaml_registered.insert(unique_id);
        }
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
    /// See [`Self::disabled_files`].
    disabled_files: BTreeMap<String, BTreeSet<String>>,
    /// See [`Self::disabled_ids`].
    disabled_ids: BTreeSet<String>,
}

impl GraphBuild {
    fn new(graph: LineageGraph, mut project_gaps: Vec<ProjectGap>) -> Self {
        project_gaps.sort();
        project_gaps.dedup();
        Self {
            graph,
            project_gaps,
            disabled_files: BTreeMap::new(),
            disabled_ids: BTreeSet::new(),
        }
    }

    /// The IDs of the nodes known to be disabled, which are not in the
    /// graph. An enabled node can have the same ID.
    pub fn disabled_ids(&self) -> &BTreeSet<String> {
        &self.disabled_ids
    }

    /// The files, other than YAML, of the nodes known to be disabled,
    /// relative to the project with `/` separators, with their IDs.
    pub fn disabled_files(&self) -> &BTreeMap<String, BTreeSet<String>> {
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
/// resolution and the resource configs of `dbt_project.yml`.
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
        &project.resource_configs(project_dir),
    )
}

/// Build the SQL graph with the macro settings from
/// [`DbtProject::macro_resolution`](crate::parser::project::DbtProject::macro_resolution),
/// without the resource configs of `dbt_project.yml`.
pub fn build_graph_report_with_macro_resolution(
    project_dir: &Path,
    files: &DiscoveredFiles,
    vars: &HashMap<String, serde_json::Value>,
    resolution: &crate::parser::project::MacroResolution,
) -> Result<GraphBuild> {
    let configs = ResourceConfigs {
        project_name: resolution.root_namespace.clone(),
        ..ResourceConfigs::default()
    };
    build(project_dir, files, vars, resolution, &configs)
}

fn build(
    project_dir: &Path,
    files: &DiscoveredFiles,
    vars: &HashMap<String, serde_json::Value>,
    resolution: &crate::parser::project::MacroResolution,
    configs: &ResourceConfigs,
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
    let evaluator = enabled::Evaluator {
        configs,
        library: &library,
        vars,
    };
    // A package can define nodes that a `ref()` or `source()` of the project
    // selects.
    let inventory_complete =
        library.packages.is_empty() && namespaces_complete && files.model_python_files.is_empty();
    let mut gb = GraphBuilder::new(project_dir, project_name, evaluator, inventory_complete);

    let yaml_result = project_yaml::process_yaml_files(&mut gb, files, project_dir, &mut skipped)?;
    // Nor are the nodes of an input that could not be read known.
    gb.inventory_complete &= skipped.is_empty();
    let mut sql_nodes = process_model_files(&mut gb, files, project_dir, &yaml_result)?;
    for (unversioned_id, latest_versioned_id) in &yaml_result.version_aliases {
        gb.add_alias(unversioned_id.clone(), latest_versioned_id);
    }
    process_seed_files(
        &mut gb,
        &files.seed_files,
        project_dir,
        &yaml_result.enabled,
    );
    sql_nodes.extend(process_snapshot_files(
        &mut gb,
        &files.snapshot_sql_files,
        project_dir,
        &yaml_result.enabled,
    )?);
    process_yaml_snapshot_nodes(&mut gb, &yaml_result.snapshot_defs);
    sql_nodes.extend(process_singular_tests(
        &mut gb,
        &files.test_sql_files,
        project_dir,
        &yaml_result.enabled,
    )?);
    link_sql_nodes(&mut gb, sql_nodes);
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
    build.disabled_files = gb.disabled_files;
    build.disabled_ids = gb.disabled;
    build.disabled_ids.extend(gb.disabled_aliases.into_keys());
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
    for prefix in REF_KINDS {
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
