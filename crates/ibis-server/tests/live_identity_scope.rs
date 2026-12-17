//! WQ-13 B3 live acceptance: scopes, home membership, roles, fork lineage and
//! the D7 lifecycle.
//!
//! `IBIS_SPIKE_SURREAL_URL` (default `ws://127.0.0.1:38000`, root/root);
//! scratch database per test, removed at the end. With `IBIS_LIVE_REQUIRED=1`
//! an unreachable server fails instead of skipping.
//!
//! Covered: one home scope per assigned repo (repo-creation hook and boot
//! reconciliation); idempotent ensure; N:M memberships with per-edge roles;
//! multiple authorities with no default winner (D3a); memory membership; the
//! permanent fork edge surviving a later scope; archive/delete/purge and the
//! home-scope cascade; the legacy `symbol→community` declaration overwritten
//! with its rows preserved and unreachable from the scope queries; the
//! `ENSURED_REPOS` cache never skipping the home-scope ensure.

use std::sync::Arc;

use async_trait::async_trait;
use ibis_ai::{AIProvider, AiError};
use ibis_core::config::{Config, ProjectConfig};
use ibis_db::executor::{Executor, SurrealDbExecutor, Vars};
use ibis_db::schema;
use ibis_db::value::{Object, ToSql, Value};
use ibis_search::memory::add::AddMemoryParams;
use ibis_search::memory::scope::{
    add_membership, archive_repo, archive_scope, authorities, create_scope, default_authority,
    delete_repo, delete_scope, ensure_home_scope, find_scope_by_name, fork_children, fork_parents,
    get_scope, home_scope_name, members, purge_scope, reconcile_home_scopes, record_fork,
    remove_membership, scope_ids_for_member, set_member_role, set_repo_status, MemberRole,
    ScopeStatus, STATUS_ACTIVE, STATUS_ARCHIVED, STATUS_DELETED,
};
use ibis_search::rows;
use ibis_search::search::SearchService;
use ibis_search::ActorContext;
use ibis_server::repo_identity::resolve_repo_identities_without_continuation;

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

async fn connect_scratch_raw() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("identity_scope_live_{}", uuid::Uuid::new_v4().simple());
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
    Some((Arc::new(exec) as Arc<dyn Executor>, db_name))
}

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let (exec, db_name) = connect_scratch_raw().await?;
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

async fn query(exec: &Arc<dyn Executor>, sql: &str) -> Vec<Object> {
    let outcome = exec.execute(sql).await.expect("query");
    let rows = rows::normalize_rows(&outcome).unwrap_or_default();
    rows::object_rows(&rows).into_iter().cloned().collect()
}

fn text(row: &Object, key: &str) -> String {
    rows::scalar_string(rows::field(row, key))
}

fn project(name: &str, url: &str) -> ProjectConfig {
    ProjectConfig {
        name: name.to_string(),
        url: url.to_string(),
        ..Default::default()
    }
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

fn role_of(memberships: &[ibis_search::memory::scope::Membership], member: &str) -> String {
    memberships
        .iter()
        .find(|membership| membership.member == member)
        .map(|membership| membership.role.clone())
        .unwrap_or_default()
}

fn status_of(memberships: &[ibis_search::memory::scope::Membership], member: &str) -> String {
    memberships
        .iter()
        .find(|membership| membership.member == member)
        .map(|membership| membership.status.clone())
        .unwrap_or_default()
}

async fn add_one_memory(service: &SearchService, repo: &str) {
    let mut params = AddMemoryParams {
        project_name: repo.to_string(),
        kind: "fact".to_string(),
        title: "home scope cache".to_string(),
        content: "the repo row cache must not skip the home scope".to_string(),
        embedding: vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8],
        ..Default::default()
    };
    service
        .add_memory(&ActorContext::LOCAL, &mut params)
        .await
        .expect("add memory");
}

