//! Contract gate:
//! all 64 tool names present in the registry, the back-compat memory tools
//! registered, export/import describe the runtime transfer, and the legacy
//! `redmine_*` names forbidden. Data-driven against the D3 registry
//! (name + description + schema) instead of grepping a source file.

use ibis_server::registry::{
    deprecation_of, resolve_tool_alias, schemas, spec_of, tool_description, MEMORY_TOOLS,
    TOOL_ALIASES, TOOL_ANNOTATIONS, TOOL_DEPRECATIONS, TOOL_SPECS,
};
use serde_json::{json, Value};

/// `TestToolContracts_TicketAndPRNamesPresent + the
/// authoritative list: every one of the 64 tools must be registered.
#[test]
fn tool_contracts_all_64_names_present() {
    let required: [&str; 64] = [
        // Project session & ingest (4)
        "init_project",
        "update_project_status",
        "sync_local_patch",
        "ingest_code",
        // Git credentials (1)
        "git_configure_credentials",
        // Memory (31)
        "provide_collaborative_memory",
        "save_reasoning_outcome",
        "memory_add",
        "memory_bootstrap_git_store",
        "memory_rebuild_git_notes",
        "as_of_project",
        "memory_search",
        "memory_list",
        "memory_review",
        "memory_promote",
        "memory_workstream_list",
        "memory_workstreams",
        "memory_expand",
        "memory_update",
        "memory_delete",
        "memory_history",
        "store_rule",
        "get_rules",
        "set_working_state",
        "get_working_state",
        "recent_failures",
        "why_changed",
        "load_session_context",
        "capture_observation",
        "capture_session_delta",
        "memory_consolidate",
        "memory_share",
        "memory_export",
        "memory_import",
        "ingest_design_note",
        "memory_insights",
        "knowledge_diff",
        // Code search (3)
        "ask_project",
        "analyze_blast_radius",
        "find_dead_code",
        // Settings (3)
        "settings_get",
        "settings_apply",
        "settings_open_ui",
        // Product health (1)
        "system_status",
        // Delegated agent runs (1)
        "agent_run",
        // Optimization (1)
        "optimize_knowledge",
        // Ticketing (15)
        "ticket_get_capabilities",
        "ticket_search",
        "ticket_search_my",
        "ticket_get",
        "ticket_create",
        "ticket_update",
        "ticket_add_comment",
        "ticket_assign",
        "ticket_transition",
        "ticket_list_statuses",
        "ticket_search_users",
        "ticket_list_projects",
        "ticket_mark_resolved",
        "ticket_mark_closed",
        "ticket_reopen",
        // Repo PR (2)
        "repo_pr_create",
        "repo_pr_complete",
        // Logs (1)
        "analyze_logs",
    ];
    assert_eq!(required.len(), 64, "the authoritative list has 64 tools");
    assert_eq!(
        TOOL_SPECS.len(),
        64,
        "registry registers exactly 64 tools (found {})",
        TOOL_SPECS.len()
    );
    for name in required {
        assert!(
            spec_of(name).is_some(),
            "missing MCP tool registration for {name}"
        );
    }
    // Registry names are unique.
    let mut names: Vec<&str> = TOOL_SPECS.iter().map(|s| s.name).collect();
    let deduped = names.len();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), deduped, "duplicate tool registration");
}

/// `TestToolContracts_BackCompatNamesUnchanged: the two legacy memory
/// tools stay registered while the typed memory model is wired.
#[test]
fn tool_contracts_back_compat_names_unchanged() {
    for name in ["provide_collaborative_memory", "save_reasoning_outcome"] {
        assert!(
            spec_of(name).is_some(),
            "back-compat tool {name} must stay registered"
        );
    }
}

/// `TestToolContracts_ExportImportDescribeRuntimeTransfer: the
/// export/import descriptions carry the plugin-isolated ↔ personal ↔ server
/// transfer semantics.
#[test]
fn tool_contracts_export_import_describe_runtime_transfer() {
    for name in ["memory_export", "memory_import"] {
        let spec = spec_of(name).unwrap_or_else(|| panic!("{name} registered"));
        for want in ["plugin-isolated", "personal", "server"] {
            assert!(
                spec.description.contains(want),
                "export/import tool surface missing {want:?} in {name} description: {}",
                spec.description
            );
        }
    }
}

