//! WQ-14 T2.2 - live `ibis health advice` CLI gate.
//!
//! Seeds a scratch SurrealDB 4.0 database (`IBIS_SPIKE_SURREAL_URL`, default
//! `ws://127.0.0.1:38000`, root/root), runs the real `ibis` binary with
//! connection overrides, and verifies list/ack/dismiss/apply plus the exit
//! codes. Skips gracefully when the DB is unreachable unless
//! `IBIS_LIVE_REQUIRED=1`.

use std::process::Command;
use std::sync::Arc;

use ibis_core::health::{AdviceStatus, OutcomeVerdict};
use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::schema;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";
const DIM: usize = 768;

const KEY_REVIEW: &str = "11111111111111111111111111111111";
const KEY_TASK: &str = "22222222222222222222222222222222";
const KEY_LOG: &str = "33333333333333333333333333333333";
const KEY_UNKNOWN: &str = "99999999999999999999999999999999";

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("t22_cli_{}", uuid::Uuid::new_v4().simple());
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
    let exec = Arc::new(exec) as Arc<dyn Executor>;
    schema::init_schema_with_dimension(exec.as_ref(), DIM)
        .await
        .expect("init schema");
    Some((exec, db_name))
}

async fn seed(exec: &dyn Executor) {
    for (key, rule, severity, message, evidence) in [
        (
            KEY_REVIEW,
            "review_backlog",
            "warn",
            "63 pending, oldest 21d",
            "evidence = {}",
        ),
        (
            KEY_TASK,
            "task_stuck",
            "error",
            "queued > 30 min",
            "evidence = {}",
        ),
        (
            KEY_LOG,
            "log_unbounded",
            "info",
            "plugin.log > 100 MiB",
            "evidence = { 'storage.log.bytes': 104857600 }",
        ),
    ] {
        let sql = format!(
            "CREATE health_advice SET rule = '{rule}', severity = '{severity}', \
             status = 'open', scope = 'global', dedupe_key = '{key}', \
             message = '{message}', {evidence}, created_at = time::now(), \
             updated_at = time::now();"
        );
        exec.execute(&sql).await.expect("seed advice");
    }
}

fn cli(db: &str, args: &[&str]) -> std::process::Output {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    Command::new(env!("CARGO_BIN_EXE_ibis"))
        .args(args)
        .args([
            "--url", &url, "--ns", NS, "--db", db, "--user", "root", "--pass", "root",
        ])
        .output()
        .expect("run ibis health advice")
}

fn json(output: &std::process::Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "CLI stdout is not JSON ({error}): stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

#[tokio::test]
async fn health_advice_cli_lifecycle_on_live_4_0() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    seed(exec.as_ref()).await;

    // list --status all --json: three rows, exit 0.
    let output = cli(
        &db_name,
        &["health", "advice", "list", "--status", "all", "--json"],
    );
    assert!(output.status.success(), "{output:?}");
    let payload = json(&output);
    assert_eq!(payload["count"], 3, "{payload}");
    let rules: Vec<&str> = payload["advice"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["rule"].as_str().unwrap())
        .collect();
    assert!(rules.contains(&"review_backlog"), "{rules:?}");
    assert!(rules.contains(&"task_stuck"), "{rules:?}");
    assert!(rules.contains(&"log_unbounded"), "{rules:?}");

    // Severity filter and text output.
    let output = cli(
        &db_name,
        &["health", "advice", "list", "--severity", "warn"],
    );
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("ADVICE 1"), "{text}");
    assert!(text.contains("review_backlog"), "{text}");
    assert!(!text.contains("task_stuck"), "{text}");

    // No matching rows is exit 1.
    let output = cli(
        &db_name,
        &["health", "advice", "list", "--status", "dismissed"],
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");

    // ack / dismiss / apply.
    let output = cli(
        &db_name,
        &[
            "health",
            "advice",
            "ack",
            KEY_REVIEW,
            "--note",
            "ops check",
            "--json",
        ],
    );
    assert!(output.status.success(), "{output:?}");
    let payload = json(&output);
    assert_eq!(payload["changed"], true, "{payload}");
    assert_eq!(payload["status"], "acknowledged", "{payload}");
    assert_eq!(payload["note"], "ops check");

    let output = cli(
        &db_name,
        &["health", "advice", "dismiss", KEY_TASK, "--json"],
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(json(&output)["status"], "dismissed");

    let output = cli(
        &db_name,
        &[
            "health",
            "advice",
            "apply",
            KEY_LOG,
            "--note",
            "manual apply",
            "--json",
        ],
    );
    assert!(output.status.success(), "{output:?}");
    let payload = json(&output);
    assert_eq!(payload["status"], "applied", "{payload}");

    // The manual apply records the audit/outcome and does not execute the
    // action (no auto_safe marker, verdict unknown).
    let applied = ibis_search::health::get_advice(exec.as_ref(), KEY_LOG)
        .await
        .expect("read applied advice")
        .expect("row");
    assert_eq!(applied.status, AdviceStatus::Applied);
    assert_eq!(applied.note.as_deref(), Some("manual apply"));
    let outcome = applied.outcome.expect("manual outcome");
    assert_eq!(outcome.applied_by.as_deref(), Some("manual"));
    assert_eq!(outcome.verdict, OutcomeVerdict::Unknown);
    assert_eq!(outcome.metric.as_str(), "storage.log.bytes");
    assert_eq!(outcome.before, 104857600.0);
    assert_eq!(outcome.after, outcome.before);

    // Invalid id is usage (2); a valid unknown id is no-change (1).
    let output = cli(&db_name, &["health", "advice", "ack", "not-a-key"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let output = cli(&db_name, &["health", "advice", "ack", KEY_UNKNOWN]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");

    // A terminal row is a no-op (exit 1) and keeps its status.
    let output = cli(&db_name, &["health", "advice", "ack", KEY_TASK, "--json"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let payload = json(&output);
    assert_eq!(payload["changed"], false);
    assert_eq!(payload["status"], "dismissed");

    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}
