use std::path::PathBuf;
use thiserror::Error;

/// The first few inputs, so that a long list from `git diff` stays readable.
fn summarize_inputs(inputs: &[String]) -> String {
    const SHOWN: usize = 3;
    let mut text = inputs
        .iter()
        .take(SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if inputs.len() > SHOWN {
        text.push_str(&format!(" and {} more", inputs.len() - SHOWN));
    }
    text
}

#[derive(Error, Debug)]
#[allow(dead_code)]
pub enum DbtLineageError {
    #[error("dbt project not found: no dbt_project.yml in {0}")]
    ProjectNotFound(PathBuf),

    #[error("Variables cannot be defined in both vars.yml and dbt_project.yml.")]
    ProjectVarsConflict,

    #[error("failed to render {field} in {path}: {message}")]
    ProjectFieldRenderError {
        path: PathBuf,
        field: String,
        message: String,
    },

    #[error("failed to read file {path}: {source}")]
    FileReadError {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("failed to parse YAML in {path}: {source}")]
    YamlParseError {
        path: PathBuf,
        source: serde_saphyr::Error,
    },

    #[error("model not found: {0}")]
    ModelNotFound(String),

    /// Inputs were given, but none of them named a node.
    #[error("no nodes found for the given inputs: {}", summarize_inputs(.0))]
    NoNodesForInputs(Vec<String>),

    #[error("ambiguous node name '{name}': {}. Specify a unique_id.", .candidates.join(", "))]
    AmbiguousNodeName {
        name: String,
        candidates: Vec<String>,
    },

    #[error("ambiguous node path '{path}': {}. Specify a unique_id.", .candidates.join(", "))]
    AmbiguousNodePath {
        path: String,
        candidates: Vec<String>,
    },

    #[error("cycle detected in lineage graph")]
    CycleDetected,

    #[error("duplicate model name '{name}' found in {path1} and {path2}")]
    DuplicateModel {
        name: String,
        path1: PathBuf,
        path2: PathBuf,
    },

    #[error("failed to parse artifact {path}: {source}")]
    ArtifactParseError {
        path: PathBuf,
        source: serde_json::Error,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    fn test_error_display() {
        let err = DbtLineageError::ProjectNotFound(PathBuf::from("/foo"));
        assert_eq!(
            err.to_string(),
            "dbt project not found: no dbt_project.yml in /foo"
        );

        let io_err = io::Error::new(io::ErrorKind::NotFound, "file not found");
        let err = DbtLineageError::FileReadError {
            path: PathBuf::from("/bar.sql"),
            source: io_err,
        };
        assert!(err.to_string().contains("/bar.sql"));

        let err = DbtLineageError::ModelNotFound("orders".into());
        assert_eq!(err.to_string(), "model not found: orders");

        let err = DbtLineageError::CycleDetected;
        assert_eq!(err.to_string(), "cycle detected in lineage graph");

        let err = DbtLineageError::ProjectVarsConflict;
        insta::assert_snapshot!(err.to_string(), @r###"
Variables cannot be defined in both vars.yml and dbt_project.yml.
"###);

        let err = DbtLineageError::DuplicateModel {
            name: "orders".into(),
            path1: PathBuf::from("a.sql"),
            path2: PathBuf::from("b.sql"),
        };
        assert!(err.to_string().contains("duplicate model name"));
        assert!(err.to_string().contains("orders"));
    }
}
