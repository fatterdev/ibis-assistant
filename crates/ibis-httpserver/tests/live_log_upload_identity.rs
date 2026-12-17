//! WQ-13 B6.1 live acceptance: the HTTP upload lane resolves the project to
//! the assigned `repo:<ulid>` and links `source_file` + the DB branch-tip
//! baseline. No id is ever derived from the display name.
//!
//! `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`, root/root);
//! scratch database per test, removed at the end. With `IBIS_LIVE_REQUIRED=1`
//! an unreachable server fails instead of skipping.

use std::sync::Arc;

use async_trait::async_trait;
use ibis_ai::{AIProvider, AiError};
use ibis_core::config::Config;
use ibis_db::executor::{Executor, SurrealDbExecutor, Vars};
use ibis_db::schema;
use ibis_db::value::Value;
use ibis_httpserver::upload::IngestAnalyzer;
use ibis_httpserver::LogUploadAnalyzer;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";

struct UploadAi;

#[async_trait]
impl AIProvider for UploadAi {
    fn name(&self) -> &str {
        "upload-live-ai"
    }

    async fn is_functional(&self) -> bool {
        true
    }

    async fn embed_text(&self, _text: &str) -> Result<Vec<f32>, AiError> {
        Ok(vec![0.1; 768])
    }

    async fn generate_content(
        &self,
        _contents: &[ibis_ai::types::Content],
        _config: ibis_ai::types::GenerationConfig,
    ) -> Result<ibis_ai::types::Candidate, AiError> {
        Ok(ibis_ai::types::Candidate {
            content: ibis_ai::types::Content {
                parts: vec![ibis_ai::types::Part {
                    text: r#"[{"category":"UPLOAD_LINK","stack_trace":"boom in app","file":"src/app.rs","line":7,"symbol":"","cause":"c","severity":6,"template":"boom in app <VAR>","supersedes":[]}]"#.to_string(),
                }],
                ..Default::default()
            },
            ..Default::default()
        })
    }
}

fn scratch_name() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("log_upload_identity_{nanos}")
}

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = scratch_name();
    let exec =
        match SurrealDbExecutor::connect(&url, "ibis_db_tests", &db_name, "root", "root").await {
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
    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema");
    Some((exec, db_name))
}

async fn count(exec: &dyn Executor, sql: &str) -> f64 {
    let outcome = exec.execute(sql).await.expect("count query");
    let values = ibis_search_rows::normalize(&outcome);
    values
        .first()
        .map(|row| ibis_search_rows::numeric(row, "count"))
        .unwrap_or(0.0)
}

/// Minimal row helpers without a new crate dependency.
mod ibis_search_rows {
    use ibis_db::executor::QueryOutcome;
    use ibis_db::value::{Number, Object, Value};

    pub fn normalize(outcome: &QueryOutcome) -> Vec<&Object> {
        match outcome.first() {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|v| match v {
                    Value::Object(obj) => Some(obj),
                    _ => None,
                })
                .collect(),
            Some(Value::Object(obj)) => vec![obj],
            _ => Vec::new(),
        }
    }

    pub fn numeric(row: &Object, key: &str) -> f64 {
        match row.get(key) {
            Some(Value::Number(Number::Int(v))) => *v as f64,
            Some(Value::Number(Number::Float(v))) => *v,
            _ => 0.0,
        }
    }
}

