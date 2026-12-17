//! WQ-13 B5 live acceptance: rename continuation + `memory_reflect` adapter.
//!
//! `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`, root/root);
//! scratch database per test, removed at the end. With `IBIS_LIVE_REQUIRED=1`
//! an unreachable server fails instead of skipping.
//!
//! The git evidence is real: a temporary git repository is created, committed,
//! ingested (history + file hashes/layout) and its remote is changed with
//! `git remote set-url`. The **only** simulated signal is the old-remote
//! network probe (`FakeProbe`), which is behind the `OldRemoteProbe` trait and
//! labelled as such; no assertion about the continuation itself is faked.
//!
//! Covered (identity doc §7):
//! 1. the repo id is unchanged after a recorded continuation;
//! 2. `remote_history` grows (old inactive, new active);
//! 3. the pre-rename `memory_search` ids are unchanged (plus the mandated
//!    identity memory);
//! 4. a session created before the rename still resolves;
//! 5. an `identity_continued` event + a recall-visible memory record the move;
//! 6. a live old remote produces a fork (new id + `forked_from`), never a
//!    fusion. The task carries the rationale and is never auto-resolved; a
//!    replay is idempotent.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use async_trait::async_trait;
use ibis_ai::{AIProvider, AiError, Candidate, Content, GenerationConfig};
use ibis_core::config::{Config, MemoryCaptureConfig, MemoryDynamicsConfig, ProjectConfig};
use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::schema;
use ibis_db::value::Value;
use ibis_decide::{Confidence, Judgement, ReversibleBy};
use ibis_ingest_code::ingest::{ingest_codebase, CodeAIClient};
use ibis_optimization::tasks::TaskPolicy;
use ibis_search::memory::add::AddMemoryParams;
use ibis_search::memory::capture::SessionCaptureParams;
use ibis_search::memory::capture_policy::CapturePolicy;
use ibis_search::memory::dynamics::DynamicsSettings;
use ibis_search::memory::scope::fork_parents;
use ibis_search::rows;
use ibis_search::search::SearchService;
use ibis_search::ActorContext;
use ibis_server::identity::{
    resolve_identity_task, undo_identity_decision, ContinuationConclusion, ContinuationJudge,
    ContinuationJudgeRecord, ContinuationOutcome, OldRemoteProbe, OldRemoteReachability,
};
use ibis_server::repo_identity::{
    resolve_repo_identities_with_continuation, resolve_repo_identities_with_continuation_and_judge,
    RepoIdSource,
};
use ibis_server::tasks::{DbTaskStore, TaskRunner, TaskStore};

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

/// B6.2: a provider that is present but cannot embed. The strict CLI path must
/// refuse to write and leave the task queued.
struct FailingEmbedding;

#[async_trait]
impl AIProvider for FailingEmbedding {
    fn name(&self) -> &str {
        "failing-embedding"
    }

    async fn is_functional(&self) -> bool {
        true
    }

    async fn embed_text(&self, _text: &str) -> Result<Vec<f32>, AiError> {
        Err(AiError::other("no embedding backend"))
    }
}

/// Code ingest needs only the embedding probe; the chunk embeddings are
/// written as `pending` by the async batch manager (never run here).
struct FakeCodeAi;

impl CodeAIClient for FakeCodeAi {
    fn is_embedding_functional(&self) -> bool {
        true
    }
}

/// FAKE network probe: the only simulated signal in this file. `Live` / `Dead`
/// are explicit per-remote choices; everything else is `Unknown`.
struct FakeProbe {
    live: Vec<String>,
    dead: Vec<String>,
}

impl FakeProbe {
    fn dead(remote: &str) -> Self {
        Self {
            live: Vec::new(),
            dead: vec![remote.to_string()],
        }
    }

    fn live(remote: &str) -> Self {
        Self {
            live: vec![remote.to_string()],
            dead: Vec::new(),
        }
    }
}

#[async_trait]
impl OldRemoteProbe for FakeProbe {
    async fn probe(&self, remote: &str) -> OldRemoteReachability {
        if self.live.iter().any(|candidate| candidate == remote) {
            OldRemoteReachability::Live
        } else if self.dead.iter().any(|candidate| candidate == remote) {
            OldRemoteReachability::Dead
        } else {
            OldRemoteReachability::Unknown
        }
    }
}

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!(
        "identity_continuation_live_{}",
        uuid::Uuid::new_v4().simple()
    );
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

fn run_git(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git must be on PATH");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn git_output(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git must be on PATH");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// A real temp git repo with two commits, a source file and a README.
fn temp_git_repo(origin: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    run_git(root, &["init", "-q"]);
    run_git(root, &["config", "user.email", "wq13@example.com"]);
    run_git(root, &["config", "user.name", "WQ-13"]);
    std::fs::create_dir_all(root.join("src")).expect("src dir");
    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn ibis() -> &'static str {\n    \"ibis\"\n}\n",
    )
    .expect("lib.rs");
    std::fs::write(root.join("README.md"), "# Ibis\n").expect("README");
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-q", "-m", "first"]);
    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn ibis() -> &'static str {\n    \"ibis\"\n}\n\npub fn version() -> u8 {\n    1\n}\n",
    )
    .expect("lib.rs v2");
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-q", "-m", "second"]);
    run_git(root, &["remote", "add", "origin", origin]);
    dir
}

