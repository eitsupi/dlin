use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, IsTerminal};
use std::path::{Path, PathBuf};

use path_slash::PathExt as _;

use crate::error::DbtLineageError;
use crate::graph::builder::GraphBuild;
use crate::graph::types::{LineageGraph, NodeType};
use crate::parser::project::{ResolvedPaths, is_sql_file};
use crate::parser::yaml_schema;

/// Classification of a stdin input line
enum InputLine {
    /// A .sql (or enabled Jinja-suffixed SQL) file path under dbt project paths
    /// (absolute path)
    SqlFile(PathBuf),
    /// A .yml/.yaml file path under dbt project paths (absolute path)
    YamlFile(PathBuf),
    /// A bare name (no extension) treated as model/source name
    ModelName(String),
    /// Ignored (non-dbt extension or file outside dbt project paths)
    Ignore,
}

/// Normalize a path by canonicalizing the longest existing ancestor and appending
/// the remaining components.  This resolves symlinks (macOS `/tmp` → `/private/tmp`)
/// and platform prefixes (Windows `\\?\`) without requiring the full path to exist.
pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    // Try canonicalizing the full path first (works when file exists)
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }
    // Otherwise, walk up until we find an existing ancestor
    let mut components_to_append = Vec::new();
    let mut current = path.to_path_buf();
    loop {
        if let Ok(canonical) = current.canonicalize() {
            let mut result = canonical;
            for component in components_to_append.into_iter().rev() {
                result.push(component);
            }
            return result;
        }
        if let Some(file_name) = current.file_name() {
            components_to_append.push(file_name.to_owned());
        }
        if !current.pop() {
            break;
        }
    }
    path.to_path_buf()
}

/// Resolve a potentially relative path to absolute using the given base directory.
/// stdin paths (e.g. from `git diff --name-only`) are relative to the working
/// directory where the command was invoked, which may differ from the dbt project
/// directory when `dbt_project.yml` lives in a subdirectory.
fn to_absolute(path_str: &str, cwd: &Path) -> PathBuf {
    let path = Path::new(path_str);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

/// Read lines from stdin if data is being piped or redirected from a file.
/// Returns an empty Vec if stdin is a terminal (interactive mode) or if
/// stdin is not a pipe/regular file (e.g. /dev/null in CI or AI agent
/// environments).
pub fn read_stdin_lines() -> Vec<String> {
    let stdin = io::stdin();
    if stdin.is_terminal() {
        return Vec::new();
    }

    // In non-TTY environments (CI, AI agents), stdin may be connected to
    // /dev/null or other non-pipe sources that shouldn't be read.
    // Only proceed if stdin is actually a pipe (FIFO) or regular file.
    // We query metadata via the raw file descriptor (fd 0) rather than
    // /dev/stdin so this works in minimal containers that lack /dev/stdin.
    // TODO: Add Windows support using GetFileType() Win32 API to check for
    // FILE_TYPE_PIPE / FILE_TYPE_DISK. Currently Windows falls back to the
    // is_terminal() check only.
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        use std::os::unix::io::{AsRawFd, FromRawFd};
        // Safety: we wrap fd 0 in a File to call metadata(). ManuallyDrop
        // ensures stdin is never closed, even if metadata() were to panic.
        let ft = {
            let f = std::mem::ManuallyDrop::new(unsafe {
                std::fs::File::from_raw_fd(stdin.as_raw_fd())
            });
            match f.metadata() {
                Ok(m) => m.file_type(),
                Err(_) => return Vec::new(),
            }
        };
        if !ft.is_fifo() && !ft.is_file() {
            return Vec::new();
        }
    }

    stdin
        .lock()
        .lines()
        .map_while(|l| l.ok())
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.trim().to_string())
        .collect()
}

/// Classify a single stdin line based on its extension and whether it falls
/// under one of the dbt project source directories.
fn classify_line(line: &str, resolved_paths: &ResolvedPaths, cwd: &Path) -> InputLine {
    let path = Path::new(line);
    if is_sql_file(path, resolved_paths.allow_jinja_file_extensions) {
        let abs = normalize_path(&to_absolute(line, cwd));
        if is_under_dbt_paths(&abs, resolved_paths) {
            return InputLine::SqlFile(abs);
        }
        return InputLine::Ignore;
    }
    // Keep disabled, exact Jinja-suffixed SQL filenames from being
    // reinterpreted as model names. Other dotted names retain the historical
    // model-name behavior.
    if !resolved_paths.allow_jinja_file_extensions
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                [".sql.j2", ".sql.jinja2", ".sql.jinja"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
            })
    {
        return InputLine::Ignore;
    }
    match path.extension().and_then(|e| e.to_str()) {
        Some("yml" | "yaml") => {
            let abs = normalize_path(&to_absolute(line, cwd));
            if is_under_dbt_paths(&abs, resolved_paths) {
                InputLine::YamlFile(abs)
            } else {
                InputLine::Ignore
            }
        }
        Some(ext) => {
            // Has a non-dbt file extension. If it has a path separator it's
            // clearly a file path → ignore.  Without a separator it could be
            // a dbt source name like "raw.orders" (extension = "orders") or a
            // root-level file like "README.md".  We distinguish them by
            // checking against common file extensions.
            if line.contains('/') || line.contains('\\') || is_common_file_extension(ext) {
                InputLine::Ignore
            } else {
                InputLine::ModelName(line.to_string())
            }
        }
        None => {
            // No extension at all (e.g. "stg_orders", "Makefile").
            // Lines with a path separator are non-dbt paths → ignore.
            if line.contains('/') || line.contains('\\') {
                InputLine::Ignore
            } else {
                InputLine::ModelName(line.to_string())
            }
        }
    }
}

