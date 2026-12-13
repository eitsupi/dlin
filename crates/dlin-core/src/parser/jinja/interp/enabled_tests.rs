//! The `enabled` of a model's `config()` calls, as dbt Fusion evaluates
//! them while parsing.

use std::collections::HashMap;
use std::path::PathBuf;

use super::*;

fn run(sql: &str, base: bool, vars: &[(&str, serde_json::Value)]) -> DependencyExtraction {
    let macros = [
        r#"{% macro disable() %}{{ config(enabled=false) }}{% endmacro %}
{% macro flag(name) %}{{ return(var(name, false) and true) }}{% endmacro %}
{% macro ref_b() %}{{ ref('b') }}{% endmacro %}"#,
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

fn run_vars(sql: &str, base: bool, vars: &[(&str, serde_json::Value)]) -> SqlEnabled {
    run(sql, base, vars).enabled.expect("evaluated")
}

/// The refs a test calls on every path, as `extract_dependencies` finds them.
fn unconditional(sql: &str) -> Vec<String> {
    let library = MacroLibrary::new(&[(
        PathBuf::from("macros/m.sql"),
        r#"{% macro ref_b() %}{{ ref('b') }}{% endmacro %}"#.to_string(),
    )]);
    let vars = HashMap::from([("x".to_string(), serde_json::Value::from("{{ ref('b') }}"))]);
    extract_dependencies(sql, &library, &vars)
        .unconditional_refs
        .into_iter()
        .map(|call| call.name)
        .collect()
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

#[test]
fn a_loop_of_unknown_length_may_set_enabled() {
    // The loop may run, so the model may be enabled.
    let e = run(
        &format!(
            "{{% for item in var('items') %}}{{{{ config(enabled=true) }}}}{{% endfor %}}{REF}"
        ),
        false,
        &[],
    );
    assert_eq!(unknown_codes(e.enabled.unwrap()), ["unresolved_var"]);
    assert_eq!(e.refs.len(), 1);
    assert_eq!(
        unknown_codes(enabled(
            "{% for item in var('items') %}{{ config(enabled='false') }}{% endfor %}"
        )),
        ["unresolved_var"]
    );
}

#[test]
fn a_loop_filter_that_stops_stops_only_the_items_it_runs_for() {
    // No item may be iterated, so the filter may never run.
    let e = run(
        &format!("{{% for x in var('items') if config(enabled=false) %}}x{{% endfor %}}{REF}"),
        true,
        &[],
    );
    assert_eq!(unknown_codes(e.enabled.unwrap()), ["unresolved_var"]);
    assert_eq!(e.refs.len(), 1);
    // The filter surely runs for the first item.
    assert_eq!(
        enabled("{% for x in [1, 2] if config(enabled=false) %}{% endfor %}"),
        SqlEnabled::Disabled
    );
    // The body breaks before the filter runs for the second item.
    let e = run(
        &format!(
            "{{% for x in [1, 2] if x == 1 or config(enabled=false) %}}{{% break %}}{{% endfor %}}{REF}"
        ),
        true,
        &[],
    );
    assert_ne!(e.enabled, Some(SqlEnabled::Disabled));
    assert_eq!(e.refs.len(), 1);
}

#[test]
fn a_call_that_is_not_followed_may_set_enabled() {
    // The package macro may call `config(enabled=true)`.
    let e = run(&format!("{{{{ pkg.enable_model() }}}}{REF}"), false, &[]);
    assert_eq!(
        unknown_codes(e.enabled.unwrap()),
        ["unsupported_macro_namespace"]
    );
    assert_eq!(e.refs.len(), 1);
    // It is taken not to disable the model, though it may.
    assert_eq!(
        enabled("{{ pkg.m() }}{{ config(enabled=true) }} select 1"),
        SqlEnabled::Enabled
    );
    assert_eq!(enabled("{{ m() }} select 1"), SqlEnabled::Enabled);
    assert_eq!(
        unknown_codes(enabled_from("{{ m() }} select 1", false)),
        ["unresolved_call"]
    );
    // A later false disables the model whatever it did.
    assert_eq!(
        enabled("{{ pkg.m() }}{{ config(enabled=false) }}"),
        SqlEnabled::Disabled
    );
    assert_eq!(
        unknown_codes(enabled_from("{{ adapter.dispatch('m')() }}", false)),
        ["unsupported_dispatch"]
    );
    // Recursion beyond the depth limit is not followed either.
    assert_eq!(
        unknown_codes(enabled_from(
            "{% macro r() %}{{ r() }}{% endmacro %}{{ r() }}",
            false
        )),
        ["analysis_limit_reached"]
    );
}

#[test]
fn a_call_that_is_not_followed_may_change_what_its_caller_sees() {
    // `wrap` may call the body, which sets the flag.
    let e = enabled(
        "{% set ns = namespace(on=false) %}\
         {% call pkg.wrap() %}{% set ns.on = true %}{% endcall %}\
         {{ config(enabled=ns.on) }}",
    );
    assert_ne!(e, SqlEnabled::Disabled);
}

#[test]
fn a_var_rendered_in_the_model_context_sets_enabled() {
    let x = |text: &str| [("x", serde_json::Value::from(text))];
    assert_eq!(
        run_vars(
            "{{ var('x') }} select 1",
            false,
            &x("{{ config(enabled=true) }}")
        ),
        SqlEnabled::Enabled
    );
    assert_eq!(
        run_vars(
            "{{ var('x') }} select 1",
            true,
            &x("{{ config(enabled=false) }}")
        ),
        SqlEnabled::Disabled
    );
    // A rendering that cannot be followed may call `config()`.
    assert_eq!(
        unknown_codes(run_vars(
            "{{ var('x') }} select 1",
            false,
            &x("{{ config(enabled=true) ")
        )),
        ["jinja_render_failed"]
    );
}

#[test]
fn positional_arguments_of_unknown_number_reach_later_parameters() {
    // `args` may be [0, true].
    assert_eq!(
        unknown_codes(enabled(
            "{% macro m(x, on=false) %}{{ config(enabled=on) }}{% endmacro %}\
             {{ m(*var('args')) }}"
        )),
        ["unresolved_var"]
    );
}

#[test]
fn env_var_defaults_do_not_disable_a_model() {
    // Another environment may set the variable.
    let e = run(
        &format!("{{{{ config(enabled=env_var('ON', 'false') == 'true') }}}}{REF}"),
        true,
        &[],
    );
    assert_eq!(unknown_codes(e.enabled.unwrap()), ["runtime_value_unknown"]);
    // The dependencies after the stop under the default are kept.
    assert_eq!(e.refs.len(), 1);
    assert_eq!(
        unknown_codes(enabled_from(
            "{% if env_var('ON', '0') == '1' %}{{ config(enabled=true) }}{% endif %}",
            false
        )),
        ["runtime_value_unknown"]
    );
    // A value that does not depend on the variable is still known.
    assert_eq!(
        enabled("{{ config(schema=env_var('S', 'x'), enabled=false) }}"),
        SqlEnabled::Disabled
    );
    // Also when the default stops only the incremental rendering.
    let e = run(
        "{% if is_incremental() %}\
         {{ config(enabled=env_var('ON', 'false') == 'true') }}\
         select * from {{ ref('incremental_source') }}\
         {% else %}select * from {{ ref('base_source') }}{% endif %}",
        true,
        &[],
    );
    assert_eq!(e.enabled, Some(SqlEnabled::Enabled));
    assert_eq!(e.refs.len(), 2, "{:?}", e.refs);
    // The dependencies still take the default.
    let e = run("select * from {{ ref(env_var('M', 'a')) }}", true, &[]);
    assert_eq!(e.enabled, Some(SqlEnabled::Enabled));
    assert_eq!(e.refs.len(), 1);
    // So does a value in YAML, which must hold in every environment.
    assert!(
        evaluate_yaml_value(
            "{{ env_var('ON', 'false') }}",
            &MacroLibrary::default(),
            &HashMap::new()
        )
        .is_err()
    );
}

#[test]
fn a_ref_on_every_path_is_unconditional() {
    assert_eq!(
        unconditional(
            "{% if target.name == 'prod' %}select * from {{ ref('b') }} where id is null\
             {% else %}select * from {{ ref('b') }} where id < 0{% endif %}"
        ),
        ["b"]
    );
    assert_eq!(unconditional("select * from {{ ref_b() }}"), ["b"]);
    // Through a macro or a var template on every branch.
    assert_eq!(
        unconditional(
            "{% if target.name == 'prod' %}select * from {{ ref_b() }}\
             {% else %}select * from {{ ref_b() }}{% endif %}"
        ),
        ["b"]
    );
    assert_eq!(
        unconditional(
            "{% if target.name == 'prod' %}select * from {{ var('x') }}\
             {% else %}select * from {{ var('x') }}{% endif %}"
        ),
        ["b"]
    );
    assert!(
        unconditional("{% if target.name == 'prod' %}select * from {{ ref_b() }}{% endif %}")
            .is_empty()
    );
    assert!(
        unconditional("{% if target.name == 'prod' %}select * from {{ ref('b') }}{% endif %}")
            .is_empty()
    );
    assert!(unconditional("{% for x in var('xs') %}{{ ref('b') }}{% endfor %}").is_empty());
    // Another environment may take the other path.
    assert!(
        unconditional("{% if env_var('X', 'a') == 'a' %}select * from {{ ref('b') }}{% endif %}")
            .is_empty()
    );
}