fn project(folder: &str, url: &str) -> Config {
    Config {
        projects: vec![ProjectConfig {
            name: "Ibis".to_string(),
            working_repo_path: folder.to_string(),
            url: url.to_string(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn service(exec: Arc<dyn Executor>) -> SearchService {
    let mut service = SearchService::new(Some(exec), Some(Arc::new(FixedEmbedding)));
    service.capture = CapturePolicy::from_config(&MemoryCaptureConfig {
        mode: "hybrid".to_string(),
        ..Default::default()
    });
    service.dynamics = DynamicsSettings::from_config(&MemoryDynamicsConfig {
        enabled: true,
        mode: "enforce".to_string(),
        ..Default::default()
    });
    service
}

fn runner(exec: Arc<dyn Executor>) -> TaskRunner {
    TaskRunner::new(
        Arc::new(DbTaskStore::new(exec)),
        TaskPolicy::default(),
        tokio_util::sync::CancellationToken::new(),
    )
}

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

async fn list_ids(service: &SearchService, repo: &str) -> Vec<String> {
    let memories = service
        .list_memories(
            &ActorContext::LOCAL,
            ibis_search::memory::MemoryListParams {
                project_name: repo.to_string(),
                limit: 100,
                ..Default::default()
            },
        )
        .await
        .expect("list memories");
    sorted_ids(&memories)
}

async fn search_ids(service: &SearchService, repo: &str, query: &str) -> Vec<String> {
    let memories = service
        .search_memory(
            &ActorContext::LOCAL,
            ibis_search::memory::MemorySearchParams {
                project_name: repo.to_string(),
                query: query.to_string(),
                limit: 100,
                ..Default::default()
            },
        )
        .await
        .expect("search memories");
    sorted_ids(&memories)
}

fn digest(session: &str, harness: &str, head: &str, base_head: &str, body: &str) -> String {
    format!(
        "SESSION: {session}\n\
         HARNESS: {harness}\n\
         COMPLETED: true\n\
         REPO: {{\"available\":true,\"coverage\":\"git\",\"branch\":\"main\",\"head\":\"{head}\",\"base_head\":\"{base_head}\",\"paths\":[\"src/lib.rs\"],\"commits\":[],\"dirty\":false,\"truncated\":false,\"note\":\"\"}}\n\
         ---\n\
         [user] {body}\n"
    )
}

fn capture_params(
    project: &str,
    harness: &str,
    session: &str,
    turn: &str,
    digest: String,
) -> SessionCaptureParams {
    SessionCaptureParams {
        project_name: project.to_string(),
        harness: harness.to_string(),
        session_id: session.to_string(),
        turn_id: turn.to_string(),
        digest,
        files_touched: vec!["src/lib.rs".to_string()],
        tool_events: vec!["file_edit".to_string()],
        completed: true,
        source: "tool".to_string(),
        owner: "alice".to_string(),
        visibility: "team".to_string(),
        commit: String::new(),
        branch: String::new(),
        close_session: false,
    }
}

async fn query(exec: &Arc<dyn Executor>, sql: &str) -> Vec<ibis_db::value::Object> {
    let outcome = exec.execute(sql).await.expect("query");
    let rows = rows::normalize_rows(&outcome).unwrap_or_default();
    rows::object_rows(&rows).into_iter().cloned().collect()
}

fn text(row: &ibis_db::value::Object, key: &str) -> String {
    rows::scalar_string(rows::field(row, key))
}

async fn ingest_real_evidence(exec: &Arc<dyn Executor>, folder: &str, repo: &str) {
    // The display label is the folder basename; `repo` is the assigned id.
    let label = std::path::Path::new(folder)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| folder.to_string());
    // Real git history: the ancestry collector reads these OIDs.
    ibis_ingest_git::ingest::ingest_repo(exec.clone(), None, folder, repo, &label, 1, &[])
        .await
        .expect("ingest git history");
    // Real file content hashes + module layout: the tree/layout collectors
    // read the same `source_file` rows code ingest writes. No model call: the
    // fake AI only satisfies the embedding-functional probe; chunks stay
    // `pending`.
    // The config stores extensions with the leading dot (`path_ext` returns
    // `.rs`); the default list has `.md` but not Rust.
    let cfg = Config {
        supported_extensions: vec![".rs".to_string(), ".md".to_string()],
        ..Default::default()
    };
    ingest_codebase(
        exec.clone(),
        Arc::new(FakeCodeAi),
        folder,
        repo,
        &label,
        Some(&cfg),
        None,
    )
    .await
    .expect("ingest code files");
    let files = query(
        exec,
        &format!("SELECT path, hash FROM source_file WHERE id[0] = {repo};"),
    )
    .await;
    assert!(!files.is_empty(), "source_file rows exist");
    assert!(
        files.iter().any(|row| !text(row, "hash").is_empty()),
        "code ingest wrote real content hashes: {files:?}"
    );
}

#[tokio::test]
async fn rename_continuation_keeps_the_id_history_memories_and_session() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let service = service(exec.clone());
    let repo_dir = temp_git_repo("https://gitlab.com/acme/ibis.git");
    let folder = repo_dir.path().to_string_lossy().to_string();
    let runner = runner(exec.clone());

    // 1. First sighting (gitlab remote) -> assigned repo id + history.
    let cfg = project(&folder, "https://gitlab.com/acme/ibis.git");
    let (first, _, pending) = resolve_repo_identities_with_continuation(
        exec.as_ref(),
        &cfg,
        &[],
        Some(&runner),
        &FakeProbe::dead("gitlab.com/acme/ibis"),
        None,
    )
    .await;
    assert_eq!(first.len(), 1, "the first sighting resolves");
    assert!(pending.is_empty());
    let repo = first[0].repo_id.clone();
    assert!(ibis_db::ids::is_repo_id(&repo), "{repo}");

    // Real evidence: commits (ancestry), file hashes (tree), paths (layout).
    ingest_real_evidence(&exec, &folder, &repo).await;

    // Memories + a pre-rename session.
    let one = add_memory(&service, &repo, "widget one").await;
    let two = add_memory(&service, &repo, "widget two").await;
    let head = git_output(repo_dir.path(), &["rev-parse", "HEAD"]);
    let base = git_output(repo_dir.path(), &["rev-list", "--max-parents=0", "HEAD"]);
    service
        .capture_session_delta(
            &ActorContext::LOCAL,
            &capture_params(
                &repo,
                "synthetic",
                "sess-pre-rename",
                "1",
                digest(
                    "sess-pre-rename",
                    "synthetic",
                    &head,
                    &base,
                    "before the rename",
                ),
            ),
        )
        .await
        .expect("pre-rename capture");
    let internal_session = service
        .resolve_session_id(&repo, "sess-pre-rename")
        .await
        .expect("resolve session")
        .expect("the pre-rename session row");
    let before_list = list_ids(&service, &repo).await;
    let before_search = search_ids(&service, &repo, "widget").await;
    assert!(before_list.contains(&one));
    assert!(before_list.contains(&two));
    assert!(before_search.contains(&one));
    assert!(before_search.contains(&two));

    // 2. The remote moves (real git + config). The sighting is unmatched.
    run_git(
        repo_dir.path(),
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/acme/ibis.git",
        ],
    );
    let moved = project(&folder, "https://github.com/acme/ibis.git");
    let (resolved, _, pending) = resolve_repo_identities_with_continuation(
        exec.as_ref(),
        &moved,
        &[],
        Some(&runner),
        &FakeProbe::dead("gitlab.com/acme/ibis"),
        None,
    )
    .await;
    assert!(
        resolved.is_empty(),
        "an ambiguous continuation mints/fuses nothing: {resolved:?}"
    );
    assert_eq!(pending.len(), 1, "one recorded abstention");
    assert_eq!(pending[0].candidate, repo);
    let task_id = pending[0].task_id.clone();

    // 3. The task carries the rationale and the evidence; it is queued and it
    //    is NOT a cluster reflection.
    let store = DbTaskStore::new(exec.clone());
    let row = store
        .get(&task_id)
        .await
        .expect("get task")
        .expect("the task row");
    assert_eq!(row.status, "queued");
    assert_eq!(row.kind, ibis_optimization::tasks::TASK_KIND_MEMORY_REFLECT);
    let params = row.params.as_ref().expect("task params");
    assert!(params.cluster_id.is_none(), "identity task, not a cluster");
    assert_eq!(
        params.decision_subject.as_deref(),
        Some("github.com/acme/ibis")
    );
    assert!(
        params
            .decision_reason
            .as_deref()
            .unwrap_or_default()
            .contains("recorded resolution"),
        "the task carries the rationale: {:?}",
        params.decision_reason
    );
    assert_eq!(params.decision_policy.as_deref(), Some("task"));
    let evidence: serde_json::Value =
        serde_json::from_str(params.decision_evidence.as_deref().unwrap()).expect("evidence json");
    assert_eq!(evidence["candidate"].as_str(), Some(repo.as_str()));
    assert_eq!(evidence["remote"].as_str(), Some("github.com/acme/ibis"));
    assert_eq!(evidence["folder"].as_str(), Some(folder.as_str()));
    assert!(
        evidence["evidence"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| {
                item["kind"]
                    .as_str()
                    .is_some_and(|kind| kind.ends_with("ancestry_counts"))
            })),
        "the brief carries the real ancestry observation: {evidence}"
    );
    assert_eq!(
        row.active_key.as_deref(),
        Some("memory_reflect:identity:github.com/acme/ibis")
    );
    assert!(
        store
            .active_reflections()
            .await
            .expect("active reflections")
            .is_empty(),
        "the identity task stays queued for resolution"
    );

    // 3b. B6.2: a present-but-failing embedder is strict — the resolution
    //     errors, the task stays queued and no identity memory is written.
    let failed = resolve_identity_task(
        exec.as_ref(),
        &store,
        &task_id,
        ContinuationOutcome::Continued,
        "the embedding backend is down",
        "test",
        Some(Arc::new(FailingEmbedding)),
        None,
    )
    .await
    .expect_err("a failed embedding must not resolve the task");
    assert!(failed.contains("embedding"), "{failed}");
    let queued_after_failure = store
        .get(&task_id)
        .await
        .expect("get queued task")
        .expect("queued row");
    assert_eq!(
        queued_after_failure.status, "queued",
        "the task stays queued after a failed embedding"
    );
    let no_partial_memory = query(
        &exec,
        &format!(
            "SELECT id FROM memory WHERE project = {repo} AND title CONTAINS 'identity_continued';"
        ),
    )
    .await;
    assert!(
        no_partial_memory.is_empty(),
        "no identity memory is written when the embedding fails"
    );

    // 4. `--outcome ambiguous` records a further abstention and leaves the
    //    task queued; it never mints or fuses.
    let abstained = resolve_identity_task(
        exec.as_ref(),
        &store,
        &task_id,
        ContinuationOutcome::Ambiguous,
        "still unsure; keep the task",
        "test",
        None,
        None,
    )
    .await
    .expect("record the abstention");
    assert_eq!(abstained.task_status, "queued");
    assert_eq!(abstained.repo, None);
    let still_queued = store
        .get(&task_id)
        .await
        .expect("get queued task")
        .expect("queued row");
    assert_eq!(still_queued.status, "queued");
    assert!(
        still_queued
            .params
            .as_ref()
            .and_then(|params| params.decision_reason.as_deref())
            .unwrap_or_default()
            .contains("still unsure"),
        "the abstention rationale is recorded"
    );

    // 5. The recorded resolution applies the continuation.
    let report = resolve_identity_task(
        exec.as_ref(),
        &store,
        &task_id,
        ContinuationOutcome::Continued,
        "the gitlab remote was retired; the git history and tree are the same",
        "test",
        Some(Arc::new(FixedEmbedding)),
        None,
    )
    .await
    .expect("resolve continued");
    assert_eq!(report.repo.as_deref(), Some(repo.as_str()));
    assert_eq!(report.parent, None);
    assert_eq!(report.event.as_deref(), Some("identity_continued"));
    assert_eq!(report.task_status, "completed");
    let identity_memory = report.memory.clone().expect("identity memory id");

    // 5. §7 assertions.
    // (1) The repo id is unchanged and the next sighting matches the history.
    let (again, _, pending) = resolve_repo_identities_with_continuation(
        exec.as_ref(),
        &moved,
        &[],
        Some(&runner),
        &FakeProbe::dead("gitlab.com/acme/ibis"),
        None,
    )
    .await;
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].repo_id, repo, "the repo id is unchanged");
    assert_eq!(again[0].source, RepoIdSource::History);
    assert!(pending.is_empty(), "the resolved sighting is quiet");

    // (2) remote_history grows: the old row stays, the new one is active.
    let history = query(
        &exec,
        &format!(
            "SELECT remote, active FROM repo_remote WHERE repo = {} ORDER BY first_seen;",
            repo
        ),
    )
    .await;
    assert_eq!(history.len(), 2, "one row per remote");
    let rows: Vec<(String, bool)> = history
        .iter()
        .map(|row| {
            (
                text(row, "remote"),
                matches!(rows::field(row, "active"), Value::Bool(true)),
            )
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            ("gitlab.com/acme/ibis".to_string(), false),
            ("github.com/acme/ibis".to_string(), true)
        ]
    );
    let current = query(&exec, &format!("SELECT remote FROM {repo};")).await;
    assert_eq!(text(&current[0], "remote"), "github.com/acme/ibis");

    // (3) The pre-rename search ids are unchanged; the identity memory is the
    //     only addition.
    let after_list = list_ids(&service, &repo).await;
    let after_search = search_ids(&service, &repo, "widget").await;
    for id in &before_list {
        assert!(
            after_list.contains(id),
            "the pre-rename memory {id} disappeared: {after_list:?}"
        );
        assert!(
            after_search.contains(id),
            "the pre-rename search id {id} disappeared: {after_search:?}"
        );
    }
    let added: Vec<&String> = after_list
        .iter()
        .filter(|id| !before_list.contains(id))
        .collect();
    assert_eq!(
        added.len(),
        1,
        "only the mandated identity memory is new: {added:?}"
    );
    assert_eq!(plain(&identity_memory), *added[0]);

    // (4) The pre-rename session still resolves to the same repo/session.
    let context = service
        .load_session_context(
            &ActorContext::LOCAL,
            &repo,
            "main",
            "alice",
            "sess-pre-rename",
        )
        .await
        .expect("load session context");
    assert_eq!(
        context.session_id, internal_session,
        "the pre-rename session resolves after the rename"
    );

    // (5) The identity_continued event + recall-visible memory.
    let memory_rows = query(
        &exec,
        &format!("SELECT kind, title, content, project, details FROM {identity_memory};"),
    )
    .await;
    assert_eq!(memory_rows.len(), 1);
    let memory = &memory_rows[0];
    assert_eq!(text(memory, "kind"), "decision");
    assert!(text(memory, "title").contains("identity_continued"));
    assert_eq!(
        rows::record_id(rows::field(memory, "project")),
        repo.replace(['⟨', '⟩'], "")
    );
    let details =
        ibis_search::memory::details::details_json_from_value(rows::field(memory, "details"));
    assert_eq!(
        details["identity_event"].as_str(),
        Some("identity_continued")
    );
    assert!(
        search_ids(&service, &repo, "identity continued")
            .await
            .contains(&plain(&identity_memory)),
        "the identity memory is recall-visible"
    );

    // 5b. B6.2: the memory carries the provider vector, and the semantic
    //     channel finds it even when the query shares no lexical token.
    let embedding_rows = query(&exec, &format!("SELECT embedding FROM {identity_memory};")).await;
    assert_eq!(embedding_rows.len(), 1);
    match rows::field(&embedding_rows[0], "embedding") {
        Value::Array(items) => assert_eq!(items.len(), DIM, "the provider vector is stored"),
        other => panic!("expected an embedding array, got {other:?}"),
    }
    assert!(
        search_ids(&service, &repo, "zzzz no lexical overlap")
            .await
            .contains(&plain(&identity_memory)),
        "the semantic channel finds the embedded identity memory"
    );

    // The task records the resolution and releases the active key.
    let resolved_row = store
        .get(&task_id)
        .await
        .expect("get resolved task")
        .expect("resolved row");
    assert_eq!(resolved_row.status, "completed");
    assert_eq!(resolved_row.active_key, None);
    assert_eq!(
        resolved_row
            .params
            .as_ref()
            .and_then(|params| params.decision_reason.as_deref()),
        Some("the gitlab remote was retired; the git history and tree are the same")
    );
    let resolution: serde_json::Value = serde_json::from_str(
        resolved_row
            .params
            .as_ref()
            .and_then(|params| params.decision_evidence.as_deref())
            .expect("evidence"),
    )
    .expect("resolution json");
    assert_eq!(resolution["resolution"]["outcome"], "continued");
    assert_eq!(resolution["resolution"]["repo"], repo);

    // 6. Replay is idempotent: no second history row, memory or event.
    let replay = resolve_identity_task(
        exec.as_ref(),
        &store,
        &task_id,
        ContinuationOutcome::Continued,
        "the gitlab remote was retired; the git history and tree are the same",
        "test",
        None,
        None,
    )
    .await
    .expect("replay");
    assert!(replay.replayed);
    assert_eq!(replay.memory.as_deref(), Some(identity_memory.as_str()));
    assert_eq!(list_ids(&service, &repo).await, after_list);
    let history_after = query(
        &exec,
        &format!("SELECT remote FROM repo_remote WHERE repo = {repo};"),
    )
    .await;
    assert_eq!(
        history_after.len(),
        2,
        "the replay does not duplicate history"
    );
    let identity_memories = query(
        &exec,
        &format!(
            "SELECT id FROM memory WHERE project = {repo} AND title CONTAINS 'identity_continued';"
        ),
    )
    .await;
    assert_eq!(identity_memories.len(), 1, "one identity memory");
    let conflict = resolve_identity_task(
        exec.as_ref(),
        &store,
        &task_id,
        ContinuationOutcome::Forked,
        "a different outcome",
        "test",
        None,
        None,
    )
    .await
    .expect_err("a different outcome is refused");
    assert!(conflict.contains("already resolved"), "{conflict}");

    cleanup(&exec, &db_name).await;
}