/// Common file extensions that are NOT dbt source/model names.
/// Used to distinguish root-level files (e.g. "README.md") from dbt source
/// references (e.g. "raw.orders") when there is no path separator.
///
/// Note: this allowlist is inherently incomplete.  In the rare case that a
/// dbt source table name collides with a listed extension (e.g. a table
/// literally named "py" referenced as "raw.py"), the input will be silently
/// ignored.  Use an explicit model name without the source prefix, or pass
/// the schema YAML path instead.
fn is_common_file_extension(ext: &str) -> bool {
    matches!(
        ext,
        "md" | "txt"
            | "py"
            | "csv"
            | "json"
            | "toml"
            | "cfg"
            | "ini"
            | "rst"
            | "lock"
            | "xml"
            | "html"
            | "htm"
            | "js"
            | "ts"
            | "sh"
            | "bat"
            | "rs"
            | "go"
            | "java"
            | "rb"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "swift"
            | "kt"
            | "log"
            | "env"
            | "gitignore"
    )
}

/// Check whether any of the given input strings look like file paths rather
/// than bare model names.  Used to decide whether to load `DbtProject` for
/// path resolution.
pub fn has_path_like_input(inputs: &[String]) -> bool {
    inputs.iter().any(|s| {
        s.contains('/')
            || s.contains('\\')
            || s.ends_with(".sql")
            || s.ends_with(".sql.j2")
            || s.ends_with(".sql.jinja2")
            || s.ends_with(".sql.jinja")
            || s.ends_with(".yml")
            || s.ends_with(".yaml")
    })
}

/// Check if an absolute path falls under any of the configured dbt project directories.
fn is_under_dbt_paths(abs_path: &Path, resolved_paths: &ResolvedPaths) -> bool {
    let abs_path = normalize_path(abs_path);
    let all_paths = resolved_paths
        .model_paths
        .iter()
        .chain(&resolved_paths.seed_paths)
        .chain(&resolved_paths.snapshot_paths)
        .chain(&resolved_paths.test_paths)
        .chain(&resolved_paths.analysis_paths);

    all_paths.into_iter().any(|dir| abs_path.starts_with(dir))
}

/// The canonical IDs of the nodes that an SQL file defines, sorted. Only a
/// file of snapshots defines several. Nodes of different packages, whose
/// paths are relative to their own package, can share a path: that is an
/// error, as the path does not tell which one is meant.
fn resolve_sql_to_unique_ids(
    abs_path: &Path,
    graph: &LineageGraph,
    project_dir: &Path,
) -> anyhow::Result<Vec<String>> {
    let abs_path = normalize_path(abs_path);
    let project_dir = normalize_path(project_dir);
    let Ok(relative) = abs_path.strip_prefix(&project_dir) else {
        return Ok(Vec::new());
    };
    let relative = relative.to_slash_lossy();
    let mut nodes: Vec<_> = graph
        .node_weights()
        .filter(|node| {
            node.file_path
                .as_ref()
                .is_some_and(|path| path.to_slash_lossy() == relative)
        })
        .collect();
    nodes.sort_unstable_by_key(|node| &node.unique_id);
    let ids: Vec<String> = nodes.iter().map(|node| node.unique_id.clone()).collect();
    // `snapshot.{package}.{name}` in a manifest, `snapshot.{name}` otherwise.
    let scope = |id: &str| id.rsplit_once('.').map(|(scope, _)| scope.to_string());
    let one_file = nodes
        .iter()
        .all(|node| node.node_type == NodeType::Snapshot)
        && ids
            .windows(2)
            .all(|pair| scope(&pair[0]) == scope(&pair[1]));
    if ids.len() > 1 && !one_file {
        return Err(DbtLineageError::AmbiguousNodePath {
            path: relative.into_owned(),
            candidates: ids,
        }
        .into());
    }
    Ok(ids)
}

/// A resource name defined in a YAML schema file.
#[derive(Debug, PartialEq)]
enum YamlName {
    /// An entry that names a node of this kind and nothing else.
    OfKind(NodeType, String),
    Other(String),
}