#[tokio::test]
async fn home_scope_is_created_once_per_assigned_repo_and_reconciled() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };

    let cfg = Config {
        projects: vec![
            project("Alpha", "https://github.com/acme/alpha.git"),
            project("Beta", "https://github.com/acme/beta.git"),
        ],
        ..Default::default()
    };
    // `working_repo_path` stays empty for both projects: the remote is the
    // decisive evidence, no local declaration is written.

    let (first, _) = resolve_repo_identities_without_continuation(exec.as_ref(), &cfg, &[]).await;
    assert_eq!(first.len(), 2);
    for identity in &first {
        assert!(ibis_db::ids::is_repo_id(&identity.repo_id));
        let name = home_scope_name(&identity.repo_id).expect("home name");
        let scope = find_scope_by_name(exec.as_ref(), &name)
            .await
            .expect("scope lookup")
            .expect("the repo-creation hook creates the home scope");
        assert!(ibis_db::ids::is_scope_id(&scope.id), "{}", scope.id);
        assert_eq!(scope.kind, "workspace");
        assert_eq!(scope.status, STATUS_ACTIVE);
        assert_eq!(scope.name, name);

        let memberships = members(exec.as_ref(), &scope.id, false)
            .await
            .expect("members");
        assert_eq!(memberships.len(), 1, "one home member");
        assert_eq!(memberships[0].member, identity.repo_id);
        assert_eq!(memberships[0].role, "authority");
        assert_eq!(memberships[0].status, STATUS_ACTIVE);
        assert_eq!(
            scope_ids_for_member(exec.as_ref(), &identity.repo_id, false)
                .await
                .expect("scope ids"),
            vec![scope.id.clone()],
            "the home scope is reachable"
        );
    }

    // Re-resolving the same sightings never mints a second home scope.
    let (again, _) = resolve_repo_identities_without_continuation(exec.as_ref(), &cfg, &[]).await;
    assert_eq!(again.len(), 2);
    for identity in &again {
        let name = home_scope_name(&identity.repo_id).expect("home name");
        let count = query(
            &exec,
            &format!("SELECT id FROM scope WHERE name = '{name}';"),
        )
        .await;
        assert_eq!(count.len(), 1, "exactly one home scope per repo");
    }

    // Boot reconciliation: a repo that predates the scope graph gets its home
    // scope in id-ordered batches; a second pass creates nothing.
    let orphan = ibis_db::ids::new_repo_id();
    exec.smart_query(
        &format!(
            "CREATE {orphan} SET label = 'orphan', status = 'active', \
             created_at = time::now();"
        ),
        Vars::new(),
    )
    .await
    .expect("orphan repo");
    let report = reconcile_home_scopes(exec.as_ref(), 1)
        .await
        .expect("reconcile");
    assert_eq!(report.repos, 3, "all assigned repos are visited");
    assert_eq!(report.created, 1, "only the orphan was missing a scope");
    let orphan_name = home_scope_name(&orphan).expect("orphan name");
    let orphan_scope = find_scope_by_name(exec.as_ref(), &orphan_name)
        .await
        .expect("lookup")
        .expect("reconciled home scope");
    assert_eq!(orphan_scope.status, STATUS_ACTIVE);
    let again = reconcile_home_scopes(exec.as_ref(), 1)
        .await
        .expect("reconcile again");
    assert_eq!(again.created, 0, "the reconciliation is idempotent");

    // The legacy symbol/community endpoint types are gone: a new legacy edge
    // is rejected by the table's IN/OUT types.
    exec.execute("CREATE symbol:one; CREATE community:one;")
        .await
        .expect("legacy placeholder nodes");
    let legacy = exec
        .execute("RELATE symbol:one->member_of->community:one;")
        .await;
    assert!(
        legacy.is_err(),
        "member_of no longer accepts symbol/community endpoints"
    );

    cleanup(&exec, &db_name).await;
}

