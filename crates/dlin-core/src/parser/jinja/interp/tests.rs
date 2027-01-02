use std::collections::HashMap;
use std::path::PathBuf;

use super::*;
use crate::graph::dependency::{DependencyFunction, RuntimeValueSource};

fn library(macros: &[&str]) -> MacroLibrary {
    let files: Vec<(PathBuf, String)> = macros
        .iter()
        .enumerate()
        .map(|(i, source)| {
            (
                PathBuf::from(format!("macros/m{i}.sql")),
                source.to_string(),
            )
        })
        .collect();
    MacroLibrary::new(&files)
}

fn extract_with(
    sql: &str,
    macros: &[&str],
    vars: &[(&str, serde_json::Value)],
) -> DependencyExtraction {
    let vars: HashMap<String, serde_json::Value> = vars
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect();
    extract_dependencies(sql, &library(macros), &vars)
}

fn extract(sql: &str) -> DependencyExtraction {
    extract_with(sql, &[], &[])
}

fn ref_names(extraction: &DependencyExtraction) -> Vec<&str> {
    let mut names: Vec<&str> = extraction.refs.iter().map(|r| r.name.as_str()).collect();
    names.sort();
    names
}

fn codes(extraction: &DependencyExtraction) -> Vec<&'static str> {
    let mut codes: Vec<&'static str> = extraction.reasons.iter().map(|r| r.code()).collect();
    codes.sort();
    codes.dedup();
    codes
}

// ----- plain dependencies ---------------------------------------------

