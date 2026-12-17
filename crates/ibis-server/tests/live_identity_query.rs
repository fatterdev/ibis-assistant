//! WQ-13 B4 live acceptance: queries through the scope union.
//!
//! `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`, root/root);
//! scratch database per test, removed at the end. With `IBIS_LIVE_REQUIRED=1`
//! an unreachable server fails instead of skipping.
//!
//! Covered: the repo scope union (own memories + memories shared into the
//! repo's scopes, never another member's unshared memories); the same ids for
//! the same repo before/after a remote change; archived scopes/memberships
//! excluded by default and reachable with `include_archived`; deleted
//! tombstones never reachable; `scope=` by name and by id, reachability and
//! errors; display name vs assigned id through the real tool handlers; old
//! clients without the new arguments unchanged. The `#[ignore]`d
//! `perf_scope_union_p95_repo_status_join` is the reproducible p95
//! measurement.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use ibis_ai::{AIProvider, AiError, Client};
use ibis_core::config::{Config, ProjectConfig};
use ibis_db::executor::{Executor, SurrealDbExecutor, Vars};
use ibis_db::schema;
use ibis_db::value::Value;
use ibis_search::memory::add::AddMemoryParams;
use ibis_search::memory::scope::{
    add_membership, archive_repo, archive_scope, create_scope, delete_repo, delete_scope,
    ensure_home_scope, remove_membership, MemberRole,
};
use ibis_search::memory::{MemoryListParams, MemorySearchParams};
use ibis_search::rows;
use ibis_search::search::SearchService;
use ibis_search::ActorContext;
use ibis_server::repo_identity::{
    resolve_repo_identities, resolve_repo_identities_without_continuation,
};
use ibis_server::state::AppState;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";
const DIM: usize = 8;

struct FixedEmbedding;

#[async_trait]
impl AIProvider for FixedEmbedding {
    fn name(&self) -> &str {
        "fixed-embedding"
    }

    async fn is_functional(&self) -> bool {
        true
    }

    async fn embed_text(&self, _text: &str) -> Result<Vec<f32>, AiError> {
        Ok(vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8])
    }
}

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("identity_query_live_{}", uuid::Uuid::new_v4().simple());
    let exec = match SurrealDbExecutor::connect(&url, NS, &db_name, "root", "root").await {
        Ok(exec) => exec,
        Err(err) => {
            if std::env::var("IBIS_LIVE_REQUIRED").as_deref() == Ok("1") {
                panic!("IBIS_LIVE_REQUIRED=1 but SurrealDB is unreachable: {err}");
            }
            eprintln!("live: SurrealDB not reachable ({err}), skipping");
            return None;
        }
    };
    let exec: Arc<dyn Executor> = Arc::new(exec);
    schema::init_schema_with_dimension(exec.as_ref(), DIM)
        .await
        .expect("init schema at the test dimension");
    Some((exec, db_name))
}

async fn cleanup(exec: &Arc<dyn Executor>, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

async fn create_repo(exec: &Arc<dyn Executor>, label: &str) -> String {
    let id = ibis_db::ids::new_repo_id();
    let mut vars = Vars::new();
    vars.insert("label".into(), Value::from_t(label));
    exec.smart_query(
        &format!(
            "CREATE {id} SET label = $label, status = 'active', \
             created_at = time::now();"
        ),
        vars,
    )
    .await
    .expect("create repo");
    ensure_home_scope(exec.as_ref(), &id)
        .await
        .expect("home scope");
    id
}

fn service(exec: Arc<dyn Executor>) -> SearchService {
    SearchService::new(Some(exec), Some(Arc::new(FixedEmbedding)))
}

/// `memory:⟨mem_x⟩` (engine-built ids) and `memory:mem_x` (decoded record
/// ids) compare equal.
fn plain(id: &str) -> String {
    id.replace(['⟨', '⟩'], "")
}

async fn add_memory(service: &SearchService, repo: &str, title: &str) -> String {
    let mut params = AddMemoryParams {
        project_name: repo.to_string(),
        kind: "fact".to_string(),
        title: title.to_string(),
        content: format!("{title} body"),
        embedding: vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8],
        ..Default::default()
    };
    let id = service
        .add_memory(&ActorContext::LOCAL, &mut params)
        .await
        .expect("add memory");
    plain(&id)
}

