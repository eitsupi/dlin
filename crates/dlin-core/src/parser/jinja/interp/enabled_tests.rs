//! The `enabled` of a model's `config()` calls, as dbt Fusion evaluates
//! them while parsing.

use std::collections::HashMap;
use std::path::PathBuf;

use super::*;

fn run(sql: &str, base: bool, vars: &[(&str, serde_json::Value)]) -> DependencyExtraction {
    let macros = [
        r#"{% macro disable() %}{{ config(enabled=false) }}{% endmacro %}
{% macro flag(name) %}{{ return(var(name, false) and true) }}{% endmacro %}"#,
    ];
    let files: Vec<(PathBuf, String)> = macros
        .iter()
        .map(|source| (PathBuf::from("macros/m.sql"), source.to_string()))
        .collect();
    let library = MacroLibrary::new(&files);
    let vars: HashMap<String, serde_json::Value> = vars
        .iter()
        .map(|(name, value)| (name.to_string(), value.clone()))
        .collect();
    extract_model_dependencies(sql, &library, &vars, Some(ConfigBool::Known(base)))
}

fn enabled(sql: &str) -> SqlEnabled {
    enabled_from(sql, true)
}

fn enabled_from(sql: &str, base: bool) -> SqlEnabled {
    run(sql, base, &[]).enabled.expect("evaluated")
}

fn unknown_codes(enabled: SqlEnabled) -> Vec<&'static str> {
    match enabled {
        SqlEnabled::Unknown(reasons) => reasons.iter().map(|reason| reason.code()).collect(),
        other => panic!("expected unknown, got {other:?}"),
    }
}

const REF: &str = " select * from {{ ref('a') }}";

#[test]
fn false_stops_rendering() {
    let e = run(&format!("{{{{ config(enabled=false) }}}}{REF}"), true, &[]);
    assert_eq!(e.enabled, Some(SqlEnabled::Disabled));
    assert!(e.refs.is_empty());
}

#[test]
fn falsy_values_stop_and_strings_convert() {
    for value in [
        "false",
        "''",
        "none",
        "var('x', false)",
        "'false'",
        "'False'",
        "'0'",
    ] {
        assert_eq!(
            enabled(&format!("{{{{ config(enabled={value}) }}}}{REF}")),
            SqlEnabled::Disabled,
            "{value}"
        );
    }
    for value in ["true", "'True'", "'TRUE'", "var('x', true)"] {
        assert_eq!(
            enabled(&format!("{{{{ config(enabled={value}) }}}}{REF}")),
            SqlEnabled::Enabled,
            "{value}"
        );
    }
}

#[test]
fn a_string_false_does_not_stop_rendering() {
    // 'false' is true in Jinja, so the call after it runs and sets true.
    let e = run(
        &format!("{{{{ config(enabled='false') }}}}{{{{ config(enabled=true) }}}}{REF}"),
        true,
        &[],
    );
    assert_eq!(e.enabled, Some(SqlEnabled::Enabled));
    assert_eq!(e.refs.len(), 1);
}

#[test]
fn true_after_a_stop_does_not_enable() {
    for sql in [
        "{{ config(enabled=false) }}{{ config(enabled=true) }}",
        "{{ config(enabled=true) }}{{ config(enabled=false) }}",
        "{{ config(enabled='') }}{{ config(enabled=true) }}",
        "{{ config(enabled=none) }}{{ config(enabled=true) }}",
    ] {
        assert_eq!(enabled(sql), SqlEnabled::Disabled, "{sql}");
    }
}

#[test]
fn only_calls_on_a_rendered_branch_count() {
    assert_eq!(
        enabled("{% if true %}{{ config(enabled=false) }}{% endif %}"),
        SqlEnabled::Disabled
    );
    assert_eq!(
        enabled("{% if false %}{{ config(enabled=false) }}{% endif %}"),
        SqlEnabled::Enabled
    );
}

#[test]
fn a_call_without_enabled_takes_the_value_from_before_rendering() {
    let tags = "{{ config(tags=['x']) }}";
    let on = "{{ config(enabled=true) }}";
    assert_eq!(enabled_from(tags, false), SqlEnabled::Disabled);
    assert_eq!(
        enabled_from(&format!("{on}{tags}"), false),
        SqlEnabled::Disabled
    );
    assert_eq!(
        enabled_from(&format!("{tags}{on}"), false),
        SqlEnabled::Disabled
    );
    assert_eq!(enabled_from(on, false), SqlEnabled::Enabled);
    assert_eq!(enabled_from("select 1", false), SqlEnabled::Disabled);
    // The string 'false' is set without stopping; the later call sets the
    // value from before rendering again.
    assert_eq!(
        enabled_from(&format!("{{{{ config(enabled='false') }}}}{tags}"), true),
        SqlEnabled::Enabled
    );
    assert_eq!(
        enabled_from("{{ config(enabled='false') }}", true),
        SqlEnabled::Disabled
    );
}

