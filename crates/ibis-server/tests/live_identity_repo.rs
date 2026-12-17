//! WQ-13 B1 live acceptance: assigned repo id + append-only remote history.
//!
//! `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`, root/root);
//! scratch database per test, removed at the end. With `IBIS_LIVE_REQUIRED=1`
//! an unreachable server fails instead of skipping.

use std::sync::Arc;

use ibis_core::config::{Config, ProjectConfig};
use ibis_db::executor::{Executor, SurrealDbExecutor, Vars};
use ibis_db::schema;
use ibis_db::value::{RecordId, Value};
use ibis_git::project::read_local_identity;
use ibis_server::assembly::check_legacy_identity_artifacts;
use ibis_server::repo_identity::{resolve_repo_identities_without_continuation, RepoIdSource};

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("identity_repo_live_{}", uuid::Uuid::new_v4().simple());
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
    Some((Arc::new(exec) as Arc<dyn Executor>, db_name))
}

async fn cleanup(exec: &Arc<dyn Executor>, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

fn project(name: &str, folder: &str, url: &str) -> ProjectConfig {
    ProjectConfig {
        name: name.to_string(),
        working_repo_path: folder.to_string(),
        url: url.to_string(),
        ..Default::default()
    }
}

#[tokio::test]
async fn assigned_repo_id_survives_a_remote_change_and_a_clone() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema");

    let dir = tempfile::TempDir::new().expect("tempdir");
    let folder = dir.path().to_string_lossy().to_string();
    let cfg = Config {
        projects: vec![project("Widget", &folder, "")],
        ..Default::default()
    };

    // First sighting: no remote, no declaration -> mint and write the file.
    let (first, _) = resolve_repo_identities_without_continuation(exec.as_ref(), &cfg, &[]).await;
    assert_eq!(first.len(), 1);
    let identity = &first[0];
    assert!(
        identity.repo_id.contains("repo:⟨"),
        "assigned id: {}",
        identity.repo_id
    );
    assert_eq!(identity.source, RepoIdSource::Assigned);
    let local = read_local_identity(&folder).expect("identity file");
    assert_eq!(local.repo_id().as_deref(), Some(identity.repo_id.as_str()));

    // The same no-remote project resolves the same id from the declaration.
    let (again, _) = resolve_repo_identities_without_continuation(exec.as_ref(), &cfg, &[]).await;
    assert_eq!(again[0].repo_id, identity.repo_id);
    assert_eq!(again[0].source, RepoIdSource::Local);

    // Add a remote: the declaration keeps the id; the history gets one row.
    let cfg = Config {
        projects: vec![project(
            "Widget",
            &folder,
            "https://github.com/acme/widget.git",
        )],
        ..Default::default()
    };
    let (with_remote, _) =
        resolve_repo_identities_without_continuation(exec.as_ref(), &cfg, &[]).await;
    assert_eq!(with_remote[0].repo_id, identity.repo_id);
    assert_eq!(with_remote[0].remote, "github.com/acme/widget");

    // Change the remote: same id, two history rows, the new one active.
    let cfg = Config {
        projects: vec![project(
            "Widget",
            &folder,
            "https://github.com/other/widget.git",
        )],
        ..Default::default()
    };
    let (renamed, _) = resolve_repo_identities_without_continuation(exec.as_ref(), &cfg, &[]).await;
    assert_eq!(renamed[0].repo_id, identity.repo_id);
    assert_eq!(renamed[0].remote, "github.com/other/widget");

    let mut vars = Vars::new();
    vars.insert(
        "repo".into(),
        Value::RecordId(RecordId::new("repo", local.repo.clone())),
    );
    let outcome = exec
        .smart_query(
            "SELECT remote, active FROM repo_remote WHERE repo = $repo ORDER BY first_seen;",
            vars,
        )
        .await
        .expect("history query");
    let rows = ibis_search::rows::normalize_rows(&outcome).unwrap_or_default();
    assert_eq!(rows.len(), 2, "one row per remote");
    let objects = ibis_search::rows::object_rows(&rows);
    let active: Vec<(String, bool)> = objects
        .iter()
        .map(|row| {
            (
                ibis_search::rows::scalar_string(ibis_search::rows::field(row, "remote")),
                matches!(ibis_search::rows::field(row, "active"), Value::Bool(true)),
            )
        })
        .collect();
    assert_eq!(active[0], ("github.com/acme/widget".to_string(), false));
    assert_eq!(active[1], ("github.com/other/widget".to_string(), true));

    // A second clone with the same remote resolves the same id (history).
    let clone = tempfile::TempDir::new().expect("clone");
    let clone_folder = clone.path().to_string_lossy().to_string();
    let clone_cfg = Config {
        projects: vec![project(
            "Widget",
            &clone_folder,
            "https://github.com/other/widget.git",
        )],
        ..Default::default()
    };
    let (clone_ids, _) =
        resolve_repo_identities_without_continuation(exec.as_ref(), &clone_cfg, &[]).await;
    assert_eq!(clone_ids[0].repo_id, identity.repo_id);
    assert_eq!(clone_ids[0].source, RepoIdSource::History);

    cleanup(&exec, &db_name).await;
}

