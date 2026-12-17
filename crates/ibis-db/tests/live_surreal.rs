//! Live SurrealDB integration tests.
//!
//! Requires a running SurrealDB server: `IBIS_SPIKE_SURREAL_URL`
//! (default `ws://127.0.0.1:38000`, root/root). Every test skips gracefully
//! (prints and returns) when the server is unreachable, so `cargo test` stays
//! green without the sidecar.
//!
//! The process-lifecycle test additionally honors `IBIS_SURREAL_BIN` (path to a
//! `surreal` binary) and is skipped when unset.

use chrono::Utc;
use surrealdb::types::{Object, RecordId, RecordIdKey, SurrealValue, ToSql, Value};

use ibis_db::executor::{vars, Executor, SurrealDbExecutor, Vars};
use ibis_db::migrate;
use ibis_db::schema;
use ibis_db::tables::{MemoryKind, MemoryRow, MemoryStatus, Visibility};
use ibis_db::value::{Embedding, F64, I64};

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";

/// Connects to the shared dev server and selects a scratch database.
/// Returns `None` when the server is unreachable (test skips) — unless
/// `IBIS_LIVE_REQUIRED=1` (CI live gate): then a failed connection FAILS the
/// test instead of skipping it, and skipped live tests can never pass CI.
async fn connect_scratch() -> Option<(SurrealDbExecutor, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("laneb_{}", uuid::Uuid::new_v4().simple());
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
    Some((exec, db_name))
}

async fn cleanup(exec: &SurrealDbExecutor, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

#[tokio::test]
async fn fresh_schema_init_is_idempotent_and_spots_rows() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };

    // Full final-state DDL (migrations 1–5 folded in), executed twice to prove
    // the statements re-run safely.
    schema::init_schema(&exec).await.expect("init schema");
    schema::init_schema(&exec).await.expect("re-init schema");

    // Spot row: server-side defaults from the typed memory fields.
    exec.execute("CREATE memory:⟨t1⟩ SET content = 'spot';")
        .await
        .expect("create memory");
    let rows: Vec<MemoryRow> = exec
        .smart_query("SELECT * FROM memory:⟨t1⟩;", Vars::new())
        .await
        .expect("select memory")
        .rows("SELECT * FROM memory:⟨t1⟩;")
        .expect("decode memory");
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.id.key, RecordIdKey::String("t1".to_string()));
    assert_eq!(row.kind, MemoryKind::Fact);
    assert_eq!(row.status, MemoryStatus::Current);
    assert_eq!(row.visibility, Visibility::Team);
    assert_eq!(row.content, "spot");
    // Q1 live: the DDL default 0.7 arrives as a Decimal and coerces through F64.
    assert_eq!(row.confidence, Some(F64(0.7)));
    assert_eq!(row.tags.as_ref().map(|t| t.len()), Some(0));
    assert!(row.created_at.into_inner() > Utc::now() - chrono::Duration::minutes(1));

    // Spot indexes: vector indexes exist on all five embedding tables.
    for table in [
        "file_chunk",
        "error_type",
        "memory",
        "reasoning",
        "commit_chunk",
    ] {
        let info = exec
            .execute(&format!("INFO FOR TABLE {table};"))
            .await
            .expect("info for table");
        let text = format!("{:?}", info.first());
        assert!(
            text.contains("embedding") || text.contains("HNSW"),
            "table {table} must expose its embedding index: {text}"
        );
    }

    // Edges exist: RELATE through the union-typed contains edge (repo→source_file).
    // WQ-7 + F02: source_file ids are arrays `[repo, file_path]` — a scalar
    // id fails the typed id field coercion.
    exec.execute("CREATE repo:⟨r1⟩ SET label = 'r'; CREATE source_file:[repo:⟨r1⟩, 'f1'] SET rel_path = 'f1'; RELATE repo:⟨r1⟩->contains->source_file:[repo:⟨r1⟩, 'f1'];")
        .await
        .expect("relate contains");
    let edge = exec
        .smart_query("SELECT in, out FROM contains;", Vars::new())
        .await
        .expect("select contains");
    let rows = edge
        .rows::<ContainsEdge>("SELECT in, out FROM contains;")
        .expect("decode edge");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].in_.table.as_str(), "repo");
    assert_eq!(rows[0].out.table.as_str(), "source_file");

    cleanup(&exec, &db_name).await;
}

#[derive(Debug, surrealdb::types::SurrealValue)]
struct ContainsEdge {
    #[surreal(rename = "in")]
    in_: RecordId,
    #[surreal(rename = "out")]
    out: RecordId,
}

#[tokio::test]
async fn memory_roundtrip_with_bound_vars() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(&exec).await.expect("init schema");

    // F-002: the record id is inlined (identifier only, built via format_record_id
    // semantics over a safe uuid key); every content-bearing value is bound (the
    // Scenario: EscapeSQL path would have been fragile here — content carries quotes,
    // backslashes and newlines).
    let content = "It's a \"quoted\" C:\\path\nwith newlines\tand tabs";
    let key = uuid::Uuid::new_v4().simple().to_string();
    let id = format!("memory:⟨{key}⟩");
    let repo_key = uuid::Uuid::new_v4().simple().to_string();
    let statement = format!(
        "CREATE {id} SET kind = 'decision', title = $title, content = $content, \
        status = 'current', visibility = 'personal', owner = $owner, tags = $tags, \
        project = $project, store = 'git', introduced_in_oid = $oid, \
        provenance = $prov, embedding = $embedding;"
    );
    let mut prov = Object::new();
    prov.insert("agent", "cursor");
    prov.insert("session", "session-42");
    prov.insert("tool", "memory_add");
    // Record links are bound as Value::RecordId — the server rejects string
    // coercion on typed record fields (live finding, Q3 write-path).
    prov.insert(
        "introduced_in_commit",
        RecordId::new("commit", "0123456789abcdef"),
    );
    prov.insert("dirty", true);
    let binding: Vec<Value> = {
        // HNSW memory_embedding enforces DIMENSION 768 (live finding).
        let mut v = vec![Value::from_t(0.25f64)];
        v.push(Value::from_t(-1.5f64));
        v.extend(std::iter::repeat_n(Value::from_t(0.0f64), 766));
        v
    };
    let v: Vars = vars([
        ("title", Value::from_t("Roundtrip memory")),
        ("content", Value::from_t(content)),
        ("owner", Value::from_t("alice")),
        ("tags", Value::from_t(vec!["rust", "port"])),
        ("project", Value::RecordId(RecordId::new("repo", repo_key))),
        ("oid", Value::from_t("0123456789abcdef")),
        ("prov", Value::Object(prov)),
        ("embedding", Value::from_t(binding)),
    ]);
    exec.smart_query(&statement, v)
        .await
        .expect("create memory");

    // Raw SELECT → decode → compare.
    let sql = format!("SELECT * FROM {id};");
    let rows: Vec<MemoryRow> = exec
        .smart_query(&sql, Vars::new())
        .await
        .expect("select")
        .rows(&sql)
        .expect("decode");
    assert_eq!(rows.len(), 1, "expected exactly one memory row");
    let row = &rows[0];
    assert_eq!(row.id.key, RecordIdKey::String(key.clone()));
    assert_eq!(row.kind, MemoryKind::Decision);
    assert_eq!(row.status, MemoryStatus::Current);
    assert_eq!(row.visibility, Visibility::Personal);
    assert_eq!(row.owner.as_deref(), Some("alice"));
    assert_eq!(
        row.tags.as_deref(),
        Some(&["rust".to_string(), "port".to_string()][..])
    );
    assert_eq!(
        row.content, content,
        "bound-var content must round-trip verbatim"
    );
    assert_eq!(row.store, Some(ibis_db::tables::Store::Git));
    assert_eq!(row.introduced_in_oid.as_deref(), Some("0123456789abcdef"));
    let project = row.project.as_ref().expect("project link");
    assert_eq!(project.table.as_str(), "repo");
    // Q6: created_at/updated_at decode as datetimes.
    assert!(row.created_at.into_inner() > Utc::now() - chrono::Duration::minutes(1));
    assert!(row.updated_at.into_inner() > Utc::now() - chrono::Duration::minutes(1));
    // Q12: embedding round-trips at f32 precision (768 dims per HNSW contract).
    let emb = row.embedding.as_ref().expect("embedding");
    assert_eq!(emb.0.len(), 768);
    assert_eq!(emb.0[0], 0.25f32);
    assert_eq!(emb.0[1], -1.5f32);
    // Provenance decodes with partial members.
    let prov = row.provenance.as_ref().expect("provenance");
    assert_eq!(prov.agent.as_deref(), Some("cursor"));
    assert_eq!(prov.dirty, Some(true));
    assert_eq!(
        prov.introduced_in_commit.as_ref().map(|r| r.to_sql()),
        Some("commit:0123456789abcdef".to_string())
    );

    // Q7: SELECT VALUE id → canonical id strings.
    let ids = exec
        .select_value_ids("SELECT VALUE id FROM memory;")
        .await
        .expect("value ids");
    assert!(
        ids.contains(&id),
        "value ids must contain {id}, got {ids:?}"
    );

    cleanup(&exec, &db_name).await;
}