fn sorted_ids(memories: &[ibis_search::memory::Memory]) -> Vec<String> {
    let mut ids: Vec<String> = memories.iter().map(|memory| plain(&memory.id)).collect();
    ids.sort();
    ids
}

async fn list_ids(
    service: &SearchService,
    project: &str,
    scope: &str,
    include_archived: bool,
) -> Vec<String> {
    let memories = service
        .list_memories(
            &ActorContext::LOCAL,
            MemoryListParams {
                project_name: project.to_string(),
                scope: scope.to_string(),
                include_archived,
                limit: 100,
                ..Default::default()
            },
        )
        .await
        .expect("list memories");
    sorted_ids(&memories)
}

async fn search_ids(
    service: &SearchService,
    project: &str,
    scope: &str,
    include_archived: bool,
) -> Vec<String> {
    let memories = service
        .search_memory(
            &ActorContext::LOCAL,
            MemorySearchParams {
                project_name: project.to_string(),
                scope: scope.to_string(),
                include_archived,
                query: "scope union".to_string(),
                limit: 100,
                ..Default::default()
            },
        )
        .await
        .expect("search memories");
    sorted_ids(&memories)
}

async fn expect_scope_error(
    service: &SearchService,
    project: &str,
    scope: &str,
    include_archived: bool,
) {
    let err = service
        .list_memories(
            &ActorContext::LOCAL,
            MemoryListParams {
                project_name: project.to_string(),
                scope: scope.to_string(),
                include_archived,
                limit: 100,
                ..Default::default()
            },
        )
        .await
        .expect_err("the scope filter must fail");
    let text = err.to_string();
    assert!(
        text.contains("scope") || text.contains("not reachable"),
        "the error names the scope problem: {text}"
    );
}

fn project(name: &str, url: &str) -> ProjectConfig {
    ProjectConfig {
        name: name.to_string(),
        url: url.to_string(),
        ..Default::default()
    }
}

#[tokio::test]
async fn scope_union_selects_own_and_shared_memories() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let service = service(exec.clone());

    let repo_a = create_repo(&exec, "repo-a").await;
    let repo_b = create_repo(&exec, "repo-b").await;
    let repo_c = create_repo(&exec, "repo-c").await;
    let a1 = add_memory(&service, &repo_a, "a one").await;
    let b1 = add_memory(&service, &repo_b, "b one").await;
    let c1 = add_memory(&service, &repo_c, "c one").await;

    // A and B share a team scope; C is not a member but shares one memory into
    // it. The union is own + shared, never another member's unshared rows.
    let team = create_scope(exec.as_ref(), "team:core", "domain")
        .await
        .expect("team scope");
    add_membership(exec.as_ref(), &repo_a, &team.id, MemberRole::Authority)
        .await
        .expect("A authority in team");
    add_membership(exec.as_ref(), &repo_b, &team.id, MemberRole::Member)
        .await
        .expect("B member in team");
    add_membership(exec.as_ref(), &c1, &team.id, MemberRole::Member)
        .await
        .expect("C memory shared into team");

    let expected_a = {
        let mut ids = vec![a1.clone(), c1.clone()];
        ids.sort();
        ids
    };
    assert_eq!(
        list_ids(&service, &repo_a, "", false).await,
        expected_a,
        "repo A sees its own memory + the memory shared into its team scope"
    );
    assert_eq!(
        search_ids(&service, &repo_a, "", false).await,
        expected_a,
        "memory_search and memory_list agree on the union"
    );
    assert!(
        !list_ids(&service, &repo_a, "", false).await.contains(&b1),
        "B's unshared memory never enters A's union"
    );

    let expected_team = {
        let mut ids = vec![a1.clone(), b1.clone(), c1.clone()];
        ids.sort();
        ids
    };
    assert_eq!(
        list_ids(&service, "", "team:core", false).await,
        expected_team,
        "scope= selects the whole scope: member repos' memories + shared"
    );
    assert_eq!(
        list_ids(&service, "", &team.id, false).await,
        expected_team,
        "the scope id and the scope name are equivalent"
    );
    assert_eq!(
        list_ids(&service, &repo_a, "team:core", false).await,
        expected_a,
        "project + scope intersect: A's own + shared into that scope"
    );

    cleanup(&exec, &db_name).await;
}