/// Legacy `redmine_*` tools are forbidden on the MCP surface gate).
#[test]
fn tool_contracts_legacy_redmine_names_forbidden() {
    for legacy in [
        "redmine_search_issues",
        "redmine_update_issue",
        "redmine_create_issue",
        "redmine_get_issue",
    ] {
        assert!(
            spec_of(legacy).is_none(),
            "legacy redmine_* tools should not be registered"
        );
    }
    // No registered name starts with the legacy prefix at all.
    for spec in TOOL_SPECS {
        assert!(
            !spec.name.starts_with("redmine_"),
            "legacy redmine_* tools should not be registered: {}",
            spec.name
        );
    }
}

/// Every registration carries a description and an reference-shaped schema:
/// `{"type":"object","properties":{…}}` with per-property
/// `{"description": …, "type": …}` (D3 byte-match shape).
#[test]
fn tool_contracts_schema_shapes() {
    for spec in TOOL_SPECS {
        assert!(
            !spec.description.is_empty(),
            "{} has an empty description",
            spec.name
        );
        let schema = schemas().get(spec.name).expect("schema cached");
        assert_eq!(schema["type"], "object", "{}", spec.name);
        let properties = schema["properties"].as_object().expect("properties object");
        assert_eq!(
            properties.len(),
            spec.properties.len(),
            "{} property count",
            spec.name
        );
        for (name, description, kind) in spec.properties {
            let prop = properties
                .get(*name)
                .unwrap_or_else(|| panic!("{}.{} property", spec.name, name));
            assert_eq!(prop["description"], *description, "{}.{}", spec.name, name);
            assert_eq!(prop["type"], kind.as_str(), "{}.{}", spec.name, name);
        }
    }
}