#[tokio::test]
async fn q5_numeric_issue_ids_stay_unwrapped() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(&exec).await.expect("init schema");

    exec.smart_query(
        "CREATE issue:42 SET provider = $p, external_key = $k;",
        vars([("p", "redmine"), ("k", "42")]),
    )
    .await
    .expect("create issue");

    let sql = "SELECT * FROM issue:42;";
    let rows: Vec<ibis_db::tables::IssueRow> = exec
        .smart_query(sql, Vars::new())
        .await
        .expect("select issue")
        .rows(sql)
        .expect("decode issue");
    assert_eq!(rows.len(), 1);
    // Q5: numeric record ids stay unwrapped in the canonical form.
    assert_eq!(ibis_db::ids::format_record(&rows[0].id), "issue:42");
    assert_eq!(rows[0].provider.as_deref(), Some("redmine"));

    cleanup(&exec, &db_name).await;
}

#[tokio::test]
async fn migration_framework_live_upsert_semantics() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };

    // WQ-9 opens the shipped history with migration 1 (dynamics backfill);
    // WQ-8 R6/A5 adds migration 2 (native `cancelled` + `cancel_requested`).
    schema::init_schema(&exec).await.expect("init schema");

    let version = migrate::migrate(&exec).await.expect("migrate");
    assert_eq!(version, 2);
    assert_eq!(migrate::current_version(&exec).await.expect("current"), 2);
    // Re-run: already applied → no-op.
    assert_eq!(migrate::migrate(&exec).await.expect("re-migrate"), 2);

    // UPSERT-only persistence: record twice — the record is created then
    // overwritten, never duplicated, never an UPDATE/CREATE error.
    migrate::record_version(&exec, 1).await.expect("record 1");
    migrate::record_version(&exec, 1)
        .await
        .expect("record 1 again");
    assert_eq!(migrate::current_version(&exec).await.expect("current"), 1);
    migrate::record_version(&exec, 2).await.expect("record 2");
    assert_eq!(migrate::current_version(&exec).await.expect("current"), 2);

    // The framework applies only versions above the current one.
    let applied = [migrate::Migration {
        id: 3,
        sql: "DEFINE TABLE _probe_migration3 SCHEMALESS;",
    }];
    let version = migrate::migrate_with(&exec, &applied)
        .await
        .expect("migrate with");
    assert_eq!(version, 3);
    assert_eq!(migrate::current_version(&exec).await.expect("current"), 3);
    // Already applied → no-op on re-run.
    let version = migrate::migrate_with(&exec, &applied)
        .await
        .expect("re-migrate");
    assert_eq!(version, 3);

    cleanup(&exec, &db_name).await;
}

#[tokio::test]
async fn retry_and_single_result_semantics() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(&exec).await.expect("init schema");

    // Single-statement responses unwrap to the statement result (Q8); count
    // over an empty table returns an empty row set (SurrealDB 3.3.4).
    let outcome = exec
        .execute("SELECT count() FROM memory;")
        .await
        .expect("count");
    match outcome.first() {
        Some(Value::Array(rows)) => assert!(
            rows.is_empty() || rows.len() == 1,
            "count() returns zero or one rows, got {rows:?}"
        ),
        other => panic!("unexpected count() shape: {other:?}"),
    }

    // Multi-statement responses keep per-statement results (Q8/Q10).
    let outcome = exec
        .execute("SELECT * FROM memory; SELECT count() FROM memory; SELECT VALUE id FROM memory;")
        .await
        .expect("multi");
    assert_eq!(
        outcome.statements().len(),
        3,
        "per-statement results preserved"
    );

    // DEFINE re-runs: the DDL uses IF NOT EXISTS (schema module), but a bare
    // re-DEFINE surfaces the "already exists" error to the caller — the client
    // demotes it to a debug log while still returning it
    exec.execute("DEFINE TABLE _retry_probe SCHEMALESS;")
        .await
        .expect("define");
    let again = exec.execute("DEFINE TABLE _retry_probe SCHEMALESS;").await;
    let err = again.expect_err("re-DEFINE must surface the already-exists error");
    assert!(
        err.to_string().to_lowercase().contains("already exists"),
        "unexpected error: {err}"
    );

    cleanup(&exec, &db_name).await;
}

#[tokio::test]
async fn embedded_process_lifecycle() {
    let Some(bin) = std::env::var("IBIS_SURREAL_BIN").ok() else {
        eprintln!("live: IBIS_SURREAL_BIN not set, skipping embedded process test");
        return;
    };
    if !std::path::Path::new(&bin).is_file() {
        eprintln!("live: IBIS_SURREAL_BIN={bin} not a file, skipping");
        return;
    }

    let data_dir = tempfile::tempdir().expect("tempdir");
    // The data path is the SurrealDB *file*: keeping it inside the tempdir
    // also isolates the sidecar ledger (recorded beside the data file).
    let db_file = data_dir.path().join("db");
    // Grab a free port, then release it for the server.
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe");
    let port = probe.local_addr().expect("port").port();
    drop(probe);

    let mut manager = ibis_db::process::ProcessManager::start_with_bin(
        std::path::Path::new(&bin),
        "root",
        "root",
        db_file.to_str().expect("utf8 path"),
        port,
    )
    .await
    .expect("embedded start");
    assert_eq!(manager.port(), port);

    // The instance accepts a full client session.
    let exec = SurrealDbExecutor::connect(
        &format!("ws://127.0.0.1:{port}"),
        "lifecycle",
        "probe",
        "root",
        "root",
    )
    .await
    .expect("connect embedded");
    exec.execute("DEFINE TABLE _lifecycle SCHEMALESS; CREATE _lifecycle:1 SET ok = true;")
        .await
        .expect("ddl on embedded instance");

    manager.stop().await.expect("stop embedded");
}