#[tokio::test]
async fn memberships_roles_authorities_and_fork_lineage_survive_lifecycle() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };

    let repo1 = create_repo(&exec, "repo-one").await;
    let repo2 = create_repo(&exec, "repo-two").await;
    let repo3 = create_repo(&exec, "repo-three").await;
    let home1 = home_scope_name(&repo1).expect("home1");
    let home1 = find_scope_by_name(exec.as_ref(), &home1)
        .await
        .expect("lookup")
        .expect("home1 row")
        .id;

    // N:M: the same repo in its home, a team and an initiative scope; the same
    // team scope over several repos.
    let team = create_scope(exec.as_ref(), "team:core", "domain")
        .await
        .expect("team scope");
    assert!(ibis_db::ids::is_scope_id(&team.id));
    assert_eq!(team.kind, "domain");
    assert_eq!(team.status, STATUS_ACTIVE);
    let initiative = create_scope(exec.as_ref(), "initiative:q4", "initiative")
        .await
        .expect("initiative scope");

    add_membership(exec.as_ref(), &repo1, &team.id, MemberRole::Authority)
        .await
        .expect("repo1 authority in team");
    add_membership(exec.as_ref(), &repo2, &team.id, MemberRole::Member)
        .await
        .expect("repo2 member in team");
    add_membership(exec.as_ref(), &repo1, &initiative.id, MemberRole::Observer)
        .await
        .expect("repo1 observer in initiative");

    let repo1_scopes = scope_ids_for_member(exec.as_ref(), &repo1, false)
        .await
        .expect("repo1 scopes");
    assert_eq!(repo1_scopes.len(), 3, "home + team + initiative");
    assert!(repo1_scopes.contains(&home1));
    assert!(repo1_scopes.contains(&team.id));
    assert!(repo1_scopes.contains(&initiative.id));
    assert_eq!(
        role_of(
            &members(exec.as_ref(), &home1, false).await.expect("home"),
            &repo1
        ),
        "authority",
        "the role is per-edge: authority at home"
    );
    assert_eq!(
        role_of(
            &members(exec.as_ref(), &team.id, false).await.expect("team"),
            &repo1
        ),
        "authority",
        "the same repo is authority in the team scope too"
    );
    assert_eq!(
        role_of(
            &members(exec.as_ref(), &initiative.id, false)
                .await
                .expect("initiative"),
            &repo1
        ),
        "observer",
        "and observer in the initiative"
    );
    assert_eq!(
        members(exec.as_ref(), &team.id, false)
            .await
            .expect("team")
            .len(),
        2,
        "N:M: one scope, two repos"
    );

    // D3: one authority wins the default proposal; D3a: two authorities have
    // no default winner.
    let single = authorities(exec.as_ref(), &team.id)
        .await
        .expect("authorities");
    assert_eq!(single, vec![repo1.clone()]);
    assert_eq!(default_authority(&single), Some(repo1.as_str()));
    add_membership(exec.as_ref(), &repo2, &team.id, MemberRole::Authority)
        .await
        .expect("repo2 authority in team");
    let two = authorities(exec.as_ref(), &team.id)
        .await
        .expect("authorities");
    assert_eq!(two.len(), 2);
    assert_eq!(
        default_authority(&two),
        None,
        "multiple authorities have no default winner"
    );
    set_member_role(exec.as_ref(), &repo2, &team.id, MemberRole::Member)
        .await
        .expect("demote repo2");
    assert_eq!(
        authorities(exec.as_ref(), &team.id)
            .await
            .expect("authorities"),
        vec![repo1.clone()]
    );

    // The home authority edge cannot be demoted or removed by hand.
    assert!(
        set_member_role(exec.as_ref(), &repo1, &home1, MemberRole::Member)
            .await
            .is_err()
    );
    assert!(remove_membership(exec.as_ref(), &repo1, &home1)
        .await
        .is_err());

    // A memory edge shares a memory into a scope (IN memory OUT scope).
    let memory =
        ibis_db::ids::format_record_id("memory", &format!("mem_{}", uuid::Uuid::new_v4().simple()));
    exec.smart_query(
        &format!(
            "CREATE {memory} SET content = 'shared into the team', project = {repo1}, \
             created_at = time::now();"
        ),
        Vars::new(),
    )
    .await
    .expect("memory row");
    add_membership(exec.as_ref(), &memory, &team.id, MemberRole::Member)
        .await
        .expect("memory membership");
    assert_eq!(
        role_of(
            &members(exec.as_ref(), &team.id, false).await.expect("team"),
            &memory
        ),
        "member"
    );
    assert_eq!(
        scope_ids_for_member(exec.as_ref(), &memory, false)
            .await
            .expect("memory scopes"),
        vec![team.id.clone()]
    );

    // Reversible removal archives the edge (team membership only).
    assert!(remove_membership(exec.as_ref(), &repo1, &initiative.id)
        .await
        .expect("remove initiative"));
    assert!(members(exec.as_ref(), &initiative.id, false)
        .await
        .expect("initiative")
        .is_empty());
    assert_eq!(
        members(exec.as_ref(), &initiative.id, true)
            .await
            .expect("initiative archived")
            .len(),
        1
    );
    add_membership(exec.as_ref(), &repo1, &initiative.id, MemberRole::Observer)
        .await
        .expect("re-add initiative");
    assert_eq!(
        status_of(
            &members(exec.as_ref(), &initiative.id, false)
                .await
                .expect("initiative"),
            &repo1
        ),
        STATUS_ACTIVE,
        "an explicit re-add reactivates the edge"
    );

    // D5: the fork edge is permanent. A later scope adds a member_of edge and
    // never consumes the lineage.
    let fork = record_fork(exec.as_ref(), &repo3, &repo1)
        .await
        .expect("fork");
    assert_eq!(
        record_fork(exec.as_ref(), &repo3, &repo1)
            .await
            .expect("fork again"),
        fork,
        "the fork is recorded once"
    );
    assert_eq!(
        fork_parents(exec.as_ref(), &repo3).await.expect("parents"),
        vec![repo1.clone()]
    );
    assert!(fork_children(exec.as_ref(), &repo1)
        .await
        .expect("children")
        .contains(&repo3));
    add_membership(exec.as_ref(), &repo3, &team.id, MemberRole::Member)
        .await
        .expect("repo3 member in team");
    assert_eq!(
        fork_parents(exec.as_ref(), &repo3)
            .await
            .expect("parents after scope"),
        vec![repo1.clone()],
        "a scope never consumes the fork edge"
    );

    // D7: archive hides, delete tombstones, purge is the only hard delete.
    assert!(archive_scope(exec.as_ref(), &team.id)
        .await
        .expect("archive team"));
    assert_eq!(
        get_scope(exec.as_ref(), &team.id)
            .await
            .expect("get team")
            .expect("team row")
            .status,
        STATUS_ARCHIVED
    );
    assert!(
        !scope_ids_for_member(exec.as_ref(), &repo1, false)
            .await
            .expect("active scopes")
            .contains(&team.id),
        "an archived scope is excluded by default"
    );
    assert!(
        scope_ids_for_member(exec.as_ref(), &repo1, true)
            .await
            .expect("with archived")
            .contains(&team.id),
        "include_archived sees it"
    );
    assert!(
        add_membership(exec.as_ref(), &repo3, &team.id, MemberRole::Member)
            .await
            .is_err(),
        "an archived scope accepts no new members"
    );
    assert!(delete_scope(exec.as_ref(), &team.id)
        .await
        .expect("delete team"));
    assert_eq!(
        get_scope(exec.as_ref(), &team.id)
            .await
            .expect("get team")
            .expect("the tombstone row stays")
            .status,
        STATUS_DELETED
    );
    assert!(
        !scope_ids_for_member(exec.as_ref(), &repo1, true)
            .await
            .expect("with archived")
            .contains(&team.id),
        "a deleted tombstone is never returned, even with include_archived"
    );

    // The home scope follows the repo; a direct home lifecycle is refused.
    assert!(
        archive_scope(exec.as_ref(), &home1).await.is_err(),
        "the repo owns the home lifecycle"
    );
    let independent = create_scope(exec.as_ref(), "team:independent", "workspace")
        .await
        .expect("independent scope");
    add_membership(exec.as_ref(), &repo1, &independent.id, MemberRole::Member)
        .await
        .expect("repo1 member in independent");
    assert!(archive_repo(exec.as_ref(), &repo1)
        .await
        .expect("archive repo"));
    let repo_status = query(&exec, &format!("SELECT status FROM {repo1};")).await;
    assert_eq!(text(&repo_status[0], "status"), "archived");
    assert_eq!(
        get_scope(exec.as_ref(), &home1)
            .await
            .expect("home")
            .expect("home row")
            .status,
        STATUS_ARCHIVED,
        "the home scope follows the repo archive"
    );
    assert_eq!(
        get_scope(exec.as_ref(), &independent.id)
            .await
            .expect("independent")
            .expect("independent row")
            .status,
        STATUS_ACTIVE,
        "team scopes are independent of the repo lifecycle"
    );
    assert!(scope_ids_for_member(exec.as_ref(), &repo1, false)
        .await
        .expect("active scopes")
        .contains(&independent.id));
    assert!(
        !scope_ids_for_member(exec.as_ref(), &repo1, false)
            .await
            .expect("active scopes")
            .contains(&home1),
        "an archived home scope is hidden by default"
    );
    assert!(delete_repo(exec.as_ref(), &repo1)
        .await
        .expect("delete repo"));
    assert_eq!(
        get_scope(exec.as_ref(), &home1)
            .await
            .expect("home")
            .expect("home row")
            .status,
        STATUS_DELETED,
        "the home scope is tombstoned with the repo"
    );
    assert_eq!(
        get_scope(exec.as_ref(), &independent.id)
            .await
            .expect("independent")
            .expect("independent row")
            .status,
        STATUS_ACTIVE,
        "team scopes stay independent on delete"
    );
    assert!(
        !scope_ids_for_member(exec.as_ref(), &repo1, true)
            .await
            .expect("with archived")
            .contains(&home1),
        "a deleted home scope is never returned"
    );

    // Explicit purge: the only hard delete (team scope + its edges). The home
    // scope is owned by the repo reset, not by purge_scope.
    assert!(purge_scope(exec.as_ref(), &team.id)
        .await
        .expect("purge team"));
    assert!(
        get_scope(exec.as_ref(), &team.id)
            .await
            .expect("get purged")
            .is_none(),
        "purge removes the row"
    );
    assert!(
        members(exec.as_ref(), &team.id, true)
            .await
            .expect("members after purge")
            .is_empty(),
        "purge removes the membership edges"
    );
    assert!(
        purge_scope(exec.as_ref(), &home1).await.is_err(),
        "the home scope is not purged directly"
    );

    // The explicit status seam is symmetric (archive -> active).
    assert!(set_repo_status(exec.as_ref(), &repo1, ScopeStatus::Active)
        .await
        .expect("reactivate repo"));
    assert_eq!(
        get_scope(exec.as_ref(), &home1)
            .await
            .expect("home")
            .expect("home row")
            .status,
        STATUS_ACTIVE
    );

    cleanup(&exec, &db_name).await;
}