/// D3 byte-match spot checks against the original reference marshaling: property
/// names and object keys serialize sorted, and `required` is the empty
/// array the reference library emits for every tool (live reference probe, NG-A01).
#[test]
fn tool_contracts_schema_wire_shapes() {
    let schema = schemas().get("init_project").expect("init_project");
    let serialized = serde_json::to_string(schema).expect("serialize");
    // Sorted property order (branch < commit < origin_url < project_name).
    assert!(
        serialized.contains(
            r#""properties":{"branch":{"description":"Target branch","type":"string"},"commit""#
        ),
        "sorted reference property order: {serialized}"
    );
    // Top-level keys sorted: properties < required < type.
    assert!(serialized.starts_with(r#"{"properties":"#), "{serialized}");
    assert!(
        serialized.ends_with(r#","required":[],"type":"object"}"#),
        "{serialized}"
    );
    let value: Value = serde_json::from_str(&serialized).expect("valid JSON");
    assert!(
        value
            .get("required")
            .and_then(Value::as_array)
            .map(|r| r.is_empty())
            .unwrap_or(false),
        "the reference MCP library emits an empty required array on every input_schema"
    );

    // Boolean and number property shapes (memory_add confidence / dry_run).
    let memory_add = schemas().get("memory_add").expect("memory_add");
    assert_eq!(memory_add["properties"]["confidence"]["type"], "number");
    let bootstrap = schemas()
        .get("memory_bootstrap_git_store")
        .expect("bootstrap");
    assert_eq!(bootstrap["properties"]["dry_run"]["type"], "boolean");

    // Tools with no arguments expose an empty properties object
    // (settings_get / ticket_get_capabilities / memory_workstream_list).
    for name in [
        "settings_get",
        "ticket_get_capabilities",
        "settings_open_ui",
        "memory_workstream_list",
        "memory_workstreams",
    ] {
        let schema = schemas().get(name).expect(name);
        assert_eq!(
            schema["properties"].as_object().map(|p| p.len()),
            Some(0),
            "{name} has no properties"
        );
    }
}

/// WQ-9 T4.2: the additive dynamics arguments are present on the memory
/// surface, and the tool count stays 64 (one health tool).
#[test]
fn wq9_t42_dynamics_arguments_are_additive() {
    let schemas = schemas();
    let has = |tool: &str, arg: &str| -> bool {
        schemas
            .get(tool)
            .and_then(|schema| schema["properties"].as_object())
            .map(|properties| properties.contains_key(arg))
            .unwrap_or(false)
    };
    for (tool, arg) in [
        ("memory_add", "tier"),
        ("memory_add", "pin"),
        ("memory_add", "decay_rate"),
        ("memory_search", "tier"),
        ("memory_search", "min_weight"),
        ("memory_search", "include_dynamics"),
        ("memory_search", "session_id"),
        ("memory_list", "tier"),
        ("memory_update", "pin"),
        ("memory_update", "tier"),
        ("memory_update", "decay_rate"),
        ("load_session_context", "session_id"),
        ("capture_observation", "turn_id"),
        ("capture_observation", "anchor_refs"),
        ("memory_consolidate", "mode"),
        ("memory_consolidate", "cluster_id"),
        ("memory_export", "include_dynamics"),
        ("memory_import", "include_dynamics"),
    ] {
        assert!(has(tool, arg), "{tool}.{arg} is missing from the registry");
    }
    assert_eq!(TOOL_SPECS.len(), 64, "the surface stays at 64 tools");
}

/// WQ-13 B4: the scope-union query surface is additive — `scope` and
/// `include_archived` on `memory_search`/`memory_list`, no new tool, and the
/// old arguments keep their shape.
#[test]
fn wq13_b4_scope_union_arguments_are_additive() {
    let schemas = schemas();
    for tool in ["memory_search", "memory_list"] {
        let spec = spec_of(tool).unwrap_or_else(|| panic!("{tool} registered"));
        let mut names: Vec<&str> = spec.properties.iter().map(|(name, _, _)| *name).collect();
        names.sort_unstable();
        assert!(
            names.contains(&"scope"),
            "{tool}.scope is missing from the registry"
        );
        assert!(
            names.contains(&"include_archived"),
            "{tool}.include_archived is missing from the registry"
        );
        let schema = schemas.get(tool).expect("schema");
        assert_eq!(schema["properties"]["scope"]["type"], "string");
        assert_eq!(schema["properties"]["include_archived"]["type"], "boolean");
        let required = schema["required"]
            .as_array()
            .expect("required array present");
        assert!(
            required.is_empty(),
            "{tool} keeps its arguments optional (reference marshaling)"
        );
        assert!(
            spec.description.contains("scope union"),
            "{tool} description advertises the scope union"
        );
    }
    assert_eq!(TOOL_SPECS.len(), 64, "the surface stays at 64 tools");
}

/// WQ-9 T4.2-R3: `ask_project` accepts the optional access-log session key.
/// The argument is additive (old clients unaffected) and the surface stays
/// at 64 tools.
#[test]
fn wq9_t42_r3_ask_project_session_id_is_additive() {
    let spec = spec_of("ask_project").expect("ask_project registered");
    let mut names: Vec<&str> = spec.properties.iter().map(|(name, _, _)| *name).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "at_ref",
            "branch_or_commit",
            "project_name",
            "query",
            "session_id"
        ],
        "ask_project keeps its arguments and adds session_id"
    );
    let schema = schemas().get("ask_project").expect("schema");
    assert_eq!(schema["properties"]["session_id"]["type"], "string");
    let required = schema["required"]
        .as_array()
        .expect("required array present");
    assert!(
        required.is_empty(),
        "session_id is optional: the reference marshaling keeps required empty"
    );
    assert!(
        spec.description.contains("session_id"),
        "the description advertises the access-log session key"
    );
    assert_eq!(TOOL_SPECS.len(), 64, "the surface stays at 64 tools");
}

/// Progress emission is pinned to exactly the three long tools.
#[test]
fn tool_contracts_progress_tools_pinned() {
    for name in ["init_project", "ingest_code", "analyze_logs"] {
        assert!(
            ibis_server::progress::tool_emits_progress(name),
            "{name} emits progress"
        );
    }
    for name in ["memory_add", "ask_project", "ticket_search", "settings_get"] {
        assert!(
            !ibis_server::progress::tool_emits_progress(name),
            "{name} must not emit progress"
        );
    }
}

/// F0.2 completeness gate: every tool declares its annotations — a bijection
/// between [`TOOL_SPECS`] and [`TOOL_ANNOTATIONS`], a non-empty title per
/// row, and the read-only set pinned to exactly the pure-read tools.
#[test]
fn tool_annotations_complete_and_pinned() {
    // Bijection: every spec has exactly one annotation row, every row names
    // a registered tool.
    for spec in TOOL_SPECS {
        let rows: Vec<_> = TOOL_ANNOTATIONS
            .iter()
            .filter(|a| a.name == spec.name)
            .collect();
        assert_eq!(
            rows.len(),
            1,
            "{} must have exactly one annotation row",
            spec.name
        );
        assert!(
            !rows[0].title.is_empty(),
            "{} must carry a title",
            spec.name
        );
    }
    assert_eq!(
        TOOL_ANNOTATIONS.len(),
        TOOL_SPECS.len(),
        "one annotation row per registered tool"
    );
    for ann in TOOL_ANNOTATIONS {
        assert!(
            spec_of(ann.name).is_some(),
            "annotation row for unregistered tool {}",
            ann.name
        );
    }

    // The read-only set is exactly the pure-read surface; everything else
    // is an explicit mutator (readOnlyHint: false).
    let read_only: [&str; 26] = [
        // Code search & analysis
        "ask_project",
        "analyze_blast_radius",
        "find_dead_code",
        // Memory reads
        "memory_search",
        "memory_list",
        "memory_workstream_list",
        "memory_workstreams",
        "memory_expand",
        "memory_history",
        "memory_insights",
        "why_changed",
        "as_of_project",
        "knowledge_diff",
        "get_working_state",
        "load_session_context",
        "recent_failures",
        "get_rules",
        // Settings read
        "settings_get",
        // Product health read
        "system_status",
        // Ticketing reads
        "ticket_get",
        "ticket_search",
        "ticket_search_my",
        "ticket_list_statuses",
        "ticket_list_projects",
        "ticket_search_users",
        "ticket_get_capabilities",
    ];
    for spec in TOOL_SPECS {
        let ann = TOOL_ANNOTATIONS
            .iter()
            .find(|a| a.name == spec.name)
            .expect("annotation row (bijection asserted above)");
        assert_eq!(
            ann.read_only,
            read_only.contains(&spec.name),
            "{} must declare readOnlyHint={} (F0.2 read-only split)",
            spec.name,
            read_only.contains(&spec.name)
        );
    }
}

/// WQ-8 S6: the `agent_run` tool contract — the full delegated-run parameter
/// set, the boolean/number shapes and the mutator annotation.
#[test]
fn agent_run_tool_contract() {
    let spec = spec_of("agent_run").expect("agent_run registered");
    let mut names: Vec<&str> = spec.properties.iter().map(|(name, _, _)| *name).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "backend",
            "budget_tokens",
            "cwd",
            "fork_from",
            "max_turns",
            "model",
            "permission",
            "prompt",
            "repository",
            "sandbox",
            "timeout_secs",
        ]
    );
    let schema = schemas().get("agent_run").expect("schema");
    assert_eq!(schema["properties"]["sandbox"]["type"], "boolean");
    assert_eq!(schema["properties"]["max_turns"]["type"], "number");
    assert_eq!(schema["properties"]["budget_tokens"]["type"], "number");
    assert_eq!(schema["properties"]["backend"]["type"], "string");
    let annotation = ibis_server::registry::annotation_of("agent_run").expect("annotation");
    assert_eq!(annotation.title, "Run Agent");
    assert!(
        !annotation.read_only,
        "agent_run mutates the repository: it must not be a read-only hint"
    );
    assert!(spec.description.contains("deny_all"));
    assert!(spec.description.contains("Approvals"));
    assert!(spec.description.contains("tasks/cancel"));
}