/// Layer 3 reconciliation e2e: the ledger records the embedded instance;
/// an owner crash is simulated by rewriting the recorded owner identity to
/// a dead pid; the restart's reconciliation must terminate the stale
/// instance and come up clean on the same data file and port.
#[tokio::test]
async fn reconciliation_terminates_stale_embedded_instance() {
    let Some(bin) = std::env::var("IBIS_SURREAL_BIN").ok() else {
        eprintln!("live: IBIS_SURREAL_BIN not set, skipping reconciliation test");
        return;
    };
    if !std::path::Path::new(&bin).is_file() {
        eprintln!("live: IBIS_SURREAL_BIN={bin} not a file, skipping");
        return;
    }

    let data_dir = tempfile::tempdir().expect("tempdir");
    let db_file = data_dir.path().join("db");
    // Grab a free port, then release it for the server.
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe");
    let port = probe.local_addr().expect("port").port();
    drop(probe);

    let ledger_dir = data_dir.path().to_path_buf();
    assert!(
        !ibis_core::sidecar_ledger::ledger_path(&ledger_dir).exists(),
        "no ledger before the first start"
    );

    // 1. First instance: registers itself in the ledger.
    let manager1 = ibis_db::process::ProcessManager::start_with_bin(
        std::path::Path::new(&bin),
        "root",
        "root",
        db_file.to_str().expect("utf8 db path"),
        port,
    )
    .await
    .expect("first embedded start");

    let entries = ibis_core::sidecar_ledger::load(&ledger_dir);
    assert_eq!(entries.len(), 1, "the first instance registered itself");
    let entry1 = entries[0].clone();
    assert_eq!(entry1.name, "surreal");
    assert_eq!(entry1.port, port);
    assert_eq!(entry1.data_file, db_file.display().to_string());
    assert!(
        ibis_core::sidecar_ledger::entry_alive(&entry1),
        "the recorded instance is alive"
    );
    let pid1 = entry1.pid;

    // Crash simulation without stopping: dropping the manager does not kill
    // the child (tokio kill_on_drop is off) — the SurrealDB instance stays
    // bound to the data file and port, owned by nobody.
    drop(manager1);

    // The recorded owner becomes a process that no longer exists — exactly
    // what reconciliation observes after a hard kill of the owner ibis.
    let dead_owner = {
        let mut cmd = if cfg!(windows) {
            let mut c = std::process::Command::new("cmd");
            c.args(["/C", "exit", "0"]);
            c
        } else {
            std::process::Command::new("true")
        };
        cmd.stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = cmd.spawn().expect("spawn dead owner");
        let pid = child.id();
        let _ = child.wait();
        pid
    };
    let mut orphaned = vec![entry1.clone()];
    orphaned[0].owner_pid = dead_owner;
    orphaned[0].owner_start_time = 1;
    ibis_core::sidecar_ledger::save(&ledger_dir, &orphaned);

    // 2. Restart: reconciliation terminates the stale instance before the
    // fresh one spawns.
    let mut manager2 = ibis_db::process::ProcessManager::start_with_bin(
        std::path::Path::new(&bin),
        "root",
        "root",
        db_file.to_str().expect("utf8 db path"),
        port,
    )
    .await
    .expect("second embedded start after reconciliation");

    assert!(
        !ibis_core::sidecar_ledger::process_alive(pid1, entry1.start_time),
        "the stale instance must have been terminated"
    );

    let entries = ibis_core::sidecar_ledger::load(&ledger_dir);
    assert_eq!(entries.len(), 1, "only the fresh instance is registered");
    assert_ne!(entries[0].pid, pid1, "the ledger tracks the fresh pid");

    // The fresh instance serves real traffic.
    let exec = SurrealDbExecutor::connect(
        &format!("ws://127.0.0.1:{port}"),
        "reconciliation",
        "probe",
        "root",
        "root",
    )
    .await
    .expect("connect after reconciliation");
    exec.execute("DEFINE TABLE _recon SCHEMALESS; CREATE _recon:1 SET ok = true;")
        .await
        .expect("ddl on the fresh instance");

    manager2.stop().await.expect("stop the fresh instance");
}

#[tokio::test]
async fn smart_query_decodes_key_usage_ints() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(&exec).await.expect("init schema");

    // Scenario: key_usage writer shape : bound ints, time::now datetimes;
    // the record id is an identifier built inline.
    let id = "key_usage:01234567_20261025";
    let mut create_vars: Vars = Vars::new();
    create_vars.insert("req".to_string(), Value::from_t(12i64));
    create_vars.insert("owner".to_string(), Value::from_t("gemini-primary"));
    exec.smart_query(
        "CREATE key_usage:01234567_20261025 SET requests = $req, owner = $owner, date = time::now();",
        create_vars,
    )
    .await
    .expect("create key usage");
    let mut update_vars: Vars = Vars::new();
    update_vars.insert("req".to_string(), Value::from_t(15i64));
    exec.smart_query(
        "UPDATE key_usage:01234567_20261025 SET requests = $req, last_updated = time::now();",
        update_vars,
    )
    .await
    .expect("update key usage");

    let sql = "SELECT * FROM key_usage:01234567_20261025;";
    let rows: Vec<ibis_db::tables::KeyUsageRow> = exec
        .smart_query(sql, vars([("id", id)]))
        .await
        .expect("select usage")
        .rows(sql)
        .expect("decode usage");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].requests, Some(I64(15)));
    assert_eq!(rows[0].owner.as_deref(), Some("gemini-primary"));
    assert!(rows[0].last_updated.is_some());

    cleanup(&exec, &db_name).await;
}

/// F02 live: lossless `source_file` array ids — the paths that collided
/// under `sanitize_id` coexist as distinct records, special characters
/// round-trip, and the canonical rendering survives decode → re-render.
#[tokio::test]
async fn source_file_ids_are_lossless_and_collision_free() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(&exec).await.expect("init schema");

    let repo_ref = format!("repo:⟨{}⟩", uuid::Uuid::new_v4().simple());
    let paths = [
        "src/a-b.rs",
        "src/a/b.rs",
        "Foo.rs",
        "foo.rs",
        "with space's file.rs",
        "uni-code_éà漢字.rs",
        "back\\slash.rs",
        "a\nb.rs",
        "he said \"hi\".rs",
        "close'; DELETE repo; --",
        "comma,file.rs",
        "brk[et].rs",
    ];
    let mut ids = Vec::new();
    for path in paths {
        let id = ibis_db::ids::source_file_id(&repo_ref, path);
        assert!(
            ibis_db::ids::is_safe_record_id(&id),
            "canonical id must be interpolatable: {id}"
        );
        // Create via bound record (the ingest write path)…
        exec.smart_query(
            "CREATE $id SET rel_path = $rel;",
            vars([
                (
                    "id",
                    Value::RecordId(ibis_db::ids::source_file_record(&repo_ref, path)),
                ),
                ("rel", Value::from_t(path)),
            ]),
        )
        .await
        .unwrap_or_else(|e| panic!("create {path}: {e}"));
        ids.push((path, id));
    }

    // …and via the interpolated rendering (the read/prune path): every
    // canonical id resolves to exactly one record.
    for (path, id) in &ids {
        let sql = format!("SELECT rel_path FROM {id};");
        let rows: Vec<RelPathRow> = exec
            .smart_query(&sql, Vars::new())
            .await
            .unwrap_or_else(|e| panic!("select {id}: {e}"))
            .rows(&sql)
            .expect("decode");
        assert_eq!(rows.len(), 1, "{id} must exist exactly once");
        assert_eq!(rows[0].rel_path.as_deref(), Some(*path), "{id}");
    }

    // Payload that simulates literal closure plus a trailing statement: the
    // canonical id carries it as inert string content only.
    let hostile = "x']; CREATE memory:⟨pwned⟩ SET content = 'owned'; --";
    let hostile_id = ibis_db::ids::source_file_id(&repo_ref, hostile);
    assert!(ibis_db::ids::is_safe_record_id(&hostile_id));
    exec.smart_query(
        "CREATE $id SET rel_path = $rel;",
        vars([
            (
                "id",
                Value::RecordId(ibis_db::ids::source_file_record(&repo_ref, hostile)),
            ),
            ("rel", Value::from_t(hostile)),
        ]),
    )
    .await
    .expect("create hostile path");

    // No side effect escaped the literal.
    let memories = exec
        .execute("SELECT VALUE id FROM memory;")
        .await
        .expect("select memories");
    let text = format!("{:?}", memories.first());
    assert!(
        !text.contains("pwned"),
        "injection attempt must not create records: {text}"
    );

    // Decode → re-render round-trip: `format_record` (the prune path) yields
    // the same canonical id the writer built.
    let rows_sql = "SELECT id, rel_path FROM source_file;";
    let rows: Vec<SourceFileIdRow> = exec
        .smart_query(rows_sql, Vars::new())
        .await
        .expect("select files")
        .rows(rows_sql)
        .expect("decode files");
    assert_eq!(rows.len(), paths.len() + 1, "one record per distinct path");
    for row in &rows {
        let rendered = ibis_db::ids::format_record(&row.id);
        assert!(
            ids.iter().any(|(_, id)| *id == rendered) || rendered == hostile_id,
            "re-rendered id must match the canonical form: {rendered}"
        );
        assert!(
            ibis_db::ids::is_safe_record_id(&rendered),
            "decoded rendering must stay interpolatable: {rendered}"
        );
    }

    cleanup(&exec, &db_name).await;
}