#[tokio::test]
async fn archived_scopes_and_memberships_are_hidden_by_default() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let service = service(exec.clone());

    let repo_a = create_repo(&exec, "repo-a").await;
    let repo_c = create_repo(&exec, "repo-c").await;
    let a1 = add_memory(&service, &repo_a, "a one").await;
    let c1 = add_memory(&service, &repo_c, "c one").await;

    let team = create_scope(exec.as_ref(), "team:archivable", "domain")
        .await
        .expect("team scope");
    add_membership(exec.as_ref(), &repo_a, &team.id, MemberRole::Member)
        .await
        .expect("A member");
    add_membership(exec.as_ref(), &c1, &team.id, MemberRole::Member)
        .await
        .expect("C memory shared");

    let mut with_shared = vec![a1.clone(), c1.clone()];
    with_shared.sort();
    assert_eq!(
        list_ids(&service, &repo_a, "", false).await,
        with_shared,
        "active scope: the shared memory is in the union"
    );

    // Archive the scope: the shared memory leaves the default union, comes
    // back with include_archived; the archived scope itself errors by default.
    archive_scope(exec.as_ref(), &team.id)
        .await
        .expect("archive team");
    assert_eq!(
        list_ids(&service, &repo_a, "", false).await,
        vec![a1.clone()],
        "an archived scope is excluded by default"
    );
    assert_eq!(
        list_ids(&service, &repo_a, "", true).await,
        with_shared,
        "include_archived traverses the archived scope"
    );
    expect_scope_error(&service, "", "team:archivable", false).await;
    assert_eq!(
        list_ids(&service, "", "team:archivable", true).await,
        with_shared,
        "an archived scope is queryable only with include_archived"
    );

    // Delete the scope: never reachable again, even with include_archived.
    delete_scope(exec.as_ref(), &team.id)
        .await
        .expect("delete team");
    expect_scope_error(&service, "", "team:archivable", true).await;
    assert_eq!(
        list_ids(&service, &repo_a, "", true).await,
        vec![a1.clone()],
        "a deleted tombstone is never traversed"
    );

    // An archived membership edge: the repo's membership disappears by default
    // and returns with include_archived.
    let second = create_scope(exec.as_ref(), "team:second", "domain")
        .await
        .expect("second scope");
    add_membership(exec.as_ref(), &repo_a, &second.id, MemberRole::Member)
        .await
        .expect("A member in second");
    add_membership(exec.as_ref(), &c1, &second.id, MemberRole::Member)
        .await
        .expect("C memory shared into second");
    remove_membership(exec.as_ref(), &repo_a, &second.id)
        .await
        .expect("archive A's membership");
    assert_eq!(
        list_ids(&service, &repo_a, "", false).await,
        vec![a1.clone()],
        "an archived membership edge is excluded by default"
    );
    assert_eq!(
        list_ids(&service, &repo_a, "", true).await,
        with_shared,
        "include_archived traverses the archived membership edge"
    );

    cleanup(&exec, &db_name).await;
}

