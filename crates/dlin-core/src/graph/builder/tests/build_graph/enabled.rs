//! The `enabled` config of each kind of node, merged from `dbt_project.yml`, YAML and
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

/// The disabled nodes of a file.
fn disabled_in<'a>(build: &'a GraphBuild, path: &str) -> Vec<&'a str> {
    build
        .disabled_files()
        .get(path)
        .into_iter()
        .flatten()
        .map(String::as_str)
        .collect()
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
    assert_eq!(disabled_in(&build, "models/b.sql"), ["model.b"]);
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

/// A file under several `model-paths` is one model. Its directories are
/// relative to the first of the paths that holds it, as in dbt Fusion.
#[test]
fn project_configs_apply_from_the_first_of_overlapping_paths() {
    let build = |paths: &str| {
        let project = format!(
            "model-paths: {paths}\nmodels: {{p: {{inner: {{+enabled: false}}, deep: {{+enabled: false}}}}}}\n"
        );
        build_project(
            &project,
            &[
                A,
                ("models/inner/b.sql", "select 2"),
                ("models/inner/deep/c.sql", "select 3"),
            ],
        )
        .1
    };
    for paths in [
        r#"["models", "models/inner"]"#,
        r#"["models", "models"]"#,
        r#"["models", "./models"]"#,
    ] {
        assert_eq!(ids(&build(paths)), ["model.a"], "{paths}");
    }
    assert_eq!(
        ids(&build(r#"["models/inner", "models"]"#)),
        ["model.a", "model.b"]
    );
}

#[test]
fn yaml_entries_in_overlapping_paths_are_read_once() {
    let yaml = r#"
models: [{name: a, columns: [{name: id, data_tests: [not_null]}]}]
sources: [{name: raw, tables: [{name: t}]}]
exposures: [{name: e, type: dashboard, owner: {name: x}, depends_on: ["ref('a')"]}]
"#;
    let (_tmp, build) = build_project(
        "model-paths: [models]\nseed-paths: [models]\nsnapshot-paths: [models/in, models]\n",
        &[
            A,
            ("models/in/s.yml", yaml),
            // A file of the same name elsewhere is another file.
            (
                "models/s.yml",
                "sources: [{name: raw2, tables: [{name: t}]}]",
            ),
        ],
    );
    assert_eq!(
        ids(&build),
        [
            "exposure.e",
            "model.a",
            "source.raw.t",
            "source.raw2.t",
            "test.not_null.a.id",
        ]
    );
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
        assert_eq!(disabled_in(&build, "models/old/b.sql"), ["model.b"]);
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

/// The unique_ids other than `model.a`, which every project here has.
fn others(build: &GraphBuild) -> Vec<&str> {
    ids(build)
        .into_iter()
        .filter(|id| *id != "model.a")
        .collect()
}

fn built(project: &str, files: &[(&str, &str)]) -> GraphBuild {
    build_project(project, &[&[A], files].concat()).1
}

const REF_A: &str = r#"select * from {{ ref('a') }}"#;

#[test]
fn a_source_table_config_overrides_its_source_and_the_project() {
    let yaml = r#"sources:
  - name: raw
    config: {enabled: false}
    tables:
      - name: t
        config: {enabled: true}
      - name: u
  - name: text
    config: {enabled: "False"}
    tables: [name: t]
  - name: var
    config: {enabled: "{{ var('x', false) }}"}
    tables: [name: t]
"#;
    let build = built("", &[("models/s/src.yml", yaml)]);
    assert_eq!(others(&build), ["source.raw.t"]);
    assert!(build.disabled_ids().contains("source.raw.u"));
    assert!(build.disabled_files().is_empty());

    let yaml = r#"sources:
  - name: raw
    tables:
      - name: t
      - name: u
        config: {enabled: true}
      - name: w
"#;
    let project = r#"sources:
  p:
    s:
      raw:
        +enabled: false
        w:
          +enabled: true
"#;
    let build = built(project, &[("models/s/src.yml", yaml)]);
    assert_eq!(others(&build), ["source.raw.u", "source.raw.w"]);
}

#[test]
fn references_to_a_disabled_source_are_told_apart_and_its_tests_are_left_out() {
    let yaml = r#"sources:
  - name: raw
    config: {enabled: false}
    tables:
      - name: u
        columns:
          - name: id
            data_tests: [not_null]
"#;
    let build = built(
        "",
        &[
            ("models/src.yml", yaml),
            ("models/b.sql", "select * from {{ source('raw', 'u') }}"),
            ("tests/check.sql", "select * from {{ source('raw', 'u') }}"),
            (
                "tests/maybe.sql",
                r#"{% if target.name == 'x' %}select * from {{ source('raw', 'u') }}{% endif %}"#,
            ),
        ],
    );
    assert_eq!(others(&build), ["model.b", "test.maybe"]);
    assert!(matches!(
        node(&build, "model.b").dependency_analysis.unresolved(),
        [DependencyReason::DisabledSource { source, table, .. }]
            if source == "raw" && table == "u"
    ));
    assert!(
        node(&build, "test.maybe")
            .dependency_analysis
            .unresolved()
            .iter()
            .any(|reason| matches!(reason, DependencyReason::DisabledSource { .. }))
    );
}

#[test]
fn seed_configs_come_from_the_project_and_yaml() {
    let seeds = [
        ("seeds/d/tiny.csv", "id\n1\n"),
        ("seeds/big.csv", "id\n1\n"),
    ];
    let yaml = r#"seeds:
  - name: big
    config: {enabled: true}
"#;
    for (project, yaml, expected) in [
        ("", "", vec!["seed.big", "seed.tiny"]),
        (
            "seeds:\n  p:\n    d:\n      +enabled: false\n",
            "",
            vec!["seed.big"],
        ),
        ("seeds:\n  +enabled: false\n", yaml, vec!["seed.big"]),
        (
            "seeds:\n  p:\n    +enabled: false\n    d:\n      tiny:\n        +enabled: true\n",
            "",
            vec!["seed.tiny"],
        ),
        // `models:` does not apply to seeds.
        (
            "models:\n  +enabled: true\n",
            "",
            vec!["seed.big", "seed.tiny"],
        ),
    ] {
        let build = built(project, &[&seeds[..], &[("seeds/p.yml", yaml)]].concat());
        assert_eq!(others(&build), expected, "{project}");
    }
}

#[test]
fn a_ref_to_a_disabled_seed_or_snapshot_names_it() {
    let yaml = r#"seeds:
  - name: tiny
    config: {enabled: false}
"#;
    let snapshot = r#"{% snapshot snap %}{{ config(enabled=false) }} select 1{% endsnapshot %}"#;
    let files = [
        ("seeds/tiny.csv", "id\n1\n"),
        ("seeds/p.yml", yaml),
        ("snapshots/f.sql", snapshot),
        ("models/b.sql", "select * from {{ ref('tiny') }}"),
        ("models/c.sql", "select * from {{ ref('snap') }}"),
        // The phantom of the first consumer does not hide the seed.
        ("models/d.sql", "select * from {{ ref('tiny') }}"),
        ("tests/check.sql", "select * from {{ ref('tiny') }}"),
    ];
    let build = built("", &files);
    assert_eq!(others(&build), ["model.b", "model.c", "model.d"]);
    for (consumer, disabled) in [
        ("model.b", "seed.tiny"),
        ("model.c", "snapshot.snap"),
        ("model.d", "seed.tiny"),
    ] {
        assert!(matches!(
            node(&build, consumer).dependency_analysis.unresolved(),
            [DependencyReason::DisabledRef { target, .. }] if target == disabled
        ));
    }
    assert_eq!(disabled_in(&build, "snapshots/f.sql"), ["snapshot.snap"]);

    // An enabled model of the same name is the target.
    let build = built(
        "",
        &[&files[..], &[("models/tiny.sql", "select 1")]].concat(),
    );
    assert!(
        node(&build, "model.b")
            .dependency_analysis
            .unresolved()
            .is_empty()
    );
}

#[test]
fn snapshot_configs_come_from_the_project_yaml_and_sql() {
    let block = |name: &str, config: &str| {
        format!(
            r#"{{% snapshot {name} %}}{{{{ config(unique_key='id'{config}) }}}} {REF_A}{{% endsnapshot %}}"#
        )
    };
    let plain = block("s1", "");
    let yaml = r#"snapshots:
  - name: s2
    relation: ref('a')
"#;
    let yaml_disabled = r#"snapshots:
  - name: s1
    config: {enabled: false}
  - name: s2
    relation: ref('a')
    config: {enabled: false}
"#;
    // A snapshot in SQL has its file's name in its configs' path.
    let project = "snapshots:\n  p:\n    d:\n      f:\n        +enabled: false\n";
    let two = block("s1", ", enabled=false") + "\n" + &block("s2", "");
    for (project, sql, yaml, expected) in [
        ("", &plain, yaml, vec!["snapshot.s1", "snapshot.s2"]),
        (project, &plain, yaml, vec!["snapshot.s2"]),
        (
            "snapshots:\n  p:\n    d:\n      s2:\n        +enabled: false\n",
            &plain,
            yaml,
            vec!["snapshot.s1"],
        ),
        ("", &plain, yaml_disabled, vec![]),
        // The YAML entry of a disabled SQL snapshot defines no other one.
        ("", &two, yaml, vec!["snapshot.s2"]),
        (
            "",
            &block("s1", ", enabled=true"),
            yaml_disabled,
            vec!["snapshot.s1"],
        ),
    ] {
        let build = built(
            project,
            &[("snapshots/d/f.sql", sql), ("snapshots/d/p.yml", yaml)],
        );
        assert_eq!(others(&build), expected, "{project} {sql} {yaml}");
    }
    let only_entry = "snapshots:\n  - name: s1\n    description: x\n";
    let build = built(
        "",
        &[
            ("snapshots/f.sql", &block("s1", ", enabled=false")),
            ("snapshots/p.yml", only_entry),
        ],
    );
    assert!(others(&build).is_empty());
}

#[test]
fn analysis_configs_come_from_the_project_yaml_and_sql() {
    let yaml = r#"analyses:
  - name: r
    config: {enabled: false}
"#;
    let on = format!("{{{{ config(enabled=true) }}}}{REF_A}");
    let off = format!("{{{{ config(enabled=false) }}}}{REF_A}");
    for (project, sql, yaml, expected) in [
        ("", off.as_str(), "", vec![]),
        ("", REF_A, yaml, vec![]),
        ("", on.as_str(), yaml, vec!["analysis.r"]),
        (
            "analyses:\n  p:\n    d:\n      +enabled: false\n",
            REF_A,
            "",
            vec![],
        ),
        (
            "models:\n  p:\n    d:\n      +enabled: false\n",
            REF_A,
            "",
            vec!["analysis.r"],
        ),
    ] {
        let build = built(
            project,
            &[("analyses/d/r.sql", sql), ("analyses/p.yml", yaml)],
        );
        assert_eq!(others(&build), expected, "{project} {sql} {yaml}");
    }
}

fn exposure(depends_on: &str, rest: &str) -> String {
    format!(
        "exposures:\n  - name: dash\n    type: dashboard\n    owner: {{name: T}}\n    depends_on: {depends_on}\n{rest}"
    )
}

#[test]
fn exposure_configs_come_from_the_project_and_yaml() {
    let project_off = "exposures:\n  p:\n    d:\n      dash:\n        +enabled: false\n";
    for (project, rest, expected) in [
        ("", "", vec!["exposure.dash"]),
        ("", "    config: {enabled: false}\n", vec![]),
        // Only the config is read.
        ("", "    enabled: false\n", vec!["exposure.dash"]),
        (project_off, "", vec![]),
        (
            project_off,
            "    config: {enabled: true}\n",
            vec!["exposure.dash"],
        ),
    ] {
        let yaml = exposure(r#"["ref('a')"]"#, rest);
        let build = built(project, &[("models/d/e.yml", &yaml)]);
        assert_eq!(others(&build), expected, "{project} {rest}");
    }
}

#[test]
fn an_exposure_of_a_disabled_or_missing_node_is_left_out() {
    let off = "{{ config(enabled=false) }} select 1";
    let yaml = r#"sources:
  - name: raw
    config: {enabled: false}
    tables: [name: t]
seeds:
  - name: tiny
    config: {enabled: false}
models:
  - name: b
    latest_version: 2
    versions: [v: 1, v: 2]
"#;
    let files = [
        ("models/p.yml", yaml),
        ("models/off.sql", off),
        ("models/b_v1.sql", "select 1"),
        ("models/b_v2.sql", off),
        ("seeds/tiny.csv", "id\n1\n"),
    ];
    for (target, kept) in [
        ("ref('off')", false),
        ("ref('p', 'off')", false),
        ("ref('tiny')", false),
        ("ref('b')", false),
        ("ref('b', v=1)", true),
        ("ref('b', v=3)", false),
        ("source('raw', 't')", false),
        ("ref('nope')", false),
        ("source('x', 'y')", false),
        // dlin does not read the nodes of another package.
        ("ref('other', 'nope')", true),
    ] {
        let yaml = exposure(&format!(r#"["ref('a')", "{target}"]"#), "");
        let build = built("", &[&files[..], &[("models/e.yml", &yaml)]].concat());
        assert_eq!(ids(&build).contains(&"exposure.dash"), kept, "{target}");
    }
}

#[test]
fn an_exposure_is_kept_when_dbt_may_keep_it() {
    let exposure = exposure(
        r#"["ref('off') if target.name == 'dev' else ref('a')", "ref('nope')"]"#,
        "",
    );
    let files = [
        ("models/off.sql", "{{ config(enabled=false) }} select 1"),
        ("models/e.yml", exposure.as_str()),
    ];
    assert!(!ids(&built("", &files)).contains(&"exposure.dash"));
    // Each of these can define `nope`.
    for (path, content) in [
        ("models/nope.py", "def model(dbt, session): ..."),
        (
            "packages.yml",
            "packages:\n  - package: x/y\n    version: 1.0.0\n",
        ),
        ("models/broken.yml", "models: {"),
    ] {
        let build = built("", &[&files[..], &[(path, content)]].concat());
        let codes: Vec<_> = node(&build, "exposure.dash")
            .dependency_analysis
            .unresolved()
            .iter()
            .map(|reason| reason.code())
            .collect();
        assert!(codes.contains(&"disabled_ref"), "{path}: {codes:?}");
        assert!(
            codes.contains(&"dependency_target_missing"),
            "{path}: {codes:?}"
        );
    }
}

#[test]
fn test_configs_come_from_the_project_and_the_test() {
    let yaml = |tests: &str| {
        format!(
            "models:\n  - name: a\n    columns:\n      - name: id\n        data_tests:\n{tests}"
        )
    };
    for (project, tests, expected) in [
        (
            "",
            r#"          - not_null: {config: {enabled: false}}
          - unique
"#,
            vec!["test.unique.a.id"],
        ),
        (
            "",
            r#"          - not_null: {enabled: false}
          - unique: {config: {enabled: "{{ var('x', false) }}"}}
          - {name: nn, test_name: not_null, config: {enabled: false}}
"#,
            vec![],
        ),
        (
            "data_tests:\n  +enabled: false\n",
            r#"          - not_null
          - unique: {config: {enabled: true}}
"#,
            vec!["test.unique.a.id"],
        ),
        // The former key, and the names dbt gives the tests.
        (
            r#"tests:
  p:
    d:
      not_null_a_id:
        +enabled: false
      uu:
        +enabled: false
"#,
            r#"          - not_null
          - unique: {name: uu}
          - unique
"#,
            vec!["test.unique.a.id"],
        ),
    ] {
        let build = built(project, &[("models/d/m.yml", &yaml(tests))]);
        assert_eq!(others(&build), expected, "{project} {tests}");
    }

    let source = r#"sources:
  - name: raw
    tables:
      - name: t
        columns:
          - name: id
            data_tests: [not_null, unique]
"#;
    let build = built(
        "data_tests:\n  p:\n    source_not_null_raw_t_id:\n      +enabled: false\n",
        &[("models/s.yml", source)],
    );
    assert_eq!(others(&build), ["source.raw.t", "test.unique.raw.t.id"]);
}

#[test]
fn singular_test_configs_come_from_the_project_yaml_and_sql() {
    let yaml = r#"data_tests:
  - name: by_yaml
    config: {enabled: false}
"#;
    let build = built(
        "data_tests:\n  p:\n    e:\n      +enabled: false\n",
        &[
            ("tests/by_yaml.sql", REF_A),
            ("tests/p.yml", yaml),
            (
                "tests/by_sql.sql",
                r#"{{ config(enabled=false) }} select * from {{ ref('a') }}"#,
            ),
            ("tests/e/by_project.sql", REF_A),
            ("tests/kept.sql", REF_A),
        ],
    );
    assert_eq!(others(&build), ["test.kept"]);
}

#[test]
fn an_unknown_config_keeps_nodes_of_every_kind() {
    let sql = r#"{{ config(enabled=var('flag')) }} select * from {{ ref('a') }}"#;
    let snapshot = format!("{{% snapshot snap %}}{sql}{{% endsnapshot %}}");
    let yaml = r#"sources:
  - name: raw
    tables:
      - name: t
        config: {enabled: "{{ var('flag') }}"}
seeds:
  - name: tiny
    config: {enabled: "{{ var('flag') }}"}
models:
  - name: a
    data_tests:
      - some_test: {config: {enabled: "{{ var('flag') }}"}}
"#;
    let exposure = exposure(
        r#"["ref('a')"]"#,
        r#"    config: {enabled: "{{ var('flag') }}"}"#,
    );
    let build = built(
        "",
        &[
            ("analyses/r.sql", sql),
            ("tests/check.sql", sql),
            ("snapshots/f.sql", &snapshot),
            ("seeds/tiny.csv", "id\n1\n"),
            ("models/p.yml", yaml),
            ("models/e.yml", &exposure),
        ],
    );
    let expected = [
        ("analysis.r", "analyses/r.sql"),
        ("exposure.dash", "models/e.yml"),
        ("seed.tiny", "seeds/tiny.csv"),
        ("snapshot.snap", "snapshots/f.sql"),
        ("source.raw.t", "models/p.yml"),
        ("test.check", "tests/check.sql"),
        ("test.some_test.a", "models/p.yml"),
    ];
    assert_eq!(others(&build), expected.map(|(id, _)| id));
    for (id, path) in expected {
        let Some(Enablement::Unknown { reasons }) = &node(&build, id).enablement else {
            panic!("{id} is not unknown");
        };
        assert_eq!(reasons[0].code(), "unresolved_var", "{id}");
        assert_eq!(reasons[0].at().unwrap().path, path, "{id}");
    }
}

#[test]
fn a_semantic_model_of_a_disabled_model_says_so() {
    let build = built(
        "",
        &[
            ("models/b.sql", "{{ config(enabled=false) }} select 1"),
            (
                "models/s.yml",
                "semantic_models:\n  - name: sm\n    model: ref('b')\n",
            ),
        ],
    );
    assert!(
        node(&build, "semantic_model.sm")
            .dependency_analysis
            .unresolved()
            .iter()
            .any(|reason| reason.code() == "disabled_ref")
    );
}

#[test]
fn a_file_records_each_disabled_snapshot_and_keeps_the_enabled_ones() {
    let on = r#"{% snapshot on %}select * from {{ ref('a') }}{% endsnapshot %}"#;
    let off = |name: &str| {
        format!(
            "{{% snapshot {name} %}}{{{{ config(enabled=false) }}}} select * from {{{{ ref('b') }}}}{{% endsnapshot %}}"
        )
    };
    let (x, y) = (off("x"), off("y"));
    for (sql, enabled, disabled) in [
        (format!("{on}{x}"), vec!["snapshot.on"], vec!["snapshot.x"]),
        (format!("{x}{on}"), vec!["snapshot.on"], vec!["snapshot.x"]),
        (
            format!("{y}{on}{x}"),
            vec!["snapshot.on"],
            vec!["snapshot.x", "snapshot.y"],
        ),
        (format!("{y}{x}"), vec![], vec!["snapshot.x", "snapshot.y"]),
    ] {
        let build = built("", &[("snapshots/f.sql", &sql)]);
        assert_eq!(others(&build), enabled, "{sql}");
        assert_eq!(disabled_in(&build, "snapshots/f.sql"), disabled, "{sql}");
        // Nothing of a disabled block is in the graph.
        assert_eq!(build.graph().edge_count(), enabled.len(), "{sql}");
        assert_eq!(build.graph().node_count(), 1 + enabled.len(), "{sql}");
    }
}

#[test]
fn a_ref_to_another_package_is_not_a_ref_to_a_disabled_node_of_the_project() {
    let semantic = r#"semantic_models:
  - name: sm
    model: ref('other', 'b')
"#;
    let build = built(
        "",
        &[
            ("models/b.sql", "{{ config(enabled=false) }} select 1"),
            ("models/local.sql", "select * from {{ ref('b') }}"),
            ("models/own.sql", "select * from {{ ref('p', 'b') }}"),
            ("models/other.sql", "select * from {{ ref('other', 'b') }}"),
            ("tests/other.sql", "select * from {{ ref('other', 'b') }}"),
            ("models/e.yml", &exposure(r#"["ref('other', 'b')"]"#, "")),
            ("models/s.yml", semantic),
        ],
    );
    for (id, codes) in [
        ("model.local", vec!["disabled_ref"]),
        ("model.own", vec!["disabled_ref"]),
        ("model.other", vec!["unsupported_ref_package"]),
        ("test.other", vec!["unsupported_ref_package"]),
        ("exposure.dash", vec!["unsupported_ref_package"]),
        ("semantic_model.sm", vec!["not_assessed"]),
    ] {
        let found: Vec<_> = node(&build, id)
            .dependency_analysis
            .unresolved()
            .iter()
            .map(|reason| reason.code())
            .collect();
        assert_eq!(found, codes, "{id}");
    }
}

#[test]
fn configs_apply_below_custom_and_nested_resource_paths() {
    let yaml = r#"sources:
  - name: raw
    tables: [name: t]
"#;
    let exposure = exposure(r#"["ref('a')"]"#, "");
    let files = [
        ("extra/mart/d/m1.sql", REF_A),
        ("extra/mart/m2.sql", REF_A),
        ("extra/mart/d/src.yml", yaml),
        ("extra/mart/d/e.yml", &exposure),
        ("data/csv/d/s1.csv", "id"),
        ("data/csv/s2.csv", "id"),
        ("adhoc/d/r1.sql", REF_A),
        ("adhoc/r2.sql", REF_A),
        ("qa/d/c1.sql", REF_A),
        ("qa/c2.sql", REF_A),
        (
            "hist/d/f.sql",
            r#"{% snapshot h1 %}select 1{% endsnapshot %}"#,
        ),
        (
            "hist/g.sql",
            r#"{% snapshot h2 %}select 1{% endsnapshot %}"#,
        ),
    ];
    let mut project = String::from(
        r#"model-paths: ["models", "extra/mart"]
seed-paths: ["data/csv"]
snapshot-paths: ["hist/"]
analysis-paths: ["adhoc"]
test-paths: ["qa"]
"#,
    );
    for key in [
        "models",
        "seeds",
        "snapshots",
        "analyses",
        "data_tests",
        "sources",
        "exposures",
    ] {
        project.push_str(&format!("{key}:\n  p:\n    d:\n      +enabled: false\n"));
    }
    assert_eq!(
        others(&built(&project, &files)),
        [
            "analysis.r2",
            "model.m2",
            "seed.s2",
            "snapshot.h2",
            "test.c2"
        ]
    );
}

#[test]
fn a_snapshot_config_path_keeps_the_sql_of_a_jinja_suffix() {
    for (name, expected) in [("f", vec!["snapshot.h"]), ("f.sql", vec![])] {
        let build = built(
            &format!(
                "flags:\n  allow_jinja_file_extensions: true\nsnapshots:\n  p:\n    {name}:\n      +enabled: false\n"
            ),
            &[(
                "snapshots/f.sql.j2",
                r#"{% snapshot h %}select 1{% endsnapshot %}"#,
            )],
        );
        assert_eq!(others(&build), expected, "{name}");
    }
}