#[derive(Debug, surrealdb::types::SurrealValue)]
struct RelPathRow {
    rel_path: Option<String>,
}

#[derive(Debug, surrealdb::types::SurrealValue)]
struct SourceFileIdRow {
    id: RecordId,
    #[allow(dead_code)]
    rel_path: Option<String>,
}

/// A2 live: `commit_chunk.updated_at` is declared (F07) — the writer's full
/// UPSERT (content/hash/date/updated_at) persists every bound value, and a
/// second schema initialization after seeding stays coherent.
#[tokio::test]
async fn commit_chunk_upsert_persists_all_values_and_schema_reinit_stays_coherent() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(&exec).await.expect("init schema");

    exec.smart_query(
        "UPSERT $id SET content = $content, batch_status = 'pending', commit_hash = $hash, commit_date = $date, updated_at = time::now();",
        vars([
            ("id", Value::RecordId(RecordId::new("commit_chunk", "live_f07"))),
            ("content", Value::from_t("meaning body")),
            ("hash", Value::from_t("abc123")),
            ("date", Value::from_t("2026-11-05T10:00:00Z")),
        ]),
    )
    .await
    .expect("upsert commit_chunk");

    let sql = "SELECT content, commit_hash, commit_date, updated_at FROM commit_chunk:⟨live_f07⟩;";
    let outcome = exec.smart_query(sql, Vars::new()).await.expect("select");
    let text = format!("{:?}", outcome.first());
    assert!(
        text.contains("meaning body"),
        "content must persist: {text}"
    );
    assert!(text.contains("abc123"), "commit_hash must persist: {text}");
    assert!(
        text.contains("2026-11-05"),
        "commit_date must persist: {text}"
    );
    assert!(
        !text.contains("updated_at: None") && !text.contains("\"updated_at\": None"),
        "updated_at must be set (declared field), got: {text}"
    );

    // Re-run the DDL after seeding: endpoints and relations must stay
    // coherent (characterization probe for the REMOVE FIELD relation note —
    // no new behavior asserted, only idempotency).
    schema::init_schema(&exec).await.expect("re-init schema");
    let re = exec.smart_query(sql, Vars::new()).await.expect("re-select");
    assert_eq!(
        format!("{:?}", re.first()),
        text,
        "re-init must not alter rows"
    );

    cleanup(&exec, &db_name).await;
}

/// F13 live: `migrate_with` applies an unsorted `[3, 2]` list in id order
/// and ends at the highest version; a re-run is a no-op.
#[tokio::test]
async fn migrations_apply_in_id_order_live() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };

    let m2 = migrate::Migration {
        id: 2,
        sql: "DEFINE TABLE IF NOT EXISTS _live_m2 SCHEMALESS;",
    };
    let m3 = migrate::Migration {
        id: 3,
        sql: "DEFINE TABLE IF NOT EXISTS _live_m3 SCHEMALESS;",
    };
    let version = migrate::migrate_with(&exec, &[m3, m2])
        .await
        .expect("migrate");
    assert_eq!(version, 3);
    assert_eq!(migrate::current_version(&exec).await.expect("current"), 3);
    for table in ["_live_m2", "_live_m3"] {
        exec.execute(&format!("SELECT * FROM {table};"))
            .await
            .unwrap_or_else(|e| panic!("table {table} must exist: {e}"));
    }
    // Re-run: already applied → no-op.
    let version = migrate::migrate_with(&exec, &[m3, m2])
        .await
        .expect("re-migrate");
    assert_eq!(version, 3);

    // Duplicate ids are rejected outright.
    let err = migrate::migrate_with(&exec, &[m3, m3])
        .await
        .expect_err("duplicate");
    assert!(err.to_string().contains("duplicate migration id"), "{err}");

    cleanup(&exec, &db_name).await;
}

/// WQ-8 live: a greenfield store initialized with a custom dimension records
/// it, the live DiskANN DDL uses it, a later boot with another dimension is
/// rejected before any DDL runs, and a same-dimension re-init is idempotent.
#[tokio::test]
async fn embedding_dimension_is_recorded_and_mismatches_are_rejected() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };

    // Greenfield: the configured dimension is adopted and recorded.
    let dim = schema::store_dimension(&exec, 1024)
        .await
        .expect("greenfield dimension");
    assert_eq!(dim, 1024);
    assert_eq!(
        schema::read_store_dimension(&exec).await.expect("read"),
        Some(1024)
    );

    // Full DDL with the custom dimension; the live index reports it.
    schema::init_schema_with_dimension(&exec, 1024)
        .await
        .expect("init 1024");
    let info = exec
        .execute("INFO FOR TABLE file_chunk;")
        .await
        .expect("info for table");
    let text = info.first().map(ToSql::to_sql).unwrap_or_default();
    assert!(
        text.contains("DIMENSION 1024"),
        "the live DiskANN index must use 1024: {text}"
    );

    // A later boot with another dimension is rejected before any DDL.
    let err = schema::init_schema_with_dimension(&exec, 768)
        .await
        .expect_err("mismatch must be rejected");
    assert!(
        matches!(
            err,
            ibis_db::DbError::EmbeddingDimensionMismatch {
                store: 1024,
                configured: 768
            }
        ),
        "unexpected error: {err}"
    );

    // Same dimension: idempotent re-init, metadata unchanged.
    schema::init_schema_with_dimension(&exec, 1024)
        .await
        .expect("re-init 1024");
    assert_eq!(
        schema::read_store_dimension(&exec).await.expect("re-read"),
        Some(1024)
    );

    // Pre-WQ-8 upgrade path: metadata field/row absent but the live DiskANN
    // index is readable — the store dimension is adopted (and recorded),
    // while a different configured dimension is still rejected.
    exec.execute("REMOVE FIELD IF EXISTS embedding_dimension ON TABLE system;")
        .await
        .expect("drop metadata field");
    assert_eq!(
        schema::read_store_dimension(&exec)
            .await
            .expect("read absent field"),
        None
    );
    assert_eq!(
        schema::store_dimension(&exec, 1024)
            .await
            .expect("adopt live index"),
        1024
    );
    assert_eq!(
        schema::read_store_dimension(&exec).await.expect("re-read"),
        Some(1024)
    );
    exec.execute("DELETE system:embedding;")
        .await
        .expect("drop metadata row again");
    let err = schema::store_dimension(&exec, 768)
        .await
        .expect_err("different dimension must be rejected");
    assert!(
        matches!(
            err,
            ibis_db::DbError::EmbeddingDimensionMismatch {
                store: 1024,
                configured: 768
            }
        ),
        "unexpected error: {err}"
    );

    cleanup(&exec, &db_name).await;
}

