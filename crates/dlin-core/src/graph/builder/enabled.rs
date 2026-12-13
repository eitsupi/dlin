//! The `enabled` config of the project's models before their SQL is
//! rendered, as dbt Fusion merges it: the default, then the `models:`
//! configs of `dbt_project.yml` from the most general to the most specific
//! level, then the model's YAML config and its version's.

use std::collections::HashMap;

use crate::graph::dependency::{DependencyReason, ExtractionSite};
use crate::parser::jinja::interp::{Causes, ConfigBool, MacroLibrary, evaluate_yaml_value};
use crate::parser::project::ModelConfigs;

/// A config value written in YAML, converted to a boolean as dbt Fusion
/// does: a string is true when it is `true` in any case. Jinja in a string
/// is rendered first. `None` when the value sets nothing, as null does.
pub(super) fn yaml_bool(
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

/// The `enabled` of a model before its SQL is rendered: the last of the
/// values set, or true.
pub(super) fn merge(layers: impl IntoIterator<Item = Option<ConfigBool>>) -> ConfigBool {
    layers
        .into_iter()
        .flatten()
        .last()
        .unwrap_or(ConfigBool::Known(true))
}

/// The `enabled` values that `dbt_project.yml` sets for the model with
/// the fully qualified name `fqn`, most general first. They are rendered
/// without the project's macros, as dbt renders the file.
pub(super) fn project_layers(configs: &ModelConfigs, fqn: &[String]) -> Vec<Option<ConfigBool>> {
    let library = MacroLibrary::default();
    configs
        .values(fqn, "enabled")
        .into_iter()
        .map(|value| yaml_bool(value, &library, &configs.vars))
        .collect()
}
