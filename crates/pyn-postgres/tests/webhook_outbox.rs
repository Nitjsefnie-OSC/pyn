use std::sync::Arc;

use chrono::{DateTime, Duration, TimeZone, Utc};
use pyn_core::contract::{Access, Store, Webhooks};
use pyn_core::{
    AccessStore, AccountId, AccountKind, DeliveryQuery, EventDraft, Limits, LimitsChange, Lock,
    MetadataStore, NewAccount, NewSubscription, PynError, RepoId, RepoRecord, RepoSettings,
    RepoUpdate, ServerSettings, SignupStage, UserId, Visibility, WebhookStore,
};
use pyn_postgres::PgMetadataStore;

async fn pg() -> Arc<PgMetadataStore> {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    )
}

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2030, 1, 1, 12, 0, 0).unwrap()
}

fn good() -> EventDraft {
    EventDraft {
        event_type: "test.event".into(),
        payload: r#"{"ok":true}"#.into(),
        at: t0(),
        repo_id: None,
        owner_id: None,
    }
}

fn bad() -> EventDraft {
    EventDraft {
        event_type: "test.event".into(),
        payload: "not json".into(),
        at: t0(),
        repo_id: None,
        owner_id: None,
    }
}

fn account(name: &str) -> NewAccount {
    NewAccount {
        id: AccountId::generate(AccountKind::User).unwrap(),
        user: UserId::new(name),
        email: None,
        password_hash: "hash".into(),
        signup: SignupStage::Complete,
        created_at: t0(),
    }
}