/// E16 live probe: `task_active_key` UNIQUE blocks a second active task while
/// multiple terminal rows with `active_key = NONE` coexist on 4.0.
#[tokio::test]
async fn unique_active_key_blocks_second_active_task() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(&exec).await.expect("init schema");

    exec.execute(
        "CREATE task:⟨a1⟩ SET kind = 'memory_consolidate', status = 'queued', \
         project = 'p', active_key = 'memory_consolidate:p';",
    )
    .await
    .expect("create first active task");

    let err = exec
        .execute(
            "CREATE task:⟨a2⟩ SET kind = 'memory_consolidate', status = 'queued', \
             project = 'p', active_key = 'memory_consolidate:p';",
        )
        .await
        .expect_err("second active task must violate the UNIQUE index");
    let text = err.to_string().to_lowercase();
    assert!(
        text.contains("unique") || text.contains("already contains"),
        "unexpected UNIQUE error: {err}"
    );

    // A terminal transition clears the slot; a new active task can take it.
    exec.execute(
        "UPDATE task:⟨a1⟩ SET status = 'completed', active_key = NONE, \
         finished_at = time::now();",
    )
    .await
    .expect("complete first task");
    exec.execute(
        "CREATE task:⟨a2⟩ SET kind = 'memory_consolidate', status = 'queued', \
         project = 'p', active_key = 'memory_consolidate:p';",
    )
    .await
    .expect("the released slot accepts a new active task");

    // Two more terminal rows with NONE: UNIQUE must ignore NONE on 4.0.
    exec.execute(
        "UPDATE task:⟨a2⟩ SET status = 'failed', active_key = NONE, \
         finished_at = time::now();",
    )
    .await
    .expect("fail second task");
    exec.execute(
        "CREATE task:⟨a3⟩ SET kind = 'memory_consolidate', status = 'completed', \
         project = 'p', active_key = NONE, finished_at = time::now();",
    )
    .await
    .expect("terminal NONE row 1");
    exec.execute(
        "CREATE task:⟨a4⟩ SET kind = 'memory_consolidate', status = 'failed', \
         project = 'p', active_key = NONE, finished_at = time::now();",
    )
    .await
    .expect("terminal NONE row 2");

    let outcome = exec
        .execute("SELECT VALUE id FROM task WHERE active_key = NONE;")
        .await
        .expect("select terminal rows");
    match outcome.first() {
        Some(Value::Array(rows)) => {
            assert_eq!(rows.len(), 4, "four terminal rows with NONE must coexist")
        }
        other => panic!("unexpected SELECT outcome: {other:?}"),
    }

    cleanup(&exec, &db_name).await;
}

// ---------------------------------------------------------------------------
// WQ-9 T0.1 — AST structural fields + transactional orphan pruning
// ---------------------------------------------------------------------------

#[derive(Debug, SurrealValue)]
struct CountRow {
    count: Option<surrealdb::types::Number>,
}

/// Runs one `SELECT count() …` and returns the scalar (0 on an empty result).
async fn count_rows(exec: &SurrealDbExecutor, sql: &str) -> i64 {
    let base = sql.trim().trim_end_matches(';');
    let sql = format!("{base} GROUP ALL;");
    let outcome = exec
        .smart_query(&sql, Vars::new())
        .await
        .unwrap_or_else(|e| panic!("count query failed ({sql}): {e}"));
    let rows: Vec<CountRow> = outcome
        .rows(&sql)
        .unwrap_or_else(|e| panic!("decode count ({sql}): {e}"));
    rows.first()
        .and_then(|r| r.count.clone())
        .and_then(|n| n.to_int())
        .unwrap_or(0)
}

/// WQ-9 T0.1: `symbol.kind`/`symbol.last_seen_at`, `file_chunk.indexed_at` and
/// `reasoning.created_at`/`updated_at` are declared as `option<…>` (legacy
/// rows without them keep working), and the orphan-prune transaction removes
/// a file's whole subtree atomically while a sibling file survives.
#[tokio::test]
async fn ast_structural_fields_and_orphan_prune_transaction() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(&exec).await.expect("init schema");

    let repo_ref = format!("repo:⟨{}⟩", uuid::Uuid::new_v4().simple());
    let file_a = ibis_db::ids::source_file_id(&repo_ref, "src/a.rs");
    let file_b = ibis_db::ids::source_file_id(&repo_ref, "src/b.rs");
    assert!(ibis_db::ids::is_safe_record_id(&file_a));
    assert!(ibis_db::ids::is_safe_record_id(&file_b));

    exec.smart_query(
        "CREATE $fa SET rel_path = 'src/a.rs'; CREATE $fb SET rel_path = 'src/b.rs';",
        vars([
            (
                "fa",
                Value::RecordId(ibis_db::ids::source_file_record(&repo_ref, "src/a.rs")),
            ),
            (
                "fb",
                Value::RecordId(ibis_db::ids::source_file_record(&repo_ref, "src/b.rs")),
            ),
        ]),
    )
    .await
    .expect("seed source_file rows");

    let tag = uuid::Uuid::new_v4().simple().to_string();
    let sym_a1 = format!("symbol:⟨{tag}_a1⟩");
    let sym_a2 = format!("symbol:⟨{tag}_a2⟩");
    let sym_b1 = format!("symbol:⟨{tag}_b1⟩");
    let sym_b2 = format!("symbol:⟨{tag}_b2⟩");
    let sym_orphan = format!("symbol:⟨{tag}_orphan⟩");
    let sym_legacy = format!("symbol:⟨{tag}_legacy⟩");
    exec.execute(&format!(
        "CREATE {sym_a1} SET name = 'a1', kind = 'function', file = {file_a}, last_seen_at = time::now(); \
         CREATE {sym_a2} SET name = 'a2', kind = 'function', file = {file_a}, last_seen_at = time::now(); \
         CREATE {sym_b1} SET name = 'b1', kind = 'struct', file = {file_b}, last_seen_at = time::now(); \
         CREATE {sym_b2} SET name = 'b2', kind = 'function', file = {file_b}, last_seen_at = time::now(); \
         CREATE {sym_orphan} SET name = 'orphan', file = {file_a}; \
         CREATE {sym_legacy} SET name = 'legacy';"
    ))
    .await
    .expect("optional symbol fields accept writes (legacy row without them too)");

    let chunk_a = ibis_db::ids::file_chunk_id(&file_a, 1);
    let chunk_b = ibis_db::ids::file_chunk_id(&file_b, 1);
    let chunk_legacy = ibis_db::ids::file_chunk_id(&file_a, 2);
    exec.execute(&format!(
        "CREATE {chunk_a} SET file = {file_a}, hash = 'ha', content = 'fn a()', indexed_at = time::now(); \
         CREATE {chunk_b} SET file = {file_b}, hash = 'hb', content = 'fn b()', indexed_at = time::now(); \
         CREATE {chunk_legacy} SET file = {file_a}, hash = 'ha2', content = 'legacy';"
    ))
    .await
    .expect("optional file_chunk.indexed_at accepts writes (and NONE)");

    exec.execute(
        "CREATE reasoning:⟨wq9_t01⟩ SET question = 'q', outcome = 'o', created_at = time::now(), updated_at = time::now(); \
         CREATE reasoning:⟨wq9_t01_legacy⟩ SET question = 'legacy';",
    )
    .await
    .expect("optional reasoning timestamps accept writes (and NONE)");

    // Declared values round-trip.
    assert_eq!(
        count_rows(
            &exec,
            &format!("SELECT count() FROM symbol WHERE file = {file_a} AND kind != NONE AND last_seen_at != NONE;")
        )
        .await,
        2,
        "symbol.kind and symbol.last_seen_at persist"
    );
    assert_eq!(
        count_rows(
            &exec,
            &format!(
                "SELECT count() FROM file_chunk WHERE file = {file_a} AND indexed_at != NONE;"
            )
        )
        .await,
        1,
        "file_chunk.indexed_at persists"
    );
    assert_eq!(
        count_rows(
            &exec,
            "SELECT count() FROM reasoning WHERE created_at != NONE AND updated_at != NONE;"
        )
        .await,
        1,
        "reasoning.created_at/updated_at persist"
    );

    // Graph: two files, cross-file call edge, one b-only edge, and one
    // file-owned symbol with NO `contains` edge (the call-edge writer shape).
    exec.execute(&format!(
        "RELATE {file_a}->contains->{sym_a1}; RELATE {file_a}->contains->{sym_a2}; \
         RELATE {file_b}->contains->{sym_b1}; \
         RELATE {sym_a1}->calls->{sym_a2}; RELATE {sym_b1}->calls->{sym_b2}; \
         RELATE {sym_a1}->calls->{sym_b1}; RELATE {sym_orphan}->calls->{sym_a2};"
    ))
    .await
    .expect("seed graph");

    // The prune transaction from `prune_repo` (WQ-9 T0.1): `$owned` covers
    // file-linked symbols without a `contains` edge (call-edge symbols).
    exec.execute(&format!(
        "BEGIN TRANSACTION; \
         LET $syms = SELECT VALUE out FROM contains WHERE in = {file_a}; \
         LET $owned = SELECT VALUE id FROM symbol WHERE file = {file_a}; \
         DELETE calls WHERE in IN $syms OR out IN $syms OR in IN $owned OR out IN $owned; \
         DELETE $syms; \
         DELETE $owned; \
         DELETE contains WHERE in = {file_a}; \
         DELETE file_chunk WHERE file IN [{file_a}]; \
         DELETE [{file_a}]; \
         COMMIT TRANSACTION;"
    ))
    .await
    .expect("prune transaction");

    assert_eq!(
        count_rows(
            &exec,
            &format!("SELECT count() FROM source_file WHERE id = {file_a};")
        )
        .await,
        0,
        "pruned file row is gone"
    );
    assert_eq!(
        count_rows(
            &exec,
            &format!("SELECT count() FROM source_file WHERE id = {file_b};")
        )
        .await,
        1,
        "sibling file row survives"
    );
    assert_eq!(
        count_rows(
            &exec,
            &format!("SELECT count() FROM symbol WHERE file = {file_a};")
        )
        .await,
        0,
        "symbols of the pruned file are gone"
    );
    assert_eq!(
        count_rows(
            &exec,
            &format!(
                "SELECT count() FROM calls WHERE in IN [{sym_a1}, {sym_a2}, {sym_orphan}] OR out IN [{sym_a1}, {sym_a2}, {sym_orphan}];"
            )
        )
        .await,
        0,
        "every call edge touching a pruned symbol is gone"
    );
    assert_eq!(
        count_rows(&exec, "SELECT count() FROM calls;").await,
        1,
        "only the sibling call edge survives"
    );
    assert_eq!(
        count_rows(
            &exec,
            &format!("SELECT count() FROM contains WHERE in = {file_a};")
        )
        .await,
        0,
        "contains edges of the pruned file are gone"
    );
    assert_eq!(
        count_rows(
            &exec,
            &format!("SELECT count() FROM contains WHERE in = {file_b};")
        )
        .await,
        1,
        "sibling contains edge survives"
    );
    assert_eq!(
        count_rows(
            &exec,
            &format!("SELECT count() FROM file_chunk WHERE file = {file_a};")
        )
        .await,
        0,
        "chunks of the pruned file are gone"
    );
    assert_eq!(
        count_rows(
            &exec,
            &format!("SELECT count() FROM file_chunk WHERE file = {file_b};")
        )
        .await,
        1,
        "sibling chunk survives"
    );

    cleanup(&exec, &db_name).await;
}