#[tokio::test]
async fn the_repo_row_cache_never_skips_the_home_scope_ensure() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch().await else {
        return;
    };
    let service = SearchService::new(Some(exec.clone()), Some(Arc::new(FixedEmbedding)));
    let repo = ibis_db::ids::new_repo_id();

    add_one_memory(&service, &repo).await;
    let name = home_scope_name(&repo).expect("home name");
    let scope = find_scope_by_name(exec.as_ref(), &name)
        .await
        .expect("lookup")
        .expect("first write creates the home scope");

    // Simulate a process that already cached the repo row before scopes
    // existed: remove the scope and its edge, then write again with the same
    // service (the ENSURED_REPOS cache still holds the repo).
    exec.smart_query(&format!("DELETE member_of WHERE in = {repo};"), Vars::new())
        .await
        .expect("delete home edge");
    exec.smart_query(&format!("DELETE {};", scope.id), Vars::new())
        .await
        .expect("delete home scope");

    add_one_memory(&service, &repo).await;
    let recreated = find_scope_by_name(exec.as_ref(), &name)
        .await
        .expect("lookup")
        .expect("the cached repo row does not skip the ensure");
    assert_eq!(
        members(exec.as_ref(), &recreated.id, false)
            .await
            .expect("members")
            .len(),
        1,
        "the home authority edge is recreated"
    );

    // A third write keeps exactly one home scope.
    add_one_memory(&service, &repo).await;
    let count = query(
        &exec,
        &format!("SELECT id FROM scope WHERE name = '{name}';"),
    )
    .await;
    assert_eq!(count.len(), 1);

    cleanup(&exec, &db_name).await;
}