#[tokio::test]
async fn scope_reachability_unknown_and_legacy_errors() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let service = service(exec.clone());

    let repo_a = create_repo(&exec, "repo-a").await;
    let repo_b = create_repo(&exec, "repo-b").await;
    let _a1 = add_memory(&service, &repo_a, "a one").await;
    let team_a = create_scope(exec.as_ref(), "team:a", "domain")
        .await
        .expect("team a");
    let team_b = create_scope(exec.as_ref(), "team:b", "domain")
        .await
        .expect("team b");
    add_membership(exec.as_ref(), &repo_a, &team_a.id, MemberRole::Member)
        .await
        .expect("A in team a");
    add_membership(exec.as_ref(), &repo_b, &team_b.id, MemberRole::Member)
        .await
        .expect("B in team b");

    // Reachable: the repo + its own scope works.
    list_ids(&service, &repo_a, "team:a", false).await;

    // Unreachable: A is not a member of B's scope.
    expect_scope_error(&service, &repo_a, "team:b", false).await;
    // Unknown name / unknown id.
    expect_scope_error(&service, "", "ghost", false).await;
    expect_scope_error(&service, "", "scope:⟨01ARZ3NDEKTSV4RRFFQ69G5FAV⟩", false).await;
    // A legacy/unassigned repo id cannot prove reachability.
    expect_scope_error(&service, "Legacy Project", "team:a", false).await;

    cleanup(&exec, &db_name).await;
}

async fn query_state(exec: Arc<dyn Executor>, cfg: Config) -> Arc<AppState> {
    let cfg = Arc::new(cfg);
    let db: Option<Arc<dyn Executor>> = Some(exec.clone());
    let ticket = ibis_server::assembly::assemble_ticketing(db.clone())
        .await
        .0;
    let repopr = ibis_server::assembly::assemble_repopr(&ticket.config().clone());
    let search = Arc::new(service(exec));
    Arc::new(AppState {
        cfg: Arc::new(RwLock::new((*cfg).clone())),
        db: Arc::new(RwLock::new(db)),
        search: Arc::new(RwLock::new(search)),
        ai: Arc::new(RwLock::new(Arc::new(Client::new(None, None, None)))),
        ticket,
        repopr,
        sessions: Mutex::new(HashMap::new()),
        repo_ids: Arc::new(RwLock::new(HashMap::new())),
        ingestion: Arc::new(ibis_ingest_dynamic::queue::ProjectIngestionManager::new(
            cfg.clone(),
            None,
        )),
        active_repos: Vec::new(),
        db_process: Mutex::new(None),
        resource_subs: ibis_server::resources::ResourceSubscriptions::default(),
        sampling: Arc::new(ibis_server::sampling::SamplingSessionRegistry::new()),
        tasks: Mutex::new(None),
        task_shutdown: tokio_util::sync::CancellationToken::new(),
        tool_discovery: ibis_server::tool_discovery::ToolDiscovery::new(false),
    })
}

async fn dispatch_ids(state: &Arc<AppState>, tool: &str, args: serde_json::Value) -> Vec<String> {
    let result = ibis_server::tools_memory::dispatch(
        tool,
        args.as_object().expect("args object").clone(),
        state,
        &ActorContext::LOCAL,
    )
    .await
    .expect("dispatch");
    assert!(
        !result.is_error.unwrap_or(false),
        "{tool} returned an error: {result:?}"
    );
    let text = match result.content.first() {
        Some(rmcp::model::ContentBlock::Text(text)) => text.text.clone(),
        other => panic!("expected text content, got {other:?}"),
    };
    let value: serde_json::Value = serde_json::from_str(&text).expect("tool JSON payload");
    let mut ids: Vec<String> = value
        .as_array()
        .expect("memory tool returns an array")
        .iter()
        .map(|row| plain(row["id"].as_str().unwrap_or_default().trim()))
        .filter(|id| !id.is_empty())
        .collect();
    ids.sort();
    ids
}

