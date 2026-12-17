//! Config load scenarios that mutate process-global state (env vars, cwd).
//! Rust tests run in parallel within a process, so these run sequentially in
//! one test function, mirroring the original per-test isolation.

use std::path::Path;

use ibis_core::config::{default_runtime_duties, Config, DEFAULT_PLUGIN_DB_URL};

const ENV_VARS: &[&str] = &[
    "PORT",
    "KNOWLEDGE_MODE",
    "KNOWLEDGE_RPM",
    "MODE",
    "GEMINI_API_KEY",
    "SURREAL_URL",
    "SURREAL_NS",
    "SURREAL_DB",
    "SURREAL_USER",
    "SURREAL_PASS",
    "DB_MODE",
    "RUNTIME_ROLE",
    "RUNTIME_DUTIES",
    "REDMINE_URL",
    "REDMINE_API_KEY",
    "DISCOVERY_ROOT",
    "LOGS_ROOT",
    "AUTO_SCAN",
    "DB_AUTO_UPDATE",
    "RUNTIME_MODE",
    "BIND_ADDRESS",
    "IBIS_DATA_DIR",
    "IBIS_WORKSPACE",
    "GIT_TOKEN",
    "LOG_FILE",
    "LOG_LEVEL",
    "EMBEDDING_PROVIDER",
    "EMBEDDING_MODEL",
    "EMBEDDING_URL",
    "REASONING_PROVIDER",
    "REASONING_MODEL",
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "ANTHROPIC_API_KEY",
    "REDMINE_CONCURRENCY",
    "CODE_CONCURRENCY",
    "DB_TIMEOUT",
];

fn clean_env() {
    for v in ENV_VARS {
        std::env::remove_var(v);
    }
}

type CwdGuard = PathBufRestore;
fn chdir(path: &Path) -> CwdGuard {
    let original = std::env::current_dir().unwrap();
    std::env::set_current_dir(path).unwrap();
    PathBufRestore(Some(original))
}
struct PathBufRestore(Option<std::path::PathBuf>);
impl Drop for PathBufRestore {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            std::env::set_current_dir(p).unwrap();
        }
    }
}

