//! The `enabled` config of models, merged from `dbt_project.yml`, YAML and
//! SQL as dbt Fusion does.

use super::*;
use crate::graph::dependency::DependencyReason;
use crate::parser::discovery::discover_files;
use crate::parser::project::DbtProject;

/// Write a project named `p` with `project` appended to its
/// `dbt_project.yml`, and build it as the CLI does.
fn build_project(project: &str, files: &[(&str, &str)]) -> (tempfile::TempDir, GraphBuild) {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(
        tmp.path().join("dbt_project.yml"),
        format!("name: p\n{project}"),
    )
    .unwrap();
    for (path, content) in files {
        let path = tmp.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    let project = DbtProject::load(tmp.path()).unwrap();
    let discovered = discover_files(&project.resolve_paths(tmp.path())).unwrap();
    let build = build_project_graph_report(tmp.path(), &project, &discovered).unwrap();
    (tmp, build)
}

fn ids(build: &GraphBuild) -> Vec<&str> {
    let mut ids: Vec<&str> = build
        .graph()
        .node_weights()
        .filter(|node| node.node_type != NodeType::Phantom)
        .map(|node| node.unique_id.as_str())
        .collect();
    ids.sort();
    ids
}

fn node<'a>(build: &'a GraphBuild, unique_id: &str) -> &'a NodeData {
    build
        .graph()
        .node_weights()
        .find(|node| node.unique_id == unique_id)
        .unwrap_or_else(|| panic!("missing node {unique_id}"))
}

const A: (&str, &str) = ("models/a.sql", "select 1 as id");

fn b(sql: &str) -> String {
    format!("{sql} select * from {{{{ ref('a') }}}}")
}

#[test]
fn a_model_disabled_in_sql_is_left_out_with_its_edges() {
    let b = b("{{ config(enabled=false) }}");
    let (_tmp, build) = build_project("", &[A, ("models/b.sql", &b)]);
    assert_eq!(ids(&build), ["model.a"]);
    assert_eq!(build.graph().edge_count(), 0);
    assert_eq!(
        build
            .disabled_files()
            .get("models/b.sql")
            .map(String::as_str),
        Some("model.b")
    );
}

#[test]
fn project_configs_apply_by_directory_and_a_deeper_level_wins() {
    let project = "models:\n  p:\n    +enabled: false\n    marts:\n      +enabled: true\n      off:\n        enabled: false\n";
    let (_tmp, build) = build_project(
        project,
        &[
            A,
            ("models/marts/b.sql", "select 2"),
            ("models/marts/off/c.sql", "select 3"),
            (
                "models/marts/off/d.sql",
                "{{ config(enabled=true) }} select 4",
            ),
        ],
    );
    assert_eq!(ids(&build), ["model.b", "model.d"]);
}

#[test]
fn project_configs_are_rendered_without_the_project_vars() {
    // dbt renders `dbt_project.yml` before its own `vars:` are known.
    let project =
        "vars:\n  x: true\nmodels:\n  p:\n    b:\n      +enabled: \"{{ var('x', false) }}\"\n";
    let (_tmp, build) = build_project(project, &[A, ("models/b.sql", "select 2")]);
    assert_eq!(ids(&build), ["model.a"]);
}

