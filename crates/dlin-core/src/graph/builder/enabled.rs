//! The `enabled` config of the project's nodes before their SQL is
//! rendered, as dbt Fusion merges it: the default, then the configs of
//! `dbt_project.yml` for the kind of node, such as `models:`, from the most
//! general to the most specific level, then the node's YAML configs.

use std::collections::HashMap;
use std::path::Path;

use crate::graph::dependency::{DependencyReason, ExtractionSite};
use crate::graph::types::NodeType;
use crate::parser::jinja::interp::{Causes, ConfigBool, MacroLibrary, evaluate_yaml_value};
use crate::parser::project::ResourceConfigs;

/// A config value written in YAML, converted to a boolean as dbt Fusion
/// does: a string is true when it is `true` in any case. Jinja in a string
/// is rendered first. `None` when the value sets nothing, as null does.
fn yaml_bool(
    value: &serde_json::Value,
    library: &MacroLibrary,
    vars: &HashMap<String, serde_json::Value>,
) -> Option<ConfigBool> {
    let unsupported = |text: String| {
        ConfigBool::Unknown(Causes::one(DependencyReason::UnsupportedJinjaConstruct {
            construct: "an enabled config that is not a boolean or a string".to_string(),
            at: ExtractionSite {
                expr: Some(text),
                ..ExtractionSite::default()
            },
        }))
    };
    match value {
        serde_json::Value::Null => None,
        serde_json::Value::Bool(value) => Some(ConfigBool::Known(*value)),
        serde_json::Value::String(text)
            if ["{{", "{%", "{#"].iter().any(|mark| text.contains(mark)) =>
        {
            match evaluate_yaml_value(text, library, vars) {
                Ok(value) => match value.kind() {
                    minijinja::value::ValueKind::Bool => Some(ConfigBool::Known(value.is_true())),
                    minijinja::value::ValueKind::String => {
                        Some(string_bool(value.as_str().unwrap_or_default()))
                    }
                    minijinja::value::ValueKind::None | minijinja::value::ValueKind::Undefined => {
                        None
                    }
                    _ => Some(unsupported(text.clone())),
                },
                Err(causes) => Some(ConfigBool::Unknown(causes)),
            }
        }
        serde_json::Value::String(text) => Some(string_bool(text)),
        other => Some(unsupported(other.to_string())),
    }
}

fn string_bool(text: &str) -> ConfigBool {
    ConfigBool::Known(text.to_lowercase() == "true")
}

/// Evaluates the `enabled` of the project's nodes.
#[derive(Clone, Copy)]
pub(super) struct Evaluator<'a> {
    pub(super) configs: &'a ResourceConfigs,
    /// The project's macros and vars, for the Jinja written in YAML.
    pub(super) library: &'a MacroLibrary,
    pub(super) vars: &'a HashMap<String, serde_json::Value>,
}

impl Evaluator<'_> {
    /// The `enabled` of a node before its SQL is rendered: the last of the
    /// values set, or true. `file` and `names` locate the node in the
    /// project's configs, as [`ResourceConfigs::values`] describes, and
    /// `yaml` are the values of its YAML configs, most general first.
    pub(super) fn evaluate<'v>(
        &self,
        kind: NodeType,
        file: &Path,
        names: &[&str],
        yaml: impl IntoIterator<Item = Option<&'v serde_json::Value>>,
    ) -> ConfigBool {
        // dbt renders `dbt_project.yml` without the project's macros.
        let no_macros = MacroLibrary::default();
        let project = self
            .configs
            .values(kind, file, names, "enabled")
            .into_iter()
            .filter_map(|value| yaml_bool(value, &no_macros, &self.configs.vars));
        let yaml = yaml
            .into_iter()
            .flatten()
            .filter_map(|value| yaml_bool(value, self.library, self.vars));
        project
            .chain(yaml)
            .last()
            .unwrap_or(ConfigBool::Known(true))
    }
}
