use super::*;
use crate::parser::discovery::discover_files;
use crate::parser::project::DbtProject;
use serde_json::json;

/// Write a project named `p`, discover it as the CLI does, and build it.
fn build_project(files: &[(&str, &str)]) -> (tempfile::TempDir, LineageGraph) {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("dbt_project.yml"), "name: p\n").unwrap();
    for (path, content) in files {
        let path = tmp.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    // The CLI canonicalises the project directory, as discovery does with
    // the paths it finds.
    let project_dir = tmp.path().canonicalize().unwrap();
    let project = DbtProject::load(&project_dir).unwrap();
    let discovered = discover_files(&project.resolve_paths(&project_dir)).unwrap();
    let graph = build_graph(&project_dir, &project.name, &discovered, &project.vars).unwrap();
    (tmp, graph)
}

fn node<'a>(graph: &'a LineageGraph, unique_id: &str) -> &'a NodeData {
    graph
        .node_indices()
        .map(|idx| &graph[idx])
        .find(|node| node.unique_id == unique_id)
        .unwrap_or_else(|| panic!("missing node {unique_id}"))
}

/// The node's dependency analysis as it is serialised.
fn analysis(graph: &LineageGraph, unique_id: &str) -> serde_json::Value {
    serde_json::to_value(&node(graph, unique_id).dependency_analysis).unwrap()
}

/// The reasons of a generic test node other than the one every such node
/// has for its unanalysed body.
fn argument_reasons(graph: &LineageGraph, unique_id: &str) -> serde_json::Value {
    let analysis = analysis(graph, unique_id);
    assert_eq!(analysis["status"], "partial", "{unique_id}: {analysis}");
    let reasons = analysis["unresolved"].as_array().unwrap();
    assert_eq!(
        reasons
            .iter()
            .filter(|reason| reason["type"] == "generic_test_body_not_analyzed")
            .count(),
        1,
        "{unique_id}: {analysis}"
    );
    reasons
        .iter()
        .filter(|reason| reason["type"] != "generic_test_body_not_analyzed")
        .cloned()
        .collect()
}

fn complete() -> serde_json::Value {
    json!({"status": "complete", "unresolved": []})
}

fn has_edge(graph: &LineageGraph, from: &str, to: &str) -> bool {
    let find = |id: &str| {
        graph
            .node_indices()
            .find(|&idx| graph[idx].unique_id == id)
            .unwrap_or_else(|| panic!("missing node {id}"))
    };
    graph.contains_edge(find(from), find(to))
}