// ---------------------------------------------------------------------------
// WQ-9 T1.1 — memory dynamics DDL, migration 1, flat f16 slots
// ---------------------------------------------------------------------------

/// Rendered `INFO FOR TABLE` payload (DEFINE lines included).
async fn table_info_text(exec: &SurrealDbExecutor, table: &str) -> String {
    let outcome = exec
        .execute(&format!("INFO FOR TABLE {table};"))
        .await
        .unwrap_or_else(|e| panic!("INFO FOR TABLE {table} failed: {e}"));
    outcome.first().map(ToSql::to_sql).unwrap_or_default()
}

/// `memory` row as the dynamics assertions need it.
#[derive(Debug, SurrealValue)]
struct MemoryDynamicsRow {
    kind: String,
    memory_tier: String,
    pinned: bool,
    access_count: I64,
    decay_rate: F64,
    relevance_weight: F64,
    residual_surprise: F64,
    momentum_acc: F64,
}

async fn memory_dynamics_rows(exec: &SurrealDbExecutor) -> Vec<MemoryDynamicsRow> {
    let sql = "SELECT kind, memory_tier, pinned, access_count, decay_rate, \
               relevance_weight, residual_surprise, momentum_acc FROM memory ORDER BY kind;";
    exec.smart_query(sql, Vars::new())
        .await
        .expect("select memory dynamics")
        .rows(sql)
        .expect("decode memory dynamics")
}

/// `memory_cluster` flat arrays (all three decode as numeric vectors).
#[derive(Debug, SurrealValue)]
struct ClusterArrays {
    slots: Option<Embedding>,
    slot_weights: Option<Embedding>,
    momentum_vec: Option<Embedding>,
}