#[test]
fn config_load_scenarios() {
    // NOTE: this must stay a single #[test] — env vars and cwd are process-global.
    // ── TestLoadDefaults ─────────────────────────────────────────────────
    clean_env();
    let cfg = Config::load();
    assert_eq!(cfg.port, 3030);
    assert_eq!(cfg.mode, "sse");
    assert_eq!(cfg.listen_addr(), ":3030");
    assert_eq!(cfg.gemini_default_rpm, 100);
    assert!(!cfg.memory.projection_enabled);
    assert_eq!(cfg.memory.git_store.personal_claims, "");

    // ── TestLoadEnvOverrides ─────────────────────────────────────────────
    clean_env();
    std::env::set_var("PORT", "4040");
    std::env::set_var("KNOWLEDGE_MODE", "stdio");
    std::env::set_var("KNOWLEDGE_RPM", "120");
    std::env::set_var("GEMINI_API_KEY", "key1,   key2");
    std::env::set_var("DB_AUTO_UPDATE", "false");
    let cfg = Config::load();
    assert_eq!(cfg.port, 4040);
    assert_eq!(cfg.mode, "stdio");
    assert_eq!(cfg.gemini_default_rpm, 120);
    assert!(!cfg.db_auto_update);
    assert_eq!(cfg.gemini_keys.len(), 2);
    assert_eq!(cfg.gemini_keys[0].key, "key1");
    assert_eq!(cfg.gemini_keys[1].key, "key2");
    assert_eq!(cfg.gemini_keys[0].rpm, 120);
    assert_eq!(cfg.gemini_keys[0].owner, "");
    assert_eq!(cfg.ai.reasoning.clouds.gemini.keys.len(), 2);
    // WQ-8: env-only credentials are migrated after the env fill.
    assert!(
        cfg.ai.endpoints.contains_key("gemini"),
        "GEMINI_API_KEY must produce the migrated gemini endpoint"
    );
    assert_eq!(cfg.ai.endpoints["gemini"].keys.len(), 2);
    assert!(cfg.ai.embedding.endpoint.is_empty(), "ollama stays legacy");

    // ── WQ-8: env-only openai_compat/claude migration ─────────────────────
    clean_env();
    std::env::set_var("OPENAI_API_KEY", "env-openai");
    std::env::set_var("OPENAI_BASE_URL", "https://env.example/v1");
    std::env::set_var("ANTHROPIC_API_KEY", "env-claude");
    let cfg = Config::load();
    let openai = &cfg.ai.endpoints["openai_compat"];
    assert_eq!(openai.api_key.get(), "env-openai");
    assert_eq!(openai.base_url, "https://env.example/v1");
    let claude = &cfg.ai.endpoints["claude"];
    assert_eq!(claude.api_key.get(), "env-claude");
    assert_eq!(claude.base_url, "https://api.anthropic.com");
    clean_env();

    // ── TestLoadFileOverrides ────────────────────────────────────────────
    clean_env();
    let tmp = tempfile::tempdir().unwrap();
    let _guard = chdir(tmp.path());
    std::fs::write(
        tmp.path().join("config.json"),
        r#"{"port": 5050, "mode": "http"}"#,
    )
    .unwrap();
    let cfg = Config::load();
    assert_eq!(cfg.port, 5050);
    assert_eq!(
        cfg.gemini_default_rpm, 100,
        "defaults persist if not in file"
    );
    assert!(cfg.config_loaded);
    drop(_guard);
    clean_env();

    // ── TestEnvOverridesFile ─────────────────────────────────────────────
    clean_env();
    let tmp = tempfile::tempdir().unwrap();
    let _guard = chdir(tmp.path());
    std::fs::write(tmp.path().join("config.json"), r#"{"port": 5050}"#).unwrap();
    std::env::set_var("PORT", "6060");
    let cfg = Config::load();
    assert_eq!(cfg.port, 6060);
    drop(_guard);
    clean_env();

    // ── TestConfigLoadResolution ─────────────────────────────────────────
    clean_env();
    let cfg = Config::load();
    assert!(
        Path::new(&cfg.db_data_path).is_absolute(),
        "DBDataPath={}",
        cfg.db_data_path
    );
    assert!(Path::new(&cfg.discovery_root).is_absolute());
    assert!(Path::new(&cfg.logs_root).is_absolute());

    // ── TestPluginIsolationUsesDataDir ───────────────────────────────────
    clean_env();
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("RUNTIME_MODE", "plugin");
    std::env::set_var("IBIS_DATA_DIR", dir.path().display().to_string());
    let cfg = Config::load();
    assert!(cfg.is_plugin());
    assert!(
        cfg.db_data_path.starts_with(dir.path().to_str().unwrap()),
        "DBDataPath={}",
        cfg.db_data_path
    );
    assert!(cfg.logs_root.starts_with(dir.path().to_str().unwrap()));
    assert!(cfg.log_file.starts_with(dir.path().to_str().unwrap()));
    assert_eq!(cfg.db_url, DEFAULT_PLUGIN_DB_URL);
    clean_env();

    // ── TestPluginLoadIgnoresCWDConfig ───────────────────────────────────
    clean_env();
    let cwd = tempfile::tempdir().unwrap();
    let personal = cwd.path().join("personal-db");
    let payload = format!(
        r#"{{"db_data_path": "{}", "runtime_mode": "personal"}}"#,
        personal.display().to_string().replace('\\', "\\\\")
    );
    std::fs::write(cwd.path().join("config.json"), payload).unwrap();
    let data = tempfile::tempdir().unwrap();
    let _guard = chdir(cwd.path());
    std::env::set_var("RUNTIME_MODE", "plugin");
    std::env::set_var("IBIS_DATA_DIR", data.path().display().to_string());
    let cfg = Config::load();
    assert!(
        !cfg.db_data_path.contains("personal-db"),
        "plugin loaded personal config: {}",
        cfg.db_data_path
    );
    assert!(cfg.db_data_path.starts_with(data.path().to_str().unwrap()));
    drop(_guard);
    clean_env();

    // ── env precedence details (merged: same process-global state) ──
    {
        clean_env();
        std::env::set_var("KNOWLEDGE_MODE", "http");
        std::env::set_var("MODE", "stdio");
        let cfg = Config::load();
        assert_eq!(
            cfg.mode, "stdio",
            "MODE wins over KNOWLEDGE_MODE when both set"
        );
        clean_env();

        std::env::set_var("AUTO_SCAN", "true");
        let cfg = Config::load();
        assert!(cfg.auto_scan, "AUTO_SCAN=true forces scan on");
        std::env::set_var("AUTO_SCAN", "false");
        let cfg = Config::load();
        assert!(cfg.auto_scan, "AUTO_SCAN=false never unsets (parity)");
        clean_env();

        std::env::set_var("DB_AUTO_UPDATE", "false");
        let cfg = Config::load();
        assert!(!cfg.db_auto_update, "DB_AUTO_UPDATE=false unsets");
        clean_env();

        std::env::set_var("GEMINI_API_KEY", "a, b");
        let cfg = Config::load();
        assert_eq!(
            cfg.gemini_keys.len(),
            2,
            "empty parts dropped, whitespace trimmed"
        );
        clean_env();

        // GEMINI_API_KEY must not override existing clouds credentials.
        let tmp = tempfile::tempdir().unwrap();
        let _guard = chdir(tmp.path());
        std::env::set_var("GEMINI_API_KEY", "envkey");
        std::fs::write(
            tmp.path().join("config.json"),
            r#"{"ai": {"reasoning": {"clouds": {"gemini": {"keys": [{"key": "filekey"}]}}}}}"#,
        )
        .unwrap();
        let cfg = Config::load();
        assert_eq!(
            cfg.ai.reasoning.clouds.gemini.keys[0].key, "filekey",
            "file keys win over env"
        );
        assert_eq!(
            cfg.ai.endpoints["gemini"].keys[0].key, "filekey",
            "the migrated endpoint carries the file keys"
        );
        drop(_guard);
        clean_env();

        // WQ-8: the same fill-only-empty rule holds for the migrated HTTP
        // clouds (OPENAI_API_KEY/ANTHROPIC_API_KEY never override the file).
        clean_env();
        let tmp = tempfile::tempdir().unwrap();
        let _guard = chdir(tmp.path());
        std::env::set_var("OPENAI_API_KEY", "env-openai");
        std::env::set_var("ANTHROPIC_API_KEY", "env-claude");
        std::fs::write(
            tmp.path().join("config.json"),
            r#"{"ai": {"reasoning": {"clouds": {
                "openai_compat": {"api_key": "file-openai"},
                "claude": {"api_key": "file-claude"}
            }}}}"#,
        )
        .unwrap();
        let cfg = Config::load();
        assert_eq!(cfg.ai.reasoning.clouds.openai_compat.api_key, "file-openai");
        assert_eq!(
            cfg.ai.endpoints["openai_compat"].api_key.get(),
            "file-openai"
        );
        assert_eq!(cfg.ai.reasoning.clouds.claude.api_key, "file-claude");
        assert_eq!(cfg.ai.endpoints["claude"].api_key.get(), "file-claude");
        drop(_guard);
        clean_env();
    }

    // ── WQ-10 T0.2: topology env overrides ───────────────────────────────
    clean_env();
    std::env::set_var("DB_MODE", "remote");
    std::env::set_var("RUNTIME_ROLE", "worker");
    std::env::set_var("RUNTIME_DUTIES", "consolidation, indexing");
    let cfg = Config::load();
    assert_eq!(cfg.db.mode, "remote");
    assert!(cfg.db.required, "required keeps its default");
    assert_eq!(cfg.runtime.role, "worker");
    assert_eq!(
        cfg.runtime.worker.duties,
        vec!["consolidation", "indexing"],
        "comma-separated, whitespace trimmed"
    );
    clean_env();

    // Unknown env values warn and keep the defaults; boot never fails.
    std::env::set_var("DB_MODE", "bogus");
    std::env::set_var("RUNTIME_ROLE", "godmode");
    std::env::set_var("RUNTIME_DUTIES", "bogus, nope");
    let cfg = Config::load();
    assert_eq!(cfg.db.mode, "embedded");
    assert_eq!(cfg.runtime.role, "all");
    assert_eq!(
        cfg.runtime.worker.duties,
        default_runtime_duties(),
        "every duty unknown → the full default list"
    );
    clean_env();

    // Env fills only empty/default values: an explicit file value wins.
    let tmp = tempfile::tempdir().unwrap();
    let _guard = chdir(tmp.path());
    std::fs::write(
        tmp.path().join("config.json"),
        r#"{"db": {"mode": "embedded", "required": false},
            "runtime": {"role": "mcp", "worker": {"duties": ["batch"]}}}"#,
    )
    .unwrap();
    std::env::set_var("DB_MODE", "remote");
    std::env::set_var("RUNTIME_ROLE", "worker");
    std::env::set_var("RUNTIME_DUTIES", "indexing");
    let cfg = Config::load();
    // `db.mode` is the documented default, so the env may fill it; the
    // explicit `required=false`, role and duty list stay untouched.
    assert_eq!(cfg.db.mode, "remote");
    assert!(!cfg.db.required, "required comes from the file");
    assert_eq!(cfg.runtime.role, "mcp");
    assert_eq!(cfg.runtime.worker.duties, vec!["batch"]);
    drop(_guard);
    clean_env();

    // An explicit empty duties list is a user choice, not "unset": the env
    // override must not repopulate it.
    let tmp = tempfile::tempdir().unwrap();
    let _guard = chdir(tmp.path());
    std::fs::write(
        tmp.path().join("config.json"),
        r#"{"runtime": {"worker": {"duties": []}}}"#,
    )
    .unwrap();
    std::env::set_var("RUNTIME_DUTIES", "indexing");
    let cfg = Config::load();
    assert!(
        cfg.runtime.worker.duties.is_empty(),
        "explicit [] must survive RUNTIME_DUTIES"
    );
    drop(_guard);
    clean_env();

    // Unknown file values are normalized by load (warn + fallback) — WQ-10
    // and WQ-11 share the same pass.
    let tmp = tempfile::tempdir().unwrap();
    let _guard = chdir(tmp.path());
    std::fs::write(
        tmp.path().join("config.json"),
        r#"{"db": {"mode": "bogus"},
            "runtime": {"role": "bogus", "worker": {"duties": ["nope"]}},
            "log_ingestion": {"http": {"mode": "bogus"},
                              "spool": {"mode": "bogus", "rotate": "weekly"}}}"#,
    )
    .unwrap();
    let cfg = Config::load();
    assert_eq!(cfg.db.mode, "embedded");
    assert_eq!(cfg.runtime.role, "all");
    assert_eq!(cfg.runtime.worker.duties, default_runtime_duties());
    assert_eq!(cfg.log_ingestion.http.mode, "sync");
    assert_eq!(cfg.log_ingestion.spool.mode, "direct");
    assert_eq!(cfg.log_ingestion.spool.rotate, "daily");
    drop(_guard);
    clean_env();
}
