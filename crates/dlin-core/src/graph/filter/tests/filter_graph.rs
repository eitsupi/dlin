use super::*;

#[test]
fn test_filter_no_focus_returns_all_nodes() {
    let g = make_test_graph();
    let filtered = filter_graph(&g, &[], None, None, &[], false).unwrap();
    // With no focus and no selectors, all nodes pass through unfiltered
    assert_eq!(filtered.node_count(), 4);
    let types: std::collections::HashSet<&str> = filtered
        .node_indices()
        .map(|i| filtered[i].node_type.label())
        .collect();
    assert!(types.contains("source"), "source node should be present");
    assert!(types.contains("model"), "model nodes should be present");
    assert!(
        types.contains("exposure"),
        "exposure node should be present"
    );
}

#[test]
fn test_filter_focus_upstream_1() {
    let g = make_test_graph();
    // Focus on "orders" with 1 upstream, 0 downstream
    let filtered = filter_graph(&g, &["orders".into()], Some(1), Some(0), &[], false).unwrap();
    // Should have: orders + stg_orders (1 upstream)
    assert_eq!(filtered.node_count(), 2);
}

#[test]
fn test_filter_excludes_exposures_via_output_filter() {
    let g = make_test_graph();
    let filtered = filter_graph(&g, &[], None, None, &[], false).unwrap();
    // Apply output filter to exclude exposures
    let filtered = filter_output_node_types(&filtered, &["model".into(), "source".into()], false);
    assert_eq!(filtered.node_count(), 3);
}

#[test]
fn test_filter_model_not_found_returns_error() {
    let g = make_test_graph();
    // All specified models not found → error
    let result = filter_graph(&g, &["nonexistent".into()], None, None, &[], false);
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("model not found"));
}

#[test]
fn test_filter_focus_source_by_label() {
    let g = make_test_graph();
    // Focus on source node using its label "raw.orders"
    let filtered = filter_graph(&g, &["raw.orders".into()], None, Some(1), &[], false).unwrap();
    // raw.orders + stg_orders (1 downstream)
    assert_eq!(filtered.node_count(), 2);
}

#[test]
fn test_filter_focus_source_by_unique_id() {
    let g = make_test_graph();
    // Focus on source node using full unique_id
    let filtered =
        filter_graph(&g, &["source.raw.orders".into()], None, Some(1), &[], false).unwrap();
    // source.raw.orders + stg_orders (1 downstream)
    assert_eq!(filtered.node_count(), 2);
}

#[test]
fn test_filter_focus_exposure_by_label() {
    let g = make_test_graph();
    let filtered = filter_graph(&g, &["dashboard".into()], Some(1), None, &[], false).unwrap();
    // dashboard + orders (1 upstream)
    assert_eq!(filtered.node_count(), 2);
}

#[test]
fn test_find_node_by_name_found() {
    let g = make_test_graph();
    assert!(find_node_by_name(&g, "orders").unwrap().is_some());
}

#[test]
fn test_find_node_by_name_not_found() {
    let g = make_test_graph();
    assert!(find_node_by_name(&g, "nonexistent").unwrap().is_none());
}

#[test]
fn test_lookup_prefers_exact_canonical_id_over_lower_priority_label() {
    let mut g = LineageGraph::new();
    let canonical = g.add_node(make_node(
        "model.package.orders",
        "orders",
        NodeType::Model,
        None,
        vec![],
    ));
    g.add_node(make_node(
        "model.package.other",
        "model.package.orders",
        NodeType::Model,
        None,
        vec![],
    ));

    let found = resolve_node_by_name(&g, "model.package.orders").unwrap();
    assert_eq!(found, canonical);
}

#[test]
fn test_lookup_ambiguity_reports_sorted_canonical_ids() {
    let mut g = LineageGraph::new();
    let package_b = g.add_node(make_node(
        "model.package_b.orders",
        "orders",
        NodeType::Model,
        None,
        vec![],
    ));
    let package_a = g.add_node(make_node(
        "model.package_a.orders",
        "orders",
        NodeType::Model,
        None,
        vec![],
    ));
    g[package_a].aliases.push("model.orders".to_string());
    g[package_b].aliases.push("model.orders".to_string());

    let metric = g.add_node(make_node(
        "metric.orders",
        "orders",
        NodeType::Metric,
        None,
        vec![],
    ));
    let candidates = ["model.package_a.orders", "model.package_b.orders"];
    for name in ["orders", "model.orders"] {
        assert!(matches!(
            find_node_by_name(&g, name)
                .unwrap_err()
                .downcast::<DbtLineageError>()
                .unwrap(),
            DbtLineageError::AmbiguousNodeName {
                name: input,
                candidates: ids,
            } if input == name && ids == candidates
        ));
    }
    let err = filter_graph(
        &g,
        &["metric.orders".into(), "orders".into()],
        Some(0),
        Some(0),
        &[],
        false,
    )
    .unwrap_err();
    assert!(err.to_string().contains("Specify a unique_id."));
    assert_eq!(resolve_node_by_name(&g, "metric.orders").unwrap(), metric);
}