/// WQ-14 T1.4: the 64th tool — `system_status` arguments, read-only
/// annotation and content-free description.
#[test]
fn system_status_tool_contract() {
    let spec = spec_of("system_status").expect("system_status registered");
    let mut names: Vec<&str> = spec.properties.iter().map(|(name, _, _)| *name).collect();
    names.sort_unstable();
    assert_eq!(names, ["format", "limit", "project_name", "section"]);
    let schema = schemas().get("system_status").expect("schema");
    assert_eq!(schema["properties"]["project_name"]["type"], "string");
    assert_eq!(schema["properties"]["section"]["type"], "string");
    assert_eq!(schema["properties"]["format"]["type"], "string");
    assert_eq!(schema["properties"]["limit"]["type"], "number");
    let required = schema["required"]
        .as_array()
        .expect("required array present");
    assert!(
        required.is_empty(),
        "all system_status arguments are optional"
    );
    let annotation = ibis_server::registry::annotation_of("system_status").expect("annotation");
    assert_eq!(annotation.title, "System Status");
    assert!(annotation.read_only, "system_status is read-only");
    assert!(spec.description.contains("Read-only"));
    assert!(spec.description.contains("Content-free"));
    assert_eq!(TOOL_SPECS.len(), 64, "the 64th tool is system_status");
}