#[test]
fn resolved_dependencies_are_complete() {
    let (_tmp, graph) = build_project(&[
        ("models/a.sql", "select 1"),
        (
            "models/b.sql",
            r#"select * from {{ ref('a') }} join {{ ref('p', 'a') }}"#,
        ),
        ("seeds/s.csv", "id\n1\n"),
        (
            "models/sources.yml",
            r#"
version: 2
sources:
  - name: raw
    tables:
      - name: t
"#,
        ),
        ("models/c.sql", r#"select * from {{ source('raw', 't') }}"#),
    ]);
    for unique_id in ["model.a", "model.b", "model.c", "seed.s", "source.raw.t"] {
        assert_eq!(analysis(&graph, unique_id), complete(), "{unique_id}");
    }
}

#[test]
fn extraction_reasons_are_located_in_the_node() {
    let (_tmp, graph) = build_project(&[
        ("models/stg_kind_x.sql", "select 1"),
        (
            "models/b.sql",
            r#"select 1
{{ ref('stg_kind_' ~ var('kind')) }}
"#,
        ),
    ]);
    assert_eq!(
        analysis(&graph, "model.b"),
        json!({
            "status": "partial",
            "unresolved": [{
                "type": "unresolved_var",
                "name": "kind",
                "at": {
                    "unique_id": "model.b",
                    "path": "models/b.sql",
                    "line": 2,
                    "expr": "var('kind')"
                }
            }]
        })
    );
    // A name computed from an unknown value is not a phantom.
    assert!(
        graph
            .node_indices()
            .all(|idx| graph[idx].node_type != NodeType::Phantom)
    );
}

#[test]
fn every_node_referencing_a_missing_target_has_a_reason() {
    let (_tmp, graph) = build_project(&[
        ("models/a.sql", r#"select * from {{ ref('missing') }}"#),
        (
            "models/b.sql",
            r#"select 1
union all select * from {{ ref('missing') }}
union all select * from {{ source('raw', 'missing') }}"#,
        ),
    ]);
    assert_eq!(
        analysis(&graph, "model.a")["unresolved"],
        json!([{
            "type": "unresolved_ref",
            "name": "missing",
            "package": null,
            "version": null,
            "at": {
                "unique_id": "model.a",
                "path": "models/a.sql",
                "line": 1,
                "expr": "ref('missing')"
            }
        }])
    );
    assert_eq!(
        analysis(&graph, "model.b")["unresolved"],
        json!([
            {
                "type": "unresolved_ref",
                "name": "missing",
                "package": null,
                "version": null,
                "at": {
                    "unique_id": "model.b",
                    "path": "models/b.sql",
                    "line": 2,
                    "expr": "ref('missing')"
                }
            },
            {
                "type": "unresolved_source",
                "source": "raw",
                "table": "missing",
                "at": {
                    "unique_id": "model.b",
                    "path": "models/b.sql",
                    "line": 3,
                    "expr": "source('raw', 'missing')"
                }
            }
        ])
    );
    let phantom = json!({
        "status": "partial",
        "unresolved": [{"type": "not_assessed", "scope": "phantom_dependencies"}]
    });
    assert_eq!(analysis(&graph, "model.missing"), phantom);
    assert_eq!(analysis(&graph, "source.raw.missing"), phantom);
    // The edges to the phantoms are kept.
    assert!(has_edge(&graph, "model.missing", "model.a"));
    assert!(has_edge(&graph, "model.missing", "model.b"));
}

#[test]
fn ref_naming_another_package_does_not_link_to_a_root_model() {
    let (_tmp, graph) = build_project(&[
        ("models/a.sql", "select 1"),
        (
            "models/b.sql",
            r#"select * from {{ ref('other_package', 'a') }}"#,
        ),
    ]);
    assert!(!has_edge(&graph, "model.a", "model.b"));
    assert_eq!(
        analysis(&graph, "model.b")["unresolved"],
        json!([{
            "type": "unsupported_ref_package",
            "package": "other_package",
            "name": "a",
            "at": {
                "unique_id": "model.b",
                "path": "models/b.sql",
                "line": 1,
                "expr": "ref('other_package', 'a')"
            }
        }])
    );
}

#[test]
fn ref_matching_several_resources_is_ambiguous() {
    let (_tmp, graph) = build_project(&[
        ("models/a.sql", "select 1"),
        ("seeds/a.csv", "id\n1\n"),
        ("models/b.sql", r#"select * from {{ ref('a') }}"#),
    ]);
    // The edge follows the same preference as before: the model.
    assert!(has_edge(&graph, "model.a", "model.b"));
    let unresolved = &analysis(&graph, "model.b")["unresolved"];
    assert_eq!(unresolved[0]["type"], "ambiguous_ref");
    assert_eq!(unresolved[0]["candidates"], json!(["model.a", "seed.a"]));
}

#[test]
fn exposure_dependencies_are_resolved_or_reported() {
    let (_tmp, graph) = build_project(&[
        ("models/a.sql", "select 1"),
        (
            "models/exposures.yml",
            r#"
version: 2
sources:
  - name: raw
    tables:
      - name: t
exposures:
  - name: dashboard
    type: dashboard
    owner:
      name: someone
    depends_on:
      - ref('a')
      - source('raw', 't')
      - ref('missing')
      - metric('revenue')
      - ref('a') | upper
      - orders
"#,
        ),
    ]);
    // `ref('a') | upper` is evaluated like the others, as dbt does.
    assert!(has_edge(&graph, "model.a", "exposure.dashboard"));
    assert!(has_edge(&graph, "source.raw.t", "exposure.dashboard"));
    let exposure = node(&graph, "exposure.dashboard");
    assert_eq!(
        exposure.file_path.as_deref(),
        Some(std::path::Path::new("models/exposures.yml"))
    );
    let at = |expr: &str| {
        json!({
            "unique_id": "exposure.dashboard",
            "path": "models/exposures.yml",
            "line": null,
            "expr": expr
        })
    };
    assert_eq!(
        analysis(&graph, "exposure.dashboard")["unresolved"],
        json!([
            {
                "type": "unresolved_call",
                "callee": "metric",
                "at": at("metric('revenue')")
            },
            {
                "type": "unsupported_dependency_expression",
                "function": null,
                "at": at("orders")
            },
            {
                "type": "dependency_target_missing",
                "name": "missing",
                "at": at("ref('missing')")
            }
        ])
    );
}

#[test]
fn generic_test_arguments_are_dependencies_as_dbt_evaluates_them() {
    let (_tmp, graph) = build_project(&[
        ("models/a.sql", "select 1 as id"),
        ("models/b.sql", "select 1 as a_id"),
        (
            "models/schema.yml",
            r#"
version: 2
models:
  - name: b
    columns:
      - name: a_id
        tests:
          - relationships:
              arguments:
                to: ref ('a')
                field: id
          - accepted_values:
              arguments:
                values: ["ref(", "see ref('a')", "x"]
      - name: id
        tests:
          - accepted_values:
              arguments:
                values: ["ref('a')"]
          - relationships:
              arguments:
                to: ref(var('target_model'))
                field: id
          - dbt_utils.equality:
              arguments:
                compare_model: ref(var('compare', 'a'))
                fallback: var('x', ref('a'))
          - custom_check:
              name: "ref('not_an_argument')"
              description: "ref('not_an_argument')"
              arguments:
                options:
                  name: "ref('a')"
                  description: "ref('a')"
                relation: "{{ choose_relation() }}"
                skipped: "{% if false %}{{ ref('never') }}{% endif %}"
          - dbt_utils.expression_is_true:
              arguments:
                expression: "{{ ref('a') }} {{ ref(var('other')) }}"
          - unique:
              config:
                where: "{{ ref('a') }} {# ref(var('x')) #} 'ref(x)'"
"#,
        ),
    ]);
    // A string that is a single call is evaluated, wherever it is in the
    // arguments, as dbt does; whitespace before the parenthesis included.
    for unique_id in ["test.relationships.b.a_id", "test.accepted_values.b.id"] {
        assert!(has_edge(&graph, "model.b", unique_id), "{unique_id}");
        assert!(has_edge(&graph, "model.a", unique_id), "{unique_id}");
        assert_eq!(
            argument_reasons(&graph, unique_id),
            json!([]),
            "{unique_id}"
        );
    }
    // Other strings are data, even when they mention `ref(`.
    let data = "test.accepted_values.b.a_id";
    assert!(!has_edge(&graph, "model.a", data));
    assert_eq!(argument_reasons(&graph, data), json!([]));
    // Expressions are interpreted as in SQL: vars resolve from the project
    // or their defaults, and arguments of other functions are evaluated.
    assert_eq!(
        argument_reasons(&graph, "test.relationships.b.id"),
        json!([{
            "type": "unresolved_var",
            "name": "target_model",
            "at": {
                "unique_id": "test.relationships.b.id",
                "path": "models/schema.yml",
                "line": null,
                "expr": "var('target_model')"
            }
        }])
    );
    assert!(has_edge(&graph, "model.a", "test.dbt_utils.equality.b.id"));
    assert_eq!(
        argument_reasons(&graph, "test.dbt_utils.equality.b.id"),
        json!([])
    );
    // A macro that is not defined may hide a dependency; a branch known to
    // be false is not followed.
    // The test's name and description are not arguments; keys with these
    // names inside the arguments are.
    let custom = "test.custom_check.b.id";
    assert!(has_edge(&graph, "model.a", custom));
    assert!(
        graph
            .node_indices()
            .all(|idx| graph[idx].unique_id != "model.not_an_argument")
    );
    assert_eq!(
        argument_reasons(&graph, custom)[0]["type"],
        "unresolved_call"
    );
    assert!(
        graph
            .node_indices()
            .all(|idx| graph[idx].unique_id != "model.never")
    );
    // A template is interpreted too; calls in comments and string literals
    // are not calls.
    let template = "test.dbt_utils.expression_is_true.b.id";
    assert!(has_edge(&graph, "model.a", template));
    assert_eq!(
        argument_reasons(&graph, template)[0]["type"],
        "unresolved_var"
    );
    assert!(has_edge(&graph, "model.a", "test.unique.b.id"));
    assert_eq!(argument_reasons(&graph, "test.unique.b.id"), json!([]));
}

/// A generic test is not complete while its body is not analysed: the body
/// may hold dependencies that no argument names. This holds for built-in
/// names too, which a project can override.
#[test]
fn generic_test_body_is_reported_as_not_analysed() {
    let (_tmp, graph) = build_project(&[
        ("models/a.sql", "select 1 as id"),
        ("models/thresholds.sql", "select 1 as limit_value"),
        (
            "macros/check_threshold.sql",
            "{% test check_threshold(model) %}select * from {{ model }} cross join {{ ref('thresholds') }}{% endtest %}",
        ),
        (
            "models/schema.yml",
            r#"
version: 2
models:
  - name: a
    tests:
      - check_threshold
    columns:
      - name: id
        tests:
          - not_null
          - relationships:
              arguments:
                to: ref('thresholds')
                field: limit_value
"#,
        ),
    ]);
    let at = |unique_id: &str| {
        json!({
            "unique_id": unique_id,
            "path": "models/schema.yml",
            "line": null,
            "expr": null
        })
    };
    for (unique_id, test_name) in [
        ("test.check_threshold.a", "check_threshold"),
        ("test.not_null.a.id", "not_null"),
        ("test.relationships.a.id", "relationships"),
    ] {
        assert_eq!(
            analysis(&graph, unique_id),
            json!({
                "status": "partial",
                "unresolved": [{
                    "type": "generic_test_body_not_analyzed",
                    "test_name": test_name,
                    "at": at(unique_id)
                }]
            }),
            "{unique_id}"
        );
    }
    // The dependencies of the arguments are still known.
    assert!(has_edge(
        &graph,
        "model.thresholds",
        "test.relationships.a.id"
    ));
}

#[test]
fn yaml_snapshot_relation_is_interpreted_as_dbt_does() {
    let (_tmp, graph) = build_project(&[
        ("models/orders.sql", "select 1"),
        (
            "snapshots/snapshots.yml",
            r#"
version: 2
snapshots:
  - name: from_ref
    relation: ref('orders')
  - name: physical
    relation: "{{ target.schema }}.orders"
  - name: from_macro
    relation: "{{ pick_relation() }}"
"#,
        ),
    ]);
    assert!(has_edge(&graph, "model.orders", "snapshot.from_ref"));
    assert_eq!(analysis(&graph, "snapshot.from_ref"), complete());
    // A relation named in SQL has no dbt dependency.
    assert_eq!(analysis(&graph, "snapshot.physical"), complete());
    assert_eq!(
        analysis(&graph, "snapshot.from_macro")["unresolved"][0]["type"],
        "unresolved_call"
    );
}

#[test]
fn semantic_nodes_are_not_assessed() {
    let (_tmp, graph) = build_project(&[
        ("models/orders.sql", "select 1 as id"),
        (
            "models/semantic.yml",
            r#"
version: 2
semantic_models:
  - name: orders_sm
    model: ref('orders')
    entities:
      - name: order
        type: primary
        expr: id
"#,
        ),
    ]);
    assert_eq!(
        analysis(&graph, "semantic_model.orders_sm"),
        json!({
            "status": "partial",
            "unresolved": [{"type": "not_assessed", "scope": "semantic_dependencies"}]
        })
    );
}

#[test]
fn reason_paths_are_relative_when_the_directory_is_not_canonical() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("dbt_project.yml"), "name: p\n").unwrap();
    fs::create_dir_all(tmp.path().join("models")).unwrap();
    fs::write(
        tmp.path().join("models/a.sql"),
        r#"select * from {{ ref('missing') }}"#,
    )
    .unwrap();
    let project = DbtProject::load(tmp.path()).unwrap();
    let discovered = discover_files(&project.resolve_paths(tmp.path())).unwrap();
    let graph = build_graph(tmp.path(), &project.name, &discovered, &project.vars).unwrap();
    assert_eq!(
        analysis(&graph, "model.a")["unresolved"][0]["at"]["path"],
        "models/a.sql"
    );
}

#[cfg(unix)]
#[test]
fn installed_macros_resolve_by_owner_and_keep_the_consumer_context() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let write = |path: &str, content: &str| {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    };
    write(
        "dbt_project.yml",
        "name: root\npackages-install-path: vendor\n",
    );
    write(
        "packages.yml",
        "packages:\n  - local: ../package_a\n  - local: .\n",
    );
    write(
        "../package_a/dbt_project.yml",
        "name: alpha\nmacro-paths: [custom]\n",
    );
    write(
        "../package_a/packages.yml",
        "packages:\n  - local: ../package_b\n",
    );
    write(
        "../package_a/custom/read.sql",
        r#"
{% macro read() %}{{ beta.read() }}{% endmacro %}
{% macro opaque() %}{{ hidden() }}{% endmacro %}
{% macro target() %}{{ ref('beta', 'input') }}{% endmacro %}
"#,
    );
    write("../package_b/dbt_project.yml", "name: beta\n");
    write(
        "../package_b/macros/read.sql",
        r#"
{% macro read() %}{{ ref('input') }} {{ source('raw', 'events') }}{% endmacro %}
"#,
    );
    write("vendor/unlisted/dbt_project.yml", "name: unlisted\n");
    write(
        "vendor/unlisted/macros/read.sql",
        r#"{% macro read() %}{{ ref('input') }}{% endmacro %}"#,
    );
    write(
        "macros/read.sql",
        r#"
{% macro read() %}{{ ref('wrong') }}{% endmacro %}
{% macro hidden() %}{{ ref('wrong') }}{% endmacro %}
"#,
    );
    write("models/input.sql", r#"select 1"#);
    write("models/wrong.sql", r#"select 2"#);
    write(
        "models/sources.yml",
        "version: 2\nsources:\n  - name: raw\n    tables: [{name: events}]\n",
    );
    write("models/consumer.sql", r#"{{ alpha.read() }}"#);
    write(
        "models/partial.sql",
        r#"{{ alpha.opaque() }} {{ alpha.target() }} {{ unlisted.read() }}"#,
    );
    write("models/missing.sql", r#"{{ beta.read() }}"#);
    symlink("..", root.join("vendor/ignored")).unwrap();
    symlink("../../package_a", root.join("vendor/different_folder")).unwrap();
    symlink("../../package_a", root.join("vendor/alias")).unwrap();
    symlink("../../package_b", root.join("vendor/beta")).unwrap();

    let build = || {
        let project = DbtProject::load(&root).unwrap();
        let discovered = discover_files(&project.resolve_paths(&root)).unwrap();
        build_graph_report_with_macro_resolution(
            &root,
            &discovered,
            &project.vars,
            &project.macro_resolution(&root),
        )
        .unwrap()
    };
    let report = build();
    let graph = report.graph();
    assert!(has_edge(graph, "model.input", "model.consumer"));
    assert!(has_edge(graph, "source.raw.events", "model.consumer"));
    assert!(!has_edge(graph, "model.wrong", "model.consumer"));
    assert_eq!(analysis(graph, "model.consumer"), complete());
    // Unqualified calls inside a package macro are looked up from the
    // rendered node, so alpha.opaque() reaches the root project's hidden().
    assert!(has_edge(graph, "model.wrong", "model.partial"));
    assert!(!has_edge(graph, "model.input", "model.partial"));
    let partial = analysis(graph, "model.partial");
    let types: std::collections::BTreeSet<_> = partial["unresolved"]
        .as_array()
        .unwrap()
        .iter()
        .map(|reason| reason["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        ["unsupported_macro_namespace", "unsupported_ref_package"].into()
    );

    write(
        "../package_b/macros/read.sql",
        r#"{% macro read() %}{{ ref('wrong') }}{% endmacro %}"#,
    );
    assert!(has_edge(build().graph(), "model.wrong", "model.consumer"));

    fs::remove_file(root.join("vendor/beta")).unwrap();
    let report = build();
    assert_eq!(
        report.project_gaps(),
        &[ProjectGap::PackageNotInstalled {
            package: "beta".into()
        }]
    );
    let diagnostics = crate::render::dependency_diagnostics::DependencyDiagnostics::collect(
        report.graph(),
        report.project_gaps(),
        &[],
        None,
    );
    assert_eq!(
        diagnostics
            .default_diagnostics()
            .iter()
            .filter(|diagnostic| {
                diagnostic
                    .to_text()
                    .contains("declared package 'beta' is not installed")
            })
            .count(),
        1
    );
    for id in ["model.consumer", "model.missing"] {
        let diagnosis = analysis(report.graph(), id);
        assert_eq!(diagnosis["unresolved"][0]["type"], "package_not_installed");
    }

    symlink("../../gone", root.join("vendor/beta")).unwrap();
    let report = build();
    assert!(report.project_gaps().is_empty());
    assert_eq!(
        analysis(report.graph(), "model.missing")["unresolved"][0]["cause"],
        "incomplete_inventory"
    );
}

/// Package macro files using syntax dbt Fusion accepts and minijinja does
/// not (a no-break space in a tag, a materialization block, a `do` with a
/// conditional expression) are parsed, so they are not project gaps and
/// leave the other macros of their package available.
#[test]
fn package_macros_with_dbt_specific_syntax_are_parsed() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("dbt_project.yml"), r#"name: root"#).unwrap();
    fs::write(
        root.join("packages.yml"),
        "packages:\n  - package: example/example_pkg\n",
    )
    .unwrap();
    let package = root.join("dbt_packages/example_pkg");
    fs::create_dir_all(package.join("macros")).unwrap();
    fs::write(package.join("dbt_project.yml"), r#"name: example_pkg"#).unwrap();
    for (file, source) in [
        (
            "relation.sql",
            r#"{% macro relation_of(name) %}{{ ref(name) }}{% endmacro %}"#.to_string(),
        ),
        (
            "nbsp_in_tag.sql",
            r#"{% macro uses_nbsp(relation) %}select * from {{<NBSP>relation }}{% endmacro %}"#
                .replace("<NBSP>", "\u{a0}"),
        ),
        (
            "materialization.sql",
            r#"{% materialization custom_mat, default %}
  {% call statement("main") %}{{ sql }}{% endcall %}
  {{ return({'relations': []}) }}
{% endmaterialization %}"#
                .to_string(),
        ),
        (
            "do_if.sql",
            r#"{% macro log_if_empty(items) %}
  {% do log('empty', info = true) if items == [] %}
{% endmacro %}"#
                .to_string(),
        ),
    ] {
        fs::write(package.join("macros").join(file), source).unwrap();
    }
    fs::create_dir(root.join("models")).unwrap();
    fs::write(root.join("models/upstream.sql"), r#"select 1"#).unwrap();
    fs::write(
        root.join("models/via_package.sql"),
        r#"select * from {{ example_pkg.relation_of('upstream') }}"#,
    )
    .unwrap();
    let project = DbtProject::load(root).unwrap();
    let discovered = discover_files(&project.resolve_paths(root)).unwrap();
    let report = build_graph_report_with_macro_resolution(
        root,
        &discovered,
        &project.vars,
        &project.macro_resolution(root),
    )
    .unwrap();
    assert!(
        report.project_gaps().is_empty(),
        "{:?}",
        report.project_gaps()
    );
    let graph = report.graph();
    assert_eq!(analysis(graph, "model.via_package"), complete());
    assert!(has_edge(graph, "model.upstream", "model.via_package"));
}

#[test]
fn declared_packages_with_the_same_project_name_are_ambiguous() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("dbt_project.yml"), "name: root\n").unwrap();
    fs::write(
        root.join("package-lock.yml"),
        "packages: [{name: first}, {name: second}]\n",
    )
    .unwrap();
    for slot in ["first", "second"] {
        let package = root.join("dbt_packages").join(slot);
        fs::create_dir_all(&package).unwrap();
        fs::write(
            package.join("dbt_project.yml"),
            "name: collision\nmacro-paths: []\n",
        )
        .unwrap();
    }
    fs::create_dir(root.join("models")).unwrap();
    fs::write(
        root.join("models/consumer.sql"),
        r#"{{ collision.read() }}"#,
    )
    .unwrap();
    let project = DbtProject::load(root).unwrap();
    let discovered = discover_files(&project.resolve_paths(root)).unwrap();
    let report = build_graph_report_with_macro_resolution(
        root,
        &discovered,
        &project.vars,
        &project.macro_resolution(root),
    )
    .unwrap();
    let diagnosis = analysis(report.graph(), "model.consumer");
    assert_eq!(diagnosis["unresolved"][0]["cause"], "ambiguous_package");
}

#[test]
fn unlocked_hub_macros_require_matching_project_names() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("dbt_project.yml"), r#"name: root"#).unwrap();
    fs::write(
        root.join("packages.yml"),
        r#"packages:
  - package: dbt-labs/dbt_utils
  - package: example/mismatched
  - package: example/missing
  - git: https://example.com/opaque.git
"#,
    )
    .unwrap();
    for (slot, owner) in [
        ("dbt_utils", "dbt_utils"),
        ("mismatched", "different"),
        ("opaque", "opaque"),
    ] {
        let package = root.join("dbt_packages").join(slot);
        fs::create_dir_all(package.join("macros")).unwrap();
        fs::write(package.join("dbt_project.yml"), format!("name: {owner}")).unwrap();
        fs::write(
            package.join("macros/read.sql"),
            r#"{% macro read() %}{{ ref('input') }}{% endmacro %}"#,
        )
        .unwrap();
    }
    fs::create_dir(root.join("models")).unwrap();
    for (model, sql) in [
        ("input", r#"select 1"#),
        ("consumer", r#"{{ dbt_utils.read() }}"#),
        ("mismatch", r#"{{ mismatched.read() }}"#),
        ("wrong_owner", r#"{{ different.read() }}"#),
        ("missing", r#"{{ missing.read() }}"#),
        ("git_package", r#"{{ opaque.read() }}"#),
    ] {
        fs::write(root.join("models").join(format!("{model}.sql")), sql).unwrap();
    }
    let project = DbtProject::load(root).unwrap();
    let discovered = discover_files(&project.resolve_paths(root)).unwrap();
    let build = || {
        build_graph_report_with_macro_resolution(
            root,
            &discovered,
            &project.vars,
            &project.macro_resolution(root),
        )
        .unwrap()
    };
    let report = build();
    let graph = report.graph();
    assert_eq!(analysis(graph, "model.consumer"), complete());
    assert!(has_edge(graph, "model.input", "model.consumer"));
    for model in [
        "model.mismatch",
        "model.missing",
        "model.wrong_owner",
        "model.git_package",
    ] {
        assert!(!has_edge(graph, "model.input", model));
    }
    for model in ["model.mismatch", "model.missing"] {
        assert_eq!(
            analysis(graph, model)["unresolved"][0]["cause"],
            "incomplete_inventory"
        );
    }
    assert!(report.project_gaps().is_empty());

    fs::write(
        root.join("package-lock.yml"),
        r#"packages:
  - package: dbt-labs/dbt_utils
    name: installed_under_another_name
"#,
    )
    .unwrap();
    fs::rename(
        root.join("dbt_packages/dbt_utils"),
        root.join("dbt_packages/installed_under_another_name"),
    )
    .unwrap();
    fs::rename(
        root.join("dbt_packages/opaque"),
        root.join("dbt_packages/dbt_utils"),
    )
    .unwrap();
    fs::write(
        root.join("dbt_packages/dbt_utils/dbt_project.yml"),
        r#"name: dbt_utils"#,
    )
    .unwrap();
    let report = build();
    assert!(has_edge(report.graph(), "model.input", "model.consumer"));
    // The conflicting slot is ignored because the lock supplies the installation name.
    assert!(report.project_gaps().is_empty());
}

/// Write `files` under a temporary directory and build the project at
/// `root` with package macro resolution.
fn build_with_packages(root: &str, files: &[(&str, &str)]) -> (tempfile::TempDir, GraphBuild) {
    let tmp = tempfile::tempdir().unwrap();
    for (path, content) in files {
        let path = tmp.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    let root = tmp.path().join(root).canonicalize().unwrap();
    let project = DbtProject::load(&root).unwrap();
    let discovered = discover_files(&project.resolve_paths(&root)).unwrap();
    let report = build_graph_report_with_macro_resolution(
        &root,
        &discovered,
        &project.vars,
        &project.macro_resolution(&root),
    )
    .unwrap();
    (tmp, report)
}

#[test]
fn root_override_of_a_context_function_applies_inside_package_macros() {
    let (_tmp, report) = build_with_packages(
        ".",
        &[
            ("dbt_project.yml", r#"name: root"#),
            ("package-lock.yml", r#"packages: [{name: pkg}]"#),
            ("dbt_packages/pkg/dbt_project.yml", r#"name: pkg"#),
            (
                "dbt_packages/pkg/macros/read.sql",
                r#"{% macro read() %}{{ ref('input') }}{% endmacro %}"#,
            ),
            (
                "macros/ref.sql",
                r#"{% macro ref(name) %}{{ return(builtins.ref('other')) }}{% endmacro %}"#,
            ),
            ("models/input.sql", r#"select 1"#),
            ("models/other.sql", r#"select 2"#),
            ("models/consumer.sql", r#"{{ pkg.read() }}"#),
        ],
    );
    let graph = report.graph();
    assert!(!has_edge(graph, "model.input", "model.consumer"));
    assert!(has_edge(graph, "model.other", "model.consumer"));
    assert_eq!(analysis(graph, "model.consumer"), complete());
}

#[test]
fn package_namespace_takes_precedence_over_a_macro_of_the_same_name() {
    let (_tmp, report) = build_with_packages(
        ".",
        &[
            ("dbt_project.yml", r#"name: root"#),
            ("package-lock.yml", r#"packages: [{name: pkg}]"#),
            ("dbt_packages/pkg/dbt_project.yml", r#"name: pkg"#),
            (
                "dbt_packages/pkg/macros/read.sql",
                r#"{% macro read() %}{{ ref('input') }}{% endmacro %}"#,
            ),
            (
                "macros/pkg.sql",
                r#"{% macro pkg() %}{{ ref('other') }}{% endmacro %}"#,
            ),
            ("models/input.sql", r#"select 1"#),
            ("models/other.sql", r#"select 2"#),
            ("models/consumer.sql", r#"{{ pkg.read() }}"#),
        ],
    );
    let graph = report.graph();
    assert!(has_edge(graph, "model.input", "model.consumer"));
    assert!(!has_edge(graph, "model.other", "model.consumer"));
    assert_eq!(analysis(graph, "model.consumer"), complete());
}

#[test]
fn local_packages_installed_as_copies_are_resolved() {
    let shared = |name: &'static str| {
        [
            ("dbt_project.yml", format!("name: {name}")),
            (
                "macros/read.sql",
                r#"{% macro read() %}{{ ref('input') }}{% endmacro %}"#.to_owned(),
            ),
        ]
    };
    let mut files: Vec<(String, String)> = vec![
        ("project/dbt_project.yml".into(), r#"name: root"#.into()),
        (
            "project/packages.yml".into(),
            "packages:\n  - local: ../shared\n  - local: ../renamed\n".into(),
        ),
        // The source of this package is gone; the lockfile names its copy.
        (
            "project/package-lock.yml".into(),
            "packages:\n  - local: ../gone\n    name: orphan\n".into(),
        ),
        ("project/models/input.sql".into(), r#"select 1"#.into()),
        (
            "project/models/consumer.sql".into(),
            r#"{{ shared.read() }} {{ orphan.read() }}"#.into(),
        ),
        (
            "project/models/mismatch.sql".into(),
            r#"{{ renamed.read() }}"#.into(),
        ),
    ];
    for (dir, name) in [
        ("shared", "shared"),
        ("project/dbt_packages/shared", "shared"),
        ("project/dbt_packages/orphan", "orphan"),
        ("renamed", "renamed"),
        // A stale copy that declares another name is not used.
        ("project/dbt_packages/renamed", "other"),
    ] {
        for (path, content) in shared(name) {
            files.push((format!("{dir}/{path}"), content));
        }
    }
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, content)| (path.as_str(), content.as_str()))
        .collect();
    let (_tmp, report) = build_with_packages("project", &files);
    let graph = report.graph();
    assert!(has_edge(graph, "model.input", "model.consumer"));
    assert_eq!(analysis(graph, "model.consumer"), complete());
    assert!(!has_edge(graph, "model.input", "model.mismatch"));
    assert_eq!(
        analysis(graph, "model.mismatch")["unresolved"][0]["cause"],
        "incomplete_inventory"
    );
}

#[test]
fn package_macros_resolve_root_calls_and_ordered_dispatch() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let write = |path: &str, text: &str| {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write(
        "packages.yml",
        r#"packages: [{package: org/pkg}, {package: org/incomplete}]"#,
    );
    write("dbt_packages/pkg/dbt_project.yml", r#"name: pkg"#);
    write(
        "dbt_packages/incomplete/dbt_project.yml",
        r#"name: incomplete"#,
    );
    write(
        "dbt_packages/incomplete/macros/broken.sql",
        r#"{% macro broken( %}"#,
    );
    write("models/root_input.sql", r#"select 1"#);
    write("models/package_input.sql", r#"select 1"#);
    write("models/wrong.sql", r#"select 1"#);
    write(
        "models/sources.yml",
        r#"
version: 2
sources:
  - name: raw
    tables: [{name: events}]
"#,
    );
    write(
        "macros/read.sql",
        r#"
{% macro read() %}{{ ref('wrong') }}{% endmacro %}
{% macro fallback() %}{{ source('raw', 'events') }}{% endmacro %}
{% macro default__pick() %}{{ ref('root_input') }}{% endmacro %}
{% macro default__unstable() %}{{ ref('wrong') }}{% endmacro %}
{% macro postgres__unstable() %}{{ ref('root_input') }}{% endmacro %}
"#,
    );
    write(
        "dbt_packages/pkg/macros/read.sql",
        r#"
{% macro local() %}{{ read() }} {{ fallback() }}{% endmacro %}
{% macro read() %}{{ ref('package_input') }}{% endmacro %}
{% macro get_pick() %}{{ return(adapter.dispatch('pick', 'pkg')) }}{% endmacro %}
{% macro default__pick() %}{{ ref('package_input') }}{% endmacro %}
{% macro duckdb__pick() %}{{ ref('wrong') }}{% endmacro %}
{% macro default__ordered() %}{{ ref('package_input') }}{% endmacro %}
{% macro internal() %}{{ type_numeric() }}{% endmacro %}
"#,
    );
    write("models/local.sql", r#"{{ pkg.local() }}"#);
    write(
        "models/picked.sql",
        r#"
{{ adapter.dispatch('pick', 'pkg')() }}
{% set pick = pkg.get_pick() %}
{{ pick() }}
"#,
    );
    write(
        "models/ordered.sql",
        r#"{{ adapter.dispatch('ordered', 'pkg')() }}"#,
    );
    write(
        "models/unstable.sql",
        r#"{{ adapter.dispatch('unstable', 'pkg')() }}"#,
    );
    write(
        "models/internal.sql",
        r#"{{ pkg.internal() }} {{ adapter.dispatch('type_numeric', 'dbt')() }}"#,
    );

    for (config, picked, ordered, assumes_bundled_absence) in [
        (
            "",
            Some("model.root_input"),
            Some("model.package_input"),
            false,
        ),
        (
            r#"
dispatch:
  - macro_namespace: unrelated
    search_order: []
"#,
            Some("model.root_input"),
            Some("model.package_input"),
            false,
        ),
        (
            r#"
dispatch:
  - macro_namespace: pkg
    search_order: [pkg, root_project]
"#,
            None,
            Some("model.package_input"),
            false,
        ),
        (
            r#"
dispatch:
  - macro_namespace: pkg
    search_order: []
"#,
            None,
            None,
            false,
        ),
        (
            r#"
dispatch:
  - macro_namespace: pkg
    search_order: [incomplete, root_project, pkg]
"#,
            None,
            None,
            false,
        ),
        (
            r#"
dispatch:
  - macro_namespace: pkg
    search_order: [dbt, root_project, pkg]
"#,
            // The pinned internal inventory has neither dispatch name.
            Some("model.root_input"),
            Some("model.package_input"),
            true,
        ),
        (
            r#"
dispatch:
  - macro_namespace: pkg
    search_order: [root_project, pkg, incomplete]
"#,
            Some("model.root_input"),
            Some("model.package_input"),
            false,
        ),
    ] {
        write("dbt_project.yml", &format!("name: root_project\n{config}"));
        let project = DbtProject::load(root).unwrap();
        let files = discover_files(&project.resolve_paths(root)).unwrap();
        let report = build_graph_report_with_macro_resolution(
            root,
            &files,
            &project.vars,
            &project.macro_resolution(root),
        )
        .unwrap();
        let graph = report.graph();
        assert!(
            analysis(graph, "model.internal")["unresolved"]
                .as_array()
                .unwrap()
                .iter()
                .any(|reason| reason["type"] == "unsupported_dispatch"
                    && reason["namespace"] == "dbt")
        );
        for (consumer, expected, reason) in [
            // Unqualified calls are looked up from the rendered node, so the
            // package's local() reaches the root project's read().
            ("model.local", Some("model.wrong"), ""),
            ("model.picked", picked, "unsupported_dispatch"),
            ("model.ordered", ordered, "unsupported_dispatch"),
            ("model.unstable", None, "unsupported_dispatch"),
            ("model.internal", None, "unresolved_call"),
        ] {
            for input in ["model.root_input", "model.package_input", "model.wrong"] {
                assert_eq!(
                    has_edge(graph, input, consumer),
                    Some(input) == expected,
                    "{consumer} <- {input}, {config}"
                );
            }
            let result = analysis(graph, consumer);
            if assumes_bundled_absence && matches!(consumer, "model.picked" | "model.ordered") {
                assert_eq!(result["status"], "partial");
                let reasons = result["unresolved"].as_array().unwrap();
                // picked resolves dispatch both directly and via pkg.get_pick().
                let count = if consumer == "model.picked" { 2 } else { 1 };
                assert_eq!(reasons.len(), count, "{result}");
                for reason in reasons {
                    assert_eq!(reason["type"], "bundled_dispatch_assumption");
                    assert_eq!(reason["namespace"], "dbt");
                }
            } else if expected.is_some() {
                assert_eq!(result, complete(), "{consumer}, {config}");
            } else {
                assert_eq!(result["status"], "partial");
                assert!(
                    result["unresolved"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|r| r["type"] == reason),
                    "{consumer}: {result}, {config}"
                );
            }
        }
        assert!(has_edge(graph, "source.raw.events", "model.local"));
        assert_eq!(
            graph.edge_count(),
            2 + usize::from(picked.is_some()) + usize::from(ordered.is_some())
        );
    }
}

/// A `dbt` macro in the catalog reaches the bundled implementations only
/// through the search order of the `dbt` namespace, and only when the root
/// project is not itself named `dbt`.
#[test]
fn bundled_dbt_macros_follow_the_dbt_dispatch_order() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let write = |path: &str, text: &str| {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write("packages.yml", r#"packages: [{package: org/pkg}]"#);
    write("dbt_packages/pkg/dbt_project.yml", r#"name: pkg"#);
    write(
        "dbt_packages/pkg/macros/types.sql",
        r#"{% macro default__type_string() %}{{ ref('from_pkg') }}{% endmacro %}"#,
    );
    write("models/from_pkg.sql", r#"select 1"#);
    write(
        "models/typed.sql",
        r#"select cast(1 as {{ dbt.type_string() }})"#,
    );
    // The reason a call leaves, and whether pkg's ref is an edge.
    for (name, config, reason, edge) in [
        ("root_project", "", Some("bundled_macro"), false),
        (
            "root_project",
            "dispatch:\n  - macro_namespace: dbt\n    search_order: [root_project, dbt]\n",
            Some("bundled_macro"),
            false,
        ),
        (
            "root_project",
            "dispatch:\n  - macro_namespace: dbt\n    search_order: [pkg, dbt]\n",
            None,
            true,
        ),
        (
            "root_project",
            "dispatch:\n  - macro_namespace: dbt\n    search_order: [root_project]\n",
            Some("unsupported_dispatch"),
            false,
        ),
        (
            "root_project",
            "dispatch:\n  - macro_namespace: dbt\n    search_order: [dbt_bigquery, dbt]\n",
            Some("unsupported_dispatch"),
            false,
        ),
        ("dbt", "", Some("unsupported_macro_namespace"), false),
    ] {
        write("dbt_project.yml", &format!("name: {name}\n{config}"));
        let project = DbtProject::load(root).unwrap();
        let files = discover_files(&project.resolve_paths(root)).unwrap();
        let report = build_graph_report_with_macro_resolution(
            root,
            &files,
            &project.vars,
            &project.macro_resolution(root),
        )
        .unwrap();
        let graph = report.graph();
        let result = analysis(graph, "model.typed");
        match reason {
            None => assert_eq!(result, complete(), "{name}: {config}"),
            Some(reason) => {
                assert_eq!(result["unresolved"][0]["type"], reason, "{name}: {config}");
                assert_eq!(result["unresolved"].as_array().unwrap().len(), 1);
            }
        }
        assert_eq!(
            has_edge(graph, "model.from_pkg", "model.typed"),
            edge,
            "{name}: {config}"
        );
    }
}

#[test]
fn undeclared_dispatch_requires_a_proven_root_default() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let write = |path: &str, text: &str| {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write("models/upstream.sql", r#"select 1"#);
    write("models/wrong.sql", r#"select 1"#);
    write(
        "macros/dispatch.sql",
        r#"
{% macro default__type_timestamp() %}{{ ref('upstream') }}{% endmacro %}
{% macro type_timestamp() %}{{ ref('wrong') }}{% endmacro %}
{% macro default__split_part() %}{{ ref('wrong') }}{% endmacro %}
{% macro default__get_create_index_sql() %}{{ ref('wrong') }}{% endmacro %}
{% macro default__custom_override() %}{{ ref('wrong') }}{% endmacro %}
{% macro redshift__custom_override() %}{{ ref('upstream') }}{% endmacro %}
{% macro default__duplicate() %}{{ ref('wrong') }}{% endmacro %}
{% macro default__duplicate() %}{{ ref('upstream') }}{% endmacro %}
{% macro bare_only() %}{{ ref('wrong') }}{% endmacro %}
"#,
    );
    for (model, source) in [
        (
            "root_default",
            r#"{{ adapter.dispatch('type_timestamp', 'other')() }}"#,
        ),
        // A BigQuery built-in absent from the effect catalog.
        (
            "internal_adapter",
            r#"{{ adapter.dispatch('split_part', 'other')() }}"#,
        ),
        // Redshift can see this Postgres implementation through its parent.
        (
            "internal_parent",
            r#"{{ adapter.dispatch('get_create_index_sql', 'other')() }}"#,
        ),
        (
            "root_override",
            r#"{{ adapter.dispatch('custom_override', 'other')() }}"#,
        ),
        (
            "duplicate",
            r#"{{ adapter.dispatch('duplicate', 'other')() }}"#,
        ),
        ("bare", r#"{{ adapter.dispatch('bare_only', 'other')() }}"#),
    ] {
        write(&format!("models/{model}.sql"), source);
    }

    write("untracked/other/dbt_project.yml", r#"name: other"#);
    write("internal/dbt_oracle/dbt_project.yml", r#"name: dbt_oracle"#);
    write(
        "internal/dbt_oracle/macros/override.sql",
        r#"{% macro oracle__type_timestamp() %}{{ ref('wrong') }}{% endmacro %}"#,
    );

    for (config, dependencies, resolves) in [
        ("", r#"packages: []"#, true),
        (
            "",
            r#"packages: [{name: other, git: https://example.com/other.git}]"#,
            false,
        ),
        ("", r#"packages: ["#, false),
        (
            r#"packages-install-path: macros/dispatch.sql"#,
            r#"packages: []"#,
            false,
        ),
        (
            r#"packages-install-path: untracked"#,
            r#"packages: []"#,
            false,
        ),
        (
            r#"packages-install-path: internal"#,
            r#"packages: [{package: org/dbt_oracle}]"#,
            false,
        ),
        (
            "",
            r#"packages: [{git: https://example.com/unknown.git}]"#,
            false,
        ),
        (
            r#"
dispatch:
  - macro_namespace: other
    search_order: []
"#,
            r#"packages: []"#,
            false,
        ),
        (
            r#"
dispatch:
  - macro_namespace: other
    search_order: "{{ var('order') }}"
"#,
            r#"packages: []"#,
            false,
        ),
    ] {
        write("dbt_project.yml", &format!("name: root_project\n{config}"));
        write("packages.yml", dependencies);
        let project = DbtProject::load(root).unwrap();
        let files = discover_files(&project.resolve_paths(root)).unwrap();
        let report = build_graph_report_with_macro_resolution(
            root,
            &files,
            &project.vars,
            &project.macro_resolution(root),
        )
        .unwrap();
        let graph = report.graph();
        assert_eq!(
            graph.edge_count(),
            usize::from(resolves),
            "{config} {dependencies}"
        );
        if resolves {
            assert!(has_edge(graph, "model.upstream", "model.root_default"));
            let result = analysis(graph, "model.root_default");
            assert_eq!(result["status"], "partial");
            let reasons = result["unresolved"].as_array().unwrap();
            assert_eq!(reasons.len(), 1, "{result}");
            assert_eq!(reasons[0]["type"], "bundled_dispatch_assumption");
            assert_eq!(reasons[0]["namespace"], "dbt");
            assert_eq!(reasons[0]["macro"], "type_timestamp");
        }
        for model in [
            "root_default",
            "internal_adapter",
            "internal_parent",
            "root_override",
            "duplicate",
            "bare",
        ] {
            if resolves && model == "root_default" {
                continue;
            }
            let result = analysis(graph, &format!("model.{model}"));
            assert_eq!(
                result["status"], "partial",
                "{model} {config} {dependencies}"
            );
            assert_eq!(
                result["unresolved"][0]["type"], "unsupported_dispatch",
                "{result}"
            );
        }
    }
}