/// Parse a YAML schema file and return the names of the nodes its entries
/// describe. Entries such as `macros:` and `unit_tests:` describe no node.
fn expand_yaml_names(abs_path: &Path) -> Vec<YamlName> {
    let content = match std::fs::read_to_string(abs_path) {
        Ok(c) => c,
        Err(e) => {
            crate::warn!("could not read {}: {}", abs_path.display(), e);
            return Vec::new();
        }
    };

    let schema = match yaml_schema::parse_schema_file(&content, Some(abs_path)) {
        Ok(s) => s,
        Err(e) => {
            crate::warn!("could not parse {}: {}", abs_path.display(), e);
            return Vec::new();
        }
    };

    let mut names = Vec::new();
    for source in &schema.sources {
        for table in &source.tables {
            names.push(YamlName::OfKind(
                NodeType::Source,
                format!("{}.{}", source.name, table.name),
            ));
        }
    }
    let entries = schema
        .models
        .iter()
        .map(|entry| (NodeType::Model, &entry.name))
        .chain(schema.seeds.iter().map(|e| (NodeType::Seed, &e.name)))
        .chain(
            schema
                .snapshots
                .iter()
                .map(|e| (NodeType::Snapshot, &e.name)),
        )
        .chain(
            schema
                .analyses
                .iter()
                .map(|e| (NodeType::Analysis, &e.name)),
        )
        .chain(
            schema
                .data_tests
                .iter()
                .chain(&schema.tests)
                .map(|e| (NodeType::Test, &e.name)),
        )
        .chain(
            schema
                .exposures
                .iter()
                .map(|e| (NodeType::Exposure, &e.name)),
        );
    names.extend(entries.map(|(kind, name)| YamlName::OfKind(kind, name.clone())));
    for sm in &schema.semantic_models {
        names.push(YamlName::Other(format!("semantic_model.{}", sm.name)));
    }
    for metric in &schema.metrics {
        names.push(YamlName::Other(format!("metric.{}", metric.name)));
    }
    for sq in &schema.saved_queries {
        names.push(YamlName::Other(format!("saved_query.{}", sq.name)));
    }
    names
}

/// Expand SQL paths to unique IDs and YAML paths to resource names for focus
/// lookup. Return an error when an SQL path is ambiguous, or when there are
/// inputs but none of them selects anything.
///
/// `cwd` is the working directory used to resolve relative file paths (e.g.
/// paths from `git diff --name-only`).  This may differ from `project_dir`
/// when the dbt project lives in a subdirectory of the git repository.
pub fn resolve_stdin_inputs(
    lines: &[String],
    graph: &LineageGraph,
    resolved_paths: &ResolvedPaths,
    project_dir: &Path,
    cwd: &Path,
) -> anyhow::Result<Vec<String>> {
    resolve_inputs(
        lines,
        graph,
        &BTreeMap::new(),
        &BTreeSet::new(),
        resolved_paths,
        project_dir,
        cwd,
    )
}

/// Like [`resolve_stdin_inputs`], for the graph of a build: the nodes the
/// build found disabled are skipped with that reason.
pub fn resolve_build_inputs(
    lines: &[String],
    build: &GraphBuild,
    resolved_paths: &ResolvedPaths,
    project_dir: &Path,
    cwd: &Path,
) -> anyhow::Result<Vec<String>> {
    resolve_inputs(
        lines,
        build.graph(),
        build.disabled_files(),
        build.disabled_ids(),
        resolved_paths,
        project_dir,
        cwd,
    )
}