fn f32_list(values: &[f32]) -> String {
    values
        .iter()
        .map(|value| format!("{value:?}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// WQ-9 T1.1: the full DDL twice on an empty scratch DB declares every
/// dynamics field/index, adds **no** `session` table and keeps the AST and the
/// structural edges free of decay/access fields; the live write shapes hit no
/// SCHEMAFULL error.
#[tokio::test]
async fn wq9_dynamics_ddl_is_idempotent_and_declared() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };

    // Empty scratch DB: `MIGRATE EXISTING ROWS` must also be safe with no rows.
    schema::init_schema(&exec).await.expect("init schema");
    schema::init_schema(&exec).await.expect("re-init schema");

    let memory = table_info_text(&exec, "memory").await;
    for field in [
        "memory_tier",
        "surprise_score",
        "residual_surprise",
        "momentum_acc",
        "relevance_weight",
        "decay_rate",
        "last_accessed_at",
        "access_count",
        "pinned",
        "last_decay_at",
        "promotion_score",
        "structural_state",
        "anchor_hash",
        "surprise_updated_at",
    ] {
        assert!(
            memory.contains(&format!("DEFINE FIELD {field} ON memory TYPE")),
            "memory.{field} is not declared: {memory}"
        );
    }
    // D7: `memory_tier` is a plain string (no DEFINE TYPE), medium by default.
    assert!(
        memory.contains("DEFINE FIELD memory_tier ON memory TYPE string DEFAULT 'medium'"),
        "memory_tier must stay a string with the medium default: {memory}"
    );
    assert!(
        !memory.contains("DEFINE TYPE memory_tier"),
        "memory_tier must not be a named type: {memory}"
    );

    let reasoning = table_info_text(&exec, "reasoning").await;
    for field in [
        "memory_tier",
        "surprise_score",
        "momentum_acc",
        "relevance_weight",
        "decay_rate",
        "last_accessed_at",
        "access_count",
        "pinned",
        "last_decay_at",
    ] {
        assert!(
            reasoning.contains(&format!("DEFINE FIELD {field} ON reasoning TYPE")),
            "reasoning.{field} is not declared: {reasoning}"
        );
    }

    let cluster = table_info_text(&exec, "memory_cluster").await;
    for field in [
        "project",
        "scope",
        "anchor_kind",
        "anchor_key",
        "slots",
        "slot_weights",
        "momentum_vec",
        "momentum_acc",
        "member_count",
        "surprise_mean",
        "surprise_m2",
        "last_event_at",
        "last_reflection_at",
        "reflection_cooldown_secs",
        "created_at",
        "updated_at",
    ] {
        assert!(
            cluster.contains(&format!("DEFINE FIELD {field} ON memory_cluster TYPE")),
            "memory_cluster.{field} is not declared: {cluster}"
        );
    }
    for index in ["memory_cluster_project", "memory_cluster_anchor"] {
        assert!(
            cluster.contains(index),
            "memory_cluster index {index} is missing: {cluster}"
        );
    }

    let access = table_info_text(&exec, "memory_access").await;
    for field in [
        "memory",
        "session_key",
        "actor",
        "channel",
        "query_hash",
        "score",
        "accessed_at",
    ] {
        assert!(
            access.contains(&format!("DEFINE FIELD {field} ON memory_access TYPE")),
            "memory_access.{field} is not declared: {access}"
        );
    }
    for index in ["memory_access_memory", "memory_access_session"] {
        assert!(
            access.contains(index),
            "memory_access index {index} is missing: {access}"
        );
    }

    let co_activated = table_info_text(&exec, "co_activated").await;
    for field in [
        "in",
        "out",
        "synaptic_weight",
        "glial_trace",
        "coactivation_count",
        "last_coactivated_at",
        "last_session_key",
    ] {
        assert!(
            co_activated.contains(&format!("DEFINE FIELD {field} ON co_activated TYPE")),
            "co_activated.{field} is not declared: {co_activated}"
        );
    }
    for index in ["co_activated_in", "co_activated_out"] {
        assert!(
            co_activated.contains(index),
            "co_activated index {index} is missing: {co_activated}"
        );
    }

    let derived = table_info_text(&exec, "derived_from").await;
    for field in [
        "synaptic_weight",
        "glial_trace",
        "coactivation_count",
        "last_coactivated_at",
        "last_session_key",
    ] {
        assert!(
            derived.contains(&format!("DEFINE FIELD {field} ON derived_from TYPE")),
            "derived_from.{field} is not declared: {derived}"
        );
    }

    // WQ-13 B2 (D2): the `session` table is first-class; WQ-9 D5's "no
    // session table" rule is superseded for the identity layer only (the
    // per-access `memory_access.session_key` buffer stays a string).
    let session = table_info_text(&exec, "session").await;
    for field in [
        "repo",
        "external_id",
        "harness",
        "actor",
        "branch",
        "start_commit",
        "started_at",
        "ended_at",
    ] {
        assert!(
            session.contains(&format!("DEFINE FIELD {field} ON session TYPE")),
            "session.{field} is not declared: {session}"
        );
    }
    assert!(
        session.contains(
            "DEFINE INDEX session_binding ON session FIELDS repo, harness, external_id UNIQUE"
        ),
        "session must bind once on (repo, harness, external_id): {session}"
    );

    // The AST and the structural edges never carry decay/access fields.
    for table in [
        "file_chunk",
        "source_file",
        "symbol",
        "issue",
        "workstream",
        "changed",
        "implements",
        "coupled_with",
        "related_to",
        "part_of_workstream",
    ] {
        let info = table_info_text(&exec, table).await;
        for banned in [
            "relevance_weight",
            "decay_rate",
            "access_count",
            "last_accessed_at",
        ] {
            assert!(
                !info.contains(banned),
                "{table} must never carry {banned} (decay is memory-only): {info}"
            );
        }
    }

    // Live write shapes: defaults arrive from the DDL, both endpoint kinds of
    // the co_activated union are accepted, and an out-of-union endpoint fails.
    exec.execute(
        "CREATE memory:⟨wq9_a⟩ SET content = 'a'; \
         CREATE memory:⟨wq9_b⟩ SET content = 'b'; \
         CREATE symbol:⟨wq9_s⟩ SET name = 's'; \
         CREATE memory_access:⟨wq9_acc⟩ SET memory = memory:⟨wq9_a⟩, channel = 'vector'; \
         CREATE memory_access:⟨wq9_acc2⟩ SET memory = memory:⟨wq9_a⟩, session_key = 's1', \
             actor = 'agent', channel = 'manual', query_hash = 'h', score = 0.5; \
         RELATE memory:⟨wq9_a⟩->co_activated->symbol:⟨wq9_s⟩; \
         RELATE memory:⟨wq9_a⟩->co_activated->memory:⟨wq9_b⟩;",
    )
    .await
    .expect("SCHEMAFULL accepts the dynamics write shapes");

    assert_eq!(
        count_rows(
            &exec,
            "SELECT count() FROM memory_access WHERE accessed_at != NONE \
             AND session_key = NONE AND score = NONE;"
        )
        .await,
        1,
        "memory_access defaults: accessed_at server-side, session_key/score NONE"
    );
    assert_eq!(
        count_rows(
            &exec,
            "SELECT count() FROM memory_access WHERE session_key = 's1' \
             AND actor = 'agent' AND score = 0.5;"
        )
        .await,
        1,
        "memory_access optional members persist"
    );
    assert_eq!(
        count_rows(
            &exec,
            "SELECT count() FROM co_activated WHERE synaptic_weight = 1.0 \
             AND glial_trace = 0.0 AND coactivation_count = 1;"
        )
        .await,
        2,
        "co_activated defaults hold on both endpoint shapes"
    );

    let err = exec
        .execute("RELATE memory:⟨wq9_a⟩->co_activated->repo:⟨wq9_r⟩;")
        .await
        .expect_err("the co_activated out union must reject repo");
    assert!(
        err.to_string().contains("co_activated"),
        "unexpected union error: {err}"
    );

    cleanup(&exec, &db_name).await;
}

/// WQ-9 T1.1: on a populated pre-WQ-9 table, `init_schema` adds the dynamics
/// fields through `MIGRATE EXISTING ROWS` (defaults on every legacy row) and
/// migration 1 applies the tier/pin/decay backfill exactly once; a re-run is
/// idempotent and the 4.0 background migration never clobbers it.
#[tokio::test]
async fn wq9_dynamics_backfill_on_a_populated_legacy_table() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };

    // Pre-WQ-9 shape. A literal `(kind, content)`-only table is not enough on
    // 4.0: the *pre-existing* final-state columns that do not accept NONE
    // (status, visibility, created_at/updated_at and the READONLY materialized
    // lists) would themselves demand `MIGRATE EXISTING ROWS`. A real WQ-8
    // store already has them, so the fixture seeds exactly those and leaves
    // every WQ-9 field absent.
    exec.execute(
        "DEFINE TYPE IF NOT EXISTS memory_kind AS 'decision' | 'fix' | 'constraint' | 'rule' | \
             'gotcha' | 'design' | 'fact' | 'working_state' | 'observation' | 'reasoning'; \
         DEFINE TYPE IF NOT EXISTS memory_status AS 'current' | 'superseded' | 'archived' | 'stale'; \
         DEFINE TYPE IF NOT EXISTS memory_visibility AS 'team' | 'personal'; \
         DEFINE TABLE IF NOT EXISTS memory SCHEMAFULL; \
         DEFINE FIELD IF NOT EXISTS kind ON TABLE memory TYPE memory_kind DEFAULT 'fact'; \
         DEFINE FIELD IF NOT EXISTS content ON TABLE memory TYPE string; \
         DEFINE FIELD IF NOT EXISTS status ON TABLE memory TYPE memory_status DEFAULT 'current'; \
         DEFINE FIELD IF NOT EXISTS visibility ON TABLE memory TYPE memory_visibility DEFAULT 'team'; \
         DEFINE FIELD IF NOT EXISTS created_at ON TABLE memory TYPE datetime DEFAULT time::now(); \
         DEFINE FIELD IF NOT EXISTS updated_at ON TABLE memory TYPE datetime DEFAULT time::now(); \
         DEFINE FIELD IF NOT EXISTS supersedes_edges ON TABLE memory TYPE array<record<supersedes>> DEFAULT [] READONLY; \
         DEFINE FIELD IF NOT EXISTS superseded_by_edges ON TABLE memory TYPE array<record<supersedes>> DEFAULT [] READONLY; \
         DEFINE FIELD IF NOT EXISTS derived_from_edges ON TABLE memory TYPE array<record<derived_from>> DEFAULT [] READONLY; \
         CREATE memory:⟨wq9_obs⟩ SET kind = 'observation', content = 'obs'; \
         CREATE memory:⟨wq9_rule⟩ SET kind = 'rule', content = 'rule'; \
         CREATE memory:⟨wq9_constraint⟩ SET kind = 'constraint', content = 'constraint'; \
         CREATE memory:⟨wq9_fact⟩ SET kind = 'fact', content = 'fact'; \
         CREATE memory:⟨wq9_decision⟩ SET kind = 'decision', content = 'decision';",
    )
    .await
    .expect("seed pre-WQ-9 memory rows");

    // The non-option WQ-9 fields carry `MIGRATE EXISTING ROWS`: every legacy
    // row reads the DDL default before the data migration runs.
    schema::init_schema(&exec)
        .await
        .expect("init schema over a populated memory table");
    assert_eq!(
        count_rows(
            &exec,
            "SELECT count() FROM memory WHERE memory_tier = 'medium' AND pinned = false \
             AND access_count = 0 AND decay_rate = 0.02 AND relevance_weight = 1.0 \
             AND residual_surprise = 1.0 AND momentum_acc = 0.0;"
        )
        .await,
        5,
        "MIGRATE EXISTING ROWS applies the DDL defaults to every legacy row"
    );
    assert_eq!(
        count_rows(
            &exec,
            "SELECT count() FROM memory WHERE last_accessed_at = NONE AND last_decay_at = NONE \
             AND surprise_score = NONE AND promotion_score = NONE AND structural_state = NONE \
             AND anchor_hash = NONE AND surprise_updated_at = NONE;"
        )
        .await,
        5,
        "optional dynamics fields stay NONE on legacy rows"
    );

    // Migration 1: tier/pin/decay split (migration 2 is the task-status one).
    assert_eq!(migrate::migrate(&exec).await.expect("migrate"), 2);
    let rows = memory_dynamics_rows(&exec).await;
    assert_eq!(rows.len(), 5, "the backfill never creates or drops rows");
    let by_kind = |kind: &str| {
        rows.iter()
            .find(|row| row.kind == kind)
            .unwrap_or_else(|| panic!("missing memory kind {kind}"))
    };
    let obs = by_kind("observation");
    assert_eq!(obs.memory_tier, "fast");
    assert_eq!(obs.decay_rate, F64(0.10));
    assert!(!obs.pinned);
    assert_eq!(obs.access_count, I64(0));
    assert_eq!(obs.relevance_weight, F64(1.0));
    assert_eq!(obs.residual_surprise, F64(1.0));
    assert_eq!(obs.momentum_acc, F64(0.0));
    for kind in ["rule", "constraint"] {
        let row = by_kind(kind);
        assert_eq!(row.memory_tier, "slow", "{kind}");
        assert!(row.pinned, "{kind} is pinned by the backfill");
        assert_eq!(row.decay_rate, F64(0.002), "{kind}");
    }
    for kind in ["fact", "decision"] {
        let row = by_kind(kind);
        assert_eq!(row.memory_tier, "medium", "{kind}");
        assert!(!row.pinned, "{kind}");
        assert_eq!(row.decay_rate, F64(0.02), "{kind}");
    }

    // The 4.0 `MIGRATE EXISTING ROWS` verification runs in the background: it
    // must not rewrite the values the data migration just wrote.
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;

    // Re-run init + migrate: idempotent, no duplicate rows, no value drift.
    schema::init_schema(&exec).await.expect("re-init schema");
    assert_eq!(migrate::migrate(&exec).await.expect("re-migrate"), 2);
    assert_eq!(count_rows(&exec, "SELECT count() FROM memory;").await, 5);
    assert_eq!(
        count_rows(
            &exec,
            "SELECT count() FROM memory WHERE \
             (kind = 'observation' AND memory_tier = 'fast' AND decay_rate = 0.10) \
             OR (kind = 'rule' AND memory_tier = 'slow' AND pinned = true AND decay_rate = 0.002) \
             OR (kind = 'constraint' AND memory_tier = 'slow' AND pinned = true AND decay_rate = 0.002) \
             OR (kind IN ['fact', 'decision'] AND memory_tier = 'medium' AND decay_rate = 0.02);"
        )
        .await,
        5,
        "re-init + re-migrate keep the backfill stable"
    );

    cleanup(&exec, &db_name).await;
}