#[tokio::test]
async fn live_old_remote_forks_instead_of_fusing() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let service = service(exec.clone());
    let repo_dir = temp_git_repo("https://gitlab.com/acme/ibis.git");
    let folder = repo_dir.path().to_string_lossy().to_string();
    let runner = runner(exec.clone());

    let cfg = project(&folder, "https://gitlab.com/acme/ibis.git");
    let (first, _, _) = resolve_repo_identities_with_continuation(
        exec.as_ref(),
        &cfg,
        &[],
        Some(&runner),
        &FakeProbe::live("gitlab.com/acme/ibis"),
        Some(Arc::new(FixedEmbedding)),
    )
    .await;
    assert_eq!(first.len(), 1);
    let parent = first[0].repo_id.clone();
    ingest_real_evidence(&exec, &folder, &parent).await;
    let parent_memory = add_memory(&service, &parent, "parent memory").await;

    // The old remote is still live: the hard law forces a fork.
    run_git(
        repo_dir.path(),
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/acme/ibis.git",
        ],
    );
    let moved = project(&folder, "https://github.com/acme/ibis.git");
    let (forked, _, pending) = resolve_repo_identities_with_continuation(
        exec.as_ref(),
        &moved,
        &[],
        Some(&runner),
        &FakeProbe::live("gitlab.com/acme/ibis"),
        Some(Arc::new(FixedEmbedding)),
    )
    .await;
    assert!(pending.is_empty(), "a live old remote is not an abstention");
    assert_eq!(forked.len(), 1);
    let child = forked[0].repo_id.clone();
    assert_ne!(child, parent, "a fork mints a new id");
    assert_eq!(forked[0].source, RepoIdSource::Fork);

    // Permanent lineage, one edge.
    let parents = fork_parents(exec.as_ref(), &child)
        .await
        .expect("fork parents");
    assert_eq!(parents, vec![parent.clone()]);
    let edges = query(
        &exec,
        &format!("SELECT id FROM forked_from WHERE in = {child} AND out = {parent};"),
    )
    .await;
    assert_eq!(edges.len(), 1);

    // Never a fusion: the parent keeps its id/memory/history; the child owns
    // only its own fork memory; the two memory sets do not overlap.
    let parent_memories = list_ids(&service, &parent).await;
    let child_memories = list_ids(&service, &child).await;
    assert!(parent_memories.contains(&parent_memory));
    assert!(
        !child_memories.contains(&parent_memory),
        "the parent's memory is never re-parented into the fork"
    );
    assert!(
        child_memories
            .iter()
            .all(|id| id.contains("identity_forked")),
        "the child starts with its own fork memory only: {child_memories:?}"
    );
    // B6.2: the forced-fork memory is embedded best-effort (the provider was
    // supplied to the resolver).
    let child_memory_rows = query(
        &exec,
        &format!("SELECT embedding FROM memory WHERE project = {child};"),
    )
    .await;
    assert_eq!(child_memory_rows.len(), 1);
    match rows::field(&child_memory_rows[0], "embedding") {
        Value::Array(items) => assert_eq!(items.len(), DIM, "the fork memory is embedded"),
        other => panic!("expected the fork memory embedding, got {other:?}"),
    }
    let parent_history = query(
        &exec,
        &format!("SELECT remote FROM repo_remote WHERE repo = {parent};"),
    )
    .await;
    assert_eq!(parent_history.len(), 1);
    assert_eq!(text(&parent_history[0], "remote"), "gitlab.com/acme/ibis");
    let child_history = query(
        &exec,
        &format!("SELECT remote FROM repo_remote WHERE repo = {child};"),
    )
    .await;
    assert_eq!(child_history.len(), 1);
    assert_eq!(text(&child_history[0], "remote"), "github.com/acme/ibis");

    cleanup(&exec, &db_name).await;
}