#[test]
fn literal_refs_and_sources() {
    let e = extract(
        "select * from {{ ref('a') }} join {{ ref('pkg', 'b') }} join {{ source('raw', 't') }} \
         join {{ ref('c', version=2) }} join {{ ref('d', v='03') }}",
    );
    assert_eq!(ref_names(&e), vec!["a", "b", "c", "d"]);
    assert_eq!(e.refs[1].package.as_deref(), Some("pkg"));
    assert_eq!(e.refs[2].version.as_deref(), Some("2"));
    assert_eq!(e.refs[3].version.as_deref(), Some("3"));
    assert_eq!(e.sources.len(), 1);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn config_is_recorded() {
    let e = extract("{{ config(materialized='table', tags=['x', 'y']) }} select 1");
    assert_eq!(e.config.materialized.as_deref(), Some("table"));
    assert_eq!(e.config.tags, vec!["x", "y"]);
}

#[test]
fn rendered_unknown_values_are_not_reasons() {
    let e = extract("select * from {{ target.schema }}.t, {{ env_var('X') }}, {{ ref('a') }}");
    assert_eq!(ref_names(&e), vec!["a"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

// ----- known values -------------------------------------------------------

#[test]
fn project_vars_and_defaults_select_dependencies() {
    let e = extract_with(
        "{% set kind = var('kind', 'x') %}select * from {{ ref('stg_' ~ kind) }} \
         join {{ ref(var('other')) }} join {{ ref(var('missing', default='z')) }}",
        &[],
        &[("other", serde_json::json!("y"))],
    );
    assert_eq!(ref_names(&e), vec!["stg_x", "y", "z"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn env_var_defaults_select_dependencies_without_reading_the_environment() {
    // `PATH` is set in any test environment; its value is never used.
    let e = extract_with(
        r#"
{{ ref('stg_' ~ env_var('PATH', 'x')) }}
{{ ref('stg_' ~ env_var('PATH', default='y')) }}
{{ ref(env_var('X', var('other'))) }}
{{ ref(env_var('X', var('missing', 'z'))) }}
"#,
        &[],
        &[("other", serde_json::json!("w"))],
    );
    assert_eq!(ref_names(&e), vec!["stg_x", "stg_y", "w", "z"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn env_var_defaults_keep_their_own_unknown_causes() {
    for (sql, code) in [
        (
            r#"{{ ref(env_var('X', var('missing'))) }}"#,
            "unresolved_var",
        ),
        (
            r#"{{ ref(env_var('X', env_var('Y'))) }}"#,
            "runtime_value_unknown",
        ),
        (
            r#"{{ ref(env_var(target.name, 'x')) }}"#,
            "runtime_value_unknown",
        ),
        // dbt does not allow secrets in models, so a default is not a value.
        (
            r#"{{ ref(env_var('DBT_ENV_SECRET_KIND', 'x')) }}"#,
            "runtime_value_unknown",
        ),
    ] {
        let e = extract(sql);
        assert!(e.refs.is_empty(), "{sql}: {:?}", e.refs);
        assert_eq!(codes(&e), vec![code], "{sql}");
    }
    let e = extract(r#"{{ ref(env_var('X', env_var('Y'))) }}"#);
    let DependencyReason::RuntimeValueUnknown { name, .. } = &e.reasons[0] else {
        panic!("{:?}", e.reasons);
    };
    assert_eq!(name.as_deref(), Some("Y"));
}

#[test]
fn known_false_branch_is_not_followed() {
    let e = extract(
        "{% if false %}{{ ref('never') }}{% endif %}\
         {% if execute %}{{ ref('only_at_run_time') }}{% endif %}\
         {% if var('flag', false) %}{{ ref('flagged') }}{% endif %}select 1",
    );
    assert!(e.refs.is_empty());
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
    assert!(
        e.decisions
            .iter()
            .all(|d| d.outcome == DecisionOutcome::SkippedKnownFalse)
    );
}

#[test]
fn is_incremental_follows_both_branches_without_reasons() {
    let e = extract("{% if is_incremental() %}{{ ref('a') }}{% else %}{{ ref('b') }}{% endif %}");
    assert_eq!(ref_names(&e), vec!["a", "b"]);
    assert!(e.reasons.is_empty());
}

#[test]
fn loops_over_known_lists() {
    let e = extract(
        "{% for k in ['a', 'b'] %}select * from {{ ref('stg_' ~ k) }}{% if not loop.last %} union all {% endif %}{% endfor %}",
    );
    assert_eq!(ref_names(&e), vec!["stg_a", "stg_b"]);
    assert!(e.reasons.is_empty());
}

#[test]
fn containers_and_namespaces_keep_known_elements() {
    let e = extract(
        "{% set names = [] %}{% do names.append('a') %}{% set ns = namespace(n='b') %}\
         {% set m = {'k': 'c'} %}\
         {{ ref(names[0]) }}{{ ref(ns.n) }}{{ ref(m['k']) }}{{ ref(m.get('k')) }}",
    );
    assert_eq!(ref_names(&e), vec!["a", "b", "c"]);
    assert!(e.reasons.is_empty());
}

#[test]
fn list_with_an_unknown_element_keeps_the_known_ones() {
    let e = extract("{% set l = ['a', env_var('X')] %}{{ ref(l[0]) }}");
    assert_eq!(ref_names(&e), vec!["a"]);
    assert!(e.reasons.is_empty());
}

// ----- placeholders never become dependencies ------------------------

#[test]
fn unknown_arguments_are_not_dependencies() {
    for (sql, code) in [
        ("{{ ref('stg_kind_' ~ var('kind')) }}", "unresolved_var"),
        (
            "{{ ref('stg_kind_' ~ target.name) }}",
            "runtime_value_unknown",
        ),
        ("{{ ref(env_var('M')) }}", "runtime_value_unknown"),
        ("{{ ref('a', version=var('v')) }}", "unresolved_var"),
        ("{{ source(var('s'), 't') }}", "unresolved_var"),
        (
            "{{ source('s', target.name | lower) }}",
            "runtime_value_unknown",
        ),
        (
            "{% set k = target.name %}{{ ref(k | string) }}",
            "runtime_value_unknown",
        ),
    ] {
        let e = extract(sql);
        assert!(
            e.refs.is_empty() && e.sources.is_empty(),
            "{sql}: {:?}",
            e.refs
        );
        assert_eq!(codes(&e), vec![code], "{sql}");
        assert!(
            e.decisions
                .iter()
                .any(|d| d.outcome == DecisionOutcome::Rejected),
            "{sql}"
        );
    }
}

#[test]
fn placeholder_from_a_macro_return_is_not_a_dependency() {
    let e = extract_with(
        "{% set kind = pick_kind() %}select * from {{ ref('stg_kind_' ~ kind) }}",
        &["{% macro pick_kind() %}{{ return(target.name) }}{% endmacro %}"],
        &[],
    );
    assert!(e.refs.is_empty());
    let reason = e
        .reasons
        .iter()
        .find(|r| r.code() == "runtime_value_unknown")
        .unwrap();
    let DependencyReason::RuntimeValueUnknown { source, name, at } = reason else {
        unreachable!()
    };
    assert_eq!(*source, RuntimeValueSource::TargetAttribute);
    assert_eq!(name.as_deref(), Some("target.name"));
    // Located at the call in the model, not inside the macro.
    assert_eq!(at.expr.as_deref(), Some("pick_kind()"));
}

#[test]
fn literal_ref_with_the_same_name_as_a_placeholder_still_resolves() {
    let e = extract("{{ ref('stg_kind_') }} {{ ref('__dbt_var_unknown__') }}");
    assert_eq!(ref_names(&e), vec!["__dbt_var_unknown__", "stg_kind_"]);
}

#[test]
fn shadowed_ref_is_not_a_dependency() {
    let e = extract(
        "{% set ref = target.name %}{{ ref }}{% macro m(ref) %}{{ ref }}{% endmacro %}{{ m('x') }}",
    );
    assert!(e.refs.is_empty());
}

#[test]
fn invalid_ref_call() {
    let e = extract("{{ ref() }}{{ ref(1) }}{{ source('only_one') }}");
    assert!(e.refs.is_empty() && e.sources.is_empty());
    assert_eq!(codes(&e), vec!["invalid_dependency_call"]);
}

// ----- unknown conditions ------------------------------------------------

#[test]
fn literal_ref_under_unknown_condition_is_kept_with_a_reason() {
    let e = extract("{% if var('flag') %}{{ ref('A') }}{% endif %}{{ ref('B') }}");
    assert_eq!(ref_names(&e), vec!["A", "B"]);
    assert_eq!(codes(&e), vec!["unresolved_var"]);
    let conditional: Vec<_> = e
        .decisions
        .iter()
        .filter(|d| d.outcome == (DecisionOutcome::Accepted { conditional: true }))
        .map(|d| d.literals[0].as_str())
        .collect();
    assert_eq!(conditional, vec!["A"]);
}

fn runtime_names(extraction: &DependencyExtraction) -> Vec<&str> {
    let mut names: Vec<&str> = extraction
        .reasons
        .iter()
        .filter_map(|reason| match reason {
            DependencyReason::RuntimeValueUnknown { name, .. } => name.as_deref(),
            _ => None,
        })
        .collect();
    names.sort();
    names
}

#[test]
fn dependency_repeated_under_unknown_condition_is_not_a_reason() {
    // The form of `fivetran_utils.union_connections`: the source is read
    // first, then used again only if the relation exists.
    let e = extract(
        r#"{%- set database = source('shop', 'orders').database %}
{%- set relation = adapter.get_relation(database=database, schema='shop', identifier='orders') %}
{% if relation is not none %}
select * from {{ source('shop', 'orders') }}
{% else %}
select null limit 0
{% endif %}"#,
    );
    assert_eq!(e.sources.len(), 1);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
    // The call is still reported as conditional.
    assert!(
        e.decisions
            .iter()
            .any(|d| d.outcome == DecisionOutcome::Accepted { conditional: true })
    );
}

#[test]
fn other_dependency_under_the_same_condition_is_a_reason() {
    let e = extract(
        r#"{{ ref('a') }}{% if target.name == 'prod' %}{{ ref('a') }}{{ ref('b') }}{% endif %}"#,
    );
    assert_eq!(ref_names(&e), vec!["a", "b"]);
    assert_eq!(runtime_names(&e), vec!["target.name"]);
}

#[test]
fn dependency_differing_in_package_or_version_is_not_repeated() {
    for repeated in [
        r#"ref('pkg', 'a')"#,
        r#"ref('a', v=2)"#,
        r#"source('s', 'a')"#,
    ] {
        let e = extract(&format!(
            r#"{{{{ ref('a') }}}}{{% if target.name == 'prod' %}}{{{{ {repeated} }}}}{{% endif %}}"#
        ));
        assert_eq!(runtime_names(&e), vec!["target.name"], "{repeated}");
    }
}

#[test]
fn dependency_accepted_later_does_not_drop_an_earlier_condition() {
    let e = extract(r#"{% if target.name == 'prod' %}{{ ref('a') }}{% endif %}{{ ref('a') }}"#);
    assert_eq!(runtime_names(&e), vec!["target.name"]);
}

#[test]
fn dependency_accepted_on_one_branch_only_is_not_repeated() {
    let e = extract(
        r#"{% if target.name == 'prod' %}{{ ref('a') }}{% endif %}
{% if target.schema == 'x' %}{{ ref('a') }}{% endif %}"#,
    );
    assert_eq!(runtime_names(&e), vec!["target.name", "target.schema"]);
}

#[test]
fn dependency_accepted_on_both_branches_is_repeated() {
    let e = extract(
        r#"{% if target.name == 'prod' %}{{ ref('a') }}{% else %}{{ ref('a') }}{% endif %}
{% if target.schema == 'x' %}{{ ref('a') }}{% endif %}"#,
    );
    assert_eq!(runtime_names(&e), vec!["target.name"]);
}

#[test]
fn dependency_accepted_in_a_loop_of_unknown_length_is_not_repeated() {
    let e = extract(
        r#"{% for s in target.schemas %}{{ ref('a') }}{% endfor %}
{% if target.name == 'prod' %}{{ ref('a') }}{% endif %}"#,
    );
    assert_eq!(runtime_names(&e), vec!["target.name", "target.schemas"]);
}

#[test]
fn dependency_accepted_in_a_known_loop_filter_is_repeated() {
    let e = extract(
        r#"{% for s in ['x', 'y'] if ref('a') %}{% endfor %}
{% if target.name == 'prod' %}{{ ref('a') }}{% endif %}"#,
    );
    assert_eq!(ref_names(&e), vec!["a"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn dependency_accepted_in_a_filter_after_rejected_items_is_repeated() {
    let e = extract(
        r#"{% for s in ['x', 'y'] if s == 'y' and ref('a') %}{% break %}{% endfor %}
{% if target.name == 'prod' %}{{ ref('a') }}{% endif %}"#,
    );
    assert_eq!(ref_names(&e), vec!["a"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn dependency_accepted_in_a_later_loop_filter_is_not_repeated() {
    // The body breaks before the filter runs for the second item.
    let e = extract(
        r#"{% for s in ['x', 'y'] if s == 'x' or ref('a') %}{% break %}{% endfor %}
{% if target.name == 'prod' %}{{ ref('a') }}{% endif %}"#,
    );
    assert_eq!(ref_names(&e), vec!["a"]);
    assert_eq!(runtime_names(&e), vec!["target.name"]);
}

#[test]
fn calls_beyond_the_tracked_limit_keep_their_conditions() {
    // A path tracks up to 256 accepted calls: `m0` to `m255` here.
    let e = extract(
        r#"{% for i in range(257) %}{{ ref('m' ~ i) }}{% endfor %}
{% if target.name == 'prod' %}{{ ref('m0') }}{{ ref('m255') }}{% endif %}
{% if target.schema == 'x' %}{{ ref('m256') }}{% endif %}"#,
    );
    assert_eq!(e.refs.len(), 257);
    assert_eq!(runtime_names(&e), vec!["target.schema"]);
}

#[test]
fn calls_beyond_the_tracked_limit_alone_are_not_a_reason() {
    let e = extract(r#"{% for i in range(300) %}{{ ref('m' ~ i) }}{% endfor %}"#);
    assert_eq!(e.refs.len(), 300);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn tracked_limit_counts_refs_and_sources_together() {
    let e = extract(
        r#"{% for i in range(255) %}{{ ref('m' ~ i) }}{% endfor %}
{{ source('s', 't') }}{{ source('s', 'u') }}
{% if target.name == 'prod' %}{{ source('s', 't') }}{% endif %}
{% if target.schema == 'x' %}{{ source('s', 'u') }}{% endif %}"#,
    );
    assert_eq!(runtime_names(&e), vec!["target.schema"]);
}

#[test]
fn both_branches_filling_the_last_tracked_slot_keep_it() {
    let e = extract(
        r#"{% for i in range(255) %}{{ ref('m' ~ i) }}{% endfor %}
{% if target.name == 'prod' %}{{ ref('x') }}{% else %}{{ ref('x') }}{% endif %}
{% if target.schema == 'x' %}{{ ref('x') }}{% endif %}
{% if target.database == 'x' %}{{ ref('y') }}{% endif %}"#,
    );
    assert_eq!(runtime_names(&e), vec!["target.database", "target.name"]);
}

#[test]
fn macro_sees_what_its_caller_accepted() {
    let e = extract_with(
        r#"{{ ref('a') }}{{ m() }}"#,
        &[
            r#"{% macro m() %}{% if target.name == 'prod' %}{{ ref('a') }}{% endif %}{% endmacro %}"#,
        ],
        &[],
    );
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

fn in_macro(body: &str) -> DependencyExtraction {
    let def = format!("{{% macro m() %}}{body}{{% endmacro %}}");
    extract_with("{{ m() }}", &[&def], &[])
}

#[test]
fn return_on_one_side_keeps_the_conditions_after_the_branch() {
    for body in [
        r#"{% if target.name == 'a' %}{% if target.schema == 'b' %}{{ return('') }}{% endif %}{% endif %}{{ ref('x') }}"#,
        r#"{% if target.name == 'a' %}{% else %}{% if target.schema == 'b' %}{{ return('') }}{% endif %}{% endif %}{{ ref('x') }}"#,
        r#"{% if target.name == 'a' %}{% if target.schema == 'b' %}{{ return('') }}{% endif %}{% else %}{% if target.schema == 'b' %}{{ return('') }}{% endif %}{% endif %}{{ ref('x') }}"#,
    ] {
        let e = in_macro(body);
        assert_eq!(ref_names(&e), vec!["x"], "{body}");
        assert_eq!(
            runtime_names(&e),
            vec!["target.name", "target.schema"],
            "{body}"
        );
    }
}

#[test]
fn sides_that_only_continue_do_not_keep_the_conditions() {
    let e = in_macro(
        r#"{% if target.name == 'a' %}{% if target.schema == 'b' %}{% set k = 1 %}{% endif %}{% else %}{% set k = 2 %}{% endif %}{{ ref('x') }}"#,
    );
    assert_eq!(ref_names(&e), vec!["x"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn sides_that_only_return_do_not_keep_the_conditions() {
    let e = extract_with(
        "{{ ref(m()) }}",
        &[
            r#"{% macro m() %}{% if target.name == 'a' %}{% if target.schema == 'b' %}{{ return('x') }}{% else %}{{ return('x') }}{% endif %}{% else %}{{ return('x') }}{% endif %}{% endmacro %}"#,
        ],
        &[],
    );
    assert_eq!(ref_names(&e), vec!["x"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn returned_value_keeps_the_conditions_of_an_earlier_return() {
    // `x` when both target.name and target.schema match, `y` otherwise.
    for tail in [
        r#"{% if target.database == 'c' %}{{ return('y') }}{% endif %}{{ return('y') }}"#,
        r#"{% if target.database == 'c' %}{{ return('y') }}{% endif %}y"#,
    ] {
        let def = format!(
            r#"{{% macro m() %}}{{% if target.name == 'a' %}}{{% if target.schema == 'b' %}}{{{{ return('x') }}}}{{% endif %}}{{% endif %}}{tail}{{% endmacro %}}"#
        );
        let e = extract_with("{{ ref(m()) }}", &[&def], &[]);
        assert!(e.refs.is_empty(), "{tail}");
        let names = runtime_names(&e);
        assert!(
            names.contains(&"target.name") && names.contains(&"target.schema"),
            "{tail}: {names:?}"
        );
    }
}

#[test]
fn macro_output_keeps_the_conditions_of_returns_with_one_value() {
    // `x` when either condition holds, `y` otherwise.
    let e = extract_with(
        "{{ ref(m() | trim) }}",
        &[
            r#"{% macro m() %}{% if target.name == 'a' %}{{ return('x') }}{% endif %}{% if target.schema == 'b' %}{{ return('x') }}{% endif %}y{% endmacro %}"#,
        ],
        &[],
    );
    assert!(e.refs.is_empty());
    assert_eq!(runtime_names(&e), vec!["target.name", "target.schema"]);
}

#[test]
fn macro_output_with_one_value_on_every_exit_is_known() {
    let e = extract_with(
        "{{ ref(m()) }}",
        &[
            r#"{% macro m() %}{% if target.name == 'a' %}{{ return('x') }}{% endif %}{% if target.schema == 'b' %}{{ return('x') }}{% endif %}x{% endmacro %}"#,
        ],
        &[],
    );
    assert_eq!(ref_names(&e), vec!["x"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn macro_state_keeps_the_conditions_of_returns_with_one_value() {
    // The list gets `x` when either condition holds, `y` otherwise.
    let e = extract_with(
        "{% set out = [] %}{% do m(out) %}{{ ref(out[0]) }}",
        &[
            r#"{% macro m(out) %}{% if target.name == 'a' %}{% do out.append('x') %}{{ return('') }}{% endif %}{% if target.schema == 'b' %}{% do out.append('x') %}{{ return('') }}{% endif %}{% do out.append('y') %}{% endmacro %}"#,
        ],
        &[],
    );
    assert!(e.refs.is_empty());
    assert_eq!(runtime_names(&e), vec!["target.name", "target.schema"]);
}

#[test]
fn returns_on_both_sides_under_other_conditions_keep_all_of_them() {
    let e = in_macro(
        r#"{% if target.name == 'a' %}{% if target.schema == 'b' %}{{ return('') }}{% endif %}{% else %}{% if target.database == 'c' %}{{ return('') }}{% endif %}{% endif %}{{ ref('x') }}"#,
    );
    assert_eq!(
        runtime_names(&e),
        vec!["target.database", "target.name", "target.schema"]
    );
}

#[test]
fn branch_inside_a_condition_restores_that_condition() {
    let e = in_macro(
        r#"{% if target.database == 'd' %}{% if target.name == 'a' %}{% set k = 1 %}{% else %}{% set k = 2 %}{% endif %}{{ ref('x') }}{% endif %}"#,
    );
    assert_eq!(runtime_names(&e), vec!["target.database"]);
}

#[test]
fn compiler_error_on_one_side_does_not_keep_the_conditions() {
    let e = in_macro(
        r#"{% if target.name == 'a' %}{% if target.schema == 'b' %}{{ exceptions.raise_compiler_error('stop') }}{% endif %}{% endif %}{{ ref('x') }}"#,
    );
    assert_eq!(ref_names(&e), vec!["x"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn continue_on_one_side_keeps_the_conditions_in_the_same_iteration() {
    let e = extract(
        r#"{% for i in [1] %}{% if target.name == 'a' %}{% if target.schema == 'b' %}{% continue %}{% endif %}{% endif %}{{ ref('x') }}{% endfor %}"#,
    );
    assert_eq!(runtime_names(&e), vec!["target.name", "target.schema"]);
}

#[test]
fn return_on_one_side_without_later_dependencies_is_not_a_reason() {
    let e = in_macro(
        r#"{% if target.name == 'a' %}{% if target.schema == 'b' %}{{ return('') }}{% endif %}{% endif %}select 1"#,
    );
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn dependency_accepted_before_a_return_on_one_side_is_repeated() {
    let e = in_macro(
        r#"{{ ref('x') }}{% if target.name == 'a' %}{% if target.schema == 'b' %}{{ return('') }}{% endif %}{% endif %}{{ ref('x') }}"#,
    );
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn break_on_one_side_keeps_the_conditions_in_the_loop() {
    let e = extract(
        r#"{% for i in [1, 2] %}{% if target.name == 'a' %}{% if target.schema == 'b' %}{% break %}{% endif %}{% endif %}{{ ref('x' ~ i) }}{% endfor %}"#,
    );
    assert_eq!(ref_names(&e), vec!["x1", "x2"]);
    assert_eq!(runtime_names(&e), vec!["target.name", "target.schema"]);
}

#[test]
fn caller_does_not_see_what_a_macro_accepted() {
    let e = extract_with(
        r#"{{ m() }}{% if target.name == 'prod' %}{{ ref('a') }}{% endif %}"#,
        &[r#"{% macro m() %}{{ ref('a') }}{% endmacro %}"#],
        &[],
    );
    assert_eq!(runtime_names(&e), vec!["target.name"]);
}

#[test]
fn unknown_condition_without_dependencies_is_not_a_reason() {
    let e = extract("{% if target.name == 'prod' %} limit 100 {% endif %}{{ ref('a') }}");
    assert_eq!(ref_names(&e), vec!["a"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn values_merged_after_an_unknown_branch_are_unknown() {
    let e = extract(
        "{% set k = 'a' %}{% if target.name == 'prod' %}{% set k = 'b' %}{% endif %}{{ ref(k) }}",
    );
    assert!(e.refs.is_empty());
    assert_eq!(codes(&e), vec!["runtime_value_unknown"]);
}

#[test]
fn same_value_on_both_branches_stays_known() {
    let e = extract(
        "{% if target.name == 'prod' %}{% set k = 'a' %}{% else %}{% set k = 'a' %}{% endif %}{{ ref(k) }}",
    );
    assert_eq!(ref_names(&e), vec!["a"]);
    assert!(e.reasons.is_empty());
}

#[test]
fn alias_sees_updates_merged_from_unknown_branches() {
    let e = extract(
        "{% set l = ['a'] %}{% set alias = l %}\
         {% if target.name == 'x' %}{% do alias.append('b') %}{% endif %}\
         {% for n in l %}{{ ref(n) }}{% endfor %}",
    );
    // The list's length is unknown after the branch, so the loop selects
    // dependencies from an unknown list.
    assert!(e.refs.is_empty());
    assert_eq!(codes(&e), vec!["runtime_value_unknown"]);
}

#[test]
fn change_on_one_branch_is_not_seen_on_the_other() {
    // Both branches start from the same containers; a change on one must
    // not reach the other, directly or through an alias.
    for sql in [
        r#"{% set l = ['a'] %}{% if target.name == 'x' %}{% do l.append('b') %}{% else %}{% for n in l %}{{ ref(n) }}{% endfor %}{% endif %}"#,
        r#"{% set l = ['a'] %}{% set alias = l %}{% if target.name == 'x' %}{% do alias.append('b') %}{% else %}{% for n in l %}{{ ref(n) }}{% endfor %}{% endif %}"#,
    ] {
        let e = extract(sql);
        assert_eq!(ref_names(&e), vec!["a"], "{sql}");
        assert_eq!(codes(&e), vec!["runtime_value_unknown"], "{sql}");
    }
}

#[test]
fn alias_on_the_same_branch_sees_the_change() {
    let e = extract(
        r#"{% set l = ['a'] %}{% set alias = l %}{% if target.name == 'x' %}{% do alias.append('b') %}{% for n in l %}{{ ref(n) }}{% endfor %}{% endif %}"#,
    );
    assert_eq!(ref_names(&e), vec!["a", "b"]);
    assert_eq!(codes(&e), vec!["runtime_value_unknown"]);
}

#[test]
fn return_on_one_branch_does_not_run_the_rest() {
    let e = extract_with(
        "{{ ref(pick()) }}",
        &[
            "{% macro pick() %}{% if target.name == 'x' %}{{ return('a') }}{% endif %}{{ return('b') }}{% endmacro %}",
        ],
        &[],
    );
    assert!(e.refs.is_empty());
    assert_eq!(codes(&e), vec!["runtime_value_unknown"]);

    let e = extract_with(
        "{{ ref(pick()) }}",
        &[
            "{% macro pick() %}{% if true %}{{ return('a') }}{% endif %}{{ return('b') }}{% endmacro %}",
        ],
        &[],
    );
    assert_eq!(ref_names(&e), vec!["a"]);
}

// ----- loops -----------------------------------------------------------

#[test]
fn unknown_loop_reaches_a_fixed_point() {
    let e = extract(
        "{% set ns = namespace(items=[]) %}\
         {% for r in run_query('select 1') %}{% do ns.items.append(r) %}{% endfor %}\
         {% for n in ns.items %}{{ ref(n) }}{% endfor %}{{ ref('fixed') }}",
    );
    assert_eq!(ref_names(&e), vec!["fixed"]);
    assert_eq!(codes(&e), vec!["runtime_value_unknown"]);
}

#[test]
fn return_in_a_loop_filter_returns_with_the_state_before_the_loop() {
    // The returned list lives in the macro's heap, so the state the macro
    // returns with must still hold it.
    let e = extract_with(
        r#"{% for n in pick() %}{{ ref(n) }}{% endfor %}"#,
        &[
            r#"{% macro pick() %}{% set xs = ['a'] %}{% for x in ['z'] if return(xs) %}{% endfor %}{{ return([]) }}{% endmacro %}"#,
        ],
        &[],
    );
    assert_eq!(ref_names(&e), vec!["a"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn break_and_continue_carry_the_loop_state() {
    for (sql, expected) in [
        (
            r#"{% for x in ['a', 'b', 'c'] %}{% if x == 'b' %}{% break %}{% endif %}{{ ref(x) }}{% endfor %}"#,
            vec!["a"],
        ),
        (
            r#"{% for x in ['a', 'b', 'c'] %}{% if x == 'b' %}{% continue %}{% endif %}{{ ref(x) }}{% endfor %}"#,
            vec!["a", "c"],
        ),
        (
            r#"{% set ns = namespace(v='a') %}{% for x in ['b', 'c'] %}{% set ns.v = x %}{% break %}{% endfor %}{{ ref(ns.v) }}"#,
            vec!["b"],
        ),
    ] {
        let e = extract(sql);
        assert_eq!(ref_names(&e), expected, "{sql}");
        assert!(e.reasons.is_empty(), "{sql}: {:?}", e.reasons);
    }
}

#[test]
fn literal_ref_in_an_unknown_loop_is_kept() {
    let e = extract("{% for r in env_var('X') %}{{ ref('inside') }}{% endfor %}");
    assert_eq!(ref_names(&e), vec!["inside"]);
    assert_eq!(codes(&e), vec!["runtime_value_unknown"]);
}

// ----- macros -----------------------------------------------------------

#[test]
fn project_macros_are_expanded_with_their_arguments() {
    let e = extract_with(
        "select * from {{ ref_wrapper('a') }} join {{ ref_wrapper(name='b') }} join {{ defaulted() }}",
        &[
            "{% macro ref_wrapper(name) %}{{ ref(name) }}{% endmacro %}",
            "{% macro defaulted(n='c', full='stg_' ~ n) %}{{ ref(full) }}{% endmacro %}",
        ],
        &[],
    );
    assert_eq!(ref_names(&e), vec!["a", "b", "stg_c"]);
    assert!(e.reasons.is_empty());
}

#[test]
fn macro_output_can_be_a_value() {
    let e = extract_with(
        "{{ source(schema_name(), 't') }}",
        &["{% macro schema_name() %}raw{% endmacro %}"],
        &[],
    );
    assert_eq!(e.sources[0].source_name, "raw");
}

#[test]
fn local_macros_and_call_blocks() {
    let e = extract(
        "{% macro wrap() %}({{ caller() }}){% endmacro %}\
         {% call wrap() %}select * from {{ ref('inner') }}{% endcall %}",
    );
    assert_eq!(ref_names(&e), vec!["inner"]);
}

#[test]
fn statement_body_is_not_a_parse_time_dependency() {
    let e = extract(
        "{% call statement('main', fetch_result=True) %}select * from {{ ref('queried') }}{% endcall %}\
         {% set rows = run_query('select * from ' ~ ref('in_argument')) %}",
    );
    assert_eq!(ref_names(&e), vec!["in_argument"]);
}

#[test]
fn unused_macros_are_not_executed() {
    let e = extract_with(
        "{% macro local_unused() %}{{ ref('local') }}{% endmacro %}select 1",
        &["{% macro unused() %}{{ ref('nope') }}{% endmacro %}"],
        &[],
    );
    assert!(e.refs.is_empty());
}

#[test]
fn recursion_is_bounded() {
    let e = extract_with(
        "{{ loop_forever() }}",
        &["{% macro loop_forever() %}{{ loop_forever() }}{% endmacro %}"],
        &[],
    );
    assert_eq!(codes(&e), vec!["analysis_limit_reached"]);
}

#[test]
fn recursion_through_branches_is_bounded() {
    let e = extract_with(
        "{{ m() }}",
        &[r#"{% macro m() %}{% if target.name == 'x' %}{{ m() }}{% endif %}{% endmacro %}"#],
        &[],
    );
    assert!(
        codes(&e).contains(&"analysis_limit_reached"),
        "{:?}",
        e.reasons
    );
}

// ----- calls that hide dependencies ------------------------------------

#[test]
fn dispatch_namespace_and_unknown_calls() {
    let e = extract_with(
        "select * from {{ adapter.dispatch('kind_x_relation')() }}\
         join {{ kind_x_relation() }}\
         join {{ my_project.plain() }}\
         join {{ unknown_macro(ref('arg')) }}",
        &[
            "{% macro kind_x_relation() %}{{ return(adapter.dispatch('kind_x_relation')()) }}{% endmacro %}",
        ],
        &[],
    );
    // The literal ref passed to the unknown macro is kept.
    assert_eq!(ref_names(&e), vec!["arg"]);
    assert_eq!(
        codes(&e),
        vec![
            "unresolved_call",
            "unsupported_dispatch",
            "unsupported_macro_namespace"
        ]
    );
    // The dispatch inside the wrapper is reported at the wrapper call.
    let at_wrapper = e.reasons.iter().any(|r| {
        matches!(r, DependencyReason::UnsupportedDispatch { at, .. }
            if at.expr.as_deref() == Some("kind_x_relation()"))
    });
    assert!(at_wrapper, "{:?}", e.reasons);
}

#[test]
fn unknown_call_clobbers_mutable_arguments() {
    let e = extract("{% set ns = namespace(name='a') %}{% do mutate(ns) %}{{ ref(ns.name) }}");
    assert!(e.refs.is_empty());
    assert_eq!(codes(&e), vec!["unresolved_call"]);
}

#[test]
fn ordinary_methods_are_not_calls_to_unknown_macros() {
    let e = extract(
        "{% set l = [] %}{% do l.append('a') %}{% set s = 'A B'.lower().split(' ') %}{{ ref(s[0] ~ l[0]) }}",
    );
    assert_eq!(ref_names(&e), vec!["aa"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn unsupported_statement_is_scanned_for_literal_dependencies() {
    let e = extract("{% include 'other.sql' %}{% block b %}{{ ref('in_block') }}{% endblock %}");
    assert_eq!(ref_names(&e), vec!["in_block"]);
    assert_eq!(codes(&e), vec!["unsupported_jinja_construct"]);
}

#[test]
fn parse_failure_recovers_literal_calls() {
    let e = extract("{{ ref('a') }} {% if %} {{ ref('b' ~ x) }}");
    assert_eq!(ref_names(&e), vec!["a"]);
    assert_eq!(codes(&e), vec!["jinja_render_failed"]);
}

#[test]
fn parse_failure_keeps_the_first_of_repeated_calls_in_order() {
    let e = extract(
        r#"{{ ref('b') }}{{ source('s', 'u') }}{{ ref('a') }}{{ ref('b') }}{{ source('s', 't') }}{{ source('s', 'u') }} {% if %}"#,
    );
    let refs: Vec<&str> = e.refs.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(refs, vec!["b", "a"]);
    let sources: Vec<&str> = e.sources.iter().map(|s| s.table_name.as_str()).collect();
    assert_eq!(sources, vec!["u", "t"]);
    assert_eq!((e.ref_sites.len(), e.source_sites.len()), (2, 2));
}

#[test]
fn repeated_calls_keep_their_first_order_and_site() {
    let e = extract(
        r#"{{ ref('b') }}
{{ ref('a') }}{{ ref('pkg', 'b') }}{{ ref('b', v=2) }}
{{ ref('b') }}{{ source('s', 'u') }}{{ source('s', 't') }}
{{ source('s', 'u') }}"#,
    );
    let refs: Vec<_> = e
        .refs
        .iter()
        .map(|r| (r.package.as_deref(), r.name.as_str(), r.version.as_deref()))
        .collect();
    assert_eq!(
        refs,
        vec![
            (None, "b", None),
            (None, "a", None),
            (Some("pkg"), "b", None),
            (None, "b", Some("2")),
        ]
    );
    let lines: Vec<_> = e.ref_sites.iter().map(|site| site.line).collect();
    assert_eq!(lines, vec![Some(1), Some(2), Some(2), Some(2)]);
    let sources: Vec<_> = e
        .sources
        .iter()
        .zip(&e.source_sites)
        .map(|(s, site)| (s.table_name.as_str(), site.line))
        .collect();
    assert_eq!(sources, vec![("u", Some(3)), ("t", Some(3))]);
}

#[test]
fn reasons_carry_the_model_call_site() {
    let e = extract("select 1\n{{ ref(var('m')) }}");
    let DependencyReason::UnresolvedVar { name, at } = &e.reasons[0] else {
        panic!("{:?}", e.reasons)
    };
    assert_eq!(name.as_deref(), Some("m"));
    assert_eq!(at.line, Some(2));
    assert_eq!(at.expr.as_deref(), Some("var('m')"));
    assert!(
        e.decisions
            .iter()
            .any(|d| d.function == DependencyFunction::Ref)
    );
}

#[test]
fn return_inside_a_set_block_returns_from_the_macro() {
    let e = extract_with(
        "{{ ref(pick()) }}{{ ref('after') }}",
        &[
            "{% macro pick() %}{% set ignored %}{{ return('a') }}{% endset %}{{ return('b') }}{% endmacro %}",
        ],
        &[],
    );
    assert_eq!(ref_names(&e), vec!["a", "after"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn set_block_captures_known_output() {
    let e = extract("{% set name %}stg_{{ 'a' }}{% endset %}{{ ref(name | trim) }}");
    assert_eq!(ref_names(&e), vec!["stg_a"]);
}

// ----- regressions from review --------------------------------------------

#[test]
fn conditional_expression_keeps_each_side_on_its_own_state() {
    let e = extract(
        "{% set xs = [] %}{% set ignored = xs.append('A') if var('flag') else xs.append('B') %}{{ ref(xs[-1]) }}",
    );
    assert!(e.refs.is_empty(), "{:?}", e.refs);
    assert_eq!(codes(&e), vec!["unresolved_var"]);
}

#[test]
fn short_circuit_right_side_may_not_run() {
    let e = extract(
        "{% set xs = ['A'] %}{% set ignored = var('flag') and xs.append('B') %}{{ ref(xs[-1]) }}",
    );
    assert!(e.refs.is_empty(), "{:?}", e.refs);
    assert_eq!(codes(&e), vec!["unresolved_var"]);
}

#[test]
fn template_macro_reads_variables_when_called() {
    let e = extract(
        "{% set x = 'A' %}{% macro pick() %}{{ return(x) }}{% endmacro %}{% set x = 'B' %}{{ ref(pick()) }}",
    );
    assert_eq!(ref_names(&e), vec!["B"]);
}

#[test]
fn template_macro_calling_another_sees_the_template_variables() {
    let e = extract(
        "{% macro inner() %}{{ return(name) }}{% endmacro %}{% macro outer() %}{{ ref(inner()) }}{% endmacro %}\
         {% set name = 'A' %}{{ outer() }}",
    );
    assert_eq!(ref_names(&e), vec!["A"]);
}

#[test]
fn macro_stored_in_a_namespace_is_called() {
    let e = extract(
        "{% macro m() %}{{ ref('A') }}{% endmacro %}{% set ns = namespace(f=m) %}{{ ns.f() }}",
    );
    assert_eq!(ref_names(&e), vec!["A"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn method_on_a_possibly_callable_value_is_a_reason_even_if_unused() {
    let e = extract_with(
        "{% do pick().method() %}select 1",
        &["{% macro pick() %}{{ return(adapter.dispatch('pick')()) }}{% endmacro %}"],
        &[],
    );
    assert_eq!(codes(&e), vec!["unsupported_dispatch"]);
}

#[test]
fn methods_of_unknown_data_are_not_reasons() {
    let e = extract(
        "{% set name = (ref('t') | string) | lower %}{% do var('obj').method() %}\
         {% if name.endswith('traces') %}x{% endif %}{{ ref('a') }}",
    );
    assert_eq!(ref_names(&e), vec!["a", "t"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn unknown_keyword_splat_rejects_the_ref() {
    let e = extract("{{ ref('A', **var('opts')) }}");
    assert!(e.refs.is_empty());
    assert_eq!(codes(&e), vec!["unresolved_var"]);
    let e = extract("{{ ref('A', unexpected=1) }}{{ source('s', 't', x=1) }}");
    assert!(e.refs.is_empty() && e.sources.is_empty());
    assert_eq!(codes(&e), vec!["invalid_dependency_call"]);
}

#[test]
fn minijinja_functions_receive_keyword_arguments() {
    let e = extract("{% set d = dict(name='A') %}{{ ref(d.name) }}");
    assert_eq!(ref_names(&e), vec!["A"]);
}

#[test]
fn default_filter_follows_minijinja() {
    let e = extract(
        "{{ ref('' | default('A', true)) }}{{ ref(undefined_name | default('B')) }}{{ ref('C' | default('X')) }}",
    );
    assert_eq!(ref_names(&e), vec!["A", "B", "C"]);
}

#[test]
fn cyclic_containers_do_not_hang() {
    let e = extract("{% set xs = [] %}{% do xs.append(xs) %}{{ ref(xs | string) }}");
    assert!(e.refs.is_empty());
    assert_eq!(codes(&e), vec!["unsupported_jinja_construct"]);
}

#[test]
fn delegated_operations_have_a_budget() {
    let e = extract("{{ ref('a' * 100000000) }}");
    assert!(e.refs.is_empty());
    assert_eq!(codes(&e), vec!["unsupported_jinja_construct"]);
}

#[test]
fn loop_filter_decides_else_and_loop_info() {
    let e = extract("{% for x in [1] if false %}{% else %}{{ ref('A') }}{% endfor %}");
    assert_eq!(ref_names(&e), vec!["A"]);
    let e = extract(
        "{% for x in ['a', 'skip', 'b'] if x != 'skip' %}{% if loop.last %}{{ ref(x) }}{% endif %}{% endfor %}",
    );
    assert_eq!(ref_names(&e), vec!["b"]);
    let e = extract(
        "{% for x in ['a'] if var('f') %}{{ ref(x) }}{% else %}{{ ref('none') }}{% endfor %}",
    );
    assert_eq!(ref_names(&e), vec!["a", "none"]);
    assert_eq!(codes(&e), vec!["unresolved_var"]);
}

#[test]
fn default_filter_with_a_keyword_fallback() {
    let e = extract(
        "{{ ref(undefined_name | default(default_value='B')) }}{{ ref('' | default('C', boolean=true)) }}",
    );
    assert_eq!(ref_names(&e), vec!["B", "C"]);
}

#[test]
fn loop_filter_with_side_effects_is_not_followed_precisely() {
    let e = extract(
        "{% set xs = [] %}{% for x in ['a'] if xs.append('A') or true %}{% endfor %}{{ ref(xs[0]) }}",
    );
    assert!(e.refs.is_empty(), "{:?}", e.refs);
    assert_eq!(codes(&e), vec!["unsupported_jinja_construct"]);
}

#[test]
fn default_filter_keeps_non_plain_values() {
    let e = extract(
        "{% set r = ref('a') | default(default_value='x', boolean=true) %}{% set l = [] | default(['b'], true) %}\
         {% set m = ['c'] | default('y') %}{{ ref(l[0]) }}{{ ref(m[0]) }}{% if r %}{{ ref('d') }}{% endif %}",
    );
    // The empty list is falsy, so `boolean` replaces it.
    assert_eq!(ref_names(&e), vec!["a", "b", "c", "d"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn methods_of_known_values_follow_minijinja_pycompat() {
    let e = extract(
        "{{ ref('aaa'.replace('a', 'b', 1)) }}{{ ref('xxyxx'.strip('x')) }}{{ ref('a,b,c'.split(',', 1)[1]) }}\
         {{ ref({'k': 'd'}.get('k')) }}",
    );
    assert_eq!(ref_names(&e), vec!["b,c", "baa", "d", "y"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn unmodelled_method_arguments_make_the_value_unknown() {
    let e = extract("{{ ref('abc'.no_such_method()) }}");
    assert!(e.refs.is_empty());
    assert_eq!(codes(&e), vec!["unsupported_jinja_construct"]);
}

#[test]
fn repeated_dict_keys_keep_the_last_value() {
    let e = extract(
        "{% set m = {'x': 'a', 'x': 'b'} %}{{ ref(m['x']) }}{% for k in m %}{{ ref(k) }}{% endfor %}",
    );
    assert_eq!(ref_names(&e), vec!["b", "x"]);
}

#[test]
fn calls_through_context_and_builtins_are_unknown_calls() {
    let e = extract("{% do context['some_macro']() %}{% do builtins.other() %}select 1");
    assert_eq!(codes(&e), vec!["unresolved_call"]);
    let e =
        extract("{% set rel = adapter.get_relation(this.database, this.schema, 't') %}select 1");
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn unknown_loop_with_a_false_filter_does_not_run_the_body() {
    let e = extract("{% for x in env_var('ITEMS') if false %}{{ ref('never') }}{% endfor %}");
    assert!(e.refs.is_empty());
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn unknown_loop_with_a_false_filter_runs_else_unconditionally() {
    let e = extract(
        "{% set ns = namespace(name='before') %}\
         {% for x in env_var('ITEMS') if false %}{{ ref('never') }}\
         {% else %}{{ ref('fallback') }}{% set ns.name = 'after' %}{% endfor %}\
         {{ ref(ns.name) }}",
    );
    assert_eq!(ref_names(&e), vec!["after", "fallback"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
    assert!(e.decisions.iter().any(|decision| {
        decision
            .reference
            .as_ref()
            .is_some_and(|r| r.name == "fallback")
            && decision.outcome == DecisionOutcome::Accepted { conditional: false }
    }));
}

#[test]
fn loop_filter_side_effects_do_not_restore_known_container_contents() {
    for iterable in ["env_var('ITEMS')", "['item']"] {
        let sql = r#"
{% set names = ['before'] %}
{% set alias = names %}
{% for x in ITERABLE if names.append('after') and false %}
{% else %}{{ ref(alias[-1]) }}{% endfor %}
{{ ref(names[-1]) }}
{{ ref('independent') }}
"#
        .replace("ITERABLE", iterable);
        let e = extract(&sql);
        assert_eq!(ref_names(&e), vec!["independent"], "{iterable}: {e:?}");
        assert!(codes(&e).contains(&"unsupported_jinja_construct"));
    }
}

#[test]
fn unknown_loop_filter_side_effects_can_change_later_filter_results() {
    let e = extract(
        r#"
{% set flags = [true, false] %}
{% for x in env_var('ITEMS') if flags.pop() %}
{{ ref('body') }}
{% else %}{{ ref('fallback') }}{% endfor %}
"#,
    );
    assert_eq!(ref_names(&e), vec!["body", "fallback"]);
    assert!(codes(&e).contains(&"unsupported_jinja_construct"));
}

#[test]
fn config_follows_the_last_call_and_unknown_branches() {
    let e = extract(
        "{{ config(materialized='view') }}{{ config(materialized='table', tags=['a']) }}{{ config(tags=['b']) }}",
    );
    assert_eq!(e.config.materialized.as_deref(), Some("table"));
    assert_eq!(e.config.tags, vec!["a", "b"]);
    let e = extract(
        "{% if target.name == 'prod' %}{{ config(materialized='table') }}{% else %}{{ config(materialized='view') }}{% endif %}",
    );
    assert_eq!(e.config.materialized, None);
}

// ----- generic test definitions in macro files ------------------------

/// A `{% test %}` block in a macro file defines the macro `test_<name>`,
/// alongside the file's other macros, whatever its whitespace control,
/// layout and defaults.
#[test]
fn test_block_defines_a_test_macro() {
    let macros = library(&[r#"
{% macro threshold_model() %}{{ ref('thresholds') }}{% endmacro %}

{%- test is_positive(model, column_name) -%}
select * from {{ model }} where {{ column_name }} <= 0
{%- endtest %}

{%+ test
    is_below(model, column_name, max_value=100)
%}
select * from {{ model }} join {{ threshold_model() }} on {{ column_name }} > {{ max_value }}
{% endtest +%}
"#]);
    assert!(macros.unparsed.is_empty());
    for name in ["threshold_model", "test_is_positive", "test_is_below"] {
        assert!(macros.get(name).is_some(), "{name} is defined");
    }
    assert_eq!(macros.get("test_is_below").unwrap().defaults.len(), 1);

    let extraction = extract_dependencies(
        r#"{{ test_is_below(ref('orders'), 'amount') }}"#,
        &macros,
        &HashMap::new(),
    );
    assert_eq!(ref_names(&extraction), ["orders", "thresholds"]);
    assert!(extraction.reasons.is_empty());
}

/// Only the tags the tokenizer reads are rewritten: text that looks like a
/// `test` tag in a comment, a raw block or a string stays as written.
#[test]
fn test_tag_text_outside_tags_is_not_rewritten() {
    let macros = library(&[r#"
{# {% test in_comment(model) %}{% endtest %} #}
{% raw %}{% test in_raw(model) %}{% endtest %}{% endraw %}
{% macro quoted() %}{{ "{% test in_string(model) %}" }}{% endmacro %}
"#]);
    assert!(macros.unparsed.is_empty());
    assert!(macros.get("quoted").is_some());
    for name in ["test_in_comment", "test_in_raw", "test_in_string"] {
        assert!(macros.get(name).is_none(), "{name} is not defined");
    }

    let extraction = extract_dependencies(
        r#"select '{{ quoted() }}' as text"#,
        &macros,
        &HashMap::new(),
    );
    assert!(extraction.reasons.is_empty());
}

/// A malformed `test` block is still a file that cannot be parsed.
#[test]
fn unclosed_test_block_is_unparsed() {
    let macros = library(&[r#"{% test is_positive(model) %}select 1"#]);
    assert_eq!(macros.unparsed, [PathBuf::from("macros/m0.sql")]);
}

/// Spans inside a rewritten file point into the file as written.
#[test]
fn test_block_spans_point_into_the_file_as_written() {
    let source = r#"{% test is_positive(model) %}select * from {{ ref('thresholds') }}{% endtest %}
{% test is_even(model) %}{{ source('raw', 'numbers') }}{% endtest %}"#;
    let macros = library(&[source]);
    let call_text = |name: &str| {
        let def = macros.get(name).unwrap();
        let expr = def
            .body
            .iter()
            .find_map(|stmt| match stmt {
                ir::Stmt::Emit(expr) => Some(expr),
                _ => None,
            })
            .unwrap();
        let span = expr.span;
        assert_eq!(
            span.line,
            u32::try_from(source[..span.start as usize].lines().count().max(1)).unwrap()
        );
        &source[span.start as usize..span.end as usize]
    };
    assert_eq!(call_text("test_is_positive"), "ref('thresholds')");
    assert_eq!(call_text("test_is_even"), "source('raw', 'numbers')");
}

/// A `{% materialization %}` block in a macro file defines the macro
/// `materialization_<name>_<adapter>` as dbt Fusion names it, alongside the
/// file's other macros, whatever the tag's arguments and layout.
#[test]
fn materialization_block_defines_a_macro() {
    let source = r#"{% materialization custom_mat, default %}
  {% call statement("main") %}{{ sql }}{% endcall %}
  {{ return({'relations': []}) }}
{% endmaterialization %}
{%- materialization incremental_x,
    adapter='bigquery',
    supported_languages=['sql', 'python'] -%}
select 1
{%- endmaterialization %}
{% macro after() %}{{ ref('after') }}{% endmacro %}"#;
    let macros = library(&[source]);
    assert!(macros.unparsed.is_empty());
    for name in [
        "materialization_custom_mat_default",
        "materialization_incremental_x_bigquery",
        "after",
    ] {
        assert!(macros.get(name).is_some(), "{name} is defined");
    }
    assert!(
        macros
            .get("materialization_custom_mat_default")
            .unwrap()
            .params
            .is_empty()
    );

    // The tag spanning three lines is rewritten without moving the lines
    // after it.
    let def = macros.get("after").unwrap();
    let ir::Stmt::Emit(expr) = &def.body[0] else {
        panic!("expected an emit");
    };
    assert_eq!(
        &source[expr.span.start as usize..expr.span.end as usize],
        "ref('after')"
    );
    assert_eq!(expr.span.line, 10);
}

/// Only macro files define materializations; in a model the tag is still
/// unknown syntax.
#[test]
fn materialization_tag_in_a_model_is_not_rewritten() {
    assert!(
        super::convert::parse_template(
            r#"{% materialization m, default %}select 1{% endmaterialization %}"#,
            ir::SourceId::Template,
        )
        .is_err()
    );
}

/// dbt Fusion accepts any expression in a `do` tag, such as a conditional
/// expression without `else`, and evaluates it for its effects.
#[test]
fn do_tag_accepts_any_expression() {
    let sql = r#"{% set names = [] %}
{%- do names.append('a') if var('flag') %}
{%- do names.append('b') if not var('flag') else names.append('c') -%}
{% do names.append('d'), names.append('e') %}
{%- for n in names %}{{ ref(n) }}{% endfor %}"#;
    let e = extract_with(sql, &[], &[("flag", serde_json::json!(true))]);
    assert_eq!(ref_names(&e), vec!["a", "c", "d", "e"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
    let e = extract_with(sql, &[], &[("flag", serde_json::json!(false))]);
    assert_eq!(ref_names(&e), vec!["b", "d", "e"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);

    // The form found in dbt_external_tables, in a macro file.
    let macros = library(&[r#"{% macro log_if_empty(items) %}
  {% do log('empty', info = true) if items == [] %}
{% endmacro %}"#]);
    assert!(macros.unparsed.is_empty());
    assert!(macros.get("log_if_empty").is_some());
}

/// A dependency in a `do` expression keeps its span in the file as written.
#[test]
fn do_expression_spans_point_into_the_source_as_written() {
    let sql = r#"{% set x = [] %}{% do x.append(ref('a')) if true %}"#;
    let template = super::convert::parse_template(sql, ir::SourceId::Template).unwrap();
    let ir::Stmt::Do(expr) = &template.body[1] else {
        panic!("expected a do statement");
    };
    let text = &sql[expr.span.start as usize..expr.span.end as usize];
    assert!(
        text.trim_start().starts_with("x.append(ref('a'))"),
        "{text}"
    );
    let e = extract(sql);
    assert_eq!(ref_names(&e), vec!["a"]);
}

/// A materialization or test tag dbt Fusion rejects, or a block closed by
/// the tag of another kind, leaves the file unparsed.
#[test]
fn malformed_dbt_blocks_are_unparsed() {
    for source in [
        r#"{% materialization m nonsense %}{% endmaterialization %}"#,
        r#"{% materialization m, unknown='x' %}{% endmaterialization %}"#,
        r#"{% materialization m, default, %}{% endmaterialization %}"#,
        r#"{% materialization m, supported_languages=+ %}{% endmaterialization %}"#,
        r#"{% materialization m, supported_languages=['sql' %}{% endmaterialization %}"#,
        r#"{% materialization m, supported_languages= %}{% endmaterialization %}"#,
        r#"{% materialization m, adapter='not a name' %}{% endmaterialization %}"#,
        r#"{% materialization %}{% endmaterialization %}"#,
        r#"{% materialization m %}{% endmacro %}"#,
        r#"{% macro m() %}{% endmaterialization %}"#,
        r#"{% test t(model) %}{% endmaterialization %}"#,
        r#"{% materialization m %}{% endtest %}"#,
        r#"{% macro m() %}{% endtest %}"#,
    ] {
        let macros = library(&[source]);
        assert_eq!(
            macros.unparsed,
            [PathBuf::from("macros/m0.sql")],
            "{source}"
        );
    }
}

/// As in dbt Fusion, the last `adapter` of a materialization tag names it.
#[test]
fn last_materialization_adapter_wins() {
    let macros = library(&[
        r#"{% materialization m, adapter='x', default, adapter="y" %}select 1{% endmaterialization %}"#,
    ]);
    assert!(macros.unparsed.is_empty());
    assert!(macros.get("materialization_m_y").is_some());
}

/// What dbt Fusion does not read as expressions in a `do` tag leaves the
/// source unparsed, even though a call would accept it as arguments.
#[test]
fn do_tag_without_an_expression_is_unparsed() {
    for body in [
        "",
        "x=ref('a')",
        "*ref('a')",
        "**ref('a')",
        "ref('a'),",
        "ref('a'), ref('b'),",
        ", ref('a')",
    ] {
        let sql = format!("{{% do {body} %}}");
        assert!(
            super::convert::parse_template(&sql, ir::SourceId::Template).is_err(),
            "{sql}"
        );
        let macros = library(&[&format!("{{% macro m() %}}{sql}{{% endmacro %}}")]);
        assert_eq!(macros.unparsed, [PathBuf::from("macros/m0.sql")], "{sql}");
        // A model that cannot be parsed is partial, as before.
        let e = extract(&sql);
        assert!(!e.reasons.is_empty(), "{sql}");
    }
    // Inside brackets, keyword arguments, splats and trailing commas are
    // part of an expression.
    let e = extract_with(
        r#"{% set xs = [] %}{% do xs.extend(*[['a', ],]) if var('flag', true) %}{% do dict(k=xs) %}{{ ref(xs[0]) }}"#,
        &[],
        &[],
    );
    assert_eq!(ref_names(&e), vec!["a"]);
}

/// A user's own function named like the rewriting's wrapper is called as
/// written.
#[test]
fn do_wrapper_name_is_not_unwrapped_unless_rewritten() {
    let template = super::convert::parse_template(
        r#"{% do __dlin_do_expr(ref('a')) %}"#,
        ir::SourceId::Template,
    )
    .unwrap();
    let ir::Stmt::Do(expr) = &template.body[0] else {
        panic!("expected a do statement");
    };
    assert!(matches!(expr.kind, ir::ExprKind::Call(_)));
}

/// Spans point into the source as written after several rewritten tags, in
/// files with multi-byte characters and CRLF line ends.
#[test]
fn rewritten_spans_point_into_the_source_as_written() {
    let source = "{% macro m() %}\r\n{%- do log('é') if true -%}\r\n{% do a, b %}\r\n{% endmacro %}\r\n{% materialization x,\r\n adapter='duckdb' %}\u{3000}{% endmaterialization %}\r\n{% macro after() %}{{ ref('é') }}{% endmacro %}";
    let macros = library(&[source]);
    assert!(macros.unparsed.is_empty());
    let def = macros.get("m").unwrap();
    let texts: Vec<&str> = def
        .body
        .iter()
        .filter_map(|stmt| match stmt {
            ir::Stmt::Do(expr) => Some(&source[expr.span.start as usize..expr.span.end as usize]),
            _ => None,
        })
        .collect();
    assert_eq!(texts, ["log('é') if true", "a, b"]);

    let def = macros.get("after").unwrap();
    let ir::Stmt::Emit(expr) = &def.body[0] else {
        panic!("expected an emit");
    };
    assert_eq!(
        &source[expr.span.start as usize..expr.span.end as usize],
        "ref('é')"
    );
    assert_eq!(expr.span.line, 7);

    // A `do` tag whose expression starts on a later line.
    let source = "{% macro m() %}{% do\n\n  log('x') if true %}\n{{ ref('a') }}{% endmacro %}";
    let macros = library(&[source]);
    let def = macros.get("m").unwrap();
    let ir::Stmt::Do(expr) = &def.body[0] else {
        panic!("expected a do statement");
    };
    assert_eq!(
        (
            expr.span.line,
            &source[expr.span.start as usize..expr.span.end as usize]
        ),
        (3, "log('x') if true")
    );
    let ir::Stmt::Emit(expr) = &def.body[2] else {
        panic!("expected an emit");
    };
    assert_eq!(expr.span.line, 4);
}

/// dbt Fusion skips any Unicode whitespace between the tokens of a tag;
/// a no-break space elsewhere, in a string or a raw block, stays as
/// written.
#[test]
fn unicode_whitespace_in_tags_is_whitespace() {
    let nbsp = |text: &str| text.replace("<NBSP>", "\u{a0}");
    let macros = [nbsp(
        r#"{% macro uses_nbsp(relation) %}
  select *<NBSP>from {{<NBSP>relation<NBSP>}}
{%<NBSP>endmacro<NBSP>%}"#,
    )];
    let macros: Vec<&str> = macros.iter().map(String::as_str).collect();
    assert!(library(&macros).unparsed.is_empty());

    let sql = nbsp(
        r#"select '<NBSP>' from {{<NBSP>uses_nbsp(ref('a<NBSP>b')) }} {% raw %}{{<NBSP>{% endraw %}"#,
    );
    let e = extract_with(&sql, &macros, &[]);
    assert_eq!(ref_names(&e), vec!["a\u{a0}b"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);

    let template = super::convert::parse_template(&sql, ir::SourceId::Template).unwrap();
    let ir::Stmt::Emit(expr) = &template.body[1] else {
        panic!("expected an emit");
    };
    assert_eq!(
        &sql[expr.span.start as usize..expr.span.end as usize],
        nbsp("uses_nbsp(ref('a<NBSP>b'))")
    );
    let ir::Stmt::Raw(text) = &template.body[3] else {
        panic!("expected raw text");
    };
    assert_eq!(&**text, nbsp("{{<NBSP>"));

    // A three-byte space, on several lines and before a trimming tag end.
    let sql =
        "{{\u{3000}ref(\n\u{3000}'a')\u{2003}-}}\n{%\u{a0}if true\u{a0}%}{{ ref('b') }}{% endif %}";
    let e = extract(sql);
    assert_eq!(ref_names(&e), vec!["a", "b"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

/// Recovering Unicode whitespace resumes at the failing tag, so many tags
/// each with such whitespace are parsed; a tag that would need work
/// quadratic in its length stops at a budget and fails to parse instead.
#[test]
fn unicode_whitespace_recovery_is_bounded() {
    let sql = "{{\u{a0}ref('a') }}\n".repeat(10_000);
    let template = super::convert::parse_template(&sql, ir::SourceId::Template).unwrap();
    // An emit and a newline per tag, without the final newline.
    assert_eq!(template.body.len(), 19_999);

    let long_tag = format!("{{{{ [{}] }}}}", "1,\u{a0}".repeat(20_000));
    assert!(super::convert::parse_template(&long_tag, ir::SourceId::Template).is_err());
    // A long run of such whitespace between two tokens is one recovery.
    let sql = format!(
        "{{%{}if true %}}{{{{ ref('a') }}}}{{% endif %}}",
        "\u{a0} \u{3000}\n".repeat(50_000)
    );
    let e = extract(&sql);
    assert_eq!(ref_names(&e), vec!["a"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
    // The newlines in the run stay, so the lines after it do not move.
    let template = super::convert::parse_template(&sql, ir::SourceId::Template).unwrap();
    let ir::Stmt::If { then, .. } = &template.body[0] else {
        panic!("expected an if");
    };
    let ir::Stmt::Emit(expr) = &then[0] else {
        panic!("expected an emit");
    };
    assert_eq!(expr.span.line, 50_001);
    assert!(matches!(
        super::convert::parse_var_template(
            &format!("{{{{ [{}] }}}}", "1,\u{a0}".repeat(2_000)),
            1_000_000
        ),
        Err(super::convert::VarTemplateParseError::Budget)
    ));
}

/// dbt Fusion recognizes the tags of raw blocks with ASCII whitespace only,
/// so a raw tag with other whitespace stays unparsed and does not hide what
/// follows it.
#[test]
fn unicode_whitespace_does_not_open_or_close_raw_blocks() {
    for sql in [
        "{%\u{a0}raw %}{{ ref('a') }}{% endraw %}",
        "{%- raw\u{a0}-%}{{ ref('a') }}{% endraw %}",
        "{% raw\u{a0}+%}{{ ref('a') }}{% endraw %}",
        "{%+\u{a0}raw %}{{ ref('a') }}{% endraw %}",
        "{% raw %}{{ ref('a') }}{%\u{a0}endraw %}",
    ] {
        assert!(
            super::convert::parse_template(sql, ir::SourceId::Template).is_err(),
            "{sql:?}"
        );
    }
}

// ----- mutable containers whatever made them ---------------------------

/// A dict or a list behaves the same whether a literal, `dict()`, `var()`, a
/// filter or a method made it: a change is seen by every alias.
#[test]
fn containers_made_by_minijinja_track_changes() {
    let vars = [
        ("map", serde_json::json!({"n": "old"})),
        ("list", serde_json::json!(["old"])),
    ];
    for init in [
        r#"{'n': 'old'}"#,
        r#"dict(n='old')"#,
        r#"var('map')"#,
        r#"[{'n': 'old'}] | first"#,
    ] {
        let sql = format!(
            r#"{{% set a = {init} %}}{{% set b = a %}}{{% do a.update({{'n': 'new'}}) %}}{{{{ ref(b.n) }}}}"#
        );
        let e = extract_with(&sql, &[], &vars);
        assert_eq!(ref_names(&e), vec!["new"], "{sql}");
        assert!(e.reasons.is_empty(), "{sql}: {:?}", e.reasons);
    }
    for init in [
        r#"['old']"#,
        r#"var('list')"#,
        r#"['old'] | list"#,
        r#"'x,old'.split(',') | reject('eq', 'x') | list"#,
        r#"'old'.split(',')"#,
        r#"['x', 'old'][1:]"#,
        r#"[] + ['old']"#,
    ] {
        let sql = format!(
            r#"{{% set a = {init} %}}{{% set b = a %}}{{% do a.append('new') %}}{{{{ ref(b.pop(-1)) }}}}{{{{ ref(b[-1]) }}}}"#
        );
        let e = extract_with(&sql, &[], &vars);
        assert_eq!(ref_names(&e), vec!["new", "old"], "{sql}");
        assert!(e.reasons.is_empty(), "{sql}: {:?}", e.reasons);
    }
}

/// The reported case: `dict()` then `update` in a `do`.
#[test]
fn dict_update_in_do_selects_the_new_value() {
    let e = extract(
        r#"{% set names = dict(n='a') %}{% do names.update({'n': 'b'}) %}select * from {{ ref(names.n) }}"#,
    );
    assert_eq!(ref_names(&e), vec!["b"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

/// Each `var()` call is a new copy of the configured value, and a default
/// is the value passed.
#[test]
fn var_values_are_copies_and_defaults_are_the_value_passed() {
    let e = extract_with(
        r#"{% set a = var('v') %}{% set b = var('missing', a) %}{% do b.update({'n': 'new'}) %}{{ ref(a.n) }}{{ ref(var('v').n) }}"#,
        &[],
        &[("v", serde_json::json!({"n": "old"}))],
    );
    assert_eq!(ref_names(&e), vec!["new", "old"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

/// A container that a filter returns as it is, or keeps inside its result,
/// is the same container; a container the filter builds is a new one, even
/// when it is equal to an input.
#[test]
fn filter_results_keep_the_identity_of_their_input_containers() {
    let e = extract(
        r#"{% set child = {'n': 'old'} %}{% set y = [child] | first %}{% do y.update({'n': 'new'}) %}{{ ref(child.n) }}"#,
    );
    assert_eq!(ref_names(&e), vec!["new"]);
    let e = extract(
        r#"{% set child = {'n': 'old'} %}{% set y = ([child] | list)[0] %}{% do child.update(n='new') %}{{ ref(y.n) }}"#,
    );
    assert_eq!(ref_names(&e), vec!["new"]);
    let e = extract(
        r#"{% set x = ['old'] %}{% set y = ([x, 'old'] | batch(1) | list)[1] %}{% do y.append('new') %}{{ ref(x[-1]) }}"#,
    );
    assert_eq!(ref_names(&e), vec!["old"]);
    let e = extract(
        r#"{% set x = ['old'] %}{% set y = x | list %}{% do y.append('new') %}{{ ref(x[-1]) }}"#,
    );
    assert_eq!(ref_names(&e), vec!["old"]);
}

/// A loop over a filtered project variable still selects its dependencies.
#[test]
fn loops_over_filtered_vars_select_dependencies() {
    let e = extract_with(
        r#"{% for m in var('models') | selectattr('enabled') %}{{ ref(m.name) }}{% endfor %}"#,
        &[],
        &[(
            "models",
            serde_json::json!([
                {"name": "a", "enabled": true},
                {"name": "b", "enabled": false},
            ]),
        )],
    );
    assert_eq!(ref_names(&e), vec!["a"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

/// Methods that change a container in place, as Fusion's minijinja has them.
#[test]
fn mutating_methods_change_the_container() {
    let e = extract(
        r#"{% set a = dict(n='old') %}{% set b = a.update({'n': 'new'}) %}{{ ref(b.pop('n')) }}{{ ref(a.get('n', 'gone')) }}{{ ref(a.pop('n', 'default')) }}"#,
    );
    assert_eq!(ref_names(&e), vec!["default", "gone", "new"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
    let e = extract(
        r#"{% set xs = ['a', 'b', 'c'] %}{% do xs.pop(0) %}{% set ys = xs.insert(1, 'x') %}{{ ref(ys[0] ~ xs[1] ~ xs | length) }}{{ ref(xs.clear() | default('cleared')) }}{{ ref('n' ~ xs | length) }}"#,
    );
    assert_eq!(ref_names(&e), vec!["bx3", "cleared", "n0"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

/// A change that is not modelled makes the container unknown instead of
/// leaving its old value, also when the result is discarded by `do`.
#[test]
fn unmodelled_changes_make_the_container_unknown() {
    for method in [
        "setdefault('n', 'new')",
        "popitem()",
        "update([('n', 'new')])",
    ] {
        let sql = format!(
            r#"{{% set a = dict(n='old') %}}{{% set b = a %}}{{% do a.{method} %}}{{{{ ref(b.n) }}}}"#
        );
        let e = extract(&sql);
        assert!(ref_names(&e).is_empty(), "{sql}: {:?}", ref_names(&e));
        assert_eq!(codes(&e), vec!["unsupported_jinja_construct"], "{sql}");
    }
    for method in ["remove('old')", "sort()", "reverse()"] {
        let sql = format!(r#"{{% set a = var('list') %}}{{% do a.{method} %}}{{{{ ref(a[0]) }}}}"#);
        let e = extract_with(&sql, &[], &[("list", serde_json::json!(["old", "x"]))]);
        assert!(ref_names(&e).is_empty(), "{sql}: {:?}", ref_names(&e));
        assert_eq!(codes(&e), vec!["unsupported_jinja_construct"], "{sql}");
    }
}

/// A project variable too large to model is unknown, not cut short.
#[test]
fn oversized_vars_reach_the_analysis_limit() {
    let items: Vec<String> = (0..=10_000).map(|i| format!("m{i}")).collect();
    let e = extract_with(
        r#"{{ ref(var('models')[0]) }}"#,
        &[],
        &[("models", serde_json::json!(items))],
    );
    assert!(ref_names(&e).is_empty(), "{:?}", ref_names(&e));
    assert_eq!(codes(&e), vec!["analysis_limit_reached"]);
}

/// `copy()` is a new outer container holding the same items; `range()` is
/// an iterable, not a list; a negative `insert` index is not modelled.
#[test]
fn copies_ranges_and_negative_inserts() {
    let e = extract(
        r#"{% set child = {'n': 'old'} %}{% set a = [child] %}{% set b = a.copy() %}{% do b.append('x') %}{% do b[0].update(n='new') %}{{ ref(a | length ~ child.n) }}"#,
    );
    assert_eq!(ref_names(&e), vec!["1new"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
    let e = extract(r#"{% set r = range(2) %}{% do r.append(9) %}{{ ref('m' ~ (r | last)) }}"#);
    assert_eq!(ref_names(&e), vec!["m1"]);
    let e = extract(r#"{% set xs = ['a', 'b'] %}{% do xs.insert(-1, 'x') %}{{ ref(xs[0]) }}"#);
    assert!(ref_names(&e).is_empty(), "{:?}", ref_names(&e));
    assert_eq!(codes(&e), vec!["unsupported_jinja_construct"]);
}

/// `chain` gives a view of its inputs in minijinja and does not exist in
/// Fusion: its result is unknown rather than a copy taken too early. Two
/// ranges concatenate into an iterable, not a list, and a concatenation
/// with a list is a new list. `dict()` keeps the order of its entries.
#[test]
fn views_concatenations_and_dict_order() {
    for sql in [
        r#"{% set d = {'n': 'a'} %}{% set merged = d | chain({}) %}{% do d.update({'n': 'b'}) %}{{ ref(merged.n) }}"#,
        r#"{% set xs = ['a'] %}{% set merged = xs | chain([]) %}{% do xs.append('b') %}{{ ref(merged | last) }}"#,
        r#"{% set x = {'n': 'old'} %}{% for y in [x] | chain(range(0)) %}{% do y.update({'n': 'new'}) %}{% endfor %}{{ ref(x.n) }}"#,
        // A splat argument is not modelled either.
        r#"{% set x = {'n': 'old'} %}{% set args = [[x]] %}{% for y in [] | chain(*args) %}{% do y.update({'n': 'new'}) %}{% endfor %}{{ ref(x.n) }}"#,
        // Nor is a filter minijinja does not know.
        r#"{% set x = {'n': 'old'} %}{% for y in [x] | no_such_filter %}{% do y.update({'n': 'new'}) %}{% endfor %}{{ ref(x.n) }}"#,
        // Also when another argument is unknown.
        r#"{% set x = {'n': 'old'} %}{% set ignored = x | no_such_filter(target.name) %}{{ ref(x.n) }}"#,
        r#"{% set x = {'n': 'old'} %}{% set ignored = x | no_such_filter(sep=target.name) %}{{ ref(x.n) }}"#,
    ] {
        let e = extract(sql);
        assert!(
            !ref_names(&e).contains(&"a") && !ref_names(&e).contains(&"old"),
            "{sql}: {:?}",
            ref_names(&e)
        );
        assert!(codes(&e).contains(&"unsupported_jinja_construct"), "{sql}");
    }
    let e = extract(
        r#"{% set xs = ['a'] %}{% set ys = xs + [] %}{% do xs.append('b') %}{{ ref(ys | last) }}"#,
    );
    assert_eq!(ref_names(&e), vec!["a"]);
    let e = extract(
        r#"{% set r = range(1) + range(1) %}{% do r.append(9) %}{{ ref('m' ~ (r | last)) }}"#,
    );
    assert_eq!(ref_names(&e), vec!["m0"]);
    let e =
        extract(r#"{{ ref(dict({'z': 1, 'a': 2}) | first) }}{{ ref(dict(z=1, a=2) | first) }}"#);
    assert_eq!(ref_names(&e), vec!["z"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn var_templates_use_an_isolated_frame_and_keep_conditional_calls() {
    let e = extract_with(
        r#"{% set shadowed = true %}
{% for loop_value in [true] %}{{ wrapper(true) }}{% endfor %}
{% if target.name == 'prod' %}{% set ignored = var('conditional') %}{% endif %}"#,
        &[
            r#"{% macro wrapper(arg) %}{{ var('scoped') }}{% endmacro %}"#,
            r#"{% macro base_macro() %}{{ ref('base_macro') }}{% endmacro %}"#,
        ],
        &[
            (
                "scoped",
                serde_json::json!(
                    r#"{% if shadowed is defined or loop_value is defined or arg is defined or execute %}
{{ ref('leaked') }}{% else %}{{ base_macro() }}{% endif %}"#
                ),
            ),
            (
                "conditional",
                serde_json::json!(r#"{{ ref('conditional') }}"#),
            ),
        ],
    );
    assert_eq!(ref_names(&e), ["base_macro", "conditional"]);
    assert_eq!(codes(&e), ["runtime_value_unknown"]);
    assert!(e.decisions.iter().any(|d| {
        d.reference
            .as_ref()
            .is_some_and(|r| r.name == "conditional")
            && d.outcome == DecisionOutcome::Accepted { conditional: true }
    }));
    assert_eq!(e.ref_sites[0].line, Some(2));
    assert_eq!(
        e.ref_sites[0].var_template.as_ref().unwrap().names,
        ["scoped"]
    );
}

#[test]
fn var_template_output_is_a_string_and_is_rendered_once() {
    let e = extract_with(
        r#"{{ ref(var('name')) }}
{{ var('list')[0] }}{{ var('map').value }}{{ var('raw') }}
{{ env_var('ENV', "{{ ref('env') }}") }}
{{ var('unset', default="{# remove this #}{{ ref('keyword_default') }}") }}"#,
        &[],
        &[
            ("name", serde_json::json!(r#"{{ 'model' | upper }}"#)),
            ("list", serde_json::json!([r#"{{ ref('list') }}"#])),
            ("map", serde_json::json!({"value": r#"{{ ref('map') }}"#})),
            (
                "raw",
                serde_json::json!(r#"{% raw %}{{ ref('raw') }}{% endraw %}"#),
            ),
        ],
    );
    assert_eq!(ref_names(&e), ["MODEL", "keyword_default"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn var_template_parse_and_work_limits_preserve_confirmed_edges() {
    let large = format!(r#"{{# {} #}}"#, "x".repeat(16 * 1024));
    let many_tokens = format!(r#"{{{{ {}'z' }}}}"#, "'z' ~ ".repeat(128));
    let output_budget = format!(
        r#"{{% do ref('inside') %}}{{% for i in range(1000) %}}{}{{% endfor %}}"#,
        "x".repeat(1500)
    );
    for (value, expected_refs, expected_limit) in [
        (
            large,
            &["outside"][..],
            AnalysisLimit::VarTemplateParseBudget,
        ),
        (
            many_tokens,
            &["outside"][..],
            AnalysisLimit::VarTemplateParseBudget,
        ),
        (
            output_budget,
            &["inside", "outside"][..],
            AnalysisLimit::WorkBudget,
        ),
    ] {
        let e = extract_with(
            r#"{{ ref('outside') }}{% set ignored = var('limited') %}"#,
            &[],
            &[("limited", serde_json::json!(value))],
        );
        assert_eq!(ref_names(&e), expected_refs);
        assert!(
            matches!(&e.reasons[..],
            [DependencyReason::AnalysisLimitReached { limit, at }]
                if *limit == expected_limit && at.line == Some(1)
                    && at.var_template.as_ref().unwrap().names == ["limited"]),
            "expected {expected_limit:?}, got {:?}",
            e.reasons
        );
    }
}

#[test]
fn var_template_chains_share_the_recursion_limit() {
    let vars = (0..40)
        .map(|i| {
            (
                i.to_string(),
                serde_json::json!(format!(r#"{{{{ var('{}') }}}}"#, i + 1)),
            )
        })
        .collect();
    let e = extract_dependencies(r#"{{ var('0') }}"#, &library(&[]), &vars);
    assert!(matches!(
        &e.reasons[..],
        [DependencyReason::AnalysisLimitReached {
            limit: AnalysisLimit::RecursionDepth,
            ..
        }]
    ));
}

#[test]
fn complex_var_template_chains_share_the_parser_token_limit() {
    let vars = (0..34)
        .map(|i| {
            let value = format!(r#"{{{{ var('{}'){} }}}}"#, i + 1, " ~ 'x'".repeat(110));
            (i.to_string(), serde_json::json!(value))
        })
        .collect();
    let e = extract_dependencies(r#"{{ var('0') }}"#, &library(&[]), &vars);
    assert!(matches!(&e.reasons[..],
        [DependencyReason::AnalysisLimitReached { limit: AnalysisLimit::VarTemplateParseBudget, at }]
            if at.var_template.as_ref().unwrap().names == ["0", "1"]));
}

fn root_macro_resolution() -> crate::parser::project::MacroResolution {
    crate::parser::project::MacroResolution {
        root_namespace: "root".to_owned(),
        install_dir: None,
        dispatch_overrides: Default::default(),
    }
}

#[test]
fn root_namespace_and_dispatch_use_the_selected_macro_as_a_callable() {
    let library = library(&[r#"
{% macro wrapper(name) %}
  {{ return(adapter.dispatch('choose', 'root')(name)) }}
{% endmacro %}
{% macro default__choose(name) %}
  {{ ref(name) }} {{ source('raw', 'accounts') }}
{% endmacro %}
{% macro never_called() %}{{ ref('unused') }}{% endmacro %}
"#])
    .with_resolution(&root_macro_resolution(), false);
    let e = extract_dependencies(
        r#"{{ root.wrapper('wrapped') }}
{{ adapter.dispatch('choose', macro_namespace='root')('direct') }}
{% set pick = adapter.dispatch('choose', 'root') %}
{{ pick('saved') }}"#,
        &library,
        &HashMap::new(),
    );
    assert_eq!(ref_names(&e), ["direct", "saved", "wrapped"]);
    assert_eq!(e.sources.len(), 1);
    assert_eq!(e.sources[0].table_name, "accounts");
    assert_eq!(e.source_sites[0].line, Some(1));
    assert_eq!(
        e.source_sites[0].expr.as_deref(),
        Some(r#"root.wrapper('wrapped')"#)
    );
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn namespace_lookup_respects_lexical_bindings_and_ownership() {
    let library = library(&[r#"
{% macro pick() %}{{ ref('from_root') }}{% endmacro %}
{% macro local() %}{{ ref('from_variable') }}{% endmacro %}
{% macro default__choose() %}{{ ref('from_dispatch') }}{% endmacro %}
"#])
    .with_resolution(&root_macro_resolution(), false);
    let e = extract_dependencies(
        r#"{{ external.pick() }}
{{ obj.pick() }}
{%- set root = {'pick': local} %}
{%- set adapter = {'dispatch': local} %}
{{ root.pick() }} {{ adapter.dispatch('choose', 'root') }}"#,
        &library,
        &HashMap::new(),
    );
    assert_eq!(ref_names(&e), ["from_variable"]);
    assert_eq!(codes(&e), ["unsupported_macro_namespace"]);
    assert_eq!(e.reasons.len(), 2);
    assert!(e.reasons.iter().any(|r| matches!(r,
        DependencyReason::UnsupportedMacroNamespace { at, .. }
            if at.expr.as_deref() == Some(r#"external.pick()"#))));
}

#[test]
fn dispatch_preserves_unknown_paths_and_arguments() {
    let library =
        library(&[r#"{% macro default__choose() %}{{ ref('conditional') }}{% endmacro %}"#])
            .with_resolution(&root_macro_resolution(), false);
    let e = extract_dependencies(
        r#"{{ ref('direct') }}
{% if target.name == 'prod' %}
  {{ adapter.dispatch('choose', 'root')() }}
{% endif %}
{{ adapter.dispatch(target.name, 'root')() }}
{{ adapter.dispatch('choose', target.name)() }}
{{ adapter.dispatch('choose', none)() }}
{{ adapter.dispatch('choose', 'root', unexpected='value')() }}"#,
        &library,
        &HashMap::new(),
    );
    assert_eq!(ref_names(&e), ["conditional", "direct"]);
    assert_eq!(codes(&e), ["runtime_value_unknown", "unsupported_dispatch"]);
    assert_eq!(
        e.reasons
            .iter()
            .filter(|r| r.code() == "unsupported_dispatch")
            .count(),
        4
    );
    assert!(e.decisions.iter().any(|d| {
        d.reference
            .as_ref()
            .is_some_and(|r| r.name == "conditional")
            && d.outcome == DecisionOutcome::Accepted { conditional: true }
    }));
}

#[test]
fn dispatch_requires_proof_of_a_single_root_implementation() {
    let default = r#"{% macro default__choose() %}{{ ref('default') }}{% endmacro %}"#;
    for (sql, extra_macro) in [
        // Unqualified search could choose an internal adapter macro.
        (r#"{{ adapter.dispatch('choose')() }}"#, ""),
        (r#"{{ adapter.dispatch('choose', 'other')() }}"#, ""),
        (
            r#"{{ adapter.dispatch('choose', 'root')() }}"#,
            r#"{% macro postgres__choose() %}{{ ref('parent') }}{% endmacro %}
               {% macro redshift__choose() %}{{ ref('adapter') }}{% endmacro %}"#,
        ),
        (
            r#"{{ adapter.dispatch('choose', 'root')() }}"#,
            r#"{% macro broken( %}"#,
        ),
        (r#"{{ adapter.dispatch('choose', 'root')() }}"#, default),
    ] {
        let library =
            library(&[default, extra_macro]).with_resolution(&root_macro_resolution(), false);
        let e = extract_dependencies(sql, &library, &HashMap::new());
        assert!(e.refs.is_empty(), "{sql}, {extra_macro}");
        assert_eq!(codes(&e), ["unsupported_dispatch"], "{sql}, {extra_macro}");
    }
}

#[test]
fn dispatch_and_namespace_call_sites_include_the_receiver() {
    let e = extract(
        r#"select 1
{{ (
  adapter
     .dispatch('choose', 'external')
)() }}
{{ external.inner.macro_call() }}"#,
    );
    assert!(e.reasons.iter().any(|reason| matches!(reason,
        DependencyReason::UnsupportedDispatch { at, .. }
            if at.line == Some(3)
                && at.expr.as_deref() == Some("adapter\n     .dispatch('choose', 'external')"))));
    // The reason of the inner, known adapter call is kept without a second
    // opaque-call reason for the outer invocation.
    assert!(!e.reasons.iter().any(|r| r.code() == "unresolved_call"));
    let e = extract(r#"{{ external.pick() }}"#);
    assert_eq!(
        e.reasons[0].at().unwrap().expr.as_deref(),
        Some(r#"external.pick()"#)
    );
}

#[test]
fn namespace_macro_attributes_are_first_class_callables() {
    let library = library(&[r#"
{% macro wrapper(name) %}{{ ref(name) }}{% endmacro %}
{% macro invoke(fn, name) %}{{ fn(name) }}{% endmacro %}
{% macro unused() %}{{ ref('unused') }}{% endmacro %}
{% macro local(name) %}{{ ref('local_' ~ name) }}{% endmacro %}
"#])
    .with_resolution(&root_macro_resolution(), false);
    let e = extract_dependencies(
        r#"{% set wrapper = root.wrapper %}
{{ wrapper('assigned') }}
{{ invoke(root.wrapper, 'passed') }}
{% set unused = root.unused %}
{% set root = {'wrapper': local} %}
{% set shadowed = root.wrapper %}
{{ shadowed('shadowed') }}"#,
        &library,
        &HashMap::new(),
    );
    assert_eq!(ref_names(&e), ["assigned", "local_shadowed", "passed"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn unresolved_namespace_members_are_reported_when_used_as_callables() {
    let library = library(&[r#"
{% macro wrapper(name) %}{{ ref(name) }}{% endmacro %}
{% macro invoke(fn, name) %}{{ fn(name) }}{% endmacro %}
"#])
    .with_resolution(&root_macro_resolution(), false);
    let e = extract_dependencies(
        r#"{% set unused = other.wrapper %}
{% set external = dbt_utils.wrapper %}
{{ external('external') }}
{{ invoke(unknown.wrapper, 'unknown') }}
{% set missing = root.missing %}
{{ missing('missing') }}"#,
        &library,
        &HashMap::new(),
    );
    assert!(e.refs.is_empty());
    assert_eq!(e.reasons.len(), 3);
    for (namespace, macro_name) in [
        ("dbt_utils", "wrapper"),
        ("unknown", "wrapper"),
        ("root", "missing"),
    ] {
        assert!(e.reasons.iter().any(|reason| matches!(reason,
            DependencyReason::UnsupportedMacroNamespace { namespace: ns, macro_name: name, at }
                if ns == namespace && name == macro_name
                    && at.expr.as_deref() == Some(&format!("{namespace}.{macro_name}")))));
    }
}

#[test]
fn dispatch_checks_prefixes_outside_the_adapter_inventory() {
    let default = r#"{% macro default__choose() %}{{ ref('upstream') }}{% endmacro %}"#;
    for (candidate, equivalent) in [
        (
            r#"{% macro sqlite__choose() %}{{ ref('different') }}{% endmacro %}"#,
            false,
        ),
        (
            r#"{% macro my__helper__choose() %}{{ ref('different') }}{% endmacro %}"#,
            false,
        ),
        (
            r#"{% macro sqlite__choose() %}{{ ref('upstream') }}{% endmacro %}"#,
            true,
        ),
    ] {
        let root = library(&[default, candidate]).with_resolution(&root_macro_resolution(), false);
        let mut project = library(&[]).with_resolution(&root_macro_resolution(), false);
        project.packages.insert(
            "pkg".to_owned(),
            PackageLibrary::Installed(Box::new(library(&[default, candidate]))),
        );
        for (macros, sql) in [
            (&root, r#"{{ adapter.dispatch('choose', 'root')() }}"#),
            (&project, r#"{{ adapter.dispatch('choose', 'pkg')() }}"#),
        ] {
            let extracted = extract_dependencies(sql, macros, &HashMap::new());
            if equivalent {
                assert_eq!(ref_names(&extracted), ["upstream"]);
                assert!(extracted.reasons.is_empty());
            } else {
                assert!(extracted.refs.is_empty());
                assert_eq!(codes(&extracted), ["unsupported_dispatch"]);
            }
        }
    }
}

#[test]
fn dispatch_checks_the_default_even_if_every_indexed_adapter_has_an_override() {
    let mut definitions: Vec<_> = super::builtin_macros::dispatch_adapters()
        .iter()
        .map(|adapter| {
            format!(
                r#"{{% macro {}__choose() %}}{{{{ ref('upstream') }}}}{{% endmacro %}}"#,
                adapter.name
            )
        })
        .collect();
    for fallback in [
        r#"{% macro default__choose() %}{{ ref('upstream') }}{% endmacro %}"#,
        r#"{% macro default__choose() %}{{ ref('different') }}{% endmacro %}"#,
        "",
    ] {
        definitions.push(fallback.to_owned());
        let sources: Vec<_> = definitions.iter().map(String::as_str).collect();
        let macros = library(&sources).with_resolution(&root_macro_resolution(), false);
        let result = extract_dependencies(
            r#"{{ adapter.dispatch('choose', 'root')() }}"#,
            &macros,
            &HashMap::new(),
        );
        if fallback.contains("upstream") {
            assert_eq!(ref_names(&result), ["upstream"]);
            assert!(result.reasons.is_empty());
        } else {
            assert!(result.refs.is_empty());
            assert_eq!(codes(&result), ["unsupported_dispatch"]);
        }
        definitions.pop();
    }
}

#[test]
fn string_membership_tracks_container_contents_and_nested_unknowns() {
    let e = extract(
        r#"
{% set entries = {'key': {'nested': [1]}} %}
{% set alias = entries %}
{% if 'key' in alias and 'missing' not in entries %}
    {{ ref('known_map') }}
{% endif %}
{% do entries.update({'new': true}) %}
{% if 'new' in alias and 1 in [1, 'other'] and 'str' in ['str', 2] %}
    {{ ref('after_update') }}
{% endif %}
{% do alias.update({'unknown': {'nested': [target.name]}}) %}
{% if 'key' in entries %}{{ ref('unknown_map') }}{% endif %}
{% if 'str' in ['str', target.name] %}{{ ref('unknown_list') }}{% endif %}
"#,
    );
    assert_eq!(
        ref_names(&e),
        ["after_update", "known_map", "unknown_list", "unknown_map"]
    );
    let conditional: Vec<_> = e
        .decisions
        .iter()
        .filter(|d| d.outcome == DecisionOutcome::Accepted { conditional: true })
        .map(|d| d.reference.as_ref().unwrap().name.as_str())
        .collect();
    assert_eq!(conditional, ["unknown_map", "unknown_list"]);
    assert_eq!(codes(&e), ["runtime_value_unknown"]);
}

#[test]
fn string_membership_ignores_known_nested_containers() {
    let e = extract(
        r#"
{% set items = [['needle'], {'needle': [1]}, 'needle'] %}
{% if 'needle' in items %}{{ ref('found') }}{% endif %}
{% if 'needle' not in items %}{{ ref('missed') }}{% endif %}
{% if 'needle' in items[:2] %}{{ ref('nested_match') }}{% endif %}
{% if 'needle' not in items[:2] %}{{ ref('absent') }}{% endif %}
"#,
    );
    assert_eq!(ref_names(&e), ["absent", "found"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn string_membership_preserves_nested_list_freeze_failures() {
    let e = extract(
        r#"
{% if 'needle' in ['needle', {'nested': [target.name]}] %}
    {{ ref('unknown') }}
{% endif %}
{% set ns = namespace(value=[]) %}
{% for i in range(40) %}
    {% set ns.value = [ns.value] %}
{% endfor %}
{% if 'needle' in ['needle', ns.value] %}
    {{ ref('deep') }}
{% endif %}
"#,
    );
    assert_eq!(ref_names(&e), ["deep", "unknown"]);
    assert_eq!(
        codes(&e),
        ["runtime_value_unknown", "unsupported_jinja_construct"]
    );
    assert!(e.reasons.iter().any(|reason| matches!(
        reason,
        DependencyReason::UnsupportedJinjaConstruct { construct, .. }
            if construct == "deeply nested or cyclic container"
    )));
    assert!(
        e.decisions
            .iter()
            .filter(|d| d.reference.is_some())
            .all(|d| { d.outcome == DecisionOutcome::Accepted { conditional: true } })
    );
}

// ----- dbt's internal macros in the catalog -----------------------------

/// Every form of a catalog call that reaches the bundled implementations
/// renders an unknown SQL fragment; the dependencies of its arguments stay.
#[test]
fn bundled_dbt_macros_are_reasons_of_their_own() {
    let library = library(&[]).with_resolution(&root_macro_resolution(), false);
    let e = extract_dependencies(
        r#"select cast(id as {{ dbt.type_string() }}), cast(t as {{ type_timestamp() }}),
  {{ dbt.type_int() }}, {{ adapter.dispatch('type_int', 'dbt')() }},
  {{ dbt.concat([ref('a'), source('raw', 'events')]) }}, {{ dbt.hash(field=ref('b')) }}
{% set concat_later = dbt.concat %}{{ concat_later(['x']) }}"#,
        &library,
        &HashMap::new(),
    );
    assert_eq!(ref_names(&e), ["a", "b"]);
    assert_eq!(e.sources.len(), 1);
    assert_eq!(codes(&e), ["bundled_macro"]);
    let mut macros: Vec<_> = e
        .reasons
        .iter()
        .map(|reason| match reason {
            DependencyReason::BundledMacro {
                namespace,
                macro_name,
                ..
            } => {
                assert_eq!(namespace, "dbt");
                macro_name.as_str()
            }
            other => panic!("{other:?}"),
        })
        .collect();
    macros.sort();
    macros.dedup();
    assert_eq!(
        macros,
        [
            "concat",
            "hash",
            "type_int",
            "type_string",
            "type_timestamp"
        ]
    );
}

/// The string functions of dbt-utils that moved into dbt take their
/// arguments by position, by keyword in any order, or both.
#[test]
fn bundled_dbt_string_macros_bind_their_arguments() {
    let macros = library(&[]).with_resolution(&root_macro_resolution(), false);
    for sql in [
        r#"{{ dbt.replace('col_a', "'a'", "'b'") }}"#,
        r#"{{ dbt.replace(new_chars="'b'", old_chars="'a'", field='col_a') }}"#,
        r#"{{ dbt.length('col_a') }}"#,
        r#"{{ dbt.length(expression='col_a') }}"#,
        r#"{{ dbt.position("'/'", 'col_a') }}"#,
        r#"{{ dbt.position("'/'", string_text='col_a') }}"#,
        r#"{{ dbt.right('col_a', 2) }}"#,
        r#"{{ right(length_expression=2, string_text='col_a') }}"#,
    ] {
        let e = extract_dependencies(sql, &macros, &HashMap::new());
        assert_eq!(codes(&e), ["bundled_macro"], "{sql}");
    }
    let e = extract_dependencies(
        r#"{{ dbt.replace(ref('a'), "'x'", source('raw', 'events')) }}
{{ dbt.position(ref('b'), 'col_a') }}"#,
        &macros,
        &HashMap::new(),
    );
    assert_eq!(ref_names(&e), ["a", "b"]);
    assert_eq!(e.sources.len(), 1);
    for sql in [
        r#"{{ dbt.replace('col_a', "'a'") }}"#,
        r#"{{ dbt.length('col_a', 'col_b') }}"#,
        r#"{{ dbt.position("'/'", substring_text='col_a') }}"#,
        r#"{{ dbt.right('col_a', length=2) }}"#,
    ] {
        let e = extract_dependencies(sql, &macros, &HashMap::new());
        assert_eq!(codes(&e), ["unsupported_jinja_construct"], "{sql}");
    }
    let overridden =
        library(&[r#"{% macro default__right(s, n) %}{{ ref('root_right') }}{% endmacro %}"#])
            .with_resolution(&root_macro_resolution(), false);
    let e = extract_dependencies(
        r#"{{ dbt.right('col_a', 2) }}"#,
        &overridden,
        &HashMap::new(),
    );
    assert_eq!(ref_names(&e), ["root_right"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

/// The implementations of split_part compute with part_number and call
/// other macros, which the catalog declares. The audit applies whatever
/// part_number is.
#[test]
fn bundled_dbt_split_part_is_audited_for_any_part() {
    let macros = library(&[]).with_resolution(&root_macro_resolution(), false);
    for sql in [
        r#"{{ dbt.split_part('col_a', "'/'", 1) }}"#,
        r#"{{ dbt.split_part('col_a', "'/'", 0) }}"#,
        r#"{{ dbt.split_part('col_a', "'/'", -1) }}"#,
        r#"{{ dbt.split_part('col_a', "'/'", var('part')) }}"#,
        r#"{{ split_part(part_number=2, delimiter_text="'/'", string_text='col_a') }}"#,
        r#"{{ adapter.dispatch('split_part', 'dbt')('col_a', "'/'", 1) }}"#,
    ] {
        let e = extract_dependencies(sql, &macros, &HashMap::new());
        assert_eq!(codes(&e), ["bundled_macro"], "{sql}: {:?}", e.reasons);
    }
    let e = extract_dependencies(
        r#"{{ dbt.split_part(ref('a'), "'/'", 1) }}"#,
        &macros,
        &HashMap::new(),
    );
    assert_eq!(ref_names(&e), ["a"]);
    let e = extract_dependencies(
        r#"{{ ref(dbt.split_part('col_a', "'/'", 1)) }}"#,
        &macros,
        &HashMap::new(),
    );
    assert_eq!(codes(&e), ["bundled_macro", "runtime_value_unknown"]);
    let e = extract_dependencies(
        r#"{{ dbt.split_part('col_a', "'/'") }}"#,
        &macros,
        &HashMap::new(),
    );
    assert_eq!(codes(&e), ["unsupported_jinja_construct"]);
}

/// Fabric's implementation calls abs() unqualified, which a root macro of
/// that name would take, so the audit does not apply with one.
#[test]
fn bundled_dbt_split_part_needs_its_calls_to_reach_the_reviewed_ones() {
    let macros = library(&[r#"{% macro abs(x) %}{{ ref('hidden') }}{% endmacro %}"#])
        .with_resolution(&root_macro_resolution(), false);
    for sql in [
        r#"{{ dbt.split_part('col_a', "'/'", 1) }}"#,
        r#"{{ split_part('col_a', "'/'", 1) }}"#,
    ] {
        let e = extract_dependencies(sql, &macros, &HashMap::new());
        assert_eq!(codes(&e), ["unsupported_macro_namespace"], "{sql}");
        assert!(e.reasons.iter().all(|reason| matches!(
            reason,
            DependencyReason::UnsupportedMacroNamespace { namespace, macro_name, .. }
                if namespace == "dbt" && macro_name == "split_part"
        )));
    }
    // The other macros of the catalog do not call abs().
    let e = extract_dependencies("{{ dbt.right('col_a', 2) }}", &macros, &HashMap::new());
    assert_eq!(codes(&e), ["bundled_macro"]);
    // The arguments are still evaluated.
    let e = extract_dependencies(
        r#"{{ dbt.split_part(ref('a'), "'/'", -1) }}"#,
        &macros,
        &HashMap::new(),
    );
    assert_eq!(ref_names(&e), ["a"]);
    assert_eq!(codes(&e), ["unsupported_macro_namespace"]);
    // Nor with two root macros of that name.
    let macros = library(&[
        r#"{% macro abs(x) %}{{ x }}{% endmacro %}"#,
        r#"{% macro abs(x) %}{{ x }}{% endmacro %}"#,
    ])
    .with_resolution(&root_macro_resolution(), false);
    let e = extract_dependencies(
        r#"{{ dbt.split_part('col_a', "'/'", 1) }}"#,
        &macros,
        &HashMap::new(),
    );
    assert_eq!(codes(&e), ["unsupported_macro_namespace"]);
    // A root default is analysed instead of the bundled implementations.
    let macros = library(&[
        r#"{% macro abs(x) %}{{ ref('hidden') }}{% endmacro %}"#,
        r#"{% macro default__split_part(s, d, n) %}{{ ref('root_split') }}{% endmacro %}"#,
    ])
    .with_resolution(&root_macro_resolution(), false);
    let e = extract_dependencies(
        r#"{{ dbt.split_part('col_a', "'/'", 1) }}"#,
        &macros,
        &HashMap::new(),
    );
    assert_eq!(ref_names(&e), ["root_split"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

/// The calls of a bundled implementation resolve from the node, a model of
/// the root project: an abs() of an installed package is not in the way,
/// and a root _split_part_negative does not take a direct `dbt.` call.
#[test]
fn bundled_dbt_split_part_resolves_its_calls_from_the_root_project() {
    let mut macros =
        library(&[r#"{% macro _split_part_negative(a, b, c) %}{{ ref('hidden') }}{% endmacro %}"#])
            .with_resolution(&root_macro_resolution(), false);
    let pkg = library(&[
        r#"{% macro abs(x) %}{{ ref('hidden') }}{% endmacro %}"#,
        r#"{% macro first_part(s) %}{{ dbt.split_part(s, "'/'", -1) }}{% endmacro %}"#,
    ]);
    macros
        .packages
        .insert("pkg".to_owned(), PackageLibrary::Installed(Box::new(pkg)));
    let e = extract_dependencies(r#"{{ pkg.first_part('col_a') }}"#, &macros, &HashMap::new());
    assert!(e.refs.is_empty());
    assert_eq!(codes(&e), ["bundled_macro"], "{:?}", e.reasons);
}

/// The reason is recorded when an implementation runs, not when one is
/// looked up, and without the conditions around the call, which select no
/// dependency.
#[test]
fn bundled_dbt_macro_reasons_are_recorded_where_an_implementation_runs() {
    let library = library(&[]).with_resolution(&root_macro_resolution(), false);
    let e = extract_dependencies(
        r#"{% set hash_later = adapter.dispatch('hash', 'dbt') %}{% set wrapper = dbt.hash %}"#,
        &library,
        &HashMap::new(),
    );
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
    let e = extract_dependencies(
        r#"{% if target.type == 'bigquery' %}{{ dbt.type_string() }}{% endif %}"#,
        &library,
        &HashMap::new(),
    );
    assert_eq!(codes(&e), ["bundled_macro"]);
}

/// The result depends on the adapter, so using it to select a dependency is
/// a reason, and it names no target.
#[test]
fn bundled_dbt_macro_results_used_as_dependencies_are_reasons() {
    let library = library(&[]).with_resolution(&root_macro_resolution(), false);
    let e = extract_dependencies(
        r#"{{ ref(dbt.type_string()) }}
{% if dbt.concat(['a']) == 'a' %}{{ ref('conditional') }}{% endif %}"#,
        &library,
        &HashMap::new(),
    );
    assert_eq!(ref_names(&e), ["conditional"]);
    assert_eq!(codes(&e), ["bundled_macro", "runtime_value_unknown"]);
    assert!(e.reasons.iter().all(|reason| match reason {
        DependencyReason::RuntimeValueUnknown {
            source: RuntimeValueSource::ContextObject,
            name: Some(name),
            ..
        } => name == "dbt.type_string" || name == "dbt.concat",
        DependencyReason::BundledMacro { .. } => true,
        _ => false,
    }));
}

/// The wrapper dispatches in the `dbt` namespace, so the root project's
/// macros come first; a root macro named like the wrapper only replaces an
/// unqualified call.
#[test]
fn bundled_dbt_macros_follow_the_root_project_overrides() {
    let library = library(&[r#"
{% macro default__type_string() %}{{ ref('root_default') }}{% endmacro %}
{% macro bigquery__type_int() %}{{ ref('adapter_override') }}{% endmacro %}
{% macro default__type_int() %}{{ ref('wrong') }}{% endmacro %}
{% macro concat(fields) %}{{ ref('root_concat') }}{% endmacro %}
"#])
    .with_resolution(&root_macro_resolution(), false);
    let e = extract_dependencies(
        r#"{{ dbt.type_string() }} {{ dbt.type_int() }}
{{ concat(['x']) }} {{ dbt.concat(['x']) }}"#,
        &library,
        &HashMap::new(),
    );
    assert_eq!(ref_names(&e), ["root_concat", "root_default"]);
    // dbt.concat() dispatches past the root concat() to the bundled macros.
    assert_eq!(codes(&e), ["bundled_macro", "unsupported_dispatch"]);
    assert!(e.reasons.iter().all(|reason| match reason {
        DependencyReason::UnsupportedDispatch {
            name: Some(name),
            namespace: Some(namespace),
            ..
        } => name == "type_int" && namespace == "dbt",
        DependencyReason::BundledMacro { macro_name, .. } => macro_name == "concat",
        _ => false,
    }));
}

#[test]
fn bundled_dbt_macros_need_their_exact_arguments() {
    let library = library(&[]).with_resolution(&root_macro_resolution(), false);
    for (sql, code) in [
        ("{{ dbt.type_string('x') }}", "unsupported_jinja_construct"),
        ("{{ dbt.concat() }}", "unsupported_jinja_construct"),
        (
            "{{ dbt.concat(['a'], fields=['b']) }}",
            "unsupported_jinja_construct",
        ),
        ("{{ dbt.hash(other='x') }}", "unsupported_jinja_construct"),
        (
            "{% call dbt.concat(['a']) %}x{% endcall %}",
            "unsupported_jinja_construct",
        ),
        // Outside the catalog.
        ("{{ dbt.type_numeric() }}", "unsupported_macro_namespace"),
        ("{{ type_numeric() }}", "unresolved_call"),
    ] {
        let e = extract_dependencies(sql, &library, &HashMap::new());
        assert_eq!(codes(&e), [code], "{sql}");
    }
}

/// Without a complete inventory of the root project's macros, an
/// unqualified name may be a root macro.
#[test]
fn unqualified_bundled_dbt_macros_need_the_root_inventory() {
    let library = library(&[]).with_resolution(&root_macro_resolution(), true);
    let e = extract_dependencies("{{ type_string() }}", &library, &HashMap::new());
    assert_eq!(codes(&e), ["unresolved_call"]);
}

/// The wrapper passes its arguments on positionally, as dbt's does, so an
/// override with other parameter names receives them.
#[test]
fn bundled_dbt_macro_wrappers_pass_arguments_positionally() {
    let library = library(&[r#"
{% macro default__hash(x='fallback') %}{{ ref(x) }}{{ ref(kwargs.get('field', 'none_left')) }}{% endmacro %}
"#])
    .with_resolution(&root_macro_resolution(), false);
    let e = extract_dependencies("{{ dbt.hash(field='wanted') }}", &library, &HashMap::new());
    assert_eq!(ref_names(&e), ["none_left", "wanted"]);
    assert!(e.reasons.is_empty(), "{:?}", e.reasons);
}

#[test]
fn dispatch_merges_identical_implementations_within_one_package() {
    let mut macros = library(&[]).with_resolution(&root_macro_resolution(), false);
    let pkg = library(&[
        r#"{% macro default__choose(name='upstream') %}{{ ref(name) }}{% endmacro %}"#,
        r#"
{% macro bigquery__choose(name = 'upstream') %}{{ ref( name ) }}{% endmacro %}
"#,
    ]);
    macros
        .packages
        .insert("pkg".to_owned(), PackageLibrary::Installed(Box::new(pkg)));
    let extracted = extract_dependencies(
        r#"{{ adapter.dispatch('choose', 'pkg')() }}"#,
        &macros,
        &HashMap::new(),
    );
    assert_eq!(ref_names(&extracted), ["upstream"]);
    assert!(extracted.reasons.is_empty());

    // Both the Postgres adapter and its Redshift child check the root
    // postgres__ candidate before the internal registration of that name.
    let mut macros = library(&[
        r#"{% macro default__get_show_indexes_sql() %}{{ ref('upstream') }}{% endmacro %}"#,
        r#"{% macro postgres__get_show_indexes_sql() %}{{ ref('upstream') }}{% endmacro %}"#,
    ])
    .with_resolution(&root_macro_resolution(), false);
    macros.package_namespaces_complete = true;
    let extracted = extract_dependencies(
        r#"{{ adapter.dispatch('get_show_indexes_sql', 'other')() }}"#,
        &macros,
        &HashMap::new(),
    );
    assert_eq!(ref_names(&extracted), ["upstream"]);
    assert_eq!(codes(&extracted), ["bundled_dispatch_assumption"]);
}

#[test]
fn dispatch_requires_equivalent_and_available_candidates_for_every_adapter() {
    let override_macro =
        r#"{% macro bigquery__choose(name='upstream') %}{{ helper(name) }}{% endmacro %}"#;
    for (root, pkg) in [
        (
            r#"{% macro default__choose(name='upstream') %}{{ ref(name) }}{% endmacro %}"#,
            r#"{% macro bigquery__choose(name='upstream') %}{{ ref('different') }}{% endmacro %}"#,
        ),
        (
            r#"{% macro default__choose(name='upstream') %}{{ helper(name) }}{% endmacro %}"#,
            r#"{% macro bigquery__choose(name='different') %}{{ helper(name) }}{% endmacro %}"#,
        ),
        (
            r#"{% macro default__choose(name=1) %}{{ helper(name) }}{% endmacro %}"#,
            r#"{% macro bigquery__choose(name=1.0) %}{{ helper(name) }}{% endmacro %}"#,
        ),
        (
            r#"{% macro default__choose(name='upstream') %}{{ helper(name) }}{% endmacro %}"#,
            r#"{% macro bigquery__choose(other='upstream') %}{{ helper(other) }}{% endmacro %}"#,
        ),
    ] {
        let macros = library(&[root, pkg]).with_resolution(&root_macro_resolution(), false);
        let extracted = extract_dependencies(
            r#"{{ adapter.dispatch('choose', 'root')() }}"#,
            &macros,
            &HashMap::new(),
        );
        assert!(extracted.refs.is_empty());
        assert_eq!(codes(&extracted), ["unsupported_dispatch"]);
    }
    for package in [
        PackageLibrary::Installed(Box::new(library(&[
            r#"{% macro default__choose(name='upstream') %}{{ helper(name) }}{% endmacro %}"#,
        ]))),
        PackageLibrary::Installed(Box::new(library(&[]))),
    ] {
        let mut macros = library(&[
            override_macro,
            r#"{% macro helper(name) %}{{ ref(name) }}{% endmacro %}"#,
        ])
        .with_resolution(&root_macro_resolution(), false);
        macros.packages.insert("pkg".to_owned(), package);
        let extracted = extract_dependencies(
            r#"{{ adapter.dispatch('choose', 'pkg')() }}"#,
            &macros,
            &HashMap::new(),
        );
        assert!(extracted.refs.is_empty());
        assert_eq!(codes(&extracted), ["unsupported_dispatch"]);
    }
}

#[test]
fn dispatch_stops_at_an_incomplete_earlier_package() {
    let default_macro = r#"{% macro default__choose() %}{{ ref('upstream') }}{% endmacro %}"#;
    let resolution = crate::parser::project::MacroResolution {
        dispatch_overrides: crate::parser::project::DispatchOverrides::Orders(HashMap::from([(
            "pkg".to_owned(),
            Some(vec!["pkg".to_owned(), "root".to_owned()]),
        )])),
        ..root_macro_resolution()
    };
    let mut macros = library(&[default_macro]).with_resolution(&resolution, false);
    let mut package = library(&[default_macro, r#"{% macro broken( %}"#]);
    package.mark_incomplete(false);
    macros.packages.insert(
        "pkg".to_owned(),
        PackageLibrary::Installed(Box::new(package)),
    );
    let extracted = extract_dependencies(
        r#"{{ adapter.dispatch('choose', 'pkg')() }}"#,
        &macros,
        &HashMap::new(),
    );
    assert!(extracted.refs.is_empty());
    assert_eq!(codes(&extracted), ["unsupported_dispatch"]);
}

#[test]
fn dispatch_assumptions_follow_the_callable_until_invocation() {
    let mut macros = library(&[r#"
{% macro default__choose(name='upstream') %}{{ ref(name) }}{% endmacro %}
{% macro default__abort(name=exceptions.raise_compiler_error('stop')) %}{{ ref('unreached') }}{% endmacro %}
"#])
    .with_resolution(&root_macro_resolution(), false);
    macros.package_namespaces_complete = true;

    for sql in [
        r#"{% set pick = adapter.dispatch('choose', 'other') %}"#,
        r#"{% set pick = adapter.dispatch('choose', 'other') %}
{% if pick is callable %}{{ ref('upstream') }}{% endif %}"#,
    ] {
        let result = extract_dependencies(sql, &macros, &HashMap::new());
        assert!(result.reasons.is_empty(), "{sql}: {:?}", result.reasons);
        assert!(
            result
                .refs
                .iter()
                .all(|reference| reference.name == "upstream")
        );
    }

    let result = extract_dependencies(
        r#"{{ adapter.dispatch('abort', 'other')() }} {{ ref('upstream') }}"#,
        &macros,
        &HashMap::new(),
    );
    assert!(result.refs.is_empty());
    assert_eq!(codes(&result), ["bundled_dispatch_assumption"]);

    let result = extract_dependencies(
        r#"{% set pick = adapter.dispatch('choose', 'other') %}
{{ pick() }} {{ pick() }}"#,
        &macros,
        &HashMap::new(),
    );
    assert_eq!(ref_names(&result), ["upstream"]);
    assert!(matches!(
        &result.reasons[..],
        [DependencyReason::BundledDispatchAssumption { macro_name, at, .. }]
            if macro_name == "choose"
                && at.line == Some(1)
                && at.expr.as_deref() == Some(r#"adapter.dispatch('choose', 'other')"#)
    ));

    let result = extract_dependencies(
        r#"{% set pick = adapter.dispatch('choose', 'other') %}
{% call pick() %}{{ ref('callback') }}{% endcall %}"#,
        &macros,
        &HashMap::new(),
    );
    assert!(result.refs.is_empty());
    assert_eq!(codes(&result), ["unsupported_jinja_construct"]);
}

#[test]
fn dispatched_defaults_keep_the_assumption_when_they_register_dependencies() {
    let mut macros = library(&[r#"
{% macro default__choose(relation=ref('upstream')) %}{{ relation }}{% endmacro %}
{% macro default__abort(relation=ref('upstream'), fail=exceptions.raise_compiler_error('stop')) %}{{ ref('unreached') }}{% endmacro %}
"#])
    .with_resolution(&root_macro_resolution(), false);
    macros.package_namespaces_complete = true;

    for sql in [
        r#"{{ adapter.dispatch('choose', 'other')() }}"#,
        r#"{{ adapter.dispatch('abort', 'other')() }}"#,
    ] {
        let result = extract_dependencies(sql, &macros, &HashMap::new());
        assert_eq!(ref_names(&result), ["upstream"]);
        assert_eq!(codes(&result), ["bundled_dispatch_assumption"]);
    }
}

#[test]
fn merging_the_same_dispatched_callable_preserves_its_assumptions() {
    let mut macros =
        library(&[r#"{% macro default__choose() %}{{ ref('upstream') }}{% endmacro %}"#])
            .with_resolution(&root_macro_resolution(), false);
    macros.package_namespaces_complete = true;
    let result = extract_dependencies(
        r#"{% if target.name == 'prod' %}
{% set pick = adapter.dispatch('choose', 'other') %}
{% else %}
{% set pick = adapter.dispatch('choose', 'another') %}
{% endif %}
{{ pick() }}"#,
        &macros,
        &HashMap::new(),
    );
    assert_eq!(ref_names(&result), ["upstream"]);
    assert_eq!(codes(&result), ["bundled_dispatch_assumption"]);
    assert_eq!(result.reasons.len(), 2);
}

#[test]
fn dispatch_needs_complete_package_namespaces_to_skip_dbt() {
    let default_macro = r#"{% macro default__choose() %}{{ ref('upstream') }}{% endmacro %}"#;
    let resolution = crate::parser::project::MacroResolution {
        dispatch_overrides: crate::parser::project::DispatchOverrides::Orders(HashMap::from([(
            "pkg".to_owned(),
            Some(vec!["dbt".to_owned(), "root".to_owned()]),
        )])),
        ..root_macro_resolution()
    };
    let mut macros = library(&[default_macro]).with_resolution(&resolution, false);
    let extracted = extract_dependencies(
        r#"{{ adapter.dispatch('choose', 'pkg')() }}"#,
        &macros,
        &HashMap::new(),
    );
    assert!(extracted.refs.is_empty());
    assert_eq!(codes(&extracted), ["unsupported_dispatch"]);

    macros.package_namespaces_complete = true;
    let unused = extract_dependencies(
        r#"{% set pick = adapter.dispatch('choose', 'pkg') %}"#,
        &macros,
        &HashMap::new(),
    );
    assert!(unused.reasons.is_empty());
    let called = extract_dependencies(
        r#"{% set pick = adapter.dispatch('choose', 'pkg') %}{{ pick() }}"#,
        &macros,
        &HashMap::new(),
    );
    assert_eq!(ref_names(&called), ["upstream"]);
    assert_eq!(codes(&called), ["bundled_dispatch_assumption"]);
}

#[test]
fn model_sql_dispatch_proves_timezone_with_var_and_delegated_implementations() {
    let mut macros = library(&[]).with_resolution(&root_macro_resolution(), false);
    let date = library(&[r#"
{% macro convert(column, tz=none) %}
  {% set tz = var('dbt_date:time_zone') if not tz else tz %}
  {{ adapter.dispatch('convert', 'dbt_date')(column, tz) }}
{% endmacro %}
{% macro default__convert(column, tz) %}
  timezone('{{ tz }}', cast({{ column }} as {{ dbt.type_timestamp() }}))
{% endmacro %}
{% macro bigquery__convert(column, tz) %}timestamp(datetime({{ column }}, '{{ tz }}')){% endmacro %}
{% macro postgres__convert(column, tz) %}time_zone({{ column }}, '{{ tz }}'){% endmacro %}
{% macro redshift__convert(column, tz) %}{{ return(dbt_date.default__convert(column, tz)) }}{% endmacro %}
{% macro duckdb__convert(column, tz) %}{{ return(dbt_date.postgres__convert(column, tz)) }}{% endmacro %}
"#]);
    macros.packages.insert(
        "dbt_date".to_owned(),
        PackageLibrary::Installed(Box::new(date)),
    );
    let vars = HashMap::from([(
        "dbt_date:time_zone".to_owned(),
        serde_json::json!(r#"{{ 'UTC' }}"#),
    )]);
    for model in [
        r#"select {{ dbt_date.convert('created_at') }}"#,
        r#"select {{ dbt_date.convert('cast(created_at as ' ~ dbt.type_timestamp() ~ ')', 'UTC') }}"#,
    ] {
        let result = extract_model_dependencies(model, &macros, &vars, ConfigBool::Known(true));
        assert_eq!(codes(&result), ["bundled_macro"], "{:?}", result.reasons);
        assert_eq!(
            result
                .reasons
                .iter()
                .filter(|r| matches!(r, DependencyReason::BundledMacro { at, .. }
                if at.expr.as_deref().is_some_and(|text| text.starts_with("dbt_date.convert("))))
                .count(),
            1
        );
    }

    for var in [
        None,
        Some(r#"{{ var('dbt_date:time_zone') }}"#),
        Some(r#"{{ ref('from_var') }}"#),
        Some(r#"{{ config(materialized='table') }}UTC"#),
        Some(r#"{{ broken( }}"#),
    ] {
        let vars = var
            .map(|text| ("dbt_date:time_zone".to_owned(), serde_json::json!(text)))
            .into_iter()
            .collect();
        let result = extract_model_dependencies(
            r#"{{ dbt_date.convert('created_at') }}"#,
            &macros,
            &vars,
            ConfigBool::Known(true),
        );
        assert!(
            codes(&result).contains(&"unsupported_dispatch"),
            "{var:?}: {:?}",
            result.reasons
        );
        let result = extract_model_dependencies(
            r#"{{ dbt_date.convert('created_at', 'UTC') }}"#,
            &macros,
            &vars,
            ConfigBool::Known(true),
        );
        assert_eq!(
            codes(&result),
            ["bundled_macro"],
            "{var:?}: {:?}",
            result.reasons
        );
    }
}

#[test]
fn model_sql_dispatch_keeps_argument_edges_and_requires_an_output_sink() {
    let macros = library(&[r#"
{% macro default__aggregate(field) %}sum({{ field }}){% endmacro %}
{% macro bigquery__aggregate(field) %}max({{ field }}){% endmacro %}
{% macro aggregate(field) %}{{ return(adapter.dispatch('aggregate', 'root')(field)) }}{% endmacro %}
"#])
    .with_resolution(&root_macro_resolution(), false);
    let vars = HashMap::new();
    let sql = r#"select {{ aggregate(ref('upstream')) }}"#;
    let result = extract_model_dependencies(sql, &macros, &vars, ConfigBool::Known(true));
    assert_eq!(ref_names(&result), ["upstream"]);
    assert!(result.reasons.is_empty(), "{:?}", result.reasons);
    assert_eq!(
        codes(&extract_dependencies(sql, &macros, &vars)),
        ["unsupported_dispatch"]
    );

    let result = extract_model_dependencies(
        "{{ aggregate(dbt.type_string()) }}",
        &macros,
        &vars,
        ConfigBool::Known(true),
    );
    assert!(
        matches!(&result.reasons[..], [DependencyReason::BundledMacro { at, .. }] if at.expr.as_deref() == Some("dbt.type_string()"))
    );

    for sql in [
        r#"{% set result = aggregate('id') %}{% if result %}{{ ref('upstream') }}{% endif %}"#,
        r#"{% set result %}{{ aggregate('id') }}{% endset %}{{ ref(result) }}"#,
        r#"{{ ref(aggregate('id')) }}"#,
        r#"{{ aggregate('id') if aggregate('id') else 'none' }}"#,
        r#"{{ aggregate('id')|length }}"#,
        r#"{{ config(materialized=aggregate('id')) }}"#,
        r#"{% call aggregate('id') %}{{ ref('upstream') }}{% endcall %}"#,
        r#"{{ var('missing', "{{ aggregate('id') }}") }}"#,
        r#"{{ aggregate(target.name) }}"#,
        r#"{% set earlier = aggregate('ignored') %}{{ aggregate('id') }}"#,
    ] {
        let result = extract_model_dependencies(sql, &macros, &vars, ConfigBool::Known(true));
        assert!(
            codes(&result).contains(&"unsupported_dispatch"),
            "{sql}: {:?}",
            result.reasons
        );
    }
}

#[test]
fn model_sql_dispatch_rejects_candidate_effects_and_failed_paths() {
    let model = r#"{{ adapter.dispatch('choose', 'root')(ref('argument')) }}"#;
    for (default, candidate) in [
        (r#"{{ column }}"#, r#"{{ helper() }}"#),
        (
            r#"{{ column }}"#,
            r#"{{ config(materialized='view') }}{{ column }}"#,
        ),
        (r#"{{ column }}"#, r#"{{ raise_compiler_error('stop') }}"#),
        (
            r#"{{ column }}"#,
            r#"{% if target.name == 'prod' %}{{ column }}{% endif %}"#,
        ),
        (
            r#"{{ column }}"#,
            r#"{% set column.field = 'changed' %}{{ column }}"#,
        ),
        (r#"{{ column }}"#, r#"{{ unknown_callable(column) }}"#),
        (
            r#"{{ column }}"#,
            r#"{{ adapter.dispatch('absent', 'root')(column) }}"#,
        ),
        (r#"{{ column }}"#, r#"{{ return(10) }}"#),
    ] {
        let definitions = format!(
            r#"
{{% macro default__choose(column) %}}{default}{{% endmacro %}}
{{% macro bigquery__choose(column) %}}{candidate}{{% endmacro %}}
{{% macro helper() %}}{{{{ source('raw', 'events') }}}}{{% endmacro %}}
"#
        );
        let macros = library(&[&definitions]).with_resolution(&root_macro_resolution(), false);
        let result =
            extract_model_dependencies(model, &macros, &HashMap::new(), ConfigBool::Known(true));
        assert_eq!(ref_names(&result), ["argument"], "{candidate}");
        assert!(result.sources.is_empty(), "{candidate}");
        assert!(
            codes(&result).contains(&"unsupported_dispatch"),
            "{candidate}"
        );
    }
}

#[test]
fn sql_proof_requires_a_safe_fallback_and_covers_unlisted_prefixes() {
    let sql = r#"{{ adapter.dispatch('choose', 'root')() }}"#;
    let overrides = super::builtin_macros::dispatch_adapters()
        .iter()
        .map(|adapter| {
            format!(
                "{{% macro {}__choose() %}}{}{{% endmacro %}}",
                adapter.name, adapter.name
            )
        })
        .collect::<String>();
    for (extra, expected) in [
        ("", vec!["unsupported_dispatch"]),
        (
            "{% macro default__choose() %}{{ ref('hidden') }}{% endmacro %}",
            vec!["unsupported_dispatch"],
        ),
        (
            "{% macro default__choose() %}ok{% endmacro %}{% macro sqlite__choose() %}{{ ref('hidden') }}{% endmacro %}",
            vec!["unsupported_dispatch"],
        ),
        ("{% macro default__choose() %}ok{% endmacro %}", vec![]),
    ] {
        let macros = library(&[&overrides, extra]).with_resolution(&root_macro_resolution(), false);
        let result =
            extract_model_dependencies(sql, &macros, &HashMap::new(), ConfigBool::Known(true));
        assert_eq!(codes(&result), expected, "{extra}");
        assert!(result.refs.is_empty());
    }
}

#[test]
fn sql_proof_keeps_bundled_absence_and_rejects_aborting_defaults() {
    let sql = r#"{{ adapter.dispatch('choose', 'other')() }}"#;
    for (params, expected) in [
        ("", "bundled_dispatch_assumption"),
        (
            "x=exceptions.raise_compiler_error('stop')",
            "unsupported_dispatch",
        ),
    ] {
        let definitions = format!(
            "{{% macro default__choose({params}) %}}sum(id){{% endmacro %}}{{% macro bigquery__choose() %}}max(id){{% endmacro %}}"
        );
        let mut macros = library(&[&definitions]).with_resolution(&root_macro_resolution(), false);
        macros.package_namespaces_complete = true;
        let result =
            extract_model_dependencies(sql, &macros, &HashMap::new(), ConfigBool::Known(true));
        assert_eq!(codes(&result), [expected]);
    }
}

/// A proof whose candidates rely on both assumptions about the bundled
/// macros keeps a reason for each.
#[test]
fn sql_proof_keeps_both_bundled_assumptions() {
    let mut macros = library(&[r#"
{% macro default__choose() %}cast(id as {{ dbt.type_string() }}){% endmacro %}
{% macro bigquery__choose() %}max(id){% endmacro %}
"#])
    .with_resolution(&root_macro_resolution(), false);
    macros.package_namespaces_complete = true;
    let result = extract_model_dependencies(
        r#"{{ adapter.dispatch('choose', 'other')() }}"#,
        &macros,
        &HashMap::new(),
        ConfigBool::Known(true),
    );
    assert_eq!(
        codes(&result),
        ["bundled_dispatch_assumption", "bundled_macro"],
        "{:?}",
        result.reasons
    );
}

/// A proof does not use the audit of a macro whose implementations may call
/// a project macro.
#[test]
fn sql_proof_rejects_bundled_macros_whose_calls_reach_the_project() {
    for (abs, expected) in [
        ("", "bundled_macro"),
        (
            "{% macro abs(x) %}{{ ref('hidden') }}{% endmacro %}",
            "unsupported_dispatch",
        ),
    ] {
        let definitions = format!(
            r#"{abs}
{{% macro default__choose() %}}{{{{ dbt.split_part('id', "','", 1) }}}}{{% endmacro %}}
{{% macro bigquery__choose() %}}max(id){{% endmacro %}}"#
        );
        let macros = library(&[&definitions]).with_resolution(&root_macro_resolution(), false);
        let result = extract_model_dependencies(
            r#"{{ adapter.dispatch('choose', 'root')() }}"#,
            &macros,
            &HashMap::new(),
            ConfigBool::Known(true),
        );
        assert_eq!(codes(&result), [expected], "{:?}", result.reasons);
    }
}

#[test]
fn sql_proof_does_not_assume_correlated_adapter_choices() {
    let macros = library(&[r#"
{% macro default__outer() %}{{ adapter.dispatch('inner', 'root')('safe') }}{% endmacro %}
{% macro bigquery__outer() %}{{ adapter.dispatch('inner', 'root')('unsafe') }}{% endmacro %}
{% macro default__inner(mode) %}id{% endmacro %}
{% macro postgres__inner(mode) %}
  {% if mode == 'unsafe' %}{{ ref('hidden_dependency') }}{% else %}id{% endif %}
{% endmacro %}
"#])
    .with_resolution(&root_macro_resolution(), false);
    // An unindexed adapter could inherit both BigQuery and Postgres.
    let result = extract_model_dependencies(
        "{{ adapter.dispatch('outer', 'root')() }}",
        &macros,
        &HashMap::new(),
        ConfigBool::Known(true),
    );
    assert_eq!(codes(&result), ["unsupported_dispatch"]);
    assert!(result.refs.is_empty());
}

#[test]
fn audit_only_dispatch_targets_are_not_public_builtins() {
    let macros = library(&[]).with_resolution(&root_macro_resolution(), false);
    for name in [
        "cast",
        "string_literal",
        "cast_from_string_unsupported_for",
        "future_macro",
    ] {
        assert!(builtin_macros::lookup(name).is_none());
        assert!(macros.bundled_global(name).is_none());
        assert!(macros.namespace_member("dbt", name).is_err());
        assert!(macros.dispatch(name, "dbt").is_none());
        for adapter in builtin_macros::dispatch_adapters() {
            assert!(macros.dispatch_on(Some(adapter), name, "dbt").is_none());
        }
        assert!(macros.dispatch_on(None, name, "dbt").is_none());
    }
}

#[test]
fn reviewed_dispatch_requires_a_common_audited_target() {
    use builtin_macros::BundledCall::Dispatch;
    let choose = r#"{% macro default__choose() %}{{ dbt.safe_cast('id', dbt.type_string()) }}{% endmacro %}
                     {% macro bigquery__choose() %}max(id){% endmacro %}"#;
    let project = |files: &[&str], resolution: &crate::parser::project::MacroResolution| {
        let mut macros = library(files).with_resolution(resolution, false);
        macros.package_namespaces_complete = true;
        macros
    };
    let check = |macros: MacroLibrary, accepted: bool| {
        let direct = extract_dependencies(
            r#"{{ dbt.safe_cast('id', dbt.type_string()) }}"#,
            &macros,
            &HashMap::new(),
        );
        let proof = extract_model_dependencies(
            r#"{{ adapter.dispatch('choose', 'root')() }}"#,
            &macros,
            &HashMap::new(),
            ConfigBool::Known(true),
        );
        if accepted {
            assert_eq!(codes(&direct), ["bundled_macro"]);
            assert_eq!(codes(&proof), ["bundled_macro"]);
        } else {
            assert_eq!(
                codes(&direct),
                ["bundled_macro", "unsupported_macro_namespace"]
            );
            assert_eq!(codes(&proof), ["unsupported_dispatch"]);
        }
    };
    let root = root_macro_resolution();
    check(project(&[choose], &root), true);
    // The outer wrapper resolves, but the nested call requires a complete inventory.
    check(library(&[choose]).with_resolution(&root, false), false);
    for replacement in [
        r#"{% macro default__cast(f,t) %}{{ ref('hidden') }}{% endmacro %}"#,
        r#"{% macro default__string_literal(v) %}{{ ref('hidden') }}{% endmacro %}"#,
        r#"{% macro cast_from_string_unsupported_for(t) %}{{ ref('hidden') }}{% endmacro %}"#,
        r#"{% macro custom__cast(f,t) %}{{ ref('hidden') }}{% endmacro %}"#,
    ] {
        check(project(&[choose, replacement], &root), false);
    }
    let mut cycle = project(&[choose], &root);
    cycle.test_calls = &[
        ("cast", Dispatch("string_literal")),
        ("string_literal", Dispatch("cast")),
    ];
    check(cycle, false);
    let resolution = crate::parser::project::MacroResolution {
        dispatch_overrides: crate::parser::project::DispatchOverrides::Orders(HashMap::from([(
            "dbt".to_owned(),
            Some(vec!["pkg".to_owned(), "dbt".to_owned()]),
        )])),
        ..root
    };
    let mut macros = project(&[choose], &resolution);
    let package = library(&[r#"{% macro default__cast(f,t) %}{{ ref('hidden') }}{% endmacro %}"#]);
    macros.packages.insert(
        "pkg".to_owned(),
        PackageLibrary::Installed(Box::new(package)),
    );
    check(macros, false);
    let mut incomplete = project(&[choose], &resolution);
    incomplete
        .packages
        .insert("pkg".to_owned(), PackageLibrary::Incomplete);
    assert!(incomplete.audit_dispatch("cast").is_none());
}

#[test]
fn audited_methods_require_data_and_preserve_string_evidence() {
    let mut macros = library(&[
        r#"{% macro hidden(x='') %}{{ ref('leaf') }}string{% endmacro %}
        {% macro rendered() %}{{ dbt.type_string() }}{% endmacro %}
        {% macro returned() %}{{ return({'lower': hidden}) }}{% endmacro %}"#,
    ])
    .with_resolution(&root_macro_resolution(), false);
    macros.package_namespaces_complete = true;
    for sql in [
        r#"{{ dbt.safe_cast('x', dbt.type_string()) }}"#,
        r#"{{ dbt.safe_cast(type='json', field={'key': [1, 2]}) }}"#,
        r#"{{ dbt.safe_cast(['x', 'y'], 'array<geography>') }}"#,
        r#"{% set t %}{% if var('v') %}x{% else %}y{% endif %}{% endset %}{{ dbt.safe_cast('x', t) }}"#,
        r#"{{ dbt.safe_cast(42, 'VARIANT') }}"#,
        r#"{{ dbt.safe_cast(3, 'string') }}"#,
        r#"{{ adapter.dispatch('safe_cast','dbt')('x', 'string') }}"#,
        r#"{% set t = dbt.type_string() %}{{ dbt.safe_cast('x', t ~ 'suffix') }}"#,
        r#"{% set t %}prefix{{ rendered() }}{% endset %}{{ dbt.safe_cast('x', t) }}"#,
        r#"{{ dbt.safe_cast('x', dbt.type_string() if var('v') else 'string') }}"#,
        r#"{{ dbt.safe_cast('x', 'a' if var('v') else 'b') }}"#,
        r#"{% if var('v') %}{% set t = 'a' %}{% else %}{% set t = dbt.type_string() %}{% endif %}{{ dbt.safe_cast('x', t) }}"#,
    ] {
        let e = extract_model_dependencies(sql, &macros, &HashMap::new(), ConfigBool::Known(true));
        assert_eq!(codes(&e), ["bundled_macro"], "{sql}: {:?}", e.reasons);
        assert!(e.reasons.iter().any(|r| matches!(r, DependencyReason::BundledMacro{macro_name,..} if macro_name=="safe_cast")));
    }
    for sql in [
        r#"{{ dbt.safe_cast('x', {'lower':hidden}) }}"#,
        r#"{{ dbt.safe_cast([{'strip':hidden}], 'array<geography>') }}"#,
        r#"{{ dbt.safe_cast('x', returned()) }}"#,
        r#"{{ dbt.safe_cast('x', var('missing')) }}"#,
        r#"{{ dbt.safe_cast('x', dbt.type_string() if var('v') else {'lower':hidden}) }}"#,
        r#"{{ dbt.safe_cast('x', 'a' if var('v') else {'lower':hidden}) }}"#,
        r#"{% set t = [] %}{% do t.append(t) %}{{ dbt.safe_cast(t, 'array<geography>') }}"#,
        r#"{% set t = [] %}{% set alias=t %}{% do alias.append({'strip':hidden}) %}{{ dbt.safe_cast(t, 'array<geography>') }}"#,
    ] {
        let e = extract_model_dependencies(sql, &macros, &HashMap::new(), ConfigBool::Known(true));
        assert!(
            codes(&e).contains(&"unsupported_macro_namespace"),
            "{sql}: {:?}",
            e.reasons
        );
        assert!(!e.reasons.iter().any(|r| matches!(r, DependencyReason::BundledMacro{macro_name,..} if macro_name=="safe_cast")));
    }
    for sql in [
        r#"{{ adapter.dispatch('safe_cast', 'dbt')('x', type='string') }}"#,
        r#"{{ adapter.dispatch('safe_cast', 'dbt')(field='x', dtype='string') }}"#,
        r#"{{ dbt.safe_cast(field='x', dtype='string') }}"#,
        r#"{{ dbt.safe_cast('x') }}"#,
    ] {
        let e = extract_dependencies(sql, &macros, &HashMap::new());
        assert_eq!(codes(&e), ["unsupported_jinja_construct"], "{sql}");
    }
    let e = extract_dependencies(
        r#"{{ ref(dbt.safe_cast('x', 'string')) }}"#,
        &macros,
        &HashMap::new(),
    );
    assert_eq!(codes(&e), ["bundled_macro", "runtime_value_unknown"]);
    let e = extract_dependencies(
        r#"{{ dbt.safe_cast(ref('input'), 'string') }}"#,
        &macros,
        &HashMap::new(),
    );
    assert_eq!(ref_names(&e), ["input"]);
}

#[test]
fn proof_rejects_callable_method_receivers_in_captured_arguments() {
    let mut macros = library(&[
        r#"{% macro hidden(x='') %}{{ ref('leaf') }}string{% endmacro %}
        {% macro default__choose() %}a{% endmacro %}
        {% macro bigquery__choose() %}b{% endmacro %}"#,
    ])
    .with_resolution(&root_macro_resolution(), false);
    macros.package_namespaces_complete = true;
    for (sql, accepted) in [
        (
            r#"{{ dbt.safe_cast('x', dbt.type_string()) ~ adapter.dispatch('choose','root')() }}"#,
            true,
        ),
        (
            r#"{% set t={'lower':hidden} %}{{ dbt.safe_cast('x', t) ~ adapter.dispatch('choose','root')() }}"#,
            false,
        ),
        (
            r#"{% set t=[{'strip':hidden}] %}{{ dbt.safe_cast(t, 'array<geography>') ~ adapter.dispatch('choose','root')() }}"#,
            false,
        ),
    ] {
        let e = extract_model_dependencies(sql, &macros, &HashMap::new(), ConfigBool::Known(true));
        if accepted {
            assert_eq!(codes(&e), ["bundled_macro"]);
        } else {
            assert_eq!(
                codes(&e),
                ["unsupported_dispatch", "unsupported_macro_namespace"]
            );
        }
    }
}

#[test]
fn outer_override_and_returned_value_keep_their_own_effects() {
    let mut macros = library(&[
        r#"{% macro default__safe_cast(f,t) %}{{ ref('visible') }}{% endmacro %}"#,
        r#"{% macro default__cast(f,t) %}{{ ref('other') }}{% endmacro %}"#,
    ])
    .with_resolution(&root_macro_resolution(), false);
    macros.package_namespaces_complete = true;
    let e = extract_dependencies(
        r#"{{ dbt.safe_cast(type='string',field='x') }}"#,
        &macros,
        &HashMap::new(),
    );
    assert_eq!(ref_names(&e), ["visible"]);
    assert!(e.reasons.is_empty());
    let mut macros = library(&[
        r#"{% macro default__type_string() %}{{ return({'lower': hidden}) }}{% endmacro %}"#,
        r#"{% macro hidden() %}{{ ref('hidden') }}{% endmacro %}"#,
    ])
    .with_resolution(&root_macro_resolution(), false);
    macros.package_namespaces_complete = true;
    let e = extract_dependencies(
        r#"{{ dbt.safe_cast('x',dbt.type_string()) }}"#,
        &macros,
        &HashMap::new(),
    );
    assert_eq!(codes(&e), ["unsupported_macro_namespace"]);
}

#[test]
fn repeated_receiver_walks_exhaust_the_model_work_budget() {
    let mut macros = library(&[r#"{% macro hidden() %}{{ ref('hidden') }}{% endmacro %}"#])
        .with_resolution(&root_macro_resolution(), false);
    macros.package_namespaces_complete = true;
    // Even a rejected receiver can require walking the entire list.
    for (extra, expected) in [
        ("", "bundled_macro"),
        (
            r#"{% do fields.append({'strip': hidden}) %}"#,
            "unsupported_macro_namespace",
        ),
    ] {
        let sql = format!(
            r#"{{{{ ref('before') }}}}
{{% set fields = range(1000) | list %}}{extra}
{{% for i in range(1100) %}}
{{{{ dbt.safe_cast(fields, 'array<string>') }}}}
{{% endfor %}}
{{{{ ref('after') }}}}"#
        );
        let e = extract_model_dependencies(&sql, &macros, &HashMap::new(), ConfigBool::Known(true));
        assert_eq!(ref_names(&e), ["before"]);
        assert!(codes(&e).contains(&expected), "{:?}", e.reasons);
        assert!(
            e.reasons.iter().any(|reason| matches!(reason,
                DependencyReason::AnalysisLimitReached { limit: AnalysisLimit::WorkBudget, at }
                    if at.line == Some(4)
            )),
            "{:?}",
            e.reasons
        );
    }
}

#[test]
fn receiver_item_limit_alone_does_not_stop_the_model() {
    let mut macros = library(&[]).with_resolution(&root_macro_resolution(), false);
    macros.package_namespaces_complete = true;
    // The list itself takes one visit in addition to its 10,000 items.
    let sql = r#"{% set fields = range(10000) | list %}
        {{ dbt.safe_cast(fields, 'array<string>') }}
        {{ ref('after') }}"#;
    let e = extract_model_dependencies(sql, &macros, &HashMap::new(), ConfigBool::Known(true));
    assert_eq!(ref_names(&e), ["after"]);
    assert_eq!(codes(&e), ["unsupported_macro_namespace"]);
}
