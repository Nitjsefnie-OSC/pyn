use std::sync::Arc;

use pyn_core::contract::Store;
use pyn_core::{AuditEvent, AuditQuery, AuditScope, AuditStore, NewAuditEvent, Result, UserId};
use pyn_postgres::PgMetadataStore;

async fn postgres() -> Store {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    )
}

pyn_core::contract_tests!(postgres(), #[ignore = "needs PYN_DATABASE_URL"]);

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_first_push_above_a_revision_floor() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = PgMetadataStore::connect_in_scratch_schema(&url)
        .await
        .unwrap();
    store.raise_revision_floor().await.unwrap();
    pyn_core::contract::a_first_push_above_a_revision_floor(Arc::new(store)).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_forks_audit_entry_names_only_a_public_source() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    );
    pyn_core::contract::a_forks_audit_entry_names_only_a_public_source(
        store.clone(),
        store.clone(),
        store,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn pull_activity_shares_the_audit_order() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    );
    pyn_core::contract::pull_activity_shares_the_audit_order(store.clone(), store).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_push_audits_in_its_own_transaction() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    );
    pyn_core::contract::a_push_audits_in_its_own_transaction(store.clone(), store).await;
}

/// Puts the policy state back as v0.4.7 keeps it and runs the migrations of an upgrade over it.
async fn upgrade_policy_state(pool: &sqlx::PgPool) {
    let migration = concat!(
        "DROP TABLE applied_policies; DROP TABLE removed_policies; ALTER TABLE commits DROP COLUMN policy_commit;",
        include_str!("../migrations/0086_commit_policy.sql"),
        include_str!("../migrations/0110_removed_policies.sql"),
        include_str!("../migrations/0111_removed_policy_revision.sql"),
        include_str!("../migrations/0115_applied_policies.sql"),
        include_str!("../migrations/0132_policy_commits.sql")
    );
    sqlx::raw_sql(migration).execute(pool).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_removed_policy_is_settled_once_at_upgrade() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    );
    let note = async || {
        upgrade_policy_state(store.pool()).await;
    };
    pyn_core::contract::a_removed_policy_is_settled_once_at_upgrade(
        store.clone(),
        store.clone(),
        store.clone(),
        note,
    )
    .await;
}

#[tokio::test]
#[ignore = "needs PYN_DATABASE_URL"]
async fn the_sweep_applies_a_pending_policy_change_once() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    );
    let note = async || {
        upgrade_policy_state(store.pool()).await;
    };
    let unmark = async |repo: &pyn_core::RepoId| {
        sqlx::query("DELETE FROM applied_policies WHERE repo = $1")
            .bind(repo.as_str())
            .execute(store.pool())
            .await
            .unwrap();
    };
    pyn_core::contract::the_sweep_applies_a_pending_policy_change_once(
        store.clone(),
        store.clone(),
        store.clone(),
        note,
        unmark,
    )
    .await;
}