/// A real temp git repo with no remote (D1 writes its declaration).
fn temp_git_repo_no_remote() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    run_git(root, &["init", "-q"]);
    run_git(root, &["config", "user.email", "wq13@example.com"]);
    run_git(root, &["config", "user.name", "WQ-13"]);
    std::fs::create_dir_all(root.join("src")).expect("src dir");
    std::fs::write(root.join("src/lib.rs"), "pub fn ibis() {}\n").expect("lib.rs");
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-q", "-m", "first"]);
    dir
}

fn declaration_config(folder: &str, url: &str) -> Config {
    let mut cfg = project(folder, url);
    cfg.identity.continuation.resolve = "declaration".to_string();
    cfg
}

/// WQ-13 C5: the opt-in auto policy.
fn auto_config(folder: &str, url: &str) -> Config {
    let mut cfg = project(folder, url);
    cfg.identity.continuation.resolve = "auto".to_string();
    cfg
}

/// FAKE judge: the only simulated model signal in this file. It is a
/// `ContinuationJudge::Decided` labelled `provider: "fake-judge"`; no model is
/// called and the rationale is the test's own text.
fn fake_judge(conclusion: ContinuationConclusion, rationale: &str) -> ContinuationJudge {
    ContinuationJudge::decided_with(
        Judgement {
            conclusion,
            confidence: Confidence::Probable,
            rationale: rationale.to_string(),
            reversible_by: ReversibleBy::action(
                "ibis identity undo --decision <task-id> --reason <text>",
            ),
        },
        ContinuationJudgeRecord {
            provider: "fake-judge".to_string(),
            model: Some("fake-model".to_string()),
            prompt_tokens: 0,
            completion_tokens: 0,
            usd_per_mtok_in: None,
            usd_per_mtok_out: None,
            cost_usd: 0.0,
        },
    )
}

/// A hostile AI provider that panics if the auto judge is consulted. The
/// live-old-remote law must fire before the provider, so this never runs.
struct PanicJudgeAi;

#[async_trait]
impl AIProvider for PanicJudgeAi {
    fn name(&self) -> &str {
        "panic-judge"
    }

    async fn is_functional(&self) -> bool {
        true
    }

    async fn generate_content(
        &self,
        _contents: &[Content],
        _config: GenerationConfig,
    ) -> Result<Candidate, AiError> {
        panic!("the live-old-remote law must not consult the auto judge");
    }
}

/// The shared auto fixture: a real repo with its first (quiet) sighting, real
/// git/code evidence, one memory, and the remote moved to github.
struct AutoFixture {
    _repo_dir: tempfile::TempDir,
    folder: String,
    repo: String,
    service: SearchService,
    runner: TaskRunner,
    store: DbTaskStore,
    memory: String,
}