#[tokio::test]
async fn assigned_ids_ignore_explicit_key_claims_and_warn_on_bad_urls() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema");

    let one = tempfile::TempDir::new().expect("one");
    let two = tempfile::TempDir::new().expect("two");
    let bad = tempfile::TempDir::new().expect("bad");
    let one = one.path().to_string_lossy().to_string();
    let two = two.path().to_string_lossy().to_string();
    let bad = bad.path().to_string_lossy().to_string();

    // A0-05/A0-06 translated: the explicit key is evidence, not an id; two
    // different remotes get two assigned ids even when they claim one key.
    let cfg = Config {
        projects: vec![
            ProjectConfig {
                key: "acme/widget".to_string(),
                ..project("Widget", &one, "https://github.com/acme/widget.git")
            },
            ProjectConfig {
                key: "acme/widget".to_string(),
                ..project("Widget", &two, "https://github.com/other/widget.git")
            },
            // A0-10: a bad configured URL masks the origin and warns.
            project("Bad", &bad, "not-a-url"),
        ],
        ..Default::default()
    };
    let (ids, _) = resolve_repo_identities_without_continuation(exec.as_ref(), &cfg, &[]).await;
    assert_eq!(ids.len(), 3);
    assert_ne!(ids[0].repo_id, ids[1].repo_id);
    assert!(ids[0].repo_id.contains("repo:⟨"));
    assert!(ids[1].repo_id.contains("repo:⟨"));
    assert!(
        ids[2]
            .warning
            .as_deref()
            .unwrap_or("")
            .contains("not a normalizable git remote"),
        "bad URL warning: {:?}",
        ids[2].warning
    );

    // A0-16 translated: one remote resolves to one id even when two projects
    // declare different keys.
    let three = tempfile::TempDir::new().expect("three");
    let four = tempfile::TempDir::new().expect("four");
    let three = three.path().to_string_lossy().to_string();
    let four = four.path().to_string_lossy().to_string();
    let cfg = Config {
        projects: vec![
            ProjectConfig {
                key: "key-one".to_string(),
                ..project("A", &three, "https://github.com/acme/widget.git")
            },
            ProjectConfig {
                key: "key-two".to_string(),
                ..project("B", &four, "https://github.com/acme/widget.git")
            },
        ],
        ..Default::default()
    };
    let (same, _) = resolve_repo_identities_without_continuation(exec.as_ref(), &cfg, &[]).await;
    assert_eq!(same.len(), 2);
    assert_eq!(same[0].repo_id, same[1].repo_id);
    assert_eq!(same[1].source, RepoIdSource::History);

    cleanup(&exec, &db_name).await;
}

/// WQ-13 B6.1: the startup probe is clean on a greenfield store and reports
/// every removed artifact on a legacy one (without blocking).
#[tokio::test]
async fn legacy_identity_artifacts_are_reported_without_blocking() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(exec.as_ref())
        .await
        .expect("init schema");
    let clean = check_legacy_identity_artifacts(exec.as_ref()).await;
    assert!(
        clean.is_empty(),
        "a greenfield store has no legacy artifacts: {clean:?}"
    );

    // Recreate the pre-B6.1 artifacts: a legacy repo id, the removed table
    // and the removed fields.
    exec.execute(
        "DEFINE TABLE IF NOT EXISTS has_memory TYPE RELATION IN repo OUT memory SCHEMAFULL; \
         DEFINE FIELD IF NOT EXISTS name ON TABLE repo TYPE option<string>; \
         DEFINE FIELD IF NOT EXISTS has_memory_edges ON TABLE repo \
             TYPE array<record<has_memory>> DEFAULT [] READONLY; \
         DEFINE FIELD IF NOT EXISTS has_memory_edges ON TABLE memory \
             TYPE array<record<has_memory>> DEFAULT [] READONLY; \
         CREATE repo:⟨legacy_slug⟩ SET label = 'legacy', status = 'active';",
    )
    .await
    .expect("seed legacy artifacts");

    let legacy = check_legacy_identity_artifacts(exec.as_ref()).await;
    assert!(!legacy.is_empty(), "the legacy store is reported");
    assert!(
        legacy
            .legacy_repo_ids
            .iter()
            .any(|id| id.contains("legacy_slug")),
        "the legacy repo id is reported: {:?}",
        legacy.legacy_repo_ids
    );
    assert!(legacy.has_memory_table);
    assert!(legacy.repo_name_field);
    assert!(legacy.repo_has_memory_edges);
    assert!(legacy.memory_has_memory_edges);

    cleanup(&exec, &db_name).await;
}