#[tokio::test]
async fn legacy_member_of_rows_survive_overwrite_and_never_enter_scope_queries() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let Some((exec, db_name)) = connect_scratch_raw().await else {
        return;
    };

    // A pre-B3 store: the legacy symbol→community endpoints, one row, an extra
    // field and the `member_of_in` index, and none of the B3 fields yet.
    exec.execute(
        "DEFINE TYPE member_role AS 'authority' | 'member' | 'observer'; \
         DEFINE TYPE scope_status AS 'active' | 'archived' | 'deleted'; \
         DEFINE TABLE repo SCHEMAFULL; \
         DEFINE FIELD label ON TABLE repo TYPE option<string>; \
         DEFINE FIELD status ON TABLE repo TYPE option<string>; \
         DEFINE FIELD created_at ON TABLE repo TYPE option<datetime>; \
         DEFINE TABLE symbol SCHEMAFULL; \
         DEFINE TABLE community SCHEMAFULL; \
         DEFINE TABLE member_of TYPE RELATION IN symbol OUT community SCHEMAFULL; \
         DEFINE FIELD role ON TABLE member_of TYPE member_role DEFAULT 'member'; \
         DEFINE FIELD status ON TABLE member_of TYPE scope_status DEFAULT 'active'; \
         DEFINE FIELD created_at ON TABLE member_of TYPE option<datetime> DEFAULT time::now(); \
         DEFINE FIELD legacy_note ON TABLE member_of TYPE option<string>; \
         DEFINE INDEX member_of_in ON TABLE member_of COLUMNS in; \
         CREATE symbol:one; CREATE community:one; \
         RELATE symbol:one->member_of->community:one SET legacy_note = 'kept'; \
         REMOVE FIELD role ON TABLE member_of; \
         REMOVE FIELD status ON TABLE member_of; \
         REMOVE FIELD created_at ON TABLE member_of;",
    )
    .await
    .expect("legacy store");
    let before = query(&exec, "SELECT id FROM member_of;").await;
    assert_eq!(before.len(), 1);

    // Apply exactly the B3 statements from the executable template (the same
    // `OVERWRITE` + field/index declarations the next boot runs). The legacy
    // row survives, the non-option fields are backfilled and the extra field
    // stays.
    let b3: Vec<&str> = schema::INIT_STATEMENTS
        .iter()
        .copied()
        .filter(|statement| {
            statement.contains("scope_kind")
                || statement.contains("scope_status")
                || statement.contains("member_role")
                || statement.contains("TABLE IF NOT EXISTS scope ")
                || statement.contains("ON TABLE scope ")
                || statement.contains("member_of")
                || statement.contains("forked_from")
        })
        .collect();
    assert!(b3.len() >= 15, "the B3 DDL subset is complete: {b3:?}");
    for statement in b3 {
        exec.execute(statement)
            .await
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
    }

    let after = query(&exec, "SELECT role, status, legacy_note FROM member_of;").await;
    assert_eq!(
        after.len(),
        1,
        "the legacy row survives the OVERWRITE (no destructive migration)"
    );
    assert_eq!(text(&after[0], "role"), "member", "role is backfilled");
    assert_eq!(text(&after[0], "status"), "active", "status is backfilled");
    assert_eq!(
        text(&after[0], "legacy_note"),
        "kept",
        "an extra field survives the OVERWRITE"
    );
    let info = exec
        .execute("INFO FOR TABLE member_of;")
        .await
        .expect("table info");
    let info = info.first().map(|value| value.to_sql()).unwrap_or_default();
    assert!(
        info.contains("member_of_in"),
        "the legacy index survives the OVERWRITE"
    );
    assert!(
        exec.execute("RELATE symbol:one->member_of->community:one;")
            .await
            .is_err(),
        "the overwritten table rejects symbol/community endpoints"
    );

    let repo = ibis_db::ids::new_repo_id();
    exec.execute(&format!(
        "CREATE {repo} SET label = 'legacy', status = 'active', \
         created_at = time::now();"
    ))
    .await
    .expect("repo row");
    ensure_home_scope(exec.as_ref(), &repo)
        .await
        .expect("home scope");
    let home = home_scope_name(&repo).expect("home name");
    let home = find_scope_by_name(exec.as_ref(), &home)
        .await
        .expect("lookup")
        .expect("home row");
    assert_eq!(
        scope_ids_for_member(exec.as_ref(), &repo, true)
            .await
            .expect("scope ids"),
        vec![home.id.clone()],
        "the legacy row is unreachable from the repo scope query"
    );
    assert_eq!(
        authorities(exec.as_ref(), &home.id)
            .await
            .expect("authorities"),
        vec![repo.clone()],
        "the legacy community row is not an authority"
    );
    assert_eq!(
        members(exec.as_ref(), &home.id, true)
            .await
            .expect("members")
            .len(),
        1,
        "only the repo edge is a member of the home scope"
    );

    cleanup(&exec, &db_name).await;
}