async fn auto_fixture(exec: &Arc<dyn Executor>) -> AutoFixture {
    let repo_dir = temp_git_repo("https://gitlab.com/acme/ibis.git");
    let folder = repo_dir.path().to_string_lossy().to_string();
    let service = service(exec.clone());
    let runner = runner(exec.clone());
    let cfg = project(&folder, "https://gitlab.com/acme/ibis.git");
    let (first, _, pending) = resolve_repo_identities_with_continuation(
        exec.as_ref(),
        &cfg,
        &[],
        Some(&runner),
        &FakeProbe::dead("gitlab.com/acme/ibis"),
        Some(Arc::new(FixedEmbedding)),
    )
    .await;
    assert!(pending.is_empty());
    assert_eq!(first.len(), 1);
    let repo = first[0].repo_id.clone();
    ingest_real_evidence(exec, &folder, &repo).await;
    let memory = add_memory(&service, &repo, "widget one").await;
    run_git(
        repo_dir.path(),
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/acme/ibis.git",
        ],
    );
    let store = DbTaskStore::new(exec.clone());
    AutoFixture {
        _repo_dir: repo_dir,
        folder,
        repo,
        service,
        runner,
        store,
        memory,
    }
}

/// B6.2: `identity.continuation.resolve = declaration` applies a matching
/// `.ibis/identity.json` continuation automatically (event + memory), while
/// the hard law still forks a live old remote. `task` mode records nothing.
#[tokio::test]
async fn declaration_mode_applies_the_continuation_and_keeps_the_hard_law() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let service = service(exec.clone());
    let repo_dir = temp_git_repo_no_remote();
    let folder = repo_dir.path().to_string_lossy().to_string();
    let runner = runner(exec.clone());
    let embedder = Some(Arc::new(FixedEmbedding) as Arc<dyn AIProvider>);

    // 1. First sighting without a remote: mints the id and writes the D1
    //    repo-local declaration.
    let no_remote = project(&folder, "");
    let (first, _, pending) = resolve_repo_identities_with_continuation(
        exec.as_ref(),
        &no_remote,
        &[],
        Some(&runner),
        &FakeProbe::dead(""),
        None,
    )
    .await;
    assert!(pending.is_empty());
    assert_eq!(first.len(), 1);
    let repo = first[0].repo_id.clone();
    assert!(
        Path::new(&folder).join(".ibis/identity.json").exists(),
        "the no-remote sighting declares its key"
    );

    // 2. A remote appears; `task` mode resolves the declaration but writes no
    //    automatic continuation event/memory.
    run_git(
        repo_dir.path(),
        &[
            "remote",
            "add",
            "origin",
            "https://gitlab.com/acme/ibis.git",
        ],
    );
    let task_mode = project(&folder, "https://gitlab.com/acme/ibis.git");
    let (resolved, _, pending) = resolve_repo_identities_with_continuation(
        exec.as_ref(),
        &task_mode,
        &[],
        Some(&runner),
        &FakeProbe::dead(""),
        None,
    )
    .await;
    assert!(pending.is_empty());
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].repo_id, repo, "the declaration resolves the id");
    assert_eq!(resolved[0].source, RepoIdSource::Local);
    let task_mode_memories = query(
        &exec,
        &format!(
            "SELECT id FROM memory WHERE project = {repo} AND title CONTAINS 'identity_continued';"
        ),
    )
    .await;
    assert!(
        task_mode_memories.is_empty(),
        "task mode records no automatic continuation"
    );

    // 3. The remote moves; declaration mode applies the continuation and
    //    writes the event + embedded memory.
    run_git(
        repo_dir.path(),
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/acme/ibis.git",
        ],
    );
    let declaration = declaration_config(&folder, "https://github.com/acme/ibis.git");
    let (resolved, _, pending) = resolve_repo_identities_with_continuation(
        exec.as_ref(),
        &declaration,
        &[],
        Some(&runner),
        &FakeProbe::dead("gitlab.com/acme/ibis"),
        embedder.clone(),
    )
    .await;
    assert!(pending.is_empty(), "a declaration is not an abstention");
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].repo_id, repo, "the continuation keeps the id");
    assert_eq!(resolved[0].source, RepoIdSource::Local);
    let memories = list_ids(&service, &repo).await;
    assert_eq!(memories.len(), 1, "one automatic continuation memory");
    let identity_memory = memories[0].clone();
    assert!(identity_memory.contains("identity_continued"));
    let memory_rows = query(
        &exec,
        &format!("SELECT kind, title, embedding, details FROM {identity_memory};"),
    )
    .await;
    assert_eq!(memory_rows.len(), 1);
    assert_eq!(text(&memory_rows[0], "kind"), "decision");
    assert!(text(&memory_rows[0], "title").contains("identity_continued"));
    match rows::field(&memory_rows[0], "embedding") {
        Value::Array(items) => assert_eq!(items.len(), DIM, "the memory is embedded"),
        other => panic!("expected the declaration memory embedding, got {other:?}"),
    }
    let details = ibis_search::memory::details::details_json_from_value(rows::field(
        &memory_rows[0],
        "details",
    ));
    assert_eq!(
        details["identity_event"].as_str(),
        Some("identity_continued")
    );
    assert_eq!(details["policy"].as_str(), Some("declaration"));
    let history = query(
        &exec,
        &format!("SELECT remote, active FROM repo_remote WHERE repo = {repo} ORDER BY first_seen;"),
    )
    .await;
    assert_eq!(history.len(), 2, "the remote history grew");

    // 4. The hard law still wins in declaration mode: the old remote is live,
    //    so the sighting is a fork, never a fusion.
    run_git(
        repo_dir.path(),
        &[
            "remote",
            "set-url",
            "origin",
            "https://codeberg.org/acme/ibis.git",
        ],
    );
    let declaration = declaration_config(&folder, "https://codeberg.org/acme/ibis.git");
    let (forked, _, pending) = resolve_repo_identities_with_continuation(
        exec.as_ref(),
        &declaration,
        &[],
        Some(&runner),
        &FakeProbe::live("github.com/acme/ibis"),
        embedder,
    )
    .await;
    assert!(pending.is_empty(), "a live old remote is not an abstention");
    assert_eq!(forked.len(), 1);
    let child = forked[0].repo_id.clone();
    assert_ne!(child, repo, "a live old remote mints a fork");
    assert_eq!(forked[0].source, RepoIdSource::Fork);
    assert_eq!(
        fork_parents(exec.as_ref(), &child)
            .await
            .expect("fork parents"),
        vec![repo.clone()],
        "the fork keeps the permanent lineage"
    );
    let parent_history = query(
        &exec,
        &format!("SELECT remote FROM repo_remote WHERE repo = {repo} ORDER BY first_seen;"),
    )
    .await;
    assert_eq!(
        parent_history
            .iter()
            .map(|row| text(row, "remote"))
            .collect::<Vec<_>>(),
        vec![
            "gitlab.com/acme/ibis".to_string(),
            "github.com/acme/ibis".to_string()
        ],
        "the parent keeps its history"
    );
    let parent_memories = list_ids(&service, &repo).await;
    assert_eq!(
        parent_memories,
        vec![identity_memory],
        "the parent keeps its continuation memory and gains no fork memory"
    );
    let child_memories = list_ids(&service, &child).await;
    assert_eq!(child_memories.len(), 1);
    assert!(child_memories[0].contains("identity_forked"));

    cleanup(&exec, &db_name).await;
}