#[test]
fn test_short_name_prefers_model_in_label_and_suffix_matches() {
    for (label, name) in [("orders", "orders"), ("display label", "orders")] {
        let mut g = LineageGraph::new();
        let metric = g.add_node(make_node(
            "metric.pkg.orders",
            label,
            NodeType::Metric,
            None,
            vec![],
        ));
        let model = g.add_node(make_node(
            "model.pkg.orders",
            label,
            NodeType::Model,
            None,
            vec![],
        ));

        assert_eq!(resolve_node_by_name(&g, name).unwrap(), model);
        assert_eq!(
            resolve_node_by_name(&g, "metric.pkg.orders").unwrap(),
            metric
        );
        assert!(resolve_node_by_name(&g, "pkg.orders").is_err());
    }
    let mut g = LineageGraph::new();
    let model = g.add_node(make_node(
        "model.pkg.orders",
        "orders",
        NodeType::Model,
        None,
        vec![],
    ));
    let metric = g.add_node(make_node(
        "metric.pkg.orders",
        "orders",
        NodeType::Metric,
        None,
        vec![],
    ));
    assert_eq!(
        apply_selectors(&g, &parse_selectors("orders")),
        HashSet::from([model, metric])
    );
}

#[test]
fn test_lookup_qualified_alias_does_not_use_model_shorthand() {
    let mut g = LineageGraph::new();
    let model = g.add_node(make_node(
        "model.project.metric_model",
        "metric.revenue",
        NodeType::Model,
        None,
        vec![],
    ));
    g[model].aliases.push("model.metric.revenue".to_string());
    let metric = g.add_node(make_node(
        "metric.project.revenue",
        "revenue",
        NodeType::Metric,
        None,
        vec![],
    ));
    g[metric].aliases.push("metric.revenue".to_string());

    assert_eq!(resolve_node_by_name(&g, "metric.revenue").unwrap(), metric);
}

#[test]
fn test_lookup_bare_model_name_uses_model_shorthand() {
    let mut g = LineageGraph::new();
    let model = g.add_node(make_node(
        "model.project.orders",
        "orders",
        NodeType::Model,
        None,
        vec![],
    ));
    g[model].aliases.push("model.orders".to_string());

    assert_eq!(resolve_node_by_name(&g, "orders").unwrap(), model);
}

#[test]
fn test_alias_spellings_only_strip_simple_model_aliases() {
    assert_eq!(
        alias_spellings("model.orders").collect::<Vec<_>>(),
        vec!["model.orders", "orders"]
    );
    assert_eq!(
        alias_spellings("model.metric.revenue").collect::<Vec<_>>(),
        vec!["model.metric.revenue"]
    );
    assert_eq!(
        alias_spellings("metric.revenue").collect::<Vec<_>>(),
        vec!["metric.revenue"]
    );
}

#[test]
fn test_filter_multiple_focus_models() {
    let g = make_test_graph();
    // Focus on both "raw.orders" and "dashboard" with 0 upstream/downstream
    let filtered = filter_graph(
        &g,
        &["raw.orders".into(), "dashboard".into()],
        Some(0),
        Some(0),
        &[],
        false,
    )
    .unwrap();
    // Should have exactly the two focus nodes
    assert_eq!(filtered.node_count(), 2);
    let labels: Vec<String> = filtered
        .node_indices()
        .map(|i| filtered[i].label.clone())
        .collect();
    assert!(labels.contains(&"raw.orders".to_string()));
    assert!(labels.contains(&"dashboard".to_string()));
}

#[test]
fn test_filter_multiple_focus_models_with_depth() {
    let g = make_test_graph();
    // Focus on "raw.orders" (downstream 1) and "dashboard" (upstream 1)
    // raw.orders -> stg_orders (1 downstream), dashboard <- orders (1 upstream)
    let filtered = filter_graph(
        &g,
        &["raw.orders".into(), "dashboard".into()],
        Some(1),
        Some(1),
        &[],
        false,
    )
    .unwrap();
    // All 4 nodes should be included
    assert_eq!(filtered.node_count(), 4);
}

#[test]
fn test_filter_multiple_focus_mixed_valid_invalid() {
    let g = make_test_graph();
    // "orders" exists, "nonexistent" does not — should skip the invalid one
    let filtered = filter_graph(
        &g,
        &["orders".into(), "nonexistent".into()],
        Some(0),
        Some(0),
        &[],
        false,
    )
    .unwrap();
    // Only "orders" should remain
    assert_eq!(filtered.node_count(), 1);
    assert_eq!(
        filtered[filtered.node_indices().next().unwrap()].label,
        "orders"
    );
}