/// WQ-9 T1.1: the flat `option<array<f16>>` slots (K × dim), the K slot
/// weights and the dim momentum vector round-trip; SCHEMAFULL rejects typos.
#[tokio::test]
async fn wq9_memory_cluster_flat_f16_slot_roundtrip() {
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    schema::init_schema(&exec).await.expect("init schema");

    const K: usize = 16;
    const DIM: usize = schema::EMBEDDING_DIMENSION;
    assert_eq!(DIM, 768, "the scratch store boots on the legacy default");

    let repo_key = uuid::Uuid::new_v4().simple().to_string();
    let repo_ref = format!("repo:⟨{repo_key}⟩");
    exec.execute(&format!("CREATE {repo_ref} SET label = 'r';"))
        .await
        .expect("create repo");

    // Deterministic values, flat K*dim for the slots.
    let slots: Vec<f32> = (0..K * DIM)
        .map(|index| (index as f32 * 0.001).sin())
        .collect();
    let slot_weights: Vec<f32> = (0..K).map(|index| (index as f32 + 1.0) / 10.0).collect();
    let momentum: Vec<f32> = (0..DIM).map(|index| (index as f32 * 0.002).cos()).collect();
    let sql = format!(
        "CREATE memory_cluster:⟨wq9_flat⟩ SET project = {repo_ref}, scope = 'team', \
         anchor_kind = 'memory', anchor_key = 'k', slots = [{}], slot_weights = [{}], \
         momentum_vec = [{}];",
        f32_list(&slots),
        f32_list(&slot_weights),
        f32_list(&momentum),
    );
    exec.execute(&sql).await.expect("flat slot write");

    let read_sql = "SELECT slots, slot_weights, momentum_vec FROM memory_cluster:⟨wq9_flat⟩;";
    let rows: Vec<ClusterArrays> = exec
        .smart_query(read_sql, Vars::new())
        .await
        .expect("select cluster")
        .rows(read_sql)
        .expect("decode cluster");
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    let slots_back = &row.slots.as_ref().expect("slots").0;
    assert_eq!(slots_back.len(), K * DIM, "slots is flat K*dim");
    assert_eq!(
        row.slot_weights.as_ref().expect("slot_weights").0.len(),
        K,
        "one weight per slot"
    );
    assert_eq!(
        row.momentum_vec.as_ref().expect("momentum_vec").0.len(),
        DIM,
        "momentum_vec is dim long"
    );

    // f16 storage keeps ~3 significant digits: compare with a small tolerance.
    for index in [0, 1, 17, K * DIM - 1] {
        let expected = slots[index];
        let actual = slots_back[index];
        assert!(
            (expected - actual).abs() <= 2e-3,
            "slots[{index}]: expected {expected}, got {actual}"
        );
    }
    let weights_back = &row.slot_weights.as_ref().expect("slot_weights").0;
    assert!(
        (weights_back[15] - 1.6).abs() <= 1e-4,
        "slot_weights[15] = {}",
        weights_back[15]
    );
    let momentum_back = &row.momentum_vec.as_ref().expect("momentum_vec").0;
    let expected_momentum = (767.0f32 * 0.002).cos();
    assert!(
        (momentum_back[767] - expected_momentum).abs() <= 2e-3,
        "momentum_vec[767]: expected {expected_momentum}, got {}",
        momentum_back[767]
    );

    // SCHEMAFULL: an undeclared field fails loudly instead of being accepted.
    let err = exec
        .execute(&format!(
            "CREATE memory_cluster:⟨wq9_bogus⟩ SET project = {repo_ref}, scope = 'team', \
             anchor_kind = 'memory', anchor_key = 'k', bogus_field = 1;"
        ))
        .await
        .expect_err("memory_cluster is SCHEMAFULL");
    assert!(
        err.to_string().to_lowercase().contains("bogus_field"),
        "unexpected SCHEMAFULL error: {err}"
    );

    cleanup(&exec, &db_name).await;
}