#[tokio::test]
async fn http_upload_links_the_assigned_repo_and_branch_tip() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let repo_id = ibis_db::ids::new_repo_id();
    let repo_key = repo_id
        .trim_start_matches("repo:⟨")
        .trim_end_matches('⟩')
        .to_string();
    exec.execute(&format!(
        "DEFINE FIELD IF NOT EXISTS name ON TABLE branch TYPE option<string>; \
         CREATE {repo_id} SET label = 'upload-proj', status = 'active', created_at = time::now(); \
         CREATE branch:⟨upload_main⟩ SET name = 'main'; \
         CREATE commit:⟨upload_tip⟩ SET hash = 'abc123'; \
         RELATE {repo_id}->contains->branch:⟨upload_main⟩; \
         RELATE branch:⟨upload_main⟩->pointed_to->commit:⟨upload_tip⟩;"
    ))
    .await
    .expect("seed repo + branch tip");

    let resolved = ibis_ingest_logs::resolve_assigned_repo_id(Some(exec.as_ref()), "upload-proj")
        .await
        .expect("the label resolves");
    assert_eq!(resolved, repo_id, "label lookup returns the assigned id");
    assert_eq!(
        ibis_ingest_logs::resolve_assigned_repo_id(Some(exec.as_ref()), &repo_id).await,
        Some(repo_id.clone()),
        "an explicit assigned id is canonicalized, not derived"
    );
    assert_eq!(
        ibis_ingest_logs::resolve_assigned_repo_id(Some(exec.as_ref()), "no-such-project").await,
        None,
        "an unknown display name is never turned into an id"
    );

    let cfg = Config {
        logs_root: std::env::temp_dir()
            .join(format!("ibis_upload_{repo_key}"))
            .display()
            .to_string(),
        ..Default::default()
    };
    let provider = Arc::new(UploadAi) as Arc<dyn AIProvider>;
    let ai = Arc::new(ibis_ai::Client::new(
        Some(provider.clone()),
        Some(provider),
        None,
    ));
    let analyzer = IngestAnalyzer::new(Arc::new(cfg), Some(exec.clone()), Some(ai));
    let anomalies = analyzer
        .analyze("upload-proj", "app.log", &["boom in app 7".to_string()])
        .await
        .expect("upload analysis");
    assert_eq!(anomalies.len(), 1, "one classified anomaly: {anomalies:?}");

    // The anomaly links the canonical source_file of the ASSIGNED repo.
    let source_file = ibis_db::ids::source_file_id(&repo_id, "src/app.rs");
    let mut vars = Vars::new();
    vars.insert("rel".into(), Value::from_t("src/app.rs"));
    vars.insert("label".into(), Value::from_t("upload-proj"));
    let outcome = exec
        .smart_query(
            &format!("SELECT rel_path, repo_name FROM {source_file};"),
            vars,
        )
        .await
        .expect("source_file read");
    let text = format!("{:?}", outcome.first());
    assert!(text.contains("src/app.rs"), "source_file rel_path: {text}");
    assert!(
        text.contains("upload-proj"),
        "source_file repo_name: {text}"
    );

    // The DB branch-tip baseline is persisted on the project record.
    let project_id = ibis_db::ids::format_record_id("project", "upload_proj");
    let outcome = exec
        .execute(&format!(
            "SELECT baseline_commit, baseline_source FROM {project_id};"
        ))
        .await
        .expect("project baseline read");
    let text = format!("{:?}", outcome.first());
    assert!(
        text.contains("abc123"),
        "baseline_commit is the tip: {text}"
    );
    assert!(text.contains("db_branch"), "baseline source: {text}");

    // A project with no repo row skips the repo-derived links instead of
    // deriving `repo:<slug>` from the name.
    let _ = analyzer
        .analyze(
            "no-such-project",
            "other.log",
            &["boom in app 8".to_string()],
        )
        .await
        .expect("analysis without a repo");
    let leaked = count(
        exec.as_ref(),
        "SELECT count() AS count FROM source_file WHERE repo_name = 'no-such-project' GROUP ALL;",
    )
    .await;
    assert_eq!(leaked, 0.0, "no name-derived source_file link");

    // An ambiguous label is refused (two rows), never guessed.
    exec.execute(
        "CREATE repo:⟨dup_a⟩ SET label = 'dup-proj', status = 'active'; \
         CREATE repo:⟨dup_b⟩ SET label = 'dup-proj', status = 'active';",
    )
    .await
    .expect("duplicate labels");
    assert_eq!(
        ibis_ingest_logs::resolve_assigned_repo_id(Some(exec.as_ref()), "dup-proj").await,
        None,
        "an ambiguous label is not resolved"
    );

    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}