#[test]
fn test_filter_multiple_focus_all_invalid() {
    let g = make_test_graph();
    let result = filter_graph(
        &g,
        &["no_such_a".into(), "no_such_b".into()],
        None,
        None,
        &[],
        false,
    );
    assert!(result.is_err());
    let msg = result.unwrap_err().to_string();
    assert!(msg.contains("no_such_a"));
    assert!(msg.contains("no_such_b"));
}

#[test]
fn test_filter_multiple_focus_overlapping_neighborhoods() {
    let g = make_test_graph();
    // stg_orders (downstream 1 = orders) and orders (upstream 1 = stg_orders)
    // Neighborhoods overlap — union should be 2 nodes, not 4
    let filtered = filter_graph(
        &g,
        &["stg_orders".into(), "orders".into()],
        Some(1),
        Some(1),
        &[],
        false,
    )
    .unwrap();
    let labels: HashSet<String> = filtered
        .node_indices()
        .map(|i| filtered[i].label.clone())
        .collect();
    // stg_orders (focus) + orders (focus) + raw.orders (upstream of stg) + dashboard (downstream of orders)
    assert!(labels.contains("stg_orders"));
    assert!(labels.contains("orders"));
    assert!(labels.contains("raw.orders"));
    assert!(labels.contains("dashboard"));
    assert_eq!(filtered.node_count(), 4);
}

#[test]
fn upstream_exploration_reports_project_scopes_except_manifest_dependencies() {
    let graph = make_test_graph();
    let root = resolve_node_by_name(&graph, "orders").unwrap();
    let project_gaps = [
        ProjectGap::NotAssessed {
            scope: ProjectScope::ManifestDependencies,
        },
        ProjectGap::NotAssessed {
            scope: ProjectScope::SemanticDependencies,
        },
    ];
    let (_, exploration) =
        filter_graph_by_indices(&graph, &project_gaps, &[root], Some(1), Some(0), &[], false)
            .unwrap();
    assert_eq!(
        exploration.unwrap().gaps(),
        [ExplorationGap::NotAssessed {
            scope: ProjectScope::SemanticDependencies,
        }]
    );
}

#[test]
fn test_lookup_prefers_model_over_analysis_with_same_name() {
    for (model_id, analysis_id) in [
        ("model.orders", "analysis.orders"),
        ("model.package.orders", "analysis.package.orders"),
    ] {
        let mut g = LineageGraph::new();
        let analysis = g.add_node(make_node(
            analysis_id,
            "orders",
            NodeType::Analysis,
            None,
            vec![],
        ));
        let model = g.add_node(make_node(model_id, "orders", NodeType::Model, None, vec![]));

        assert_eq!(resolve_node_by_name(&g, "orders").unwrap(), model);
        assert_eq!(resolve_node_by_name(&g, analysis_id).unwrap(), analysis);
    }
}

#[test]
fn test_lookup_prefers_real_node_over_phantom_with_same_name() {
    // `ref('report')` cannot resolve to the analysis, so it leaves a phantom.
    let mut g = LineageGraph::new();
    let analysis = g.add_node(make_node(
        "analysis.report",
        "report",
        NodeType::Analysis,
        None,
        vec![],
    ));
    let phantom = g.add_node(make_node(
        "model.report",
        "report",
        NodeType::Phantom,
        None,
        vec![],
    ));

    assert_eq!(resolve_node_by_name(&g, "report").unwrap(), analysis);
    assert_eq!(resolve_node_by_name(&g, "model.report").unwrap(), phantom);
}

#[test]
fn test_lookup_looks_past_a_phantom_alias_for_a_real_node() {
    // A versioned model without SQL leaves a phantom aliased `model.report`,
    // which an earlier stage matches than the analysis label.
    let mut g = LineageGraph::new();
    let mut versioned = make_node(
        "model.report.v2",
        "report.v2",
        NodeType::Phantom,
        None,
        vec![],
    );
    versioned.aliases = vec!["model.report".to_string()];
    let phantom = g.add_node(versioned);
    let analysis = g.add_node(make_node(
        "analysis.report",
        "report",
        NodeType::Analysis,
        None,
        vec![],
    ));

    assert_eq!(resolve_node_by_name(&g, "report").unwrap(), analysis);
    assert_eq!(resolve_node_by_name(&g, "model.report").unwrap(), phantom);

    g.remove_node(analysis);
    assert_eq!(resolve_node_by_name(&g, "report").unwrap(), phantom);
}