#[test]
fn yaml_config_applies_and_sql_config_overrides_it() {
    let yaml = |value: &str| {
        format!("version: 2\nmodels:\n  - name: b\n    config:\n      enabled: {value}\n")
    };
    for (value, sql, expected) in [
        ("false", "select 2", vec!["model.a"]),
        (r#""false""#, "select 2", vec!["model.a"]),
        (r#""x{{ true }}""#, "select 2", vec!["model.a"]),
        (r#""{{ var('x', false) }}""#, "select 2", vec!["model.a"]),
        (
            "false",
            "{{ config(enabled=true) }} select 2",
            vec!["model.a", "model.b"],
        ),
        // A call without `enabled` takes the value from before rendering.
        (
            "false",
            "{{ config(enabled=true) }}{{ config(tags=['t']) }}",
            vec!["model.a"],
        ),
        (r#""TRUE""#, "select 2", vec!["model.a", "model.b"]),
    ] {
        let yaml = yaml(value);
        let (_tmp, build) = build_project(
            "vars:\n  y: 1\n",
            &[A, ("models/b.sql", sql), ("models/schema.yml", &yaml)],
        );
        assert_eq!(ids(&build), expected, "{value} {sql}");
    }
}

#[test]
fn yaml_config_reads_the_project_vars() {
    let (_tmp, build) = build_project(
        "vars:\n  x: true\n",
        &[
            A,
            ("models/b.sql", "select 2"),
            (
                "models/schema.yml",
                "version: 2\nmodels:\n  - name: b\n    config:\n      enabled: \"{{ var('x', false) }}\"\n",
            ),
        ],
    );
    assert_eq!(ids(&build), ["model.a", "model.b"]);
}

#[test]
fn an_unknown_config_keeps_the_node_and_says_why() {
    let (_tmp, build) = build_project(
        "",
        &[
            A,
            (
                "models/b.sql",
                &b("{{ config(enabled=target.name == 'prod') }}"),
            ),
            ("models/c.sql", &b("{{ config(enabled=var('flag')) }}")),
        ],
    );
    assert_eq!(ids(&build), ["model.a", "model.b", "model.c"]);
    for (unique_id, code) in [
        ("model.b", "runtime_value_unknown"),
        ("model.c", "unresolved_var"),
    ] {
        let Some(Enablement::Unknown { reasons }) = &node(&build, unique_id).enablement else {
            panic!("{unique_id} is not unknown");
        };
        assert_eq!(
            reasons
                .iter()
                .map(|reason| reason.code())
                .collect::<Vec<_>>(),
            [code]
        );
        assert_eq!(
            reasons[0].at().unwrap().path,
            format!("models/{}.sql", &unique_id[6..])
        );
    }
    // Its dependencies are kept.
    assert_eq!(build.graph().edge_count(), 2);
    assert_eq!(node(&build, "model.a").enablement, None);
}

#[test]
fn a_ref_to_a_disabled_model_is_a_phantom_with_its_reason() {
    let (_tmp, build) = build_project(
        "",
        &[
            A,
            ("models/b.sql", &b("{{ config(enabled=false) }}")),
            ("models/c.sql", "select * from {{ ref('b') }}"),
            ("models/d.sql", "select * from {{ ref('b') }}"),
        ],
    );
    for consumer in ["model.c", "model.d"] {
        let reasons = node(&build, consumer).dependency_analysis.unresolved();
        assert!(
            matches!(
                reasons,
                [DependencyReason::DisabledRef { name, target, .. }]
                    if name == "b" && target == "model.b"
            ),
            "{consumer}: {reasons:?}"
        );
    }
    assert_eq!(node(&build, "model.b").node_type, NodeType::Phantom);
}

#[test]
fn a_disabled_latest_version_is_not_replaced_by_an_earlier_one() {
    let yaml = "version: 2\nmodels:\n  - name: b\n    latest_version: 2\n    versions:\n      - v: 1\n      - v: 2\n        config:\n          enabled: false\n";
    let (_tmp, build) = build_project(
        "",
        &[
            A,
            ("models/b_v1.sql", "select * from {{ ref('a') }}"),
            ("models/b_v2.sql", "select * from {{ ref('a') }}"),
            ("models/schema.yml", yaml),
            ("models/c.sql", "select * from {{ ref('b') }}"),
            ("models/d.sql", "select * from {{ ref('b', v=1) }}"),
        ],
    );
    assert_eq!(ids(&build), ["model.a", "model.b.v1", "model.c", "model.d"]);
    assert!(matches!(
        node(&build, "model.c").dependency_analysis.unresolved(),
        [DependencyReason::DisabledRef { target, .. }] if target == "model.b.v2"
    ));
    assert!(
        node(&build, "model.d")
            .dependency_analysis
            .unresolved()
            .is_empty()
    );
}

#[test]
fn tests_of_or_on_a_disabled_model_are_left_out() {
    let yaml = "version: 2\nmodels:\n  - name: a\n    columns:\n      - name: id\n        data_tests:\n          - not_null\n          - relationships:\n              arguments:\n                to: ref('b')\n                field: id\n  - name: b\n    columns:\n      - name: id\n        data_tests: [not_null]\n";
    let (_tmp, build) = build_project(
        "",
        &[
            A,
            ("models/b.sql", &b("{{ config(enabled=false) }}")),
            ("models/schema.yml", yaml),
            ("tests/check_b.sql", "select * from {{ ref('b') }}"),
            ("tests/check_a.sql", "select * from {{ ref('a') }}"),
        ],
    );
    assert_eq!(
        ids(&build),
        ["model.a", "test.check_a", "test.not_null.a.id"]
    );
}

#[test]
fn an_unknown_model_keeps_its_tests() {
    let (_tmp, build) = build_project(
        "",
        &[
            A,
            ("models/b.sql", &b("{{ config(enabled=var('flag')) }}")),
            ("tests/check_b.sql", "select * from {{ ref('b') }}"),
        ],
    );
    assert_eq!(ids(&build), ["model.a", "model.b", "test.check_b"]);
}

#[test]
fn an_analysis_config_is_not_evaluated_yet() {
    let (_tmp, build) = build_project(
        "",
        &[
            A,
            ("analyses/report.sql", &b("{{ config(enabled=false) }}")),
        ],
    );
    assert_eq!(ids(&build), ["analysis.report", "model.a"]);
}

#[test]
fn a_disabled_model_does_not_hide_an_enabled_one_of_the_same_name() {
    for sql in [
        "select * from {{ ref('a') }}",
        &b("{{ config(enabled=var('use_new')) }}"),
    ] {
        let (_tmp, build) = build_project(
            "",
            &[
                A,
                (
                    "models/old/b.sql",
                    "{{ config(enabled=false) }} select 0 as id",
                ),
                ("models/new/b.sql", sql),
            ],
        );
        assert_eq!(ids(&build), ["model.a", "model.b"], "{sql}");
        assert_eq!(build.graph().edge_count(), 1, "{sql}");
        assert_eq!(
            build
                .disabled_files()
                .get("models/old/b.sql")
                .map(String::as_str),
            Some("model.b")
        );
    }
}

#[test]
fn a_test_that_may_reference_a_disabled_model_is_kept() {
    let yaml = r#"version: 2
models:
  - name: a
    columns:
      - name: id
        data_tests:
          - relationships:
              arguments:
                to: "{{ ref('b') if target.name == 'prod' else ref('a') }}"
                field: id
"#;
    let (_tmp, build) = build_project(
        "",
        &[
            A,
            ("models/b.sql", &b("{{ config(enabled=false) }}")),
            ("models/schema.yml", yaml),
            (
                "tests/check.sql",
                r#"{% if target.name == 'prod' %}
select * from {{ ref('b') }} union all select * from {{ ref('b') }}
{% else %}
select * from {{ ref('a') }}
{% endif %}"#,
            ),
        ],
    );
    assert_eq!(
        ids(&build),
        ["model.a", "test.check", "test.relationships.a.id"]
    );
    for test in ["test.check", "test.relationships.a.id"] {
        let reasons = node(&build, test).dependency_analysis.unresolved();
        assert!(
            reasons
                .iter()
                .any(|reason| matches!(reason, DependencyReason::DisabledRef { .. })),
            "{test}: {reasons:?}"
        );
    }
}