#[tokio::test]
async fn display_name_and_assigned_id_return_the_same_ids() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let cfg = Config {
        port: 3030,
        runtime_mode: "server".into(),
        projects: vec![project("Widget", "https://github.com/acme/widget.git")],
        ..Default::default()
    };
    let state = query_state(exec.clone(), cfg).await;
    let identities = resolve_repo_identities(&state).await;
    assert_eq!(identities.len(), 1);
    let assigned = identities[0].repo_id.clone();
    assert!(ibis_db::ids::is_repo_id(&assigned));
    assert_eq!(
        state.project_key("Widget"),
        assigned,
        "the handler map resolves the display name to the assigned id"
    );

    let search = state.search();
    let one = add_memory(&search, &assigned, "widget one").await;
    let two = add_memory(&search, &assigned, "widget two").await;
    let expected = {
        let mut ids = vec![one, two];
        ids.sort();
        ids
    };

    for tool in ["memory_search", "memory_list"] {
        let mut base = serde_json::json!({ "project_name": "Widget", "limit": 100 });
        if tool == "memory_search" {
            base["query"] = serde_json::json!("scope union");
        }
        let by_name = dispatch_ids(&state, tool, base.clone()).await;
        assert_eq!(by_name, expected, "{tool}: display name -> assigned id");
        base["project_name"] = serde_json::json!(assigned);
        let by_id = dispatch_ids(&state, tool, base.clone()).await;
        assert_eq!(by_id, expected, "{tool}: assigned id");
        assert_eq!(by_name, by_id, "{tool}: both argument forms agree");

        // Old clients omit the new arguments: the same ids as the explicit
        // defaults, and the same ids the pre-B4 project filter returned for a
        // home-only repo.
        let old = dispatch_ids(
            &state,
            tool,
            serde_json::json!({
                "project_name": "Widget",
                "query": "scope union",
                "limit": 100,
            }),
        )
        .await;
        assert_eq!(old, expected, "{tool}: old client unchanged");
        let explicit_defaults = dispatch_ids(
            &state,
            tool,
            serde_json::json!({
                "project_name": "Widget",
                "query": "scope union",
                "limit": 100,
                "scope": "",
                "include_archived": false,
            }),
        )
        .await;
        assert_eq!(
            old, explicit_defaults,
            "{tool}: omitted args == explicit defaults"
        );
    }

    // The raw display name never reaches the service as an id: the legacy
    // derivation returns nothing, proving the handler resolution was used.
    assert!(
        list_ids(&search, "Widget", "", false).await.is_empty(),
        "a raw display name is not a repo id; the handler must resolve it"
    );

    cleanup(&exec, &db_name).await;
}