#[test]
fn test_lookup_keeps_phantoms_at_one_stage_ambiguous() {
    let mut g = LineageGraph::new();
    for id in ["model.report.v1", "model.report.v2"] {
        let mut node = make_node(id, id, NodeType::Phantom, None, vec![]);
        node.aliases = vec!["model.report".to_string()];
        g.add_node(node);
    }

    let error = find_node_by_name(&g, "report").unwrap_err();
    assert!(matches!(
        error.downcast_ref::<DbtLineageError>(),
        Some(DbtLineageError::AmbiguousNodeName { candidates, .. })
            if candidates == &["model.report.v1", "model.report.v2"]
    ));
}

#[test]
fn test_lookup_holds_phantom_stages_until_a_real_node_or_the_end() {
    let mut g = LineageGraph::new();
    for id in ["model.report.v1", "model.report.v2"] {
        let mut node = make_node(id, id, NodeType::Phantom, None, vec![]);
        node.aliases = vec!["model.report".to_string()];
        g.add_node(node);
    }
    let mut first = make_node(
        "model.daily.v2",
        "daily.v2",
        NodeType::Phantom,
        None,
        vec![],
    );
    first.aliases = vec!["model.daily".to_string()];
    let first = g.add_node(first);
    // A later stage with only phantoms does not replace the first group.
    g.add_node(make_node(
        "model.pkg.daily",
        "daily",
        NodeType::Phantom,
        None,
        vec![],
    ));
    assert_eq!(resolve_node_by_name(&g, "daily").unwrap(), first);

    // Several phantoms at an earlier stage are not ambiguous when a later
    // stage has a real node.
    let analysis = g.add_node(make_node(
        "analysis.report",
        "report",
        NodeType::Analysis,
        None,
        vec![],
    ));
    assert_eq!(resolve_node_by_name(&g, "report").unwrap(), analysis);
}

#[test]
fn test_lookup_of_a_kind_considers_only_that_kind() {
    let mut g = LineageGraph::new();
    g.add_node(make_node(
        "analysis.report",
        "report",
        NodeType::Analysis,
        None,
        vec![],
    ));
    g.add_node(make_node(
        "seed.report",
        "report",
        NodeType::Seed,
        None,
        vec![],
    ));
    assert_eq!(
        find_node_of_kind(&g, NodeType::Model, "report").unwrap(),
        None
    );

    let phantom = g.add_node(make_node(
        "model.report",
        "report",
        NodeType::Phantom,
        None,
        vec![],
    ));
    g.add_node(make_node(
        "source.raw.report",
        "raw.report",
        NodeType::Phantom,
        None,
        vec![],
    ));
    assert_eq!(
        find_node_of_kind(&g, NodeType::Model, "report").unwrap(),
        Some(phantom)
    );

    let model = g.add_node(make_node(
        "model.shop.report",
        "report",
        NodeType::Model,
        None,
        vec![],
    ));
    assert_eq!(
        find_node_of_kind(&g, NodeType::Model, "report").unwrap(),
        Some(model)
    );
    assert_eq!(
        find_node_of_kind(&g, NodeType::Model, "analysis.report").unwrap(),
        None
    );
}

#[test]
fn test_analyses_shadowed_by_a_model_of_the_same_name() {
    let mut g = LineageGraph::new();
    let model = g.add_node(make_node(
        "model.orders",
        "orders",
        NodeType::Model,
        None,
        vec![],
    ));
    let analysis = g.add_node(make_node(
        "analysis.orders",
        "orders",
        NodeType::Analysis,
        None,
        vec![],
    ));
    g.add_node(make_node(
        "seed.orders",
        "orders",
        NodeType::Seed,
        None,
        vec![],
    ));

    assert_eq!(
        analyses_shadowed_by(&g, "orders", model),
        ["analysis.orders"]
    );
    assert!(analyses_shadowed_by(&g, "model.orders", model).is_empty());
    assert!(analyses_shadowed_by(&g, "orders", analysis).is_empty());
}

#[test]
fn test_lookup_keeps_analysis_and_other_real_node_ambiguous() {
    let mut g = LineageGraph::new();
    g.add_node(make_node(
        "analysis.orders_summary",
        "orders_summary",
        NodeType::Analysis,
        None,
        vec![],
    ));
    g.add_node(make_node(
        "seed.orders_summary",
        "orders_summary",
        NodeType::Seed,
        None,
        vec![],
    ));

    let error = find_node_by_name(&g, "orders_summary").unwrap_err();
    assert!(matches!(
        error.downcast_ref::<DbtLineageError>(),
        Some(DbtLineageError::AmbiguousNodeName { candidates, .. })
            if candidates == &["analysis.orders_summary", "seed.orders_summary"]
    ));
}
