# dlin

[![Crates.io](https://img.shields.io/crates/v/dlin)](https://crates.io/crates/dlin)
[![PyPI](https://img.shields.io/pypi/v/dlin-cli)](https://pypi.org/project/dlin-cli/)
[![Ask DeepWiki](https://deepwiki.com/badge.svg)](https://deepwiki.com/eitsupi/dlin)

dbt model lineage CLI. Parses SQL files directly or reads a compiled `manifest.json`. No Python required.

Works for developers navigating live SQL files, analysts exploring a shared manifest, AI agents via CLI prompt or MCP server, and CI pipelines.

Column-level lineage (`dlin column upstream` / `dlin column downstream`) requires a compiled `manifest.json`.

## Motivation

When I edited dbt models in VS Code, [dbt Power User](https://marketplace.visualstudio.com/items?itemName=innoverio.vscode-dbt-power-user) was my go-to companion for navigating lineage. AI agents have no such companion. I watched them `grep` through dbt projects to find model dependencies. It works, but they end up calling `grep` repeatedly and relying on fragile string matching to piece together `ref()` and `source()` relationships.

dlin is designed to fill that gap: a CLI tool that lets AI agents understand a dbt project's structure without falling back to `grep`. It is equally useful for humans, and its stdin/stdout interface makes it easy to combine with `jq`, `git diff`, and other CLI tools.

To replace `grep`, speed and size matter. dlin is a small, self-contained binary with no runtime dependencies. It parses SQL directly, interprets the Jinja that selects dependencies without Python, parallelizes file I/O, and caches manifest and column-lineage analysis.

The key idea behind dlin is that finding the right models fast is what matters most. The hard part for agents is knowing which models to look at in the first place. dlin focuses on making model-level lineage fast and provides column-level lineage for deeper analysis.

## Install

### Cargo (Rust)

```sh
cargo install dlin
```

### pip / uv (Python)

For convenience, dlin is also available as a Python package. The installed binary is native and does not require Python at runtime.

```sh
pip install dlin-cli   # or: uv tool install dlin-cli
```

### GitHub Releases

Pre-built binaries for Linux, macOS, and Windows are available on the [Releases](https://github.com/eitsupi/dlin/releases) page. You can also use the installer scripts:

macOS / Linux:

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/eitsupi/dlin/releases/latest/download/dlin-installer.sh | sh
```

Windows (PowerShell):

```powershell
powershell -ExecutionPolicy Bypass -c "irm https://github.com/eitsupi/dlin/releases/latest/download/dlin-installer.ps1 | iex"
```

## Quick start

```sh
# Full lineage graph
dlin graph -p path/to/dbt/project

# Downstream impact analysis
dlin impact orders

# List models as JSON
dlin list -o json --json-fields unique_id,file_path

# Pipe changed files into lineage
git diff --name-only main | dlin graph -o json
```

## Source modes

dlin supports two source modes for model-level commands.

**SQL parse mode (default)** is for developers editing a live dbt project. It interprets the Jinja in SQL files and in YAML dependency expressions to find `ref()` and `source()` calls without waiting for `dbt compile`, so model-level lineage quickly identifies the related models. Read the relevant SQL for exact transformation behavior.

**Manifest mode** (`--source manifest`) is for analysts or agents analyzing compiled state rather than editing live SQL. A developer compiles once and shares `manifest.json`; users explore the resolved graph without SQL or Python. Use column-level lineage when a field-level trace is needed; it requires the compiled manifest.

```sh
# SQL parse mode: reads SQL files directly (default)
dlin graph orders

# Manifest mode: reads manifest.json only
dlin graph orders --source manifest
dlin summary --source manifest
```

For model-name inputs, `manifest.json` is the only file needed in manifest mode. File-path inputs (e.g. `models/foo.sql`) fall back to standard dbt directory layout when `dbt_project.yml` is absent, which may not match projects with custom path configuration. (`check-manifest` always requires a full project.)

### Limitations of SQL parse mode

- `var()` resolves from `vars.yml` or `dbt_project.yml`, then its default (`--vars` CLI overrides not supported). Entries scoped to the root project take precedence over global entries. A selected Jinja string is rendered when called
- `env_var()` uses its default and never reads the environment. A different value at run time can select a different dependency or branch than the one shown
- Values known only at run time (`target`, `env_var()` without a default, `run_query()` results) do not select dependencies; `execute` is false, as when dbt parses the project
- SQL mode resolves macros from the root project and installed packages identified by a dependency declaration or lockfile. Run `dbt deps` to install missing packages. As in dbt, unqualified calls, also inside a package macro, are looked up in the root project. Explicit `adapter.dispatch(name, namespace)` follows the root project's `dispatch.search_order` and resolves a project macro when each possible implementation is equivalent and the search always has a fallback. The search considers project and package prefixes even for adapters outside the Fusion index. Equivalent definitions have the same parameters, defaults and parsed body. For SQL emitted directly by a model, dlin also checks whether different implementations only generate SQL. A custom adapter can inherit several prefixes, so dlin leaves a dispatch gap if an expression needs more than one adapter-dependent choice. It also keeps the gap if a candidate can add dependencies, change configuration or use an unsupported operation. This check does not apply to values captured for later use. For a namespace outside the root project and its dependencies, dlin can select a root default after ruling out earlier candidates using the bundled registrations from the audited dbt Fusion revision. When choosing an implementation relies on the absence of a higher-priority bundled registration, calling it includes the recovered edges and marks the node partial with a `bundled_dispatch_assumption` reason. dlin knows the dependency effects of a few of dbt's internal macros: `type_string`, `type_timestamp`, `type_int`, `concat`, `hash`, `replace`, `length`, `position`, `right`, `split_part` and `safe_cast`. An unqualified call such as `type_string()` uses a macro of that name in the root project if there is one. `dbt.type_string()` and `adapter.dispatch('type_string', 'dbt')` dispatch in the `dbt` namespace: the root project, or the `search_order` configured for `dbt`, comes before the macros dbt bundles. When the bundled macros are reached, their result is an unknown SQL fragment, and the dependencies in the arguments are kept. Their implementations were audited for every adapter bundled with dbt Fusion at a fixed revision, but another version of dbt or another adapter may select one that is not, so the call leaves a `bundled_macro` reason. A root macro named `abs` can intercept a call inside Fabric's `split_part`. For `safe_cast`, dlin checks the adapter helpers, dispatches to `cast` and `string_literal`, and whether methods on arguments or array elements could invoke a macro. If an override or an unknown argument prevents these checks, dlin keeps an `unsupported_macro_namespace` reason. The two assumptions about the fixed revision are accepted separately: `--accept-gap bundled_macro:dbt` for the audited implementations and `--accept-gap bundled_dispatch_assumption:dbt` for the absent registrations. Calls that reach other internal macros or require an adapter-specific choice can leave nodes partial (see [Completeness of model-level dependencies](#completeness-of-model-level-dependencies)).
- Generic test IDs are dlin-specific (e.g. `test.not_null.orders.order_id`) and do not match dbt's naming; use manifest mode when exact test IDs matter

When these limitations matter, use `--source manifest`.

### Disabled nodes

dlin leaves out models and other nodes that dbt does not build. In SQL mode it evaluates the `enabled` config of each node as dbt Fusion does. The value starts as `true`, then the configs of `dbt_project.yml` for its kind apply from the project down to the node's directories and name, then its YAML config, then the `config()` calls in its SQL. A deeper level can enable a node that a higher one disables. In YAML, write `true` or `false`: as in dbt Fusion, `yes` and `on` are strings, which disable a node. `dbt_project.yml` is rendered with the vars of `vars.yml` only, as in dbt.

| Kind | Key in `dbt_project.yml` | Path below the project | YAML and SQL configs |
| --- | --- | --- | --- |
| Model | `models:` | directories, name, version (`v1`) | The model, its version, SQL |
| Seed | `seeds:` | directories, name | The seed |
| Snapshot | `snapshots:` | directories, file name if it is defined in SQL, name | The snapshot, SQL |
| Source table | `sources:` | directories of the YAML file, source, table | The source, the table |
| Analysis | `analyses:` | directories, name | The analysis, SQL |
| Exposure | `exposures:` | directories of the YAML file, name | The exposure |
| Singular test | `data_tests:` or `tests:` | directories, name | The `data_tests:` entry, SQL |
| Generic test | `data_tests:` or `tests:` | directories of the YAML file, name | The test |

In SQL, a `config()` call whose `enabled` is false in Jinja (`false`, `''` or `none`) stops rendering: a later call cannot enable the node again, and the `ref()` and `source()` calls after it are not dependencies. A string such as `'false'` does not stop rendering. It sets the value, which is true only for `true` in any case. A `config()` call without `enabled` sets the value the node had before its SQL.

- A disabled node is not in the graph. The tests of a disabled model or source are left out, as are tests that always reference a disabled node, such as a `relationships` test. A test that references one only under a condition dlin cannot evaluate is kept, and the reference has a `disabled_ref` or `disabled_source` reason. A disabled model can share its name with an enabled one, as dbt allows.
- An exposure that always references a disabled or missing node is left out with a warning, as in dbt Fusion. It is kept with a reason if dbt may find the missing node where dlin does not look: in a package, a Python model or a file dlin could not read.
- A `ref()` or `source()` that selects only a disabled node is kept as an unresolved reference with a `disabled_ref` or `disabled_source` reason. dbt fails to parse such a project, but dlin reports it so that a project being edited can still be explored. When the latest version of a model is disabled, an unversioned `ref()` selects it, not an earlier version.
- When the config depends on a value known only at run time, such as `target`, or on a `var()` without a value or default, the node is kept with its dependencies and its JSON has `"enablement": {"status": "unknown", "reasons": [...]}`. dbt Fusion disables a model whose `var()` has no value, but dlin keeps it, since the value can be given on the command line. An `enablement_summary` warning and `dlin summary` count these nodes.
- `env_var()` is unknown here even with a default, since another environment can set the variable. Its default still selects the dependencies, as elsewhere.
- A macro or call that dlin does not follow, such as one from a package that is not installed or an adapter dispatch, may call `config()`. dlin assumes that it does not disable the node, but it may enable one: a node disabled before such a call is unknown, not left out, unless a later `config()` call disables it.
- A file or YAML entry of a disabled node given as input is skipped with a warning.
- dlin does not work out the name dbt gives a generic test with arguments, such as `relationships`. A config in `dbt_project.yml` for that one name is not applied, unless the test sets its own `name`.

In manifest mode, dbt has already moved disabled nodes out of `nodes`. dlin also leaves out a node of `nodes` whose config has `enabled: false`, such as a test of a disabled model.

## AI agent integration

### CLI approach

Recommended for developers with access to a live dbt project. Works with SQL parse mode (no `dbt compile` needed) as well as manifest mode.

Install dlin and add the following to your `AGENTS.md`, `CLAUDE.md`, or system prompt:

````md
## dbt project structure analysis

Use `dlin` to explore dbt model dependencies.
Do NOT grep/cat/find through SQL files.

```bash
dlin summary                                           # Project overview (start here)
dlin graph <model> -u 2 -d 1 -q                        # Upstream/downstream lineage
dlin impact <model>                                    # Downstream impact with severity
dlin list -o json --json-fields unique_id,sql_content  # Read SQL content
git diff --name-only main | dlin graph -q              # Lineage of changed files
```

For full option reference: `dlin --help`, `dlin graph --help`, etc.
````

The key line is **"Do NOT grep/cat/find through SQL files"**. Without it, agents default to familiar tools. `dlin --help` is designed for tool discovery, so the prompt can stay minimal.

### MCP server (experimental)

For analysts and agents who work from a distributed `manifest.json` without access to the full project. Runs in manifest mode only.

`dlin mcp` exposes a stdio MCP server that AI assistants supporting MCP can connect to directly.

```sh
dlin mcp --manifest-path path/to/manifest.json
```

Tools return compact JSON as a single text result. Use `get_project_summary` to check manifest freshness and loading diagnostics. Lineage and impact results distinguish confirmed paths from possible paths and show where analysis could not continue. Request `detail: "full"` for paths and evidence, or follow `page.next_cursor` with the same query for more rows. Use `include_sql: true` with `find_nodes` to request compiled SQL.

The SQL dialect for column lineage is detected from the manifest's `adapter_type`; `--dialect` overrides it. Requires a compiled `manifest.json` (`dbt compile`).

## Features

- **SQL parse mode**: single binary, no Python, no `manifest.json` needed for model-level lineage
- **Manifest mode**: works from `manifest.json` alone; useful for analysts or agents without a full project checkout
- **MCP server** (experimental): `dlin mcp` serves lineage data via stdio MCP for direct AI assistant integration
- **Recursive upstream / downstream**: `-u N` / `-d N` to control traversal depth
- **Impact analysis with severity**: `dlin impact` scores downstream nodes and flags exposure reachability
- **Composable**: stdin accepts model names or file paths; pipe with `jq`, `dlin list`, `git diff`, etc.
- **Agent-friendly**: `--error-format json` emits structured `{"level","what","why","hint"}` on stderr; `--help` is designed for tool discovery
- **Column-level lineage**: traces columns across models with transformation classification, reports partial results, where tracing stopped and the assumptions it relied on; requires `manifest.json`

## Mermaid diagrams

dlin outputs Mermaid flowcharts that render natively on GitHub, GitLab, Notion, and other Markdown environments.

### Simplified graphs with `--collapse`

Automatically remove intermediate nodes to see just the endpoints (nodes with no predecessors or no successors); everything in between becomes transitive "(via N)" edges:

```sh
# Collapse intermediate models; only endpoints remain
dlin graph --collapse -o mermaid

# Focal mode: keep only sources, exposures, and specified focus models
# (ignores BFS window pseudo-endpoints; works best with -u/-d limits)
dlin graph orders --collapse=focal -u 3 -o mermaid
```

```mermaid
flowchart LR
    exposure_weekly_report>"weekly_report"]
    model_combined_orders["combined_orders"]
    model_order_summary["order_summary"]
    source_raw_customers(["raw.customers"])
    source_raw_orders(["raw.orders"])
    source_raw_payments(["raw.payments"])

    source_raw_customers ==>|"exposure (via 2)"| exposure_weekly_report
    source_raw_orders ==>|"exposure (via 3)"| exposure_weekly_report
    source_raw_orders -.->|"source (via 1)"| model_combined_orders
    source_raw_orders -.->|"source (via 1)"| model_order_summary
    source_raw_payments ==>|"exposure (via 3)"| exposure_weekly_report
    source_raw_payments -.->|"source (via 1)"| model_order_summary

    classDef model fill:#4A90D9,stroke:#333,color:#fff
    classDef source fill:#27AE60,stroke:#333,color:#fff
    classDef exposure fill:#E74C3C,stroke:#333,color:#fff
    class exposure_weekly_report exposure
    class model_combined_orders model
    class model_order_summary model
    class source_raw_customers source
    class source_raw_orders source
    class source_raw_payments source
```

Positional focus models are always preserved during collapse, so `dlin graph orders --collapse` keeps `orders` even if it would otherwise be intermediate.

### Pipe to build focused diagrams

Combine `dlin list`, `jq`, and `dlin graph` to extract exactly the nodes you want:

```sh
# Staging models → 1 hop downstream, models only, grouped by directory
dlin list -s 'path:models/staging' -o json | jq -r '.[].label' |
  dlin graph -d 1 --node-type model --group-by directory -o mermaid
```

```mermaid
flowchart LR
    subgraph models_marts["models/marts"]
        model_combined_orders["combined_orders"]
        model_customers["customers"]
        model_order_summary["order_summary"]
        model_orders["orders"]
    end
    subgraph models_staging["models/staging"]
        model_stg_customers["stg_customers"]
        model_stg_online_orders["stg_online_orders"]
        model_stg_orders["stg_orders"]
        model_stg_payments["stg_payments"]
        model_stg_retail_orders["stg_retail_orders"]
    end

    model_orders -->|ref| model_customers
    model_stg_customers -->|ref| model_customers
    model_stg_online_orders -->|ref| model_combined_orders
    model_stg_orders -->|ref| model_order_summary
    model_stg_orders -->|ref| model_orders
    model_stg_payments -->|ref| model_order_summary
    model_stg_payments -->|ref| model_orders
    model_stg_retail_orders -->|ref| model_combined_orders

    classDef model fill:#4A90D9,stroke:#333,color:#fff
    class model_combined_orders model
    class model_customers model
    class model_order_summary model
    class model_orders model
    class model_stg_customers model
    class model_stg_online_orders model
    class model_stg_orders model
    class model_stg_payments model
    class model_stg_retail_orders model
```

### Column names in nodes with `--show-columns`

Add `--show-columns` to include column names inside Mermaid node labels, useful for understanding what each model produces at a glance:

```sh
dlin graph orders -u 1 -d 0 --show-columns --node-type model,source -o mermaid
```

```mermaid
flowchart LR
    model_orders["orders<br/>---<br/>order_id, customer_id, order_date, status, total_amount, payment_method"]
    model_stg_orders["stg_orders<br/>---<br/>order_id, customer_id, order_date, status"]
    model_stg_payments["stg_payments<br/>---<br/>payment_id, order_id, amount, payment_method"]

    model_stg_orders -->|ref| model_orders
    model_stg_payments -->|ref| model_orders

    classDef model fill:#4A90D9,stroke:#333,color:#fff
    class model_orders model
    class model_stg_orders model
    class model_stg_payments model
```

Combines well with `--collapse` to show rich detail on fewer endpoint nodes.

### Other graph options

```sh
dlin graph orders -u 2 -d 1                            # focus on specific model
dlin graph -o mermaid --collapse --show-columns        # columns in collapsed nodes
dlin graph orders --collapse=focal -u 3 -o mermaid    # focal: sources + exposures + orders
dlin graph -o mermaid --group-by directory             # group by directory
dlin graph -o mermaid --direction tb                   # top-to-bottom layout
dlin graph --node-type source,exposure                 # filter by node type
dlin graph -o dot | dot -Tsvg > out.svg                # Graphviz rendering
```

Output formats: ASCII (default), JSON, Mermaid, Graphviz DOT, Plain, SVG, HTML.

## Column-level lineage

`dlin column upstream` and `dlin column downstream` trace columns across models. They require a compiled `manifest.json`, so run `dbt compile` first. When a column cannot be traced completely, for example because of SQL syntax that is not supported yet or `SELECT *` over a relation whose columns are not known, the result is marked partial and says where and why tracing stopped instead of guessing; see [Known limitations](#known-limitations).

Output is JSON by default; `-o plain` is easier to read, and `-o mermaid` / `-o dot` draw diagrams.

```sh
# Where does each output column of orders come from?
dlin column upstream orders -o plain

# What downstream columns are affected if stg_orders.order_id changes?
dlin column downstream stg_orders --column order_id

# Mermaid flowchart
dlin column upstream customers -o mermaid
dlin column downstream stg_orders --column order_id -o mermaid

# Specific columns only
dlin column upstream orders --column order_id --column status

# Verify manifest freshness before querying
dlin check-manifest && dlin column upstream orders
```

### Column upstream

Traces each output column of a model back to its source columns, following references across intermediate models. Output columns are listed in SQL order; duplicate names and identifier quoting are kept.

```sh
dlin column upstream customers --column order_count --column lifetime_value -o plain
```

```
customers (2 columns listed: 2 complete, 0 partial)
  order_count     →  raw.orders.id → stg_orders.order_id → orders.order_id (aggregation)
                       boundary: external relation at stg_orders.order_id for customers.order_count: raw.orders (source, policy: snapshot unsupported; seed external)
  lifetime_value  →  raw.payments.amount → stg_payments.amount → orders.total_amount (aggregation)
                       boundary: external relation at stg_payments.amount for customers.lifetime_value: raw.payments (source, policy: snapshot unsupported; seed external)
  assumes yaml:source.clp.raw.orders (YAML columns taken as exhaustive): order_count
  assumes yaml:source.clp.raw.payments (YAML columns taken as exhaustive): lifetime_value
```

Each column's lineage is `complete`, or `partial` when some contributions could not be resolved. A partial column keeps its known sources and lists the unresolved parts with a reason (for example a column hidden behind an unexpanded `SELECT *`, an ambiguous name, or unsupported syntax).

When an unexpanded star may also provide a column name, the unresolved binding is nonfatal. A known ambiguity still produces exit code 1.

A `boundary` line says where tracing stopped and why. Reaching a source, seed or other external relation, or a constant, is a legitimate end. A model that failed analysis, a missing definition, a cycle, an ambiguous model name or a snapshot is an incomplete stop, and the column stays partial.

An `assumes` line names a schema the result relies on without proof. By default, a column list declared in YAML is taken as the full list of columns, and the line shows which conclusions depend on that.

Transformation types: `direct`, `aggregation`, `expression`, `cast`, `conditional`, `unknown`.

### Column downstream

Finds the downstream models and columns whose values depend on a column.

```sh
dlin column downstream stg_payments --column amount -o mermaid
```

```mermaid
flowchart LR
  subgraph sg0["customers"]
    n0_0["lifetime_value"]
  end
  subgraph sg1["order_enriched"]
    n1_0["amount"]
  end
  subgraph sg2["orders"]
    n2_0["total_amount"]
  end
  subgraph sg3["stg_payments"]
    n3_0["amount"]
  end

  n3_0 -->|"value direct"|n2_0
  n2_0 -->|"value aggregation"|n0_0
  n3_0 -->|"value direct"|n1_0
```

`stg_payments.amount` flows directly into `orders.total_amount` and `order_enriched.amount`, and `orders.total_amount` is aggregated into `customers.lifetime_value`.

Results are split into `confirmed` impacts, `possible` impacts reached through a finite set of candidates (such as an ambiguous name), and an `exploration` status that says whether the search was complete. No impact is concluded only when nothing is confirmed or possible and the exploration is complete. Only value dependencies are reported; columns used only in filter predicates and join conditions (row dependencies) are not collected yet.

### Performance benchmark

Correctness-gated medians from the synthetic scalability run (10 runs after 2 warmups, 60-second timeout per run):

| Workload | dlin 0.3.0-rc.2, no cache / warm cache | [Parrant 0.21.1](https://pypi.org/project/parrant/0.21.1/) | [dbt-meta 0.3.10](https://pypi.org/project/dbt-meta/0.3.10/) with `sqlglot[c]`, build + query |
| --- | ---: | ---: | ---: |
| Volume, 100,150 columns, single upstream | 76.2 ms / 74.6 ms | 24.5 s | build >60 s timeout; query not run |
| Deep 64, single upstream | 87.2 ms / 54.5 ms | 823 ms | 1.42 s + 341 ms |
| Fan-out 128, downstream | 59.7 ms / 31.2 ms | 1.14 s | 2.51 s + 346 ms |
| Wide 200 columns × 8 models, single upstream | 47.0 ms / 22.3 ms | 813 ms | 4.89 s + 339 ms |

These synthetic results use artifacts derived from the real dbt fixture. Each time is a separate process, so it includes reading the artifacts. dlin "no cache" uses `--no-cache` and includes SQL analysis; "warm cache" reuses a cache filled once by the same query. Parrant has no persistent cache and includes parsing. dbt-meta builds a lineage artifact once and then queries it, so its end-to-end time is build plus query; for repeated queries over one build, compare its query time with dlin's warm cache. They are not a general ranking; see the [full results and reproduction](benchmarks/column-lineage/results/published/scalability/summary.md).

### Known limitations

- **Requires `dbt compile`**: no SQL parse mode fallback; manifest with compiled SQL is always needed
- **Value dependencies only**: row dependencies (filter predicates, join conditions) are not collected
- **Partial results**: `SELECT *` over relations without known columns, unsupported syntax and ambiguous names leave lineage partial. In JSON, check `output.columns[].lineage.status`, `output.columns[].lineage.unresolved[]`, `output.shape` and `boundaries[]`; `errors[]` holds diagnostics such as parse failures
- **Nested field precision**: a STRUCT field is traced to the inputs of that field when the SQL that builds the STRUCT is in the same query. Across dbt model boundaries, and through `CAST`, `CASE`, set operations, array subscripts or `UNNEST` of an array built elsewhere, lineage follows the containing column as a whole. For example, tracing `s.x` from a model that reads `s` from another model includes the inputs of `s.y`, even when the result is `complete`
- **YAML column lists are assumed complete**: when a YAML column list is used as a schema, it is treated as exhaustive; results that rely on this cite it in `evidence[]` and show an `assumes` note in plain, Mermaid and DOT output
- **Dialect**: auto-detected from the manifest's `adapter_type`; pass `--dialect` to override
- **Cache**: results are cached in `.dlin_cache/` (`--no-cache` and `--refresh-cache` control it)

## Key subcommands

For `graph`, `list`, and `impact`, an exact unique ID takes precedence. A short name prefers existing nodes over unresolved references, and models when other node types share the name. If multiple candidates remain, the command reports their IDs and asks you to specify one. `--node-type` filters the output, and `--select` matches a set of nodes.

SQL files under `analysis-paths` are nodes of type `analysis`, with IDs such as `analysis.<name>` in SQL mode and `analysis.<package>.<name>` in manifest mode. Their `ref()` and `source()` calls are dependencies, but `ref()` never resolves to an analysis, as in dbt. Unlike `dbt ls`, the default output includes analyses; use `--node-type` to leave them out. Column lineage does not cover them. To select an analysis that shares its name with a model, use its unique ID; the short name selects the model and warns about the analysis.

Focused SQL graph queries can report `exploration.status: "incomplete"` with upstream `gaps`. Consumer gaps give the node ID, its shortest depth from a focus, and the reasons. Consumers at the depth limit are excluded. Project gaps include skipped inputs and have no consumer or depth. Output filters do not hide diagnostics. Text formats summarize gaps on stderr, with details under `--verbose`.

MCP `get_lineage` uses the same format. Manifest queries use the declared dependencies. The absence of `exploration` does not prove completeness.

An SQL file path selects the node with that file path by unique ID, even when other packages have a model with the same name. A file of `{% snapshot %}` blocks selects each of its snapshots. If nodes of several packages share the path, dlin reports their IDs so you can select one. YAML paths expand to the resources they describe. An entry under `models:`, `seeds:`, `snapshots:`, `analyses:`, `data_tests:` or `exposures:` selects only a node of that kind, and is skipped with a warning when there is none. `models:` also selects an unresolved model reference, such as a declared version whose SQL file is missing. Entries that have no node, such as `macros:` and `unit_tests:`, select nothing. Paths outside the project's dbt files are ignored. When paths are given but they yield no node name or ID, as when `git diff` lists only other files or a YAML file with only `macros:`, the command fails instead of showing the whole project; `graph` and `list` show everything only when run without inputs. An empty pipe counts as no input, so check that `git diff` printed something if that matters. Plain output gives names, which do not tell apart nodes that share one; to pass nodes to another command, take `unique_id` from JSON output, for example with `jq -r '.nodes[].unique_id'` for `graph` or `jq -r '.[].unique_id'` for `list`.

### `list`

```sh
dlin list                                                   # all models and sources
dlin list orders -o json --json-fields unique_id,file_path  # specific model as JSON
dlin list --node-type source                                # sources only
```

### `impact`

By default, impact reports every downstream node type except tests. A test is the end of a path in dbt: nothing can `ref()` it, so it never leads to another node. Use `--node-type` to choose the types to report, such as `--node-type model,test` or `--node-type test`; it replaces the default. MCP `get_impact` takes the same selection as a `node_types` array. Paths and distances still pass through nodes of any type.

Reports include the effective `node_types`. In JSON, each of `affected_models`, `affected_tests`, and `affected_exposures` is null when its type is outside the selection. Other types, such as analyses, have no count of their own; count them in `impacted_nodes`. Analyses have low severity, as tests do, because a normal build does not create a relation for them. `overall_severity` is null when no selected node was reached. Exposure paths are reported only when exposures are selected.

```sh
$ dlin impact orders
Impact Analysis: orders
==================================================
Node Types: model, source, seed, snapshot, exposure, semantic_model, metric, saved_query, analysis
Overall Severity: CRITICAL

Summary:
  Affected models:    1
  Affected tests:     out of scope
  Affected exposures: 1

Impacted Nodes:
  [critical] weekly_report (exposure, distance: 1)
  [high    ] customers (model, distance: 1) [models/marts/customers.sql]
```

### Completeness of model-level dependencies

dlin reports where it could not analyse the model-level dependencies (`ref()`, `source()`, tests, exposures), so a program can tell whether a result may be missing something.

- **Each node** has `dependency_analysis` in `list` JSON (by default), in `graph` JSON (with `--json-full` or `--json-fields dependency_analysis`) and in `impact` JSON. Its `status` is `complete` or `partial`; `unresolved` lists a typed reason for each part that could not be analysed. `complete` means that, under dlin's evaluation rules, no part was left unresolved. In particular, `env_var()` is evaluated with its default, so a different value at run time can select another dependency; check run-time dependencies with a manifest generated for that environment.
- **Each impact report** has `exploration`, which says whether the reached nodes can be missing a node. It is `complete` when there are no gaps that could hide a node of a selected type. Node-level gaps come from unreached targets or their unreached dependencies. Skipped inputs and project-wide unassessed scopes still count. Otherwise `gaps` lists why. An empty `exploration` means the search did not run, as for an input that is an unresolved reference. Manifest mode takes the manifest's dependencies as they are, so its exploration is always incomplete with `not_assessed` (`manifest_dependencies`).
- `complete` concerns the reached set only. It does not confirm that each reached node is affected, nor the distances or paths. It is relative to the project and the paths it configures: a configured path that does not exist is a warning, not a gap.
- A node whose analysis is `complete` says nothing about the project as a whole: an input that could not be read is not attributed to any node. Do not conclude that a project is fully analysed because every listed node is `complete`.
- A reason states that something was not analysed, not that a dependency is missing.

On stderr, a command that builds the graph prints, once and before any filtering:

- at most one configuration warning, such as a path in `dbt_project.yml` that does not exist;
- one `enablement_summary` when the `enabled` config of some nodes is not known (see [Disabled nodes](#disabled-nodes));
- one `dependency_analysis_summary` when any node has reasons or any project gap remains. It counts the whole project: `partial_nodes` (as in node JSON), `not_assessed_nodes` (the partial nodes whose only reasons are `not_assessed`), reasons by type and namespace, and project gaps. It is a warning when a node is partially analysed or an input was skipped, and info when only scopes are not assessed, as in manifest mode. It is not the exploration of any impact report.

`--verbose` adds one diagnostic per reason, with its node and call site, one per node whose `enabled` config is not known, one per project gap, and the info diagnostics for default paths that do not exist. `--quiet` suppresses all of them. With `--error-format json`, these diagnostics carry a `code` and typed fields next to `level`, `what`, `why` and `hint`; read the code and the fields, not the text.

#### Using impact in CI

To accept "no impact" only when it is proved, check `proves_no_impact`, not only an empty `impacted_nodes`. It requires an empty `impacted_nodes` and a complete model dependency exploration. The proof covers only the report's `node_types`, which exclude tests by default; add `--node-type` if your check must cover tests too, and check `node_types` so that a change of default cannot narrow your check:

```sh
dlin impact orders -o json -q > impact.json && jq -e --arg id model.orders '
  length == 1
  and (.[0] | .source_node.unique_id == $id
      and .node_types == ["model", "source", "seed", "snapshot", "exposure",
                          "semantic_model", "metric", "saved_query", "analysis"]
      and .proves_no_impact == true)
' impact.json
```

The MCP `proves_no_impact` field has the same meaning. Checking `source_node.unique_id` catches an input that did not resolve to the node you meant; with several inputs, check that the reports are for exactly the inputs you expect, then check each one. `impact` succeeds when at least one input is found and no input is ambiguous. Its exit code does not depend on completeness.

You may decide, after checking them, that some reasons do not hide a dependency in your project. To proceed despite them, give each checked rule as `--accept-gap CODE:NAMESPACE`. A rule accepts the reasons of that `code` naming exactly that `namespace` (case-sensitive); `CODE` is one of `bundled_macro`, `bundled_dispatch_assumption`, `unsupported_macro_namespace`, `unsupported_dispatch`, `package_macro_unavailable` and `package_not_installed`. Each report then has a `policy`:

```json
"policy": {
  "rules": [{"kind": "reason", "code": "unsupported_macro_namespace", "namespace": "dbt"}],
  "acceptable": true,
  "unaccepted_gaps": 0
}
```

`acceptable` is true when every gap of the model dependency exploration is accepted, so a complete exploration is acceptable without any rule. A gap is accepted only when it has reasons and every one of them matches a rule. `unaccepted_gaps` counts the gaps that are not; a gap with several reasons counts once. `rules` lists the effective rules, sorted and without duplicates, including those that matched nothing. A rule never accepts a skipped input, a missing package of the project (as opposed to a `package_not_installed` reason on a node), or a scope not assessed, so manifest mode is never acceptable. A report whose search did not run, as for an input that is an unresolved reference, is not acceptable either. The rules do not change `exploration` or `proves_no_impact`. For example, to proceed when nothing is reached and the only gaps are calls to dbt's macros and dispatches to `dbt_date`:

```sh
dlin impact orders -o json -q \
  --accept-gap bundled_macro:dbt \
  --accept-gap unsupported_macro_namespace:dbt \
  --accept-gap unsupported_dispatch:dbt_date > impact.json && jq -e --arg id model.orders '
  length == 1
  and (.[0] | .source_node.unique_id == $id
      and .node_types == ["model", "source", "seed", "snapshot", "exposure",
                          "semantic_model", "metric", "saved_query", "analysis"]
      and (.impacted_nodes | length == 0)
      and .policy.acceptable == true)
' impact.json
```

`--accept-gap` is for SQL mode. MCP `get_impact` reads a manifest, whose dependencies are not assessed, so it takes no rules and reports no `policy`.

Accepting gaps is a decision to take the risk; it does not prove that the change has no impact. The `namespace` is the name written in the call, not the package that owns the macro, so a namespace alone does not make a call safe. Before accepting a rule, check that the macro and the macros it calls read no `ref()` or `source()`, and that no argument, branch or dispatch inside them selects a dependency.

In the table, *miss* means the graph may lack a dependency, and *wrong edge* that an edge dlin kept may not be the one dbt uses.

| Reason `type` | Meaning | May | Check |
| --- | --- | --- | --- |
| `unresolved_ref`, `unresolved_source` | The target could not be resolved in the searched paths | miss | The name, or that its file is in a searched path |
| `disabled_ref` | A `ref()` selects only a disabled node (`target`); the edge goes to an unresolved reference, or is left out for an exposure | miss | The `enabled` config of the target |
| `disabled_source` | Like `disabled_ref`, for a `source()` of a disabled table | miss | The `enabled` config of the source |
| `invalid_dependency_call` | `ref()` or `source()` with arguments that are not valid | miss | The call |
| `generic_test_body_not_analyzed` | The body of a generic test macro is not analysed; its YAML arguments are evaluated, and may carry reasons of their own | miss | Whether the test macro reads other models |
| `unsupported_dependency_expression`, `dependency_target_missing` | An exposure `depends_on` entry that is not supported or names nothing | miss | The entry |
| `unresolved_var` | A `var()` without a value or default selects a dependency | miss, wrong edge | Set the variable or give a default |
| `cyclic_var_template` | A variable template reads a configured variable whose template is still rendering | miss, wrong edge | Break the cycle between variable templates |
| `runtime_value_unknown` | A value known only when dbt runs (`target`, `env_var()` without a default, `run_query()`, ...) selects a dependency | miss, wrong edge | A manifest generated for that environment |
| `unsupported_dispatch` | The implementation selected by `adapter.dispatch()` could not be determined | miss, wrong edge | The dispatched implementations |
| `package_not_installed` | The declared macro package is missing | miss | Run `dbt deps` |
| `package_macro_unavailable` | The installed macro or its ownership could not be resolved | miss, wrong edge | Check the package installation and macro paths |
| `bundled_macro` | A call of `macro` reaches the bundled implementations audited at a fixed dbt Fusion revision. `namespace` is always `dbt` | miss, wrong edge | That your dbt version and adapter select an implementation with the same dependencies |
| `bundled_dispatch_assumption` | A dispatch of `macro` selects a project macro because the bundled macros of a fixed dbt Fusion revision register no implementation before it. `namespace` is always `dbt` | miss, wrong edge | That your dbt version and adapter bundle no implementation of `macro` that comes first |
| `unsupported_macro_namespace` | A macro called through a namespace (`dbt_utils.star()`, `dbt.future_macro()`) is not analysed | miss, wrong edge | That macro, as described above |
| `unresolved_call` | A call whose callee could not be identified | miss, wrong edge | That the macro is defined in a searched path |
| `macro_reachability_unknown` | The macros a call can reach could not be determined | miss, wrong edge | Which macro the call selects |
| `unsupported_jinja_construct` | A Jinja construct the analysis does not model | miss, wrong edge | That part of the template |
| `jinja_render_failed` | The template could not be interpreted | miss, wrong edge | The template syntax |
| `analysis_limit_reached` | The analysis stopped at a recursion, parser, or work limit | miss, wrong edge | Check recursive macros and large or deeply nested variable templates |
| `unsupported_ref_package` | A `ref()` naming a package, resolved by name only | miss, wrong edge | That the edge goes to the intended node |
| `ambiguous_ref` | A `ref()` matching several nodes (`candidates`); the edge goes to one of them | miss, wrong edge | Rename one of them |
| `not_assessed` | The node's dependencies are not assessed at all (`scope`: `manifest_dependencies`, `semantic_dependencies`, or `phantom_dependencies` on phantom nodes, which is never a gap) | anything | |

A reason does not establish that an edge is wrong or that one is missing. Literal `ref()` calls under a condition dlin cannot evaluate still produce edges, so `impacted_nodes` may include nodes that are not affected.

A skipped input (`input_skipped`: a file that could not be listed, read or parsed) belongs to no node. Besides the dependencies it holds, it can change how names and macros resolve elsewhere, so it is included in impact and in focused graph queries that can traverse upstream.

## Filtering

```sh
dlin graph -s tag:finance,path:marts  # selector expressions (union)
dlin graph --node-type model,source   # filter by node type
```

## Credits

Hard fork of [dbt-lineage-viewer](https://github.com/sipemu/dbt-lineage-viewer) by Simon Muller (MIT license). The original focused on TUI-based exploration; dlin removes the TUI and targets non-interactive use: scripting, CI, and AI agents.

## License

MIT
