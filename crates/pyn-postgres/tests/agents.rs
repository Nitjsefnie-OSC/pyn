use std::sync::Arc;

use chrono::{Duration, TimeZone, Utc};
use pyn_core::contract::{Access, Store, Webhooks};
use pyn_core::{
    AccessStore, AgentAccess, Claimant, MetadataStore, RepoId, RepoPath, TokenId, TokenRecord,
    UserId, fixtures,
};
use pyn_postgres::PgMetadataStore;

async fn postgres() -> (Store, Access, Webhooks) {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    );
    (store.clone(), store.clone(), store)
}

pyn_core::agent_contract_tests!(postgres(), #[ignore = "needs PYN_DATABASE_URL"]);

/// The checkout of the release before agent tokens, as that release sends it.
const EARLIER_UPSERT: &str = "
    INSERT INTO locks AS l (repo, path, owner, acquired_at, expires_at, fold_key)
    VALUES ($1, $2, $3, $4, $5, $2)
    ON CONFLICT (repo, path) DO UPDATE SET
        fold_key = EXCLUDED.fold_key,
        acquired_at = CASE WHEN l.owner = EXCLUDED.owner AND l.expires_at > $4
                           THEN l.acquired_at ELSE EXCLUDED.acquired_at END,
        expiry_warned_for = CASE WHEN l.owner = EXCLUDED.owner AND l.expires_at > $4
                                 THEN l.expiry_warned_for END,
        owner = EXCLUDED.owner,
        expires_at = EXCLUDED.expires_at
    WHERE l.owner = EXCLUDED.owner OR l.expires_at <= $4
    RETURNING owner";

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn the_release_before_agent_tokens_may_run_beside_this_one() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = PgMetadataStore::connect_in_scratch_schema(&url)
        .await
        .unwrap();
    let t0 = Utc.with_ymd_and_hms(2030, 1, 1, 12, 0, 0).unwrap();
    let (alice, bob) = (UserId::new("alice"), UserId::new("bob"));
    for user in [&alice, &bob] {
        store.ensure_user(user, t0).await.unwrap();
    }
    let repo = RepoId::new("game");
    let token = TokenRecord {
        agent: Some(AgentAccess::Granted),
        expires_at: Some(t0 + Duration::days(1)),
        ..fixtures::token_record("aaaaaaaaaaaa", "alice", &[], vec![repo.clone()], t0)
    };
    store.create_token(token.clone()).await.unwrap();

    // It reads the row and finds a digest that is nobody's; its own inserts still work.
    let (hash, grants): (String, Vec<String>) = sqlx::query_as(
        "SELECT secret_hash, grants FROM tokens WHERE id = $1 AND hash_scheme = 'sha256'",
    )
    .bind(&token.id.0)
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert!(hash.len() < token.secret_hash.len() && !grants.is_empty());
    sqlx::query(
        "INSERT INTO tokens (id, user_id, name, secret_hash, owner, repo_access, grants, repos, created_at)
         VALUES ('bbbbbbbbbbbb', 'alice', 'ci', 'x', 'alice', 'all', '{}', '{}', now())",
    )
    .execute(store.pool())
    .await
    .unwrap();
    let ordinary = store.get_token(&TokenId("bbbbbbbbbbbb".into())).await;
    assert_eq!(ordinary.unwrap().unwrap().agent, None);

    let person = Claimant::from(&alice);
    let agent = Claimant::new(&alice, token.agent_view(), false);
    let path = RepoPath::new("Content/a.umap").unwrap();
    let take = |at| {
        store.acquire_lock_with_events(
            &repo,
            &path,
            &agent,
            at,
            at + Duration::hours(1),
            5,
            None,
            None,
            false,
            None,
            None,
        )
    };
    let earlier = |user: &UserId, at: chrono::DateTime<Utc>| {
        sqlx::query_scalar::<_, String>(EARLIER_UPSERT)
            .bind(repo.as_str())
            .bind(path.as_str())
            .bind(user.as_str().to_string())
            .bind(at)
            .bind(at + Duration::hours(1))
            .fetch_optional(store.pool())
    };
    take(t0).await.unwrap();
    let later = t0 + Duration::minutes(5);
    assert_eq!(earlier(&bob, later).await.unwrap(), None, "never free");
    earlier(&alice, later).await.unwrap().unwrap();
    let kept = store.get_lock(&repo, &path, later).await.unwrap().unwrap();
    assert!(agent.holds(&kept) && !person.holds(&kept));

    // A lapsed row it takes over belongs to whoever took it, not to the agent that had it.
    let mut at = later + Duration::hours(2);
    for (user, who) in [(&bob, Claimant::from(&bob)), (&alice, person)] {
        earlier(user, at).await.unwrap().unwrap();
        let lock = store.get_lock(&repo, &path, at).await.unwrap().unwrap();
        assert!(who.holds(&lock), "{lock:?}");
        at += Duration::hours(2);
        take(at).await.unwrap();
        at += Duration::hours(2);
    }

    // It ends a token without releasing anything: the sweep does.
    take(at).await.unwrap();
    sqlx::query("UPDATE tokens SET revoked_at = now() WHERE id = $1")
        .bind(&token.id.0)
        .execute(store.pool())
        .await
        .unwrap();
    assert!(store.get_lock(&repo, &path, at).await.unwrap().is_some());
    let swept = store.release_orphaned_agent_locks(at, None).await.unwrap();
    assert_eq!(swept, 1);
    assert!(store.get_lock(&repo, &path, at).await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn revoking_an_agent_token_lands_with_its_audit_entries_or_not_at_all() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    );
    let alter = async |change: &'static str| {
        sqlx::query(change).execute(store.pool()).await.unwrap();
    };
    pyn_core::contract::revoking_an_agent_token_lands_with_its_audit_entries_or_not_at_all(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        async || {
            alter("ALTER TABLE audit_events ADD CONSTRAINT refused CHECK (action <> 'release') NOT VALID").await
        },
        async || alter("ALTER TABLE audit_events DROP CONSTRAINT IF EXISTS refused").await,
    )
    .await;
}