#[test]
fn a_call_in_a_macro_stops_rendering() {
    let e = run(&format!("{{{{ disable() }}}}{REF}"), true, &[]);
    assert_eq!(e.enabled, Some(SqlEnabled::Disabled));
    assert!(e.refs.is_empty());
}

#[test]
fn a_value_from_a_macro_and_vars_is_evaluated() {
    let sql = format!("{{{{ config(enabled=flag('claims_enabled')) }}}}{REF}");
    let on = run(&sql, true, &[("claims_enabled", serde_json::json!(true))]);
    assert_eq!(on.enabled, Some(SqlEnabled::Enabled));
    assert_eq!(on.refs.len(), 1);
    let off = run(&sql, true, &[]);
    assert_eq!(off.enabled, Some(SqlEnabled::Disabled));
    assert!(off.refs.is_empty());
}

#[test]
fn an_unknown_value_leaves_the_model_unknown() {
    // A var without a default may be given on the command line.
    let e = run(
        &format!("{{{{ config(enabled=var('flag')) }}}}{REF}"),
        true,
        &[],
    );
    assert_eq!(unknown_codes(e.enabled.unwrap()), ["unresolved_var"]);
    assert_eq!(e.refs.len(), 1);
    assert_eq!(
        unknown_codes(enabled("{{ config(enabled=target.name == 'prod') }}")),
        ["runtime_value_unknown"]
    );
}

#[test]
fn a_stop_under_an_unknown_condition_leaves_the_model_unknown() {
    let e = run(
        &format!(
            "{{% if target.name == 'prod' %}}{{{{ config(enabled=false) }}}}{{% endif %}}{REF}"
        ),
        true,
        &[],
    );
    assert_eq!(unknown_codes(e.enabled.unwrap()), ["runtime_value_unknown"]);
    // The path that did not stop still calls ref().
    assert_eq!(e.refs.len(), 1);
    // A later true does not undo a stop on the other path.
    assert_eq!(
        unknown_codes(enabled(
            "{% if target.name == 'prod' %}{{ config(enabled=false) }}{% endif %}\
             {{ config(enabled=true) }}"
        )),
        ["runtime_value_unknown"]
    );
    // Every path ends disabled.
    assert_eq!(
        enabled(
            "{% if target.name == 'prod' %}{{ config(enabled=false) }}{% endif %}\
             {{ config(enabled=false) }}"
        ),
        SqlEnabled::Disabled
    );
    assert_eq!(
        enabled(
            "{% if target.name == 'prod' %}{{ config(enabled=false) }}\
             {% else %}{{ config(enabled='false') }}{% endif %}"
        ),
        SqlEnabled::Disabled
    );
    // Both paths set true.
    assert_eq!(
        enabled(
            "{% if target.name == 'prod' %}{{ config(enabled=true) }}\
             {% else %}{{ config(enabled='true') }}{% endif %}"
        ),
        SqlEnabled::Enabled
    );
}

#[test]
fn an_unknown_value_before_rendering_stays_unknown() {
    let causes = Causes::one(DependencyReason::UnresolvedVar {
        name: Some("flag".to_string()),
        at: ExtractionSite::default(),
    });
    let library = MacroLibrary::default();
    let vars = HashMap::new();
    let unknown = |sql: &str| {
        extract_model_dependencies(
            sql,
            &library,
            &vars,
            Some(ConfigBool::Unknown(causes.clone())),
        )
        .enabled
        .unwrap()
    };
    assert_eq!(unknown_codes(unknown("select 1")), ["unresolved_var"]);
    assert_eq!(
        unknown_codes(unknown("{{ config(tags=['x']) }}")),
        ["unresolved_var"]
    );
    assert_eq!(unknown("{{ config(enabled=true) }}"), SqlEnabled::Enabled);
    assert_eq!(unknown("{{ config(enabled=false) }}"), SqlEnabled::Disabled);
}

#[test]
fn a_dict_argument_and_unknown_kwargs_are_read() {
    assert_eq!(
        enabled("{{ config({'enabled': false}) }}"),
        SqlEnabled::Disabled
    );
    assert_eq!(
        unknown_codes(enabled("{{ config(**target.extra) }}")),
        ["runtime_value_unknown"]
    );
}

#[test]
fn not_evaluated_without_a_value_before_rendering() {
    let library = MacroLibrary::default();
    let e = extract_model_dependencies(
        &format!("{{{{ config(enabled=false) }}}}{REF}"),
        &library,
        &HashMap::new(),
        None,
    );
    assert_eq!(e.enabled, None);
    assert_eq!(e.refs.len(), 1);
}

#[test]
fn a_template_that_cannot_be_parsed_is_unknown() {
    assert_eq!(
        unknown_codes(enabled("{{ config(enabled=false) ")),
        ["jinja_render_failed"]
    );
}