/// A log that only wraps the store's, as the server's copy to its own log output does.
struct Copied {
    log: Arc<PgMetadataStore>,
    seen: std::sync::Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl AuditStore for Copied {
    fn inner(&self) -> Option<&dyn AuditStore> {
        Some(self.log.as_ref())
    }

    fn appended(&self, _: &AuditScope, events: &[NewAuditEvent]) {
        let mut seen = self.seen.lock().unwrap();
        seen.extend(events.iter().map(|e| e.action.to_string()));
    }

    async fn record(&self, scope: &AuditScope, event: NewAuditEvent) -> Result<()> {
        self.log.record(scope, event).await
    }

    async fn list(&self, scope: &AuditScope, query: &AuditQuery) -> Result<Vec<AuditEvent>> {
        self.log.list(scope, query).await
    }

    async fn list_across(
        &self,
        scopes: &[AuditScope],
        query: &AuditQuery,
    ) -> Result<Vec<(AuditScope, AuditEvent)>> {
        self.log.list_across(scopes, query).await
    }

    async fn actor_appears(&self, actor: &UserId) -> Result<bool> {
        self.log.actor_appears(actor).await
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn an_import_lands_with_its_audit_entries_or_not_at_all() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    for wrapped in [false, true] {
        let store = Arc::new(
            PgMetadataStore::connect_in_scratch_schema(&url)
                .await
                .unwrap(),
        );
        let copied = Arc::new(Copied {
            log: store.clone(),
            seen: Default::default(),
        });
        let audit: Arc<dyn AuditStore> = match wrapped {
            true => copied.clone(),
            false => store.clone(),
        };
        let alter = async |change: &'static str| {
            sqlx::query(change).execute(store.pool()).await.unwrap();
        };
        pyn_core::contract::an_import_lands_with_its_audit_entries_or_not_at_all(
            store.clone(),
            audit,
            alter("ALTER TABLE audit_events ADD CONSTRAINT refused CHECK (action <> 'policy_changed')"),
            alter("ALTER TABLE audit_events DROP CONSTRAINT refused"),
        )
        .await;
        let seen = copied.seen.lock().unwrap().clone();
        let wanted: &[&str] = match wrapped {
            true => &[
                "checkout",
                "checkin",
                "checkin",
                "force_unlock",
                "policy_changed",
            ],
            false => &[],
        };
        assert_eq!(seen, wanted);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_lock_change_lands_with_its_audit_entry_or_not_at_all() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    for wrapped in [false, true] {
        let store = Arc::new(
            PgMetadataStore::connect_in_scratch_schema(&url)
                .await
                .unwrap(),
        );
        let copied = Arc::new(Copied {
            log: store.clone(),
            seen: Default::default(),
        });
        let audit: Arc<dyn AuditStore> = match wrapped {
            true => copied.clone(),
            false => store.clone(),
        };
        let alter = async |change: &'static str| {
            sqlx::query(change).execute(store.pool()).await.unwrap();
        };
        pyn_core::contract::a_lock_change_lands_with_its_audit_entry_or_not_at_all(
            store.clone(),
            audit,
            async || {
                alter("ALTER TABLE audit_events ADD CONSTRAINT refused CHECK (action NOT IN ('checkout', 'release', 'force_unlock')) NOT VALID").await
            },
            async || alter("ALTER TABLE audit_events DROP CONSTRAINT IF EXISTS refused").await,
        )
        .await;
        let seen = copied.seen.lock().unwrap().clone();
        let wanted: &[&str] = match wrapped {
            true => &[
                "checkout",
                "checkout",
                "release",
                "checkout",
                "force_unlock",
            ],
            false => &[],
        };
        assert_eq!(seen, wanted);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_deletion_lands_with_its_audit_entry_or_not_at_all() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    for wrapped in [false, true] {
        let store = Arc::new(
            PgMetadataStore::connect_in_scratch_schema(&url)
                .await
                .unwrap(),
        );
        let copied = Arc::new(Copied {
            log: store.clone(),
            seen: Default::default(),
        });
        let audit: Arc<dyn AuditStore> = match wrapped {
            true => copied.clone(),
            false => store.clone(),
        };
        let alter = async |change: &'static str| {
            sqlx::query(change).execute(store.pool()).await.unwrap();
        };
        pyn_core::contract::a_deletion_lands_with_its_audit_entry_or_not_at_all(
            store.clone(),
            store.clone(),
            store.clone(),
            audit,
            async || {
                alter("ALTER TABLE audit_events ADD CONSTRAINT refused CHECK (action <> 'repo_deleted')").await
            },
            async || alter("ALTER TABLE audit_events DROP CONSTRAINT refused").await,
        )
        .await;
        let seen = copied.seen.lock().unwrap().clone();
        let wanted: &[&str] = match wrapped {
            true => &["repo_deleted"],
            false => &[],
        };
        assert_eq!(seen, wanted);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn writes_racing_a_delete_leave_no_row_of_the_repository() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    for _ in 0..8 {
        let store = Arc::new(
            PgMetadataStore::connect_in_scratch_schema(&url)
                .await
                .unwrap(),
        );
        pyn_core::contract::writes_racing_a_delete_leave_nothing_behind(store.clone()).await;
        for table in [
            "locks",
            "revisions",
            "path_keys",
            "repo_commits",
            "commits",
            "commit_pointers",
            "branches",
            "applied_policies",
            "repo_tags",
            "trees",
            "repo_objects",
            "failed_uploads",
            "pull_requests",
            "pull_events",
            "pull_reviews",
            "pull_thread_comments",
            "pull_threads",
            "pull_review_requests",
            "pull_review_rules",
        ] {
            let left: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT count(*) FROM {table} WHERE repo = 'game'"
            )))
            .fetch_one(store.pool())
            .await
            .unwrap();
            assert_eq!(left, 0, "{table} keeps rows of a deleted repository");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_branch_that_left_a_path_alone_meets_no_conflict_when_main_removed_it_as_exclusive() {
    pyn_core::contract::a_branch_that_left_a_path_alone_meets_no_conflict_when_main_removed_it_as_exclusive(
        postgres().await,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn an_upgraded_history_merges_with_no_line_rows() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    );
    let upgrade = async || {
        let migration = concat!(
            "DROP TABLE commit_lines;",
            include_str!("../migrations/0138_commit_lines.sql"),
            // As in every scratch store, whose harness repositories have no row.
            "ALTER TABLE commit_lines DROP CONSTRAINT commit_lines_repo_fk;"
        );
        sqlx::raw_sql(migration)
            .execute(store.pool())
            .await
            .unwrap();
    };
    pyn_core::contract::an_upgraded_history_merges_with_no_line_rows(store.clone(), upgrade).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn verify_reports_a_damaged_line_row() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    );
    let damage = async || {
        let done = sqlx::query("UPDATE commit_lines SET revision = 99")
            .execute(store.pool())
            .await
            .unwrap();
        assert!(done.rows_affected() > 0);
    };
    pyn_core::contract::verify_reports_a_damaged_line_row(store.clone(), damage).await;
}