/// B6.2: `declaration` mode never auto-resolves machine evidence. Without a
/// matching `.ibis/identity.json`, a linked sighting still queues the
/// `memory_reflect` task and mints nothing.
#[tokio::test]
async fn declaration_mode_still_tasks_machine_evidence() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let repo_dir = temp_git_repo("https://gitlab.com/acme/ibis.git");
    let folder = repo_dir.path().to_string_lossy().to_string();
    let runner = runner(exec.clone());
    let cfg = project(&folder, "https://gitlab.com/acme/ibis.git");
    let (first, _, _) = resolve_repo_identities_with_continuation(
        exec.as_ref(),
        &cfg,
        &[],
        Some(&runner),
        &FakeProbe::dead("gitlab.com/acme/ibis"),
        None,
    )
    .await;
    assert_eq!(first.len(), 1);
    let repo = first[0].repo_id.clone();
    ingest_real_evidence(&exec, &folder, &repo).await;

    run_git(
        repo_dir.path(),
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/acme/ibis.git",
        ],
    );
    let declaration = declaration_config(&folder, "https://github.com/acme/ibis.git");
    let (resolved, _, pending) = resolve_repo_identities_with_continuation(
        exec.as_ref(),
        &declaration,
        &[],
        Some(&runner),
        &FakeProbe::dead("gitlab.com/acme/ibis"),
        None,
    )
    .await;
    assert!(
        resolved.is_empty(),
        "machine evidence is never auto-resolved by the declaration policy"
    );
    assert_eq!(pending.len(), 1, "the linked sighting queues a task");
    assert_eq!(pending[0].candidate, repo);
    let memories = query(
        &exec,
        &format!(
            "SELECT id FROM memory WHERE project = {repo} AND title CONTAINS 'identity_continued';"
        ),
    )
    .await;
    assert!(memories.is_empty(), "no continuation memory is written");

    cleanup(&exec, &db_name).await;
}
/// B6.2: `--no-embedding` writes the lexical identity memory (no vector) and
/// still completes the task; the lexical channel finds it, the semantic one
/// has nothing to match.
#[tokio::test]
async fn no_embedding_writes_a_lexical_identity_memory() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let service = service(exec.clone());
    let repo_dir = temp_git_repo("https://gitlab.com/acme/ibis.git");
    let folder = repo_dir.path().to_string_lossy().to_string();
    let runner = runner(exec.clone());
    let cfg = project(&folder, "https://gitlab.com/acme/ibis.git");
    let (first, _, _) = resolve_repo_identities_with_continuation(
        exec.as_ref(),
        &cfg,
        &[],
        Some(&runner),
        &FakeProbe::dead("gitlab.com/acme/ibis"),
        None,
    )
    .await;
    assert_eq!(first.len(), 1);
    let repo = first[0].repo_id.clone();
    ingest_real_evidence(&exec, &folder, &repo).await;

    run_git(
        repo_dir.path(),
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/acme/ibis.git",
        ],
    );
    let moved = project(&folder, "https://github.com/acme/ibis.git");
    let (resolved, _, pending) = resolve_repo_identities_with_continuation(
        exec.as_ref(),
        &moved,
        &[],
        Some(&runner),
        &FakeProbe::dead("gitlab.com/acme/ibis"),
        None,
    )
    .await;
    assert!(resolved.is_empty());
    assert_eq!(pending.len(), 1);
    let store = DbTaskStore::new(exec.clone());
    let task_id = pending[0].task_id.clone();

    let report = resolve_identity_task(
        exec.as_ref(),
        &store,
        &task_id,
        ContinuationOutcome::Continued,
        "the gitlab remote was retired; the git history and tree are the same",
        "test",
        None,
        None,
    )
    .await
    .expect("resolve without an embedding");
    assert_eq!(report.task_status, "completed");
    let identity_memory = report.memory.expect("identity memory id");
    let rows = query(&exec, &format!("SELECT embedding FROM {identity_memory};")).await;
    assert_eq!(rows.len(), 1);
    assert!(
        matches!(
            rows::field(&rows[0], "embedding"),
            Value::None | Value::Null
        ),
        "no vector is written with --no-embedding"
    );
    let memories = list_ids(&service, &repo).await;
    assert!(
        memories.contains(&plain(&identity_memory)),
        "the lexical memory is visible through memory_list"
    );
    // `memory_search` is vector-gated (`embedding != NONE`), so the lexical
    // memory is visible through `memory_list` (the lexical surface) and is not
    // a semantic hit. This is the existing search contract, not a B6.2 change.
    assert!(
        !search_ids(&service, &repo, "identity_continued")
            .await
            .contains(&plain(&identity_memory)),
        "memory_search is vector-gated; the lexical memory is not a semantic hit"
    );
    let resolved_row = store
        .get(&task_id)
        .await
        .expect("get resolved task")
        .expect("resolved row");
    assert_eq!(resolved_row.status, "completed");

    cleanup(&exec, &db_name).await;
}

// ─────────────────────────────────────────────────────────────────────────
// WQ-13 C5 — auto: a labelled fake judge, the recorded resolution and undo
// ─────────────────────────────────────────────────────────────────────────