/// F0.2 wire gate: the `Tool` objects the registry builds carry the title
/// (top-level and inside the annotations) and the explicit `readOnlyHint`
/// serialized camelCase as `readOnlyHint`.
#[test]
fn tool_annotations_reach_the_tool_objects() {
    for spec in TOOL_SPECS {
        let ann = ibis_server::registry::annotation_of(spec.name)
            .unwrap_or_else(|| panic!("{} annotation row", spec.name));
        let tool = ibis_server::registry::annotated_tool(spec);
        assert_eq!(
            tool.title.as_deref(),
            Some(ann.title),
            "{} title",
            spec.name
        );
        let annotations = tool.annotations.as_ref().expect("annotations present");
        assert_eq!(
            annotations.read_only_hint,
            Some(ann.read_only),
            "{} annotations.read_only_hint",
            spec.name
        );
        assert_eq!(
            annotations.title.as_deref(),
            Some(ann.title),
            "{} annotations.title",
            spec.name
        );

        // Wire shape: camelCase key, boolean value, title inside annotations.
        let wire = serde_json::to_value(&tool).expect("tool serializes");
        assert_eq!(
            wire["annotations"]["readOnlyHint"],
            json!(ann.read_only),
            "{} wire readOnlyHint",
            spec.name
        );
        assert_eq!(
            wire["annotations"]["title"],
            json!(ann.title),
            "{}",
            spec.name
        );
        assert_eq!(wire["title"], json!(ann.title), "{}", spec.name);
    }
}

/// WQ-12 T2.4: the memory-surface grouping, the deprecation table and the
/// rename aliases are wired and back-compatible.
#[test]
fn tool_contracts_deprecations_and_aliases_are_wired() {
    let mut seen = std::collections::HashSet::new();
    for name in MEMORY_TOOLS {
        assert!(
            spec_of(name).is_some(),
            "memory group names an unregistered tool: {name}"
        );
        assert!(seen.insert(*name), "duplicate memory group entry: {name}");
    }
    assert!(
        seen.contains("memory_workstream_list"),
        "the canonical workstream tool is in the memory group"
    );
    assert!(
        !seen.contains("memory_workstreams"),
        "the deprecated alias is not a canonical group member"
    );

    for row in TOOL_DEPRECATIONS {
        let spec = spec_of(row.name)
            .unwrap_or_else(|| panic!("deprecated tool {} is not registered", row.name));
        assert!(
            spec_of(row.replacement).is_some(),
            "replacement {} is not registered",
            row.replacement
        );
        let description = tool_description(spec);
        assert!(
            description.starts_with("DEPRECATED"),
            "{} must advertise its deprecation: {description}",
            row.name
        );
        assert!(
            description.contains(row.replacement),
            "{} must name its replacement: {description}",
            row.name
        );
    }
    assert!(deprecation_of("memory_workstreams").is_some());
    assert!(deprecation_of("memory_search").is_none());

    for (alias, canonical) in TOOL_ALIASES {
        assert!(
            spec_of(alias).is_some(),
            "alias {alias} must stay registered for back-compat"
        );
        assert!(
            spec_of(canonical).is_some(),
            "canonical {canonical} must be registered"
        );
        assert_eq!(resolve_tool_alias(alias), *canonical);
        assert!(
            deprecation_of(alias).is_some(),
            "alias {alias} must be in the deprecation table"
        );
    }
    assert_eq!(resolve_tool_alias("memory_search"), "memory_search");
    assert_eq!(resolve_tool_alias("not_a_tool"), "not_a_tool");
}