fn repo(id: &str, name: &str) -> RepoRecord {
    RepoRecord {
        id: RepoId::new(id),
        owner: UserId::new("alice"),
        name: name.into(),
        visibility: Visibility::Private,
        settings: RepoSettings::default(),
        storage_cap: None,
        object_format: Default::default(),
        initial_policy: None,
        import_policy: None,
        created_at: t0(),
        about: Default::default(),
        fork_of: None,
        restriction: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn changes_queue_their_events_in_order() {
    let store = pg().await;
    let (meta, access, hooks): (Store, Access, Webhooks) =
        (store.clone(), store.clone(), store.clone());
    pyn_core::contract::changes_queue_their_events_in_order(meta, access, hooks).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn disabling_an_account_disables_the_webhooks_it_created() {
    let store = pg().await;
    let (meta, access, hooks): (Store, Access, Webhooks) =
        (store.clone(), store.clone(), store.clone());
    pyn_core::contract::disabling_an_account_disables_the_webhooks_it_created(meta, access, hooks)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn repository_events_reach_only_their_repository_webhooks() {
    let store = pg().await;
    let (meta, access, hooks): (Store, Access, Webhooks) =
        (store.clone(), store.clone(), store.clone());
    pyn_core::contract::repository_events_reach_only_their_repository_webhooks(meta, access, hooks)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn organization_events_reach_only_their_organization() {
    let store = pg().await;
    let (meta, access, hooks): (Store, Access, Webhooks) =
        (store.clone(), store.clone(), store.clone());
    pyn_core::contract::organization_events_reach_only_their_organization(meta, access, hooks)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_webhook_created_meanwhile_counts_against_the_cap() {
    let store = pg().await;
    let (meta, access, hooks): (Store, Access, Webhooks) =
        (store.clone(), store.clone(), store.clone());
    pyn_core::contract::a_webhook_created_meanwhile_counts_against_the_cap(meta, access, hooks)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn revisions_policy_and_membership_reach_the_repository_webhooks() {
    let store = pg().await;
    let (meta, access, hooks): (Store, Access, Webhooks) =
        (store.clone(), store.clone(), store.clone());
    pyn_core::contract::revisions_policy_and_membership_reach_the_repository_webhooks(
        meta, access, hooks,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_membership_event_is_written_with_its_change_or_not_at_all() {
    let store = pg().await;
    let (meta, access, hooks): (Store, Access, Webhooks) =
        (store.clone(), store.clone(), store.clone());
    pyn_core::contract::a_membership_event_is_written_with_its_change_or_not_at_all(
        meta, access, hooks,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_failing_event_leaves_branch_and_pull_changes_unwritten() {
    let store = pg().await;
    let (meta, access, hooks): (Store, Access, Webhooks) =
        (store.clone(), store.clone(), store.clone());
    pyn_core::contract::a_failing_event_leaves_branch_and_pull_changes_unwritten(
        meta, access, hooks,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn lock_changes_queue_their_events() {
    let store = pg().await;
    let (meta, access, hooks): (Store, Access, Webhooks) =
        (store.clone(), store.clone(), store.clone());
    pyn_core::contract::lock_changes_queue_their_events(meta, access, hooks).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn lock_events_read_back_by_repository_and_cursor() {
    let store = pg().await;
    let (meta, access, hooks): (Store, Access, Webhooks) =
        (store.clone(), store.clone(), store.clone());
    pyn_core::contract::lock_events_read_back_by_repository_and_cursor(meta, access, hooks).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn refused_changes_queue_no_event() {
    let store = pg().await;
    let (meta, access, hooks): (Store, Access, Webhooks) =
        (store.clone(), store.clone(), store.clone());
    pyn_core::contract::refused_changes_queue_no_event(meta, access, hooks).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_failed_event_append_rolls_the_change_back() {
    let s = pg().await;
    let alice = UserId::new("alice");
    let sub = s
        .create_subscription(
            NewSubscription {
                scope: pyn_core::WebhookScope::Server,
                name: "all".into(),
                url: "https://example.test/hook".into(),
                event_types: vec![],
                enabled: true,
                created_by: alice.clone(),
            },
            t0(),
        )
        .await
        .unwrap();
    let failed = |r: Result<_, PynError>| assert!(r.is_err());

    failed(
        s.create_account_with_events(account("alice"), &[good(), bad()])
            .await
            .map(|_| ()),
    );
    assert!(s.account(&alice).await.unwrap().is_none());
    failed(
        s.create_user_with_events(&alice, &AccountId::new("uaa"), t0(), &[bad()])
            .await
            .map(|_| ()),
    );
    assert!(!s.user_exists(&alice).await.unwrap());
    failed(
        s.complete_setup_with_events(
            account("root"),
            ServerSettings {
                initialised_at: t0(),
                server_name: None,
                public_url: None,
                registration: None,
                access_mode: pyn_core::AccessMode::Private,
                two_factor: None,
            },
            &[bad()],
        )
        .await
        .map(|_| ()),
    );
    assert!(s.server_settings().await.unwrap().is_none());
    failed(
        s.create_org_with_events(
            &UserId::new("acme"),
            &AccountId::new("oaa"),
            &alice,
            t0(),
            None,
            &[bad()],
        )
        .await
        .map(|_| ()),
    );
    assert!(!s.user_exists(&UserId::new("acme")).await.unwrap());
    assert!(!s.user_exists(&alice).await.unwrap());

    assert!(s.create_user(&alice, t0()).await.unwrap());
    failed(
        s.set_disabled_with_events(&alice, Some((t0(), None)), &[bad()])
            .await
            .map(|_| ()),
    );
    assert!(
        s.account(&alice)
            .await
            .unwrap()
            .unwrap()
            .disabled_at
            .is_none()
    );
    failed(
        s.disable_account_with_events(&alice, t0(), None, &[bad()], None)
            .await
            .map(|_| ()),
    );
    assert!(
        s.account(&alice)
            .await
            .unwrap()
            .unwrap()
            .disabled_at
            .is_none()
    );
    failed(
        s.set_signup_with_events(&alice, SignupStage::PendingApproval, &[bad()])
            .await
            .map(|_| ()),
    );
    assert_eq!(
        s.account(&alice).await.unwrap().unwrap().signup,
        SignupStage::Complete
    );
    failed(
        s.update_owner_limits_with_events(
            &alice,
            LimitsChange {
                repositories: Some(Some(2)),
                ..Default::default()
            },
            &|_| Ok(bad()),
        )
        .await
        .map(|_| ()),
    );
    assert_eq!(s.owner_limits(&alice).await.unwrap(), Limits::default());

    failed(
        s.create_repo_capped_with_events(repo("r1", "game"), "main", None, &[bad()])
            .await
            .map(|_| ()),
    );
    assert!(s.find_repo(&alice, "game").await.unwrap().is_none());
    s.create_repo(repo("r1", "game")).await.unwrap();
    failed(
        s.update_repo_with_events(
            &RepoId::new("r1"),
            RepoUpdate {
                name: Some("game2".into()),
                ..Default::default()
            },
            &[bad()],
        )
        .await
        .map(|_| ()),
    );
    assert!(s.find_repo(&alice, "game").await.unwrap().is_some());
    failed(
        s.delete_repo_with_events(&RepoId::new("r1"), &[bad()], None)
            .await
            .map(|_| ()),
    );
    assert!(s.find_repo(&alice, "game").await.unwrap().is_some());

    let org = UserId::new("acme");
    assert!(s.create_org(&org, &alice, t0()).await.unwrap());
    failed(
        s.delete_org_with_events(&org, chrono::Utc::now(), &[bad()])
            .await
            .map(|_| ()),
    );
    assert!(s.user_exists(&org).await.unwrap());

    let queued = s
        .list_deliveries(
            sub.id,
            &DeliveryQuery {
                limit: 100,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(queued.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn watchers_are_queued_the_events_their_level_asks_for() {
    let store = pg().await;
    let (meta, access, hooks): (Store, Access, Webhooks) =
        (store.clone(), store.clone(), store.clone());
    pyn_core::contract::watchers_are_queued_the_events_their_level_asks_for(meta, access, hooks)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn revoked_access_stops_notifications() {
    let store = pg().await;
    let (meta, access, hooks): (Store, Access, Webhooks) =
        (store.clone(), store.clone(), store.clone());
    pyn_core::contract::revoked_access_stops_notifications(meta, access, hooks).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn one_failing_repository_leaves_the_lock_sweeps_to_the_others() {
    let store = pg().await;
    let (meta, access, hooks): (Store, Access, Webhooks) =
        (store.clone(), store.clone(), store.clone());
    let end_agent = async |repo: &RepoId, now: DateTime<Utc>| {
        sqlx::query(
            "INSERT INTO locks (repo, path, owner, acquired_at, expires_at, fold_key, agent_token, agent_name, agent_since)
             VALUES ($1, 'agent.bin', 'alice', $2, $3, 'agent.bin', 'ended', 'bot', $2)",
        )
        .bind(repo.as_str())
        .bind(now)
        .bind(now + Duration::hours(10))
        .execute(store.pool())
        .await
        .unwrap();
        1_usize
    };
    pyn_core::contract::one_failing_repository_leaves_the_lock_sweeps_to_the_others(
        meta, access, hooks, end_agent,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn lapsed_locks_of_an_unregistered_repository_go_without_an_event() {
    let store = pg().await;
    let (meta, access, hooks): (Store, Access, Webhooks) =
        (store.clone(), store.clone(), store.clone());
    // The scratch schema has no `locks_repo_fk`, which refuses such a row.
    let leave = async |repo: &RepoId, lock: Lock| {
        sqlx::query(
            "INSERT INTO locks (repo, path, owner, acquired_at, expires_at, fold_key)
             VALUES ($1, $2, $3, $4, $5, $2)",
        )
        .bind(repo.as_str())
        .bind(lock.path.as_str())
        .bind(lock.holder.account().as_str())
        .bind(lock.acquired_at)
        .bind(lock.expires_at)
        .execute(store.pool())
        .await
        .unwrap();
    };
    pyn_core::contract::lapsed_locks_of_an_unregistered_repository_go_without_an_event(
        meta, access, hooks, leave,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_busy_store_puts_a_deletion_off_without_a_trace() {
    let store = pg().await;
    let (meta, access, hooks): (Store, Access, Webhooks) =
        (store.clone(), store.clone(), store.clone());
    pyn_core::contract::a_busy_store_puts_a_deletion_off_without_a_trace(meta, access, hooks).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_fork_that_cannot_be_undone_keeps_its_objects() {
    let store = pg().await;
    let (meta, access, hooks): (Store, Access, Webhooks) =
        (store.clone(), store.clone(), store.clone());
    pyn_core::contract::a_fork_that_cannot_be_undone_keeps_its_objects(meta, access, hooks).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn an_expiring_lease_raises_one_event_across_servers() {
    let store = pg().await;
    let (meta, access, hooks): (Store, Access, Webhooks) =
        (store.clone(), store.clone(), store.clone());
    pyn_core::contract::an_expiring_lease_raises_one_event_across_servers(meta, access, hooks)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_key_rotation_changes_seeds_and_webhook_secrets_together() {
    let store = pg().await;
    let (access, hooks): (Access, Webhooks) = (store.clone(), store.clone());
    pyn_core::contract::a_key_rotation_changes_seeds_and_webhook_secrets_together(access, hooks)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn only_unencrypted_rows_are_encrypted_and_once() {
    let store = pg().await;
    let (access, hooks): (Access, Webhooks) = (store.clone(), store.clone());
    pyn_core::contract::only_unencrypted_rows_are_encrypted_and_once(access, hooks).await;
}