/// C5: `auto` + a labelled fake judge that says `continued` applies the
/// recorded, reversible resolution: same id, history grows, a completed
/// decision task carries the provider rationale/evidence/model/undo, and
/// `ibis identity undo` restores the previous current remote (append-only)
/// without mutating the original resolution row.
#[tokio::test]
async fn auto_mode_judges_continuation_and_undo_restores_the_remote() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let fixture = auto_fixture(&exec).await;
    let repo = fixture.repo.clone();
    let auto = auto_config(&fixture.folder, "https://github.com/acme/ibis.git");
    let judge = fake_judge(
        ContinuationConclusion::Continued {
            candidate: repo.clone(),
        },
        "fake-judge: the ancestry, tree and layout continue the repo; the gitlab remote is dead",
    );
    let (resolved, _, pending) = resolve_repo_identities_with_continuation_and_judge(
        exec.as_ref(),
        &auto,
        &[],
        Some(&fixture.runner),
        &FakeProbe::dead("gitlab.com/acme/ibis"),
        Some(Arc::new(FixedEmbedding)),
        Some(&judge),
    )
    .await;
    assert!(
        pending.is_empty(),
        "the judge resolved the sighting: {pending:?}"
    );
    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].repo_id, repo,
        "a continued decision keeps the id"
    );
    assert_eq!(resolved[0].source, RepoIdSource::Judged);

    // The history grows and the current remote moves.
    let history = query(
        &exec,
        &format!("SELECT remote, active FROM repo_remote WHERE repo = {repo} ORDER BY first_seen;"),
    )
    .await;
    let rows: Vec<(String, bool)> = history
        .iter()
        .map(|row| {
            (
                text(row, "remote"),
                matches!(rows::field(row, "active"), Value::Bool(true)),
            )
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            ("gitlab.com/acme/ibis".to_string(), false),
            ("github.com/acme/ibis".to_string(), true)
        ]
    );
    let current = query(&exec, &format!("SELECT remote FROM {repo};")).await;
    assert_eq!(text(&current[0], "remote"), "github.com/acme/ibis");

    // The decision task: the B5 memory_reflect envelope, completed, policy
    // auto, with the provider rationale/evidence/model/undo in the resolution.
    let task_rows = query(
        &exec,
        &format!(
            "SELECT id FROM task WHERE kind = 'memory_reflect' AND project = '{repo}' \
             ORDER BY created_at DESC LIMIT 1;"
        ),
    )
    .await;
    assert_eq!(task_rows.len(), 1, "one recorded auto decision");
    let task_id = rows::record_id(rows::field(&task_rows[0], "id"));
    let row = fixture
        .store
        .get(&task_id)
        .await
        .expect("get task")
        .expect("task row");
    assert_eq!(row.status, "completed");
    assert_eq!(row.active_key, None);
    let params = row.params.as_ref().expect("params");
    assert_eq!(params.decision_policy.as_deref(), Some("auto"));
    assert_eq!(
        params.decision_subject.as_deref(),
        Some("github.com/acme/ibis")
    );
    assert!(params
        .decision_reason
        .as_deref()
        .unwrap_or_default()
        .contains("fake-judge"));
    let evidence_before = params.decision_evidence.clone().expect("evidence");
    let evidence: serde_json::Value =
        serde_json::from_str(&evidence_before).expect("evidence json");
    assert_eq!(evidence["policy"], "auto");
    assert_eq!(evidence["judge"]["provider"], "fake-judge");
    assert_eq!(evidence["judge"]["model"], "fake-model");
    assert_eq!(evidence["resolution"]["outcome"], "continued");
    assert_eq!(evidence["resolution"]["repo"], repo);
    assert_eq!(
        evidence["resolution"]["previous_remote"],
        "gitlab.com/acme/ibis"
    );
    assert_eq!(evidence["resolution"]["judge"]["provider"], "fake-judge");
    assert!(evidence["resolution"]["undo"]
        .as_str()
        .unwrap_or_default()
        .contains("identity undo --decision"));
    let identity_memory = evidence["resolution"]["memory"]
        .as_str()
        .expect("identity memory")
        .to_string();

    let memory_rows = query(
        &exec,
        &format!("SELECT kind, title FROM {identity_memory};"),
    )
    .await;
    assert_eq!(memory_rows.len(), 1);
    assert_eq!(text(&memory_rows[0], "kind"), "decision");
    assert!(text(&memory_rows[0], "title").contains("identity_continued"));
    assert!(
        search_ids(&fixture.service, &repo, "identity continued")
            .await
            .contains(&plain(&identity_memory)),
        "the identity memory is recall-visible"
    );
    assert!(
        list_ids(&fixture.service, &repo)
            .await
            .contains(&fixture.memory),
        "the pre-existing memory stays"
    );

    // Undo: restore the previous current remote, append the reversal fact,
    // mark the continuation memory overturned; the task evidence is untouched.
    let report = undo_identity_decision(
        exec.as_ref(),
        &fixture.store,
        &task_id,
        "the rename was a false positive",
        "test",
        None,
    )
    .await
    .expect("undo");
    assert!(!report.replayed);
    assert_eq!(report.repo, repo);
    assert_eq!(report.restored_remote, "gitlab.com/acme/ibis");
    assert_eq!(report.overturned_remote, "github.com/acme/ibis");
    assert!(report.memory.contains("identity_continued_undone"));
    let current = query(&exec, &format!("SELECT remote FROM {repo};")).await;
    assert_eq!(text(&current[0], "remote"), "gitlab.com/acme/ibis");
    let history = query(
        &exec,
        &format!("SELECT remote, active FROM repo_remote WHERE repo = {repo} ORDER BY first_seen;"),
    )
    .await;
    let rows: Vec<(String, bool)> = history
        .iter()
        .map(|row| {
            (
                text(row, "remote"),
                matches!(rows::field(row, "active"), Value::Bool(true)),
            )
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            ("gitlab.com/acme/ibis".to_string(), true),
            ("github.com/acme/ibis".to_string(), false)
        ],
        "history is append-only; only the active marker moves back"
    );
    let continuation_status = query(&exec, &format!("SELECT status FROM {identity_memory};")).await;
    assert_eq!(text(&continuation_status[0], "status"), "superseded");
    let reversal_rows = query(
        &exec,
        &format!("SELECT status, details FROM {};", report.memory),
    )
    .await;
    assert_eq!(reversal_rows.len(), 1);
    assert_eq!(text(&reversal_rows[0], "status"), "current");
    let details = ibis_search::memory::details::details_json_from_value(rows::field(
        &reversal_rows[0],
        "details",
    ));
    assert_eq!(
        details["identity_event"].as_str(),
        Some("identity_continued_undone")
    );
    assert_eq!(details["undo_of"].as_str(), Some(task_id.as_str()));
    assert_eq!(details["overturned"].as_bool(), Some(true));
    assert_eq!(
        details["restored_remote"].as_str(),
        Some("gitlab.com/acme/ibis")
    );
    let after = fixture
        .store
        .get(&task_id)
        .await
        .expect("get task")
        .expect("task row");
    assert_eq!(
        after
            .params
            .as_ref()
            .and_then(|params| params.decision_evidence.as_deref()),
        Some(evidence_before.as_str()),
        "the original resolution row is never mutated"
    );

    // A second undo is an idempotent replay; no second reversal memory.
    let replay = undo_identity_decision(
        exec.as_ref(),
        &fixture.store,
        &task_id,
        "again",
        "test",
        None,
    )
    .await
    .expect("replay");
    assert!(replay.replayed);
    assert_eq!(replay.memory, report.memory);
    let reversal_count = query(
        &exec,
        &format!(
            "SELECT id FROM memory WHERE project = {repo} \
             AND title CONTAINS 'identity_continued undone';"
        ),
    )
    .await;
    assert_eq!(reversal_count.len(), 1);

    cleanup(&exec, &db_name).await;
}

/// C5: `auto` + a labelled fake judge that says `forked` mints the new repo
/// and the permanent lineage edge; the parent keeps its id/memories/history
/// and the decision task records the forked resolution (never a fusion).
#[tokio::test]
async fn auto_mode_judges_a_fork_without_fusing() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let fixture = auto_fixture(&exec).await;
    let parent = fixture.repo.clone();
    let auto = auto_config(&fixture.folder, "https://github.com/acme/ibis.git");
    let judge = fake_judge(
        ContinuationConclusion::Forked {
            candidate: parent.clone(),
        },
        "fake-judge: the trees diverged; the sighting is a fork, not a continuation",
    );
    let (resolved, _, pending) = resolve_repo_identities_with_continuation_and_judge(
        exec.as_ref(),
        &auto,
        &[],
        Some(&fixture.runner),
        &FakeProbe::dead("gitlab.com/acme/ibis"),
        Some(Arc::new(FixedEmbedding)),
        Some(&judge),
    )
    .await;
    assert!(pending.is_empty(), "a judged fork is not an abstention");
    assert_eq!(resolved.len(), 1);
    let child = resolved[0].repo_id.clone();
    assert_ne!(child, parent, "a judged fork mints a new id");
    assert_eq!(resolved[0].source, RepoIdSource::Fork);
    assert_eq!(
        fork_parents(exec.as_ref(), &child)
            .await
            .expect("fork parents"),
        vec![parent.clone()]
    );

    // Never a fusion: the parent keeps its id/memory/history; the child owns
    // only its own fork memory.
    let parent_memories = list_ids(&fixture.service, &parent).await;
    assert!(parent_memories.contains(&fixture.memory));
    let child_memories = list_ids(&fixture.service, &child).await;
    assert_eq!(child_memories.len(), 1);
    assert!(child_memories[0].contains("identity_forked"));
    let parent_history = query(
        &exec,
        &format!("SELECT remote FROM repo_remote WHERE repo = {parent};"),
    )
    .await;
    assert_eq!(parent_history.len(), 1);
    assert_eq!(text(&parent_history[0], "remote"), "gitlab.com/acme/ibis");

    // The decision task is completed with the forked resolution and the
    // permanent-edge undo.
    let task_rows = query(
        &exec,
        &format!(
            "SELECT id FROM task WHERE kind = 'memory_reflect' AND project = '{parent}' \
             ORDER BY created_at DESC LIMIT 1;"
        ),
    )
    .await;
    assert_eq!(task_rows.len(), 1);
    let task_id = rows::record_id(rows::field(&task_rows[0], "id"));
    let row = fixture
        .store
        .get(&task_id)
        .await
        .expect("get task")
        .expect("task row");
    assert_eq!(row.status, "completed");
    let evidence: serde_json::Value = serde_json::from_str(
        row.params
            .as_ref()
            .and_then(|params| params.decision_evidence.as_deref())
            .expect("evidence"),
    )
    .expect("evidence json");
    assert_eq!(evidence["resolution"]["outcome"], "forked");
    assert_eq!(evidence["resolution"]["repo"], child);
    assert_eq!(evidence["resolution"]["parent"], parent);
    assert!(evidence["resolution"]["undo"]
        .as_str()
        .unwrap_or_default()
        .contains("permanent"));

    cleanup(&exec, &db_name).await;
}