#[tokio::test]
async fn repo_ids_and_query_results_survive_a_remote_change() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let service = service(exec.clone());
    // B1 keeps an assigned id across a remote change through the local
    // declaration (`.ibis/identity.json`); a remote-only sighting with no
    // declaration is a new repo until B5 judges continuation.
    let dir = tempfile::TempDir::new().expect("tempdir");
    let folder = dir.path().to_string_lossy().to_string();
    let cfg = Config {
        projects: vec![ProjectConfig {
            name: "Widget".to_string(),
            working_repo_path: folder.clone(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let (first, _) = resolve_repo_identities_without_continuation(exec.as_ref(), &cfg, &[]).await;
    assert_eq!(first.len(), 1);
    let repo = first[0].repo_id.clone();
    let one = add_memory(&service, &repo, "widget one").await;
    let two = add_memory(&service, &repo, "widget two").await;
    let expected = {
        let mut ids = vec![one, two];
        ids.sort();
        ids
    };
    let before_list = list_ids(&service, &repo, "", false).await;
    let before_search = search_ids(&service, &repo, "", false).await;
    assert_eq!(before_list, expected);
    assert_eq!(before_search, expected);

    // The remote moves: the assigned id and the query ids do not move.
    let moved = Config {
        projects: vec![ProjectConfig {
            name: "Widget".to_string(),
            working_repo_path: folder,
            url: "https://github.com/acme/widget.git".to_string(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let (second, _) =
        resolve_repo_identities_without_continuation(exec.as_ref(), &moved, &[]).await;
    assert_eq!(second.len(), 1);
    assert_eq!(
        second[0].repo_id, repo,
        "a remote change keeps the declared repo id (B5 judges an undeclared one)"
    );
    assert_eq!(list_ids(&service, &repo, "", false).await, before_list);
    assert_eq!(search_ids(&service, &repo, "", false).await, before_search);

    cleanup(&exec, &db_name).await;
}

// ─────────────────────────────────────────────────────────────────────────
// D7 repo-level lifecycle (B6.1)
// ─────────────────────────────────────────────────────────────────────────

/// D7: a queried archived repo is empty by default and reachable with
/// `include_archived=true`; a deleted repo is always empty; a shared memory
/// follows its **owner** repo status; `scope=` follows the member repos.
#[tokio::test]
async fn repo_lifecycle_hides_own_and_shared_memories() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let service = service(exec.clone());

    let repo_a = create_repo(&exec, "lifecycle-a").await;
    let repo_b = create_repo(&exec, "lifecycle-b").await;
    let repo_c = create_repo(&exec, "lifecycle-c").await;
    let repo_d = create_repo(&exec, "lifecycle-d").await;
    let mem_a = add_memory(&service, &repo_a, "own a").await;
    let _mem_b = add_memory(&service, &repo_b, "own b").await;
    let mem_c = add_memory(&service, &repo_c, "shared c").await;

    let team = create_scope(exec.as_ref(), "team:lifecycle", "domain")
        .await
        .expect("team scope");
    for repo in [&repo_a, &repo_c, &repo_d] {
        add_membership(exec.as_ref(), repo, &team.id, MemberRole::Member)
            .await
            .expect("team member");
    }
    add_membership(exec.as_ref(), &mem_c, &team.id, MemberRole::Member)
        .await
        .expect("shared memory");

    let mut expected_a = vec![mem_a.clone(), mem_c.clone()];
    expected_a.sort();
    let mut expected_d = vec![mem_c.clone()];
    expected_d.sort();
    assert_eq!(list_ids(&service, &repo_a, "", false).await, expected_a);
    assert_eq!(search_ids(&service, &repo_a, "", false).await, expected_a);
    assert_eq!(list_ids(&service, &repo_d, "", false).await, expected_d);
    assert_eq!(search_ids(&service, &repo_d, "", false).await, expected_d);

    // Archived queried repo: empty by default, reachable with include_archived.
    archive_repo(exec.as_ref(), &repo_a)
        .await
        .expect("archive a");
    assert!(list_ids(&service, &repo_a, "", false).await.is_empty());
    assert!(search_ids(&service, &repo_a, "", false).await.is_empty());
    assert_eq!(list_ids(&service, &repo_a, "", true).await, expected_a);
    assert_eq!(search_ids(&service, &repo_a, "", true).await, expected_a);

    // Shared memory owned by an archived repo: hidden from an active repo by
    // default, included with include_archived=true.
    archive_repo(exec.as_ref(), &repo_c)
        .await
        .expect("archive c");
    assert!(list_ids(&service, &repo_d, "", false).await.is_empty());
    assert!(search_ids(&service, &repo_d, "", false).await.is_empty());
    assert_eq!(list_ids(&service, &repo_d, "", true).await, expected_d);
    assert_eq!(search_ids(&service, &repo_d, "", true).await, expected_d);

    // scope= follows the member repos: archived owners are hidden by default
    // and reachable with include_archived; a deleted member never contributes.
    assert!(list_ids(&service, "", &team.name, false).await.is_empty());
    assert!(search_ids(&service, "", &team.name, false).await.is_empty());
    assert_eq!(list_ids(&service, "", &team.name, true).await, expected_a);
    assert_eq!(search_ids(&service, "", &team.name, true).await, expected_a);

    // Deleted queried repo: always empty, even with include_archived.
    delete_repo(exec.as_ref(), &repo_b).await.expect("delete b");
    assert!(list_ids(&service, &repo_b, "", false).await.is_empty());
    assert!(list_ids(&service, &repo_b, "", true).await.is_empty());
    assert!(search_ids(&service, &repo_b, "", false).await.is_empty());
    assert!(search_ids(&service, &repo_b, "", true).await.is_empty());

    // Deleted shared-memory owner: never returned, even widened.
    delete_repo(exec.as_ref(), &repo_c).await.expect("delete c");
    assert!(list_ids(&service, &repo_d, "", true).await.is_empty());
    assert!(search_ids(&service, &repo_d, "", true).await.is_empty());
    let mut expected_team_widened = vec![mem_a.clone()];
    expected_team_widened.sort();
    assert_eq!(
        list_ids(&service, "", &team.name, true).await,
        expected_team_widened
    );

    // A scope whose only member is a deleted repo contributes nothing.
    let dead_team = create_scope(exec.as_ref(), "team:lifecycle-dead", "domain")
        .await
        .expect("dead team");
    add_membership(exec.as_ref(), &repo_b, &dead_team.id, MemberRole::Member)
        .await
        .expect("deleted member edge");
    assert!(list_ids(&service, "", &dead_team.name, false)
        .await
        .is_empty());
    assert!(list_ids(&service, "", &dead_team.name, true)
        .await
        .is_empty());

    cleanup(&exec, &db_name).await;
}

// ─────────────────────────────────────────────────────────────────────────
// Reproducible p95 measurement (explicit run, not part of the default gate)
// ─────────────────────────────────────────────────────────────────────────

async fn seed_memory(exec: &Arc<dyn Executor>, repo: &str, key: &str) -> String {
    let id = ibis_db::ids::format_record_id("memory", key);
    let mut vars = Vars::new();
    vars.insert("vec".into(), Value::from_t(vec![0.1f64; DIM]));
    let sql = format!(
        "CREATE {id} SET kind = 'fact', title = '{key}', content = 'perf seed {key}', \
         status = 'current', confidence = 0.7, visibility = 'team', owner = '', \
         tags = [], project = {repo}, memory_tier = 'medium', pinned = false, \
         decay_rate = 0.02, relevance_weight = 1.0, access_count = 0, \
         residual_surprise = 1.0, momentum_acc = 0.0, embedding = $vec, \
         created_at = time::now(), updated_at = time::now();"
    );
    exec.smart_query(&sql, vars)
        .await
        .unwrap_or_else(|error| panic!("seed {key}: {error}"));
    id
}

fn p95(samples: &mut [std::time::Duration]) -> std::time::Duration {
    samples.sort_unstable();
    let index = ((samples.len() as f64) * 0.95).ceil() as usize;
    samples[index.saturating_sub(1).min(samples.len() - 1)]
}

/// The B4 union without the B6.1 owner-repo lifecycle predicate — the p95
/// baseline this task measures against.
fn b4_union_sql(repo: &str) -> String {
    format!(
        "(project = {repo} OR id IN (SELECT VALUE in FROM member_of WHERE out IN \
         (SELECT VALUE out FROM member_of WHERE in = {repo} AND status = 'active' \
         AND out IN (SELECT VALUE id FROM scope WHERE status = 'active')) AND status = 'active'))"
    )
}

/// Reproducible p95: 2,000 home memories + 100 memories shared into a team
/// scope, B4 union vs the B6.1 union with the owner-repo lifecycle join,
/// interleaved 200 samples.
///
/// Run explicitly:
/// `IBIS_LIVE_REQUIRED=1 cargo test -p ibis-server --test live_identity_query \
///  -- --ignored perf_scope_union_p95_repo_status_join --nocapture`
#[tokio::test]
#[ignore = "p95 measurement: run explicitly with --ignored"]
async fn perf_scope_union_p95_repo_status_join() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let repo = create_repo(&exec, "perf-home").await;
    let other = create_repo(&exec, "perf-other").await;
    let shared_owner = create_repo(&exec, "perf-shared").await;

    // 2,000 home memories.
    for index in 0..2_000 {
        seed_memory(&exec, &repo, &format!("perf_home_{index}")).await;
    }
    // 100 memories owned by another repo and shared into the team scope.
    let team = create_scope(exec.as_ref(), "team:perf", "domain")
        .await
        .expect("perf team");
    add_membership(exec.as_ref(), &repo, &team.id, MemberRole::Member)
        .await
        .expect("home member");
    add_membership(exec.as_ref(), &other, &team.id, MemberRole::Member)
        .await
        .expect("other member");
    for index in 0..100 {
        let id = seed_memory(&exec, &shared_owner, &format!("perf_shared_{index}")).await;
        add_membership(exec.as_ref(), &id, &team.id, MemberRole::Member)
            .await
            .expect("shared membership");
    }

    let old_scope = format!("SELECT VALUE id FROM memory WHERE {};", b4_union_sql(&repo));
    let new_scope = format!(
        "SELECT VALUE id FROM memory WHERE {};",
        ibis_search::memory::memory_scope_union_sql("", &repo, false)
    );
    let old_list = format!(
        "SELECT id, kind, title, content, status, confidence, visibility, owner, tags, branch, \
         valid_from, valid_until, created_at, updated_at, store, details FROM memory \
         WHERE visibility = 'team' AND {} ORDER BY updated_at DESC LIMIT 100;",
        b4_union_sql(&repo)
    );
    let new_list = format!(
        "SELECT id, kind, title, content, status, confidence, visibility, owner, tags, branch, \
         valid_from, valid_until, created_at, updated_at, store, details FROM memory \
         WHERE visibility = 'team' AND {} ORDER BY updated_at DESC LIMIT 100;",
        ibis_search::memory::memory_scope_union_sql("", &repo, false)
    );

    for _ in 0..20 {
        exec.execute(&old_scope).await.expect("warm old scope");
        exec.execute(&new_scope).await.expect("warm new scope");
        exec.execute(&old_list).await.expect("warm old list");
        exec.execute(&new_list).await.expect("warm new list");
    }

    let samples = 200;
    let mut old_scope_times = Vec::with_capacity(samples);
    let mut new_scope_times = Vec::with_capacity(samples);
    let mut old_list_times = Vec::with_capacity(samples);
    let mut new_list_times = Vec::with_capacity(samples);
    for _ in 0..samples {
        let start = std::time::Instant::now();
        let old = exec.execute(&old_scope).await.expect("old scope");
        old_scope_times.push(start.elapsed());
        let start = std::time::Instant::now();
        let new = exec.execute(&new_scope).await.expect("new scope");
        new_scope_times.push(start.elapsed());
        let old_rows = rows::normalize_rows(&old).unwrap_or_default().len();
        let new_rows = rows::normalize_rows(&new).unwrap_or_default().len();
        assert_eq!(
            old_rows, new_rows,
            "the D7 owner gate must not change the active-repo result set"
        );
        assert_eq!(new_rows, 2_100, "2000 home + 100 shared");

        let start = std::time::Instant::now();
        exec.execute(&old_list).await.expect("old list");
        old_list_times.push(start.elapsed());
        let start = std::time::Instant::now();
        exec.execute(&new_list).await.expect("new list");
        new_list_times.push(start.elapsed());
    }

    let old_scope_p95 = p95(&mut old_scope_times);
    let new_scope_p95 = p95(&mut new_scope_times);
    let old_list_p95 = p95(&mut old_list_times);
    let new_list_p95 = p95(&mut new_list_times);
    let scope_delta_ms =
        new_scope_p95.as_secs_f64() * 1000.0 - old_scope_p95.as_secs_f64() * 1000.0;
    let list_delta_ms = new_list_p95.as_secs_f64() * 1000.0 - old_list_p95.as_secs_f64() * 1000.0;
    println!(
        "perf p95 (n={samples}, 2000 home + 100 shared): \
         scope old={old_scope_p95:?} new={new_scope_p95:?} delta={scope_delta_ms:+.3}ms; \
         list old={old_list_p95:?} new={new_list_p95:?} delta={list_delta_ms:+.3}ms"
    );
    assert!(
        new_scope_p95 <= old_scope_p95 + std::time::Duration::from_millis(5),
        "scope p95 regression over the 5 ms budget: old={old_scope_p95:?} new={new_scope_p95:?}"
    );
    assert!(
        new_list_p95 <= old_list_p95 + std::time::Duration::from_millis(5),
        "list p95 regression over the 5 ms budget: old={old_list_p95:?} new={new_list_p95:?}"
    );

    cleanup(&exec, &db_name).await;
}