fn resolve_inputs(
    lines: &[String],
    graph: &LineageGraph,
    disabled_files: &BTreeMap<String, BTreeSet<String>>,
    disabled_ids: &BTreeSet<String>,
    resolved_paths: &ResolvedPaths,
    project_dir: &Path,
    cwd: &Path,
) -> anyhow::Result<Vec<String>> {
    let mut seen = std::collections::HashSet::new();
    let mut names = Vec::new();

    for line in lines {
        match classify_line(line, resolved_paths, cwd) {
            InputLine::SqlFile(abs_path) => {
                let ids = resolve_sql_to_unique_ids(&abs_path, graph, project_dir)?;
                let disabled = normalize_path(&abs_path)
                    .strip_prefix(normalize_path(project_dir))
                    .ok()
                    .and_then(|relative| disabled_files.get(relative.to_slash_lossy().as_ref()));
                // The file can also define nodes that are not disabled.
                for id in disabled.into_iter().flatten() {
                    crate::warn!("{} is disabled, skipping it in {}.", id, abs_path.display());
                }
                if ids.is_empty() && disabled.is_none() {
                    crate::warn!("no node found for file {}, skipping.", abs_path.display());
                }
                for id in ids {
                    if seen.insert(id.clone()) {
                        names.push(id);
                    }
                }
            }
            InputLine::YamlFile(abs_path) => {
                for name in expand_yaml_names(&abs_path) {
                    let name = match name {
                        YamlName::OfKind(kind, name) => {
                            let found =
                                crate::graph::filter::find_node_of_kind(graph, kind, &name)?;
                            // A phantom can stand for a disabled node.
                            let known =
                                found.filter(|&idx| graph[idx].node_type != NodeType::Phantom);
                            let id = format!("{}.{name}", kind.label());
                            if known.is_none() && disabled_ids.contains(&id) {
                                crate::warn!(
                                    "{} is disabled, skipping its entry in {}.",
                                    id,
                                    abs_path.display()
                                );
                                continue;
                            }
                            match found {
                                Some(idx) => graph[idx].unique_id.clone(),
                                None => {
                                    crate::warn!(
                                        "no {} found for '{}' in {}, skipping.",
                                        kind.label(),
                                        name,
                                        abs_path.display()
                                    );
                                    continue;
                                }
                            }
                        }
                        YamlName::Other(name) => name,
                    };
                    if seen.insert(name.clone()) {
                        names.push(name);
                    }
                }
            }
            InputLine::ModelName(name) => {
                if seen.insert(name.clone()) {
                    names.push(name);
                }
            }
            InputLine::Ignore => {}
        }
    }

    // Inputs that select nothing must not fall back to the whole project,
    // which is what no input means.
    if names.is_empty() && !lines.is_empty() {
        return Err(DbtLineageError::NoNodesForInputs(lines.to_vec()).into());
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::types::NodeData;
    use std::fs;

    fn make_resolved_paths(project_dir: &Path) -> ResolvedPaths {
        let norm = |name: &str| vec![normalize_path(&project_dir.join(name))];
        ResolvedPaths {
            model_paths: norm("models"),
            seed_paths: norm("seeds"),
            snapshot_paths: norm("snapshots"),
            test_paths: norm("tests"),
            macro_paths: norm("macros"),
            analysis_paths: norm("analyses"),
            allow_jinja_file_extensions: false,
            origins: Default::default(),
        }
    }

    fn make_node(unique_id: &str, label: &str, node_type: NodeType) -> NodeData {
        NodeData {
            unique_id: unique_id.to_string(),
            label: label.to_string(),
            node_type,
            file_path: None,
            description: None,
            materialization: None,
            tags: vec![],
            columns: vec![],
            exposure: None,
            aliases: vec![],
            dependency_analysis: crate::graph::dependency::DependencyAnalysis::new([]),
            enablement: None,
        }
    }

    // --- classify_line tests ---
    // classify_line uses `cwd` to resolve relative paths to absolute.
    // In tests, we pass the tempdir as cwd so that relative paths resolve correctly.

    #[test]
    fn test_classify_sql_under_models() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        let result = classify_line("models/staging/stg_orders.sql", &paths, tmp.path());
        assert!(matches!(result, InputLine::SqlFile(_)));
    }

    #[test]
    fn test_classify_jinja_sql_suffix_respects_project_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let mut paths = make_resolved_paths(tmp.path());
        assert!(matches!(
            classify_line("models/orders.sql.jinja", &paths, tmp.path()),
            InputLine::Ignore
        ));
        paths.allow_jinja_file_extensions = true;
        assert!(matches!(
            classify_line("models/orders.sql.jinja", &paths, tmp.path()),
            InputLine::SqlFile(_)
        ));
        paths.allow_jinja_file_extensions = false;
        for filename in ["orders.sql.j2", "orders.sql.jinja2", "orders.sql.jinja"] {
            assert!(matches!(
                classify_line(&format!("models/{filename}"), &paths, tmp.path()),
                InputLine::Ignore
            ));
        }
        assert!(matches!(
            classify_line("models/orders.sql.other", &paths, tmp.path()),
            InputLine::Ignore
        ));
    }

    #[test]
    fn test_classify_separator_free_dotted_model_name() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        assert!(matches!(
            classify_line("orders.sql.archive", &paths, tmp.path()),
            InputLine::ModelName(name) if name == "orders.sql.archive"
        ));
    }

    #[test]
    fn test_classify_sql_under_snapshots() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        let result = classify_line("snapshots/snap_orders.sql", &paths, tmp.path());
        assert!(matches!(result, InputLine::SqlFile(_)));
    }

    #[test]
    fn test_classify_sql_under_analyses() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        let result = classify_line("analyses/my_analysis.sql", &paths, tmp.path());
        assert!(matches!(result, InputLine::SqlFile(_)));
    }

    #[test]
    fn test_classify_sql_outside_dbt_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        let result = classify_line("other/script.sql", &paths, tmp.path());
        assert!(matches!(result, InputLine::Ignore));
    }

    #[test]
    fn test_classify_yml_under_models() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        let result = classify_line("models/staging/schema.yml", &paths, tmp.path());
        assert!(matches!(result, InputLine::YamlFile(_)));
    }

    #[test]
    fn test_classify_yaml_under_models() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        let result = classify_line("models/schema.yaml", &paths, tmp.path());
        assert!(matches!(result, InputLine::YamlFile(_)));
    }

    #[test]
    fn test_classify_yml_outside_dbt_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        let result = classify_line(".github/workflows/ci.yml", &paths, tmp.path());
        assert!(matches!(result, InputLine::Ignore));
    }

    #[test]
    fn test_classify_non_dbt_extension_with_separator() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        // Files with path separators and non-dbt extensions are ignored
        assert!(matches!(
            classify_line("seeds/data.csv", &paths, tmp.path()),
            InputLine::Ignore
        ));
        assert!(matches!(
            classify_line("models/model.py", &paths, tmp.path()),
            InputLine::Ignore
        ));
    }

    #[test]
    fn test_classify_non_dbt_extension_without_separator() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        // Root-level files with common extensions are ignored
        assert!(matches!(
            classify_line("README.md", &paths, tmp.path()),
            InputLine::Ignore
        ));
        assert!(matches!(
            classify_line("Cargo.toml", &paths, tmp.path()),
            InputLine::Ignore
        ));
        assert!(matches!(
            classify_line("setup.py", &paths, tmp.path()),
            InputLine::Ignore
        ));
    }

    #[test]
    fn test_classify_no_extension() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        let result = classify_line("stg_orders", &paths, tmp.path());
        assert!(matches!(result, InputLine::ModelName(ref n) if n == "stg_orders"));
    }

    #[test]
    fn test_classify_source_name() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        // "raw.orders" has no recognized extension (.orders is not .sql/.yml/.yaml)
        let result = classify_line("raw.orders", &paths, tmp.path());
        assert!(matches!(result, InputLine::ModelName(ref n) if n == "raw.orders"));
    }

    // --- is_under_dbt_paths tests ---

    #[test]
    fn test_is_under_dbt_paths_nested() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        let abs = tmp.path().join("models/staging/stg_orders.sql");
        assert!(is_under_dbt_paths(&abs, &paths));
    }

    #[test]
    fn test_is_under_dbt_paths_absolute() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        let abs = tmp.path().join("models/orders.sql");
        assert!(is_under_dbt_paths(&abs, &paths));
    }

    #[test]
    fn test_is_not_under_dbt_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        let abs = tmp.path().join("other/file.sql");
        assert!(!is_under_dbt_paths(&abs, &paths));
    }

    // --- resolve_sql_to_unique_ids tests ---

    #[test]
    fn test_resolve_sql_to_unique_ids_found() {
        let project_dir = Path::new("/project");
        let mut graph = LineageGraph::new();
        let mut node = make_node("model.stg_orders", "stg_orders", NodeType::Model);
        node.file_path = Some(PathBuf::from("models/staging/stg_orders.sql"));
        graph.add_node(node);

        let abs = Path::new("/project/models/staging/stg_orders.sql");
        let result = resolve_sql_to_unique_ids(abs, &graph, project_dir).unwrap();
        assert_eq!(result, ["model.stg_orders"]);
    }

    #[test]
    fn test_resolve_sql_to_unique_ids_not_found() {
        let project_dir = Path::new("/project");
        let graph = LineageGraph::new();

        let abs = Path::new("/project/models/nonexistent.sql");
        let result = resolve_sql_to_unique_ids(abs, &graph, project_dir).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn test_resolve_sql_to_unique_ids_of_several_nodes() {
        let resolve = |nodes: &[(&str, NodeType)]| {
            let mut graph = LineageGraph::new();
            for &(id, kind) in nodes {
                let mut node = make_node(id, id, kind);
                node.file_path = Some("x/f.sql".into());
                graph.add_node(node);
            }
            resolve_sql_to_unique_ids(Path::new("/p/x/f.sql"), &graph, Path::new("/p"))
        };
        for ids in [
            ["snapshot.a", "snapshot.b"],
            ["snapshot.p.a", "snapshot.p.b"],
        ] {
            let nodes = [(ids[1], NodeType::Snapshot), (ids[0], NodeType::Snapshot)];
            assert_eq!(resolve(&nodes).unwrap(), ids);
        }
        // Each package has its own file of that path.
        for (ids, kind) in [
            (["snapshot.p.a", "snapshot.q.b"], NodeType::Snapshot),
            (["model.p.f", "model.q.f"], NodeType::Model),
        ] {
            let error = resolve(&ids.map(|id| (id, kind))).unwrap_err().to_string();
            assert!(error.contains("ambiguous node path 'x/f.sql'"), "{error}");
        }
    }

    fn expand_yaml_name_strings(path: &Path) -> Vec<String> {
        expand_yaml_names(path)
            .into_iter()
            .map(|name| match name {
                YamlName::OfKind(_, name) | YamlName::Other(name) => name,
            })
            .collect()
    }

    // --- expand_yaml_names tests ---

    #[test]
    fn test_expand_yaml_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let yaml_path = tmp.path().join("schema.yml");
        fs::write(
            &yaml_path,
            r#"
sources:
  - name: raw
    tables:
      - name: orders
      - name: customers
"#,
        )
        .unwrap();

        let names = expand_yaml_name_strings(&yaml_path);
        assert_eq!(names, vec!["raw.orders", "raw.customers"]);
    }

    #[test]
    fn test_expand_yaml_models() {
        let tmp = tempfile::tempdir().unwrap();
        let yaml_path = tmp.path().join("schema.yml");
        fs::write(
            &yaml_path,
            r#"
models:
  - name: stg_orders
  - name: stg_customers
"#,
        )
        .unwrap();

        let names = expand_yaml_name_strings(&yaml_path);
        assert_eq!(names, vec!["stg_orders", "stg_customers"]);
    }

    #[test]
    fn test_expand_yaml_mixed() {
        let tmp = tempfile::tempdir().unwrap();
        let yaml_path = tmp.path().join("schema.yml");
        fs::write(
            &yaml_path,
            r#"
sources:
  - name: raw
    tables:
      - name: orders
models:
  - name: stg_orders
"#,
        )
        .unwrap();

        let names = expand_yaml_name_strings(&yaml_path);
        assert_eq!(names, vec!["raw.orders", "stg_orders"]);
    }

    #[test]
    fn test_expand_yaml_semantic_layer_types() {
        let tmp = tempfile::tempdir().unwrap();
        let yaml_path = tmp.path().join("semantic.yml");
        fs::write(
            &yaml_path,
            r#"
semantic_models:
  - name: orders_sm
    model: ref('orders')
metrics:
  - name: revenue
    type: simple
    type_params:
      measure: total_revenue
saved_queries:
  - name: revenue_by_month
"#,
        )
        .unwrap();

        let names = expand_yaml_name_strings(&yaml_path);
        assert!(
            names.contains(&"semantic_model.orders_sm".to_string()),
            "missing semantic_model.orders_sm in {:?}",
            names
        );
        assert!(
            names.contains(&"metric.revenue".to_string()),
            "missing metric.revenue in {:?}",
            names
        );
        assert!(
            names.contains(&"saved_query.revenue_by_month".to_string()),
            "missing saved_query.revenue_by_month in {:?}",
            names
        );
    }

    #[test]
    fn test_expand_yaml_file_not_found() {
        let names = expand_yaml_name_strings(Path::new("/nonexistent/schema.yml"));
        assert!(names.is_empty());
    }

    #[test]
    fn test_expand_yaml_empty_file() {
        let tmp = tempfile::tempdir().unwrap();
        let yaml_path = tmp.path().join("schema.yml");
        fs::write(&yaml_path, "").unwrap();

        let names = expand_yaml_name_strings(&yaml_path);
        assert!(names.is_empty());
    }

    // --- has_path_like_input tests ---

    #[test]
    fn test_has_path_like_input_with_paths() {
        assert!(has_path_like_input(&["models/foo.sql".into()]));
        assert!(has_path_like_input(&[
            "stg_orders".into(),
            "models/bar.yml".into()
        ]));
        assert!(has_path_like_input(&["schema.yaml".into()]));
        assert!(has_path_like_input(&["orders.sql.jinja".into()]));
    }

    #[test]
    fn test_has_path_like_input_model_names_only() {
        assert!(!has_path_like_input(&["stg_orders".into()]));
        assert!(!has_path_like_input(&[
            "raw.orders".into(),
            "customers".into()
        ]));
    }

    // --- resolve_stdin_inputs integration tests ---

    #[test]
    fn test_resolve_stdin_model_name() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        let graph = LineageGraph::new();

        let lines = vec!["stg_orders".to_string()];
        let result = resolve_stdin_inputs(&lines, &graph, &paths, tmp.path(), tmp.path()).unwrap();
        assert_eq!(result, vec!["stg_orders"]);
    }

    #[test]
    fn test_resolve_stdin_yaml_model_entry_selects_only_models() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        fs::create_dir_all(tmp.path().join("models")).unwrap();
        fs::write(
            tmp.path().join("models/schema.yml"),
            r#"
models:
  - name: orders
  - name: daily
  - name: weekly
  - name: legacy
  - name: report
"#,
        )
        .unwrap();
        let mut graph = LineageGraph::new();
        graph.add_node(make_node("model.orders", "orders", NodeType::Model));
        graph.add_node(make_node("analysis.orders", "orders", NodeType::Analysis));
        let mut daily = make_node("model.daily.v2", "daily_v2", NodeType::Model);
        daily.aliases = vec!["model.daily".to_string()];
        graph.add_node(daily);
        // A declared version whose SQL is missing stays reachable.
        let mut weekly = make_node("model.weekly.v2", "weekly.v2", NodeType::Phantom);
        weekly.aliases = vec!["model.weekly".to_string()];
        graph.add_node(weekly);
        // So does a model that is gone but still referenced by `ref()`.
        graph.add_node(make_node("model.legacy", "legacy", NodeType::Phantom));
        // The model `report` is missing; other resources have its name.
        graph.add_node(make_node("analysis.report", "report", NodeType::Analysis));
        graph.add_node(make_node("seed.report", "report", NodeType::Seed));

        let lines = vec!["models/schema.yml".to_string()];
        let result = resolve_stdin_inputs(&lines, &graph, &paths, tmp.path(), tmp.path()).unwrap();
        assert_eq!(
            result,
            [
                "model.orders",
                "model.daily.v2",
                "model.weekly.v2",
                "model.legacy"
            ]
        );

        // Skipping the only entry selects nothing rather than everything.
        fs::write(
            tmp.path().join("models/schema.yml"),
            r#"
models:
  - name: report
"#,
        )
        .unwrap();
        let error =
            resolve_stdin_inputs(&lines, &graph, &paths, tmp.path(), tmp.path()).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<DbtLineageError>(),
            Some(DbtLineageError::NoNodesForInputs(_))
        ));
    }

    #[test]
    fn test_resolve_stdin_yaml_entries_select_only_their_kind() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        fs::create_dir_all(tmp.path().join("models")).unwrap();
        // A graph from SQL files, and one from a manifest, whose IDs have
        // the package.
        for package in ["", "shop."] {
            let mut graph = LineageGraph::new();
            for kind in [
                NodeType::Model,
                NodeType::Seed,
                NodeType::Snapshot,
                NodeType::Analysis,
                NodeType::Test,
                NodeType::Exposure,
            ] {
                let id = format!("{}.{package}report", kind.label());
                graph.add_node(make_node(&id, "report", kind));
            }
            graph.add_node(make_node("model.gone", "gone", NodeType::Phantom));

            for (key, kind) in [
                ("seeds", "seed"),
                ("snapshots", "snapshot"),
                ("analyses", "analysis"),
                ("data_tests", "test"),
                ("tests", "test"),
                ("exposures", "exposure"),
            ] {
                // `gone` is an unresolved model, so no entry here names it.
                let yaml = format!("{key}:\n  - name: gone\n  - name: report\n");
                fs::write(tmp.path().join("models/schema.yml"), yaml).unwrap();
                let lines = vec!["models/schema.yml".to_string()];
                let result =
                    resolve_stdin_inputs(&lines, &graph, &paths, tmp.path(), tmp.path()).unwrap();
                assert_eq!(result, [format!("{kind}.{package}report")], "{key}");
            }
        }
    }

    #[test]
    fn test_resolve_stdin_yaml_without_node_entries_selects_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        fs::create_dir_all(tmp.path().join("models")).unwrap();
        fs::write(
            tmp.path().join("models/macros.yml"),
            r#"
macros:
  - name: orders
"#,
        )
        .unwrap();
        let mut graph = LineageGraph::new();
        graph.add_node(make_node("model.orders", "orders", NodeType::Model));

        let mut lines = vec!["models/macros.yml".to_string()];
        let error =
            resolve_stdin_inputs(&lines, &graph, &paths, tmp.path(), tmp.path()).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<DbtLineageError>(),
            Some(DbtLineageError::NoNodesForInputs(_))
        ));

        // It does not get in the way of inputs that select a node.
        lines.push("orders".to_string());
        let result = resolve_stdin_inputs(&lines, &graph, &paths, tmp.path(), tmp.path()).unwrap();
        assert_eq!(result, ["orders"]);
    }

    #[test]
    fn test_resolve_stdin_yaml_model_entry_in_several_packages_is_ambiguous() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        fs::create_dir_all(tmp.path().join("models")).unwrap();
        fs::write(
            tmp.path().join("models/schema.yml"),
            r#"
models:
  - name: orders
"#,
        )
        .unwrap();
        let mut graph = LineageGraph::new();
        for id in ["model.shop.orders", "model.erp.orders"] {
            let mut node = make_node(id, "orders", NodeType::Model);
            node.aliases = vec!["model.orders".to_string()];
            graph.add_node(node);
        }

        let lines = vec!["models/schema.yml".to_string()];
        let error =
            resolve_stdin_inputs(&lines, &graph, &paths, tmp.path(), tmp.path()).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<DbtLineageError>(),
            Some(DbtLineageError::AmbiguousNodeName { candidates, .. })
                if candidates == &["model.erp.orders", "model.shop.orders"]
        ));
    }

    #[test]
    fn test_resolve_stdin_ignores_non_dbt() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        let graph = LineageGraph::new();

        // Files with path separators and non-dbt extensions are ignored
        let lines = vec![
            "docs/README.md".to_string(),
            "seeds/data.csv".to_string(),
            "stg_orders".to_string(),
        ];
        let result = resolve_stdin_inputs(&lines, &graph, &paths, tmp.path(), tmp.path()).unwrap();
        assert_eq!(result, vec!["stg_orders"]);
    }

    #[test]
    fn test_resolve_stdin_inputs_selecting_nothing_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        let graph = LineageGraph::new();

        let lines: Vec<String> = ["docs/README.md", "a/b.md", "c/d.md", "e/f.md"]
            .map(String::from)
            .to_vec();
        let error = resolve_stdin_inputs(&lines, &graph, &paths, tmp.path(), tmp.path())
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "no nodes found for the given inputs: docs/README.md, a/b.md, c/d.md and 1 more"
        );
    }

    #[test]
    fn test_resolve_stdin_deduplicates_paths_and_retains_explicit_names() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        let mut graph = LineageGraph::new();
        let mut node = make_node("model.stg_orders", "stg_orders", NodeType::Model);
        node.file_path = Some(PathBuf::from("models/stg_orders.sql"));
        graph.add_node(node);

        // An explicit name still needs name resolution even when a path matched.
        let models_dir = tmp.path().join("models");
        fs::create_dir_all(&models_dir).unwrap();
        let lines = vec![
            "models/stg_orders.sql".to_string(),
            "stg_orders".to_string(),
            "models/stg_orders.sql".to_string(),
        ];
        let result = resolve_stdin_inputs(&lines, &graph, &paths, tmp.path(), tmp.path()).unwrap();
        assert_eq!(result, vec!["model.stg_orders", "stg_orders"]);
    }

    #[test]
    fn test_resolve_stdin_ignores_root_files() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        let graph = LineageGraph::new();

        // Root-level files with common extensions are ignored (no separator)
        let lines = vec![
            "README.md".to_string(),
            "Cargo.toml".to_string(),
            "stg_orders".to_string(),
        ];
        let result = resolve_stdin_inputs(&lines, &graph, &paths, tmp.path(), tmp.path()).unwrap();
        assert_eq!(result, vec!["stg_orders"]);
    }

    // --- classify_line + resolve integration (cwd-aware) ---

    #[test]
    fn test_classify_and_resolve_sql() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = make_resolved_paths(tmp.path());
        let mut graph = LineageGraph::new();
        let mut node = make_node("model.stg_orders", "stg_orders", NodeType::Model);
        node.file_path = Some(PathBuf::from("models/staging/stg_orders.sql"));
        graph.add_node(node);

        // Simulate: cwd = tmp.path(), stdin line = relative path
        let line = "models/staging/stg_orders.sql";
        match classify_line(line, &paths, tmp.path()) {
            InputLine::SqlFile(abs_path) => {
                let label = resolve_sql_to_unique_ids(&abs_path, &graph, tmp.path()).unwrap();
                assert_eq!(label, ["model.stg_orders"]);
            }
            other => panic!("Expected SqlFile, got {:?}", std::mem::discriminant(&other)),
        }
    }

    #[test]
    fn test_classify_and_resolve_jinja_sql_path() {
        let tmp = tempfile::tempdir().unwrap();
        let mut paths = make_resolved_paths(tmp.path());
        paths.allow_jinja_file_extensions = true;
        let mut graph = LineageGraph::new();
        let mut node = make_node("model.orders", "orders", NodeType::Model);
        node.file_path = Some(PathBuf::from("models/orders.sql.jinja"));
        graph.add_node(node);

        let result = resolve_stdin_inputs(
            &["models/orders.sql.jinja".to_string()],
            &graph,
            &paths,
            tmp.path(),
            tmp.path(),
        )
        .unwrap();
        assert_eq!(result, vec!["model.orders"]);
    }

    #[test]
    fn test_classify_and_resolve_yaml() {
        let tmp = tempfile::tempdir().unwrap();
        let models_dir = tmp.path().join("models");
        fs::create_dir_all(&models_dir).unwrap();
        fs::write(
            models_dir.join("schema.yml"),
            "sources:\n  - name: raw\n    tables:\n      - name: orders\n",
        )
        .unwrap();

        let paths = make_resolved_paths(tmp.path());

        let line = "models/schema.yml";
        match classify_line(line, &paths, tmp.path()) {
            InputLine::YamlFile(abs_path) => {
                let names = expand_yaml_name_strings(&abs_path);
                assert_eq!(names, vec!["raw.orders"]);
            }
            other => panic!(
                "Expected YamlFile, got {:?}",
                std::mem::discriminant(&other)
            ),
        }
    }

    #[test]
    fn test_classify_and_resolve_mixed() {
        let tmp = tempfile::tempdir().unwrap();
        let models_dir = tmp.path().join("models");
        fs::create_dir_all(models_dir.join("staging")).unwrap();
        fs::write(
            models_dir.join("schema.yml"),
            "sources:\n  - name: raw\n    tables:\n      - name: orders\n",
        )
        .unwrap();

        let paths = make_resolved_paths(tmp.path());
        let mut graph = LineageGraph::new();
        let mut node = make_node("model.stg_orders", "stg_orders", NodeType::Model);
        node.file_path = Some(PathBuf::from("models/staging/stg_orders.sql"));
        graph.add_node(node);

        let inputs = vec![
            "models/staging/stg_orders.sql",
            "models/schema.yml",
            "raw.customers",
            ".github/workflows/ci.yml",
            "docs/README.md",
        ];

        let mut result = Vec::new();
        for line in inputs {
            match classify_line(line, &paths, tmp.path()) {
                InputLine::SqlFile(abs) => {
                    result.extend(resolve_sql_to_unique_ids(&abs, &graph, tmp.path()).unwrap());
                }
                InputLine::YamlFile(abs) => {
                    result.extend(expand_yaml_name_strings(&abs));
                }
                InputLine::ModelName(name) => result.push(name),
                InputLine::Ignore => {}
            }
        }
        assert_eq!(
            result,
            vec!["model.stg_orders", "raw.orders", "raw.customers"]
        );
    }

    #[test]
    fn test_subdir_project_path_resolution() {
        // Simulate: git root = tmp, dbt project in tmp/dbt/
        let tmp = tempfile::tempdir().unwrap();
        let dbt_dir = tmp.path().join("dbt");
        let models_dir = dbt_dir.join("models");
        fs::create_dir_all(&models_dir).unwrap();

        // resolved_paths are absolute under dbt_dir
        let paths = make_resolved_paths(&dbt_dir);

        let mut graph = LineageGraph::new();
        let mut node = make_node("model.stg_orders", "stg_orders", NodeType::Model);
        // file_path stored relative to project_dir (dbt/)
        node.file_path = Some(PathBuf::from("models/stg_orders.sql"));
        graph.add_node(node);

        // stdin line is relative to CWD (git root), so includes "dbt/" prefix
        let line = "dbt/models/stg_orders.sql";
        // cwd = git root (tmp.path())
        match classify_line(line, &paths, tmp.path()) {
            InputLine::SqlFile(abs_path) => {
                // abs_path should be tmp/dbt/models/stg_orders.sql
                // project_dir = dbt_dir = tmp/dbt
                let label = resolve_sql_to_unique_ids(&abs_path, &graph, &dbt_dir).unwrap();
                assert_eq!(label, ["model.stg_orders"]);
            }
            other => panic!("Expected SqlFile, got {:?}", std::mem::discriminant(&other)),
        }
    }

    // --- stdin file-type detection tests ---

    /// Verify that the fd-based metadata approach correctly identifies
    /// /dev/null as neither a FIFO nor a regular file (so it would be skipped).
    #[cfg(unix)]
    #[test]
    fn test_dev_null_is_not_fifo_or_file() {
        use std::os::unix::fs::FileTypeExt;

        let f = std::fs::File::open("/dev/null").unwrap();
        let ft = f.metadata().unwrap().file_type();
        // /dev/null is a character device — not a pipe, not a regular file
        assert!(!ft.is_fifo());
        assert!(!ft.is_file());
    }

    /// Verify that a regular file is correctly detected as a file (readable stdin source).
    #[cfg(unix)]
    #[test]
    fn test_regular_file_is_file() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let ft = tmp.as_file().metadata().unwrap().file_type();
        assert!(ft.is_file());
    }
}
