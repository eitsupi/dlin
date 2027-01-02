//! Snapshots defined in `{% snapshot %}` blocks of SQL files.

use super::*;

/// Build a project with the snapshot files `files` and the models `a` and
/// `b`.
fn build(files: &[(&str, &str)]) -> LineageGraph {
    let (_tmp, dir) = setup_temp_project();
    fs::create_dir_all(dir.join("models")).unwrap();
    fs::create_dir_all(dir.join("snapshots")).unwrap();
    for name in ["a", "b"] {
        fs::write(dir.join(format!("models/{name}.sql")), "select 1").unwrap();
    }
    for (name, content) in files {
        fs::write(dir.join("snapshots").join(name), content).unwrap();
    }
    let files = DiscoveredFiles {
        model_sql_files: vec![dir.join("models/a.sql"), dir.join("models/b.sql")],
        snapshot_sql_files: files
            .iter()
            .map(|(name, _)| dir.join("snapshots").join(name))
            .collect(),
        ..Default::default()
    };
    build_graph(&dir, "p", &files, &HashMap::new()).unwrap()
}

/// Each snapshot with its parents and the codes of its reasons.
fn snapshots(graph: &LineageGraph) -> Vec<(&str, Vec<&str>, Vec<&str>)> {
    let mut snapshots: Vec<_> = graph
        .node_indices()
        .filter(|&idx| graph[idx].node_type == NodeType::Snapshot)
        .map(|idx| {
            let mut parents: Vec<&str> = graph
                .neighbors_directed(idx, petgraph::Direction::Incoming)
                .map(|parent| graph[parent].unique_id.as_str())
                .collect();
            parents.sort();
            let reasons = graph[idx].dependency_analysis.unresolved();
            (
                graph[idx].unique_id.as_str(),
                parents,
                reasons.iter().map(|reason| reason.code()).collect(),
            )
        })
        .collect();
    snapshots.sort();
    snapshots
}

#[test]
fn each_block_is_a_snapshot_with_its_own_dependencies() {
    let graph = build(&[(
        "file.sql",
        r#"
{# {% snapshot commented %}{% endsnapshot %} #}
{{ ref('outside') }}
{% macro from_b() %}{{ ref('b') }}{% endmacro %}
{%- snapshot one -%}
{{ config(unique_key='id') }} select * from {{ ref('a') }}
{%- endsnapshot -%}
{% snapshot two %}select * from {{ from_b() }}{% endsnapshot %}
"#,
    )]);
    assert_eq!(
        snapshots(&graph),
        [
            ("snapshot.one", vec!["model.a"], vec![]),
            ("snapshot.two", vec!["model.b"], vec![]),
        ]
    );
}

#[test]
fn a_reason_in_a_block_is_at_its_line_of_the_file() {
    let graph = build(&[(
        "file.sql",
        "-- é\n{% snapshot one %}\nselect * from {{ ref('gone') }}{% endsnapshot %}",
    )]);
    let node = graph
        .node_weights()
        .find(|node| node.node_type == NodeType::Snapshot)
        .unwrap();
    let at = node.dependency_analysis.unresolved()[0].at().unwrap();
    assert_eq!(at.line, Some(3));
    assert_eq!(at.expr.as_deref(), Some("ref('gone')"));
}

#[test]
fn a_file_without_a_block_defines_no_snapshot() {
    let graph = build(&[("file.sql", "select * from {{ ref('a') }}")]);
    assert_eq!(snapshots(&graph), []);
}

#[test]
fn a_file_whose_blocks_cannot_be_read_keeps_a_node() {
    for content in [
        r#"{% snapshot one %}select * from {{ ref('a') }}"#,
        r#"{% snapshot one %}{% snapshot two %}{{ ref('a') }}{% endsnapshot %}"#,
        r#"{{ ref('a') }}{% endsnapshot %}"#,
        r#"{% snapshot %}{{ ref('a') }}{% endsnapshot %}"#,
    ] {
        let graph = build(&[("file.sql", content)]);
        assert_eq!(
            snapshots(&graph),
            [(
                "snapshot.file",
                vec!["model.a"],
                vec!["jinja_render_failed"]
            )],
            "{content}"
        );
    }
}