/// C5: `auto` without a provider is `Unavailable`: the policy falls back to
/// the B5 task path (queued, no mint, no fusion), never a fabricated verdict.
#[tokio::test]
async fn auto_mode_without_a_provider_queues_the_task() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let fixture = auto_fixture(&exec).await;
    let auto = auto_config(&fixture.folder, "https://github.com/acme/ibis.git");
    let (resolved, _, pending) = resolve_repo_identities_with_continuation(
        exec.as_ref(),
        &auto,
        &[],
        Some(&fixture.runner),
        &FakeProbe::dead("gitlab.com/acme/ibis"),
        None,
    )
    .await;
    assert!(
        resolved.is_empty(),
        "no provider: the sighting stays unresolved"
    );
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].candidate, fixture.repo);
    let row = fixture
        .store
        .get(&pending[0].task_id)
        .await
        .expect("get task")
        .expect("task row");
    assert_eq!(row.status, "queued");
    let params = row.params.as_ref().expect("params");
    assert_eq!(params.decision_policy.as_deref(), Some("task"));
    assert!(params
        .decision_reason
        .as_deref()
        .unwrap_or_default()
        .contains("provider unavailable"));
    let current = query(&exec, &format!("SELECT remote FROM {};", fixture.repo)).await;
    assert_eq!(text(&current[0], "remote"), "gitlab.com/acme/ibis");
    let memories = query(
        &exec,
        &format!(
            "SELECT id FROM memory WHERE project = {} \
             AND title CONTAINS 'identity_continued';",
            fixture.repo
        ),
    )
    .await;
    assert!(memories.is_empty(), "no continuation memory is written");

    cleanup(&exec, &db_name).await;
}

/// C5: `auto` + a labelled fake judge that says `ambiguous` queues the B5 task
/// with the provider's rationale and records the resolution as queued; it
/// mints/fuses nothing and is not undoable (it is not a resolution).
#[tokio::test]
async fn auto_mode_queues_a_judged_ambiguous_task() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let fixture = auto_fixture(&exec).await;
    let parent = fixture.repo.clone();
    let auto = auto_config(&fixture.folder, "https://github.com/acme/ibis.git");
    let judge = fake_judge(
        ContinuationConclusion::Ambiguous {
            candidate: parent.clone(),
        },
        "fake-judge: the ancestry overlaps but the tree is inconclusive",
    );
    let (resolved, _, pending) = resolve_repo_identities_with_continuation_and_judge(
        exec.as_ref(),
        &auto,
        &[],
        Some(&fixture.runner),
        &FakeProbe::dead("gitlab.com/acme/ibis"),
        Some(Arc::new(FixedEmbedding)),
        Some(&judge),
    )
    .await;
    assert!(resolved.is_empty(), "an ambiguous verdict mints nothing");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].candidate, parent);
    let row = fixture
        .store
        .get(&pending[0].task_id)
        .await
        .expect("get task")
        .expect("task row");
    assert_eq!(row.status, "queued");
    let params = row.params.as_ref().expect("params");
    assert_eq!(params.decision_policy.as_deref(), Some("auto"));
    assert!(params
        .decision_reason
        .as_deref()
        .unwrap_or_default()
        .contains("fake-judge"));
    let evidence: serde_json::Value = serde_json::from_str(
        params
            .decision_evidence
            .as_deref()
            .expect("decision evidence"),
    )
    .expect("evidence json");
    assert_eq!(evidence["resolution"]["outcome"], "ambiguous");
    assert_eq!(evidence["resolution"]["task_status"], "queued");
    assert_eq!(evidence["resolution"]["judge"]["provider"], "fake-judge");
    let current = query(&exec, &format!("SELECT remote FROM {parent};")).await;
    assert_eq!(text(&current[0], "remote"), "gitlab.com/acme/ibis");
    let memories = query(
        &exec,
        &format!(
            "SELECT id FROM memory WHERE project = {parent} \
             AND title CONTAINS 'identity_continued';"
        ),
    )
    .await;
    assert!(memories.is_empty(), "no continuation memory is written");
    let refused = undo_identity_decision(
        exec.as_ref(),
        &fixture.store,
        &pending[0].task_id,
        "not a resolution",
        "test",
        None,
    )
    .await
    .expect_err("an ambiguous task is not a resolution");
    assert!(refused.contains("ambiguous"), "{refused}");

    cleanup(&exec, &db_name).await;
}

/// C5: the hard law wins before the provider. A hostile AI provider that would
/// panic if consulted is never asked: the live old remote forces the B5 fork
/// (new id + forked_from), and no decision task is written because the law is
/// not a model decision.
#[tokio::test]
async fn auto_hostile_provider_is_overridden_by_the_live_old_remote_law() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let fixture = auto_fixture(&exec).await;
    let parent = fixture.repo.clone();
    let auto = auto_config(&fixture.folder, "https://github.com/acme/ibis.git");
    let hostile = ContinuationJudge::Ai(Arc::new(PanicJudgeAi));
    let (resolved, _, pending) = resolve_repo_identities_with_continuation_and_judge(
        exec.as_ref(),
        &auto,
        &[],
        Some(&fixture.runner),
        &FakeProbe::live("gitlab.com/acme/ibis"),
        Some(Arc::new(FixedEmbedding)),
        Some(&hostile),
    )
    .await;
    assert!(pending.is_empty(), "a live old remote is not an abstention");
    assert_eq!(resolved.len(), 1);
    let child = resolved[0].repo_id.clone();
    assert_ne!(child, parent, "a live old remote mints a fork");
    assert_eq!(resolved[0].source, RepoIdSource::Fork);
    assert_eq!(
        fork_parents(exec.as_ref(), &child)
            .await
            .expect("fork parents"),
        vec![parent.clone()]
    );
    let tasks = query(&exec, "SELECT id FROM task WHERE kind = 'memory_reflect';").await;
    assert!(
        tasks.is_empty(),
        "the hard law is not a model decision: no decision task"
    );
    let parent_memories = list_ids(&fixture.service, &parent).await;
    assert!(parent_memories.contains(&fixture.memory));
    let child_memories = list_ids(&fixture.service, &child).await;
    assert_eq!(child_memories.len(), 1);
    assert!(child_memories[0].contains("identity_forked"));

    cleanup(&exec, &db_name).await;
}
