//! Account, organization, repository and limit changes queue their webhook events with the change.

use std::sync::Arc;

use chrono::{DateTime, Duration, TimeZone, Utc};

use super::{Access, Audit, Fault, HookedMeta, Store, Webhooks, path};
use crate::clock::Clock;
use crate::is_repository_event;
use crate::memory::{MemoryAuditStore, MemoryObjectStore};
use crate::{
    AccessConfig, AccessService, Area, AuditAction, AuditQuery, AuditScope, Credential,
    DeliveryQuery, EventDraft, Holder, Identity, LimitsChange, Lock, ManualClock, MaybeKnown,
    MemoryLimitEvents, NewSubscription, ObjectBackend, Principal, PynError, Registration,
    RegistrationMode, RepoId, RepoUpdate, Repositories, Role, Rules, Space, TotpAlgorithm, UserId,
    WatchLevel, WebhookSettings,
};

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2030, 1, 1, 12, 0, 0).unwrap()
}

fn who(name: &str) -> Identity {
    Identity {
        user: UserId::new(name),
        credential: Credential::Session,
    }
}

struct World {
    clock: Arc<ManualClock>,
    access: Arc<AccessService>,
    repos: Repositories,
    hooks: Webhooks,
    audit: Audit,
    objects: Arc<MemoryObjectStore>,
}

fn ids() -> crate::correlation::Correlation {
    crate::correlation::Correlation {
        request_id: None,
        operation_id: "op".into(),
        outbound: false,
    }
}

async fn world(meta: Store, access_store: Access, hooks: Webhooks) -> World {
    world_with(meta, access_store, hooks, Rules::empty()).await
}

async fn world_with(meta: Store, access_store: Access, hooks: Webhooks, rules: Rules) -> World {
    world_logged(
        meta,
        access_store,
        hooks,
        rules,
        Arc::new(MemoryAuditStore::new()),
    )
    .await
}

async fn world_logged(
    meta: Store,
    access_store: Access,
    hooks: Webhooks,
    rules: Rules,
    audit: Audit,
) -> World {
    let clock = Arc::new(ManualClock::new(t0()));
    let access = Arc::new(
        AccessService::new(
            access_store,
            clock.clone(),
            Arc::new(MemoryLimitEvents::new()),
        )
        .with_config(AccessConfig {
            registration: RegistrationMode::Open,
            require_email_verification: false,
            require_approval: true,
            ..AccessConfig::default()
        })
        .with_registry(meta.clone())
        .with_audit(audit.clone())
        .with_webhooks(hooks.clone(), WebhookSettings::default()),
    );
    let objects = Arc::new(MemoryObjectStore::new());
    let repos = Repositories::new(
        meta,
        objects.clone(),
        audit.clone(),
        access.clone(),
        clock.clone(),
        rules,
    );
    hooks
        .create_subscription(
            NewSubscription {
                scope: crate::WebhookScope::Server,
                name: "all".into(),
                url: "https://example.test/hook".into(),
                event_types: vec![],
                enabled: true,
                created_by: UserId::new("root"),
            },
            t0(),
        )
        .await
        .unwrap();
    World {
        clock,
        access,
        repos,
        hooks,
        audit,
        objects,
    }
}

/// The actions of the repository's audit log, newest first.
async fn logged(w: &World, repo: &RepoId) -> Vec<AuditAction> {
    let query = AuditQuery {
        limit: 100,
        ..Default::default()
    };
    let log = w.audit.list(&AuditScope::Repo(repo.clone()), &query).await;
    log.unwrap()
        .iter()
        .map(|e| e.action.known().unwrap())
        .collect()
}

async fn queued(hooks: &Webhooks) -> Vec<String> {
    let due = hooks
        .claim_due(1000, Duration::minutes(1), t0() + Duration::hours(1))
        .await
        .unwrap();
    let mut events: Vec<_> = due.into_iter().map(|d| d.event).collect();
    events.sort_by_key(|e| e.id);
    events.into_iter().map(|e| e.event_type).collect()
}

pub async fn a_key_rotation_changes_seeds_and_webhook_secrets_together(
    access_store: Access,
    hooks: Webhooks,
) {
    use crate::webhook_secret::rotate_keys;
    use crate::{FactorKind, FactorRecord, NewAccount, SecretKey};

    let key = |byte: &str| SecretKey::from_hex(&byte.repeat(32)).unwrap();
    let (old, new, lost) = (key("01"), key("02"), key("03"));
    let alice = UserId::new("alice");
    let account = NewAccount {
        id: crate::AccountId::new("ualice"),
        user: alice.clone(),
        email: None,
        password_hash: "h".into(),
        signup: crate::SignupStage::Complete,
        created_at: t0(),
    };
    assert!(access_store.create_account(account).await.unwrap());
    access_store
        .create_factor(FactorRecord {
            id: "f1".into(),
            user: alice.clone(),
            kind: FactorKind::Totp,
            label: "app".into(),
            secret: b"seed".to_vec(),
            encrypted: false,
            key_id: None,
            seal_scheme: None,
            algorithm: TotpAlgorithm::CURRENT,
            created_at: t0(),
            confirmed_at: None,
            last_step: None,
        })
        .await
        .unwrap();
    let hook = hooks
        .create_subscription(
            NewSubscription {
                scope: crate::WebhookScope::Server,
                name: "rotation".into(),
                url: "https://example.test/hook".into(),
                event_types: vec![],
                enabled: true,
                created_by: alice.clone(),
            },
            t0(),
        )
        .await
        .unwrap();
    let unreadable = hooks
        .add_secret(hook.id, lost.seal("whsec_a").unwrap(), t0())
        .await
        .unwrap();

    // An active secret nobody can read stops the whole rotation, seeds included.
    assert!(
        rotate_keys(access_store.as_ref(), None, &new)
            .await
            .is_err()
    );
    let factor = &access_store.factors_of(&alice).await.unwrap()[0];
    assert!(!factor.encrypted, "the seed was left as it was");

    hooks
        .add_secret(hook.id, old.seal("whsec_b").unwrap(), t0())
        .await
        .unwrap();
    hooks
        .retire_secret(hook.id, unreadable.expect("room for a secret").id, t0())
        .await
        .unwrap();
    let done = rotate_keys(access_store.as_ref(), Some(&old), &new)
        .await
        .unwrap();
    assert_eq!(
        (done.seeds, done.secrets, done.unreadable_retired),
        (1, 1, 1)
    );
    let factor = &access_store.factors_of(&alice).await.unwrap()[0];
    assert_eq!(factor.key_id.as_deref(), Some(new.key_id()));
    let active = hooks.list_active_secrets(hook.id).await.unwrap();
    assert_eq!(active[0].key_id.as_deref(), Some(new.key_id()));
}

pub async fn only_unencrypted_rows_are_encrypted_and_once(access_store: Access, hooks: Webhooks) {
    use crate::two_factor::reveal_seed;
    use crate::webhook_secret::{
        count_plaintext_secrets, encrypt_plaintext_secrets, reveal_secret,
    };
    use crate::{FactorKind, FactorRecord, NewSecret, PlaintextSecrets, SecretKey};

    let key = |byte: &str| SecretKey::from_hex(&byte.repeat(32)).unwrap();
    let (ours, other) = (key("01"), key("02"));
    let alice = UserId::new("alice");
    access_store.ensure_user(&alice, t0()).await.unwrap();
    access_store
        .create_factor(FactorRecord {
            id: "f1".into(),
            user: alice.clone(),
            kind: FactorKind::Totp,
            label: "app".into(),
            secret: b"seed".to_vec(),
            encrypted: false,
            key_id: None,
            seal_scheme: None,
            algorithm: TotpAlgorithm::CURRENT,
            created_at: t0(),
            confirmed_at: None,
            last_step: None,
        })
        .await
        .unwrap();
    let new_hook = |name: &str| NewSubscription {
        scope: crate::WebhookScope::Server,
        name: name.into(),
        url: "https://example.test/hook".into(),
        event_types: vec![],
        enabled: true,
        created_by: alice.clone(),
    };
    let mixed = hooks
        .create_subscription(new_hook("mixed"), t0())
        .await
        .unwrap();
    let retired = hooks
        .add_secret(mixed.id, NewSecret::plaintext(b"whsec_old".to_vec()), t0())
        .await
        .unwrap()
        .unwrap();
    hooks
        .retire_secret(mixed.id, retired.id, t0())
        .await
        .unwrap();
    hooks
        .add_secret(
            mixed.id,
            NewSecret::plaintext(b"whsec_plain".to_vec()),
            t0(),
        )
        .await
        .unwrap();
    let foreign = other.seal("whsec_other").unwrap();
    hooks.add_secret(mixed.id, foreign, t0()).await.unwrap();

    let count = |seeds, secrets| PlaintextSecrets { seeds, secrets };
    let before = count_plaintext_secrets(access_store.as_ref())
        .await
        .unwrap();
    assert_eq!(before, count(1, 2));

    // Two copies starting at once encrypt each row exactly once.
    let (a, b) = tokio::join!(
        encrypt_plaintext_secrets(access_store.as_ref(), &ours),
        encrypt_plaintext_secrets(access_store.as_ref(), &ours),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!((a.seeds + b.seeds, a.secrets + b.secrets), (1, 2));
    let after = count_plaintext_secrets(access_store.as_ref())
        .await
        .unwrap();
    assert_eq!(after, count(0, 0));

    let seed = &access_store.factors_of(&alice).await.unwrap()[0];
    assert!(seed.encrypted);
    assert_eq!(reveal_seed(Some(&ours), seed).unwrap(), b"seed");
    let active = hooks.list_active_secrets(mixed.id).await.unwrap();
    assert_eq!(
        reveal_secret(Some(&ours), &active[0]).unwrap(),
        b"whsec_plain"
    );
    assert_eq!(
        reveal_secret(Some(&other), &active[1]).unwrap(),
        b"whsec_other",
        "a row under another key is left as it was"
    );
}

pub async fn disabling_an_account_disables_the_webhooks_it_created(
    meta: Store,
    access_store: Access,
    hooks: Webhooks,
) {
    let w = world(meta, access_store.clone(), hooks).await;
    let names = ["amy", "ben", "cat", "dan"];
    let mut ids = Vec::new();
    for name in names {
        let user = UserId::new(name);
        access_store.ensure_user(&user, t0()).await.unwrap();
        let hook = NewSubscription {
            scope: crate::WebhookScope::Server,
            name: name.into(),
            url: "https://example.test/hook".into(),
            event_types: vec![],
            enabled: true,
            created_by: user,
        };
        ids.push(w.hooks.create_subscription(hook, t0()).await.unwrap().id);
    }
    let enabled = async |id: i64| w.hooks.get_subscription(id).await.unwrap().unwrap().enabled;
    let at = t0() + Duration::minutes(1);

    access_store
        .set_disabled(&UserId::new("amy"), Some((at, None)))
        .await
        .unwrap();
    access_store
        .disable_account(&UserId::new("ben"), at, None)
        .await
        .unwrap();
    let deletion = crate::AccountDeletion {
        user: UserId::new("cat"),
        requested_by: UserId::new("cat"),
        by_owner: true,
        reason: None,
        scheduled_at: at,
        purge_at: at + Duration::days(30),
    };
    access_store
        .schedule_account_deletion_with_events(deletion, true, &[], None)
        .await
        .unwrap();
    for (id, name) in ids.iter().zip(names) {
        assert_eq!(enabled(*id).await, name == "dan", "{name}");
    }

    // Enabling the account again leaves its webhooks off.
    access_store
        .set_disabled(&UserId::new("amy"), None)
        .await
        .unwrap();
    assert!(!enabled(ids[0]).await);

    // A webhook follows its creator through a rename.
    let (dan, dana) = (UserId::new("dan"), UserId::new("dana"));
    access_store
        .rename_account(&dan, &dana, at, &[])
        .await
        .unwrap();
    access_store
        .set_disabled(&dana, Some((at, None)))
        .await
        .unwrap();
    assert!(!enabled(ids[3]).await);
}

pub async fn lock_changes_queue_their_events(meta: Store, access_store: Access, hooks: Webhooks) {
    let w = world(meta, access_store.clone(), hooks).await;
    let (alice, bob) = (who("alice"), who("bob"));
    for user in ["alice", "bob"] {
        access_store
            .ensure_user(&UserId::new(user), t0())
            .await
            .unwrap();
    }
    w.repos
        .create(&alice, &alice.user, "game", None, None)
        .await
        .unwrap();
    let svc = w.repos.open("alice", "game").await.unwrap().service;
    let path = crate::RepoPath::try_from("Content/a.umap".to_string()).unwrap();
    let repo_id = w.repos.open("alice", "game").await.unwrap().record.id;
    w.hooks
        .create_subscription(
            NewSubscription {
                scope: crate::WebhookScope::Repository(repo_id),
                name: "repo".into(),
                url: "https://example.test/hook".into(),
                event_types: vec![],
                enabled: true,
                created_by: alice.user.clone(),
            },
            t0(),
        )
        .await
        .unwrap();

    svc.checkout(&path, &alice.user, None).await.unwrap();
    svc.checkout(&path, &alice.user, None).await.unwrap();
    assert!(svc.checkout(&path, &bob.user, None).await.is_err());
    svc.release(&path, &alice.user).await.unwrap();
    assert!(svc.release(&path, &alice.user).await.is_err());
    svc.checkout(&path, &alice.user, None).await.unwrap();
    svc.force_unlock(&path, &bob.user, "stuck").await.unwrap();
    svc.checkout(&path, &alice.user, None).await.unwrap();
    let record = w.repos.open("alice", "game").await.unwrap().record;
    let principal = w.access.principal(&record.id, &alice.user).await.unwrap();
    let content = svc.upload_blob(b"v1".to_vec()).await.unwrap();
    let rev = svc
        .checkin(&principal, &path, content, None, "v1".into())
        .await
        .unwrap();
    svc.checkout(&path, &alice.user, Some(rev.id))
        .await
        .unwrap();
    w.clock.advance(Duration::days(30));
    svc.checkout(&path, &bob.user, Some(rev.id)).await.unwrap();

    let due = w
        .hooks
        .claim_due(1000, Duration::minutes(1), t0() + Duration::days(31))
        .await
        .unwrap();
    let mut events: Vec<_> = due.into_iter().map(|d| d.event).collect();
    events.sort_by_key(|e| e.id);
    let locks: Vec<String> = events
        .into_iter()
        .map(|e| e.event_type)
        .filter(|t| t.starts_with("lock."))
        .collect();
    assert_eq!(
        locks,
        [
            "lock.acquired",
            "lock.released",
            "lock.acquired",
            "lock.forced",
            "lock.acquired",
            "lock.released",
            "lock.acquired",
            "lock.expired",
            "lock.acquired",
        ]
    );
}

/// Repository events reach the webhooks of their repository only, server events the server's, and a repository's
/// webhooks go with it and survive their creator.
pub async fn repository_events_reach_only_their_repository_webhooks(
    meta: Store,
    access_store: Access,
    hooks: Webhooks,
) {
    let w = world(meta, access_store.clone(), hooks.clone()).await;
    let alice = who("alice");
    access_store.ensure_user(&alice.user, t0()).await.unwrap();
    for name in ["game", "other"] {
        w.repos
            .create(&alice, &alice.user, name, None, None)
            .await
            .unwrap();
    }
    let game = w.repos.open("alice", "game").await.unwrap();
    let other = w.repos.open("alice", "other").await.unwrap();
    let subscribe = async |scope: crate::WebhookScope, name: &str| {
        hooks
            .create_subscription(
                NewSubscription {
                    scope,
                    name: name.into(),
                    url: "https://example.test/hook".into(),
                    event_types: vec![],
                    enabled: true,
                    created_by: alice.user.clone(),
                },
                t0(),
            )
            .await
            .unwrap()
    };
    let on_game = subscribe(
        crate::WebhookScope::Repository(game.record.id.clone()),
        "game",
    )
    .await;
    let on_other = subscribe(
        crate::WebhookScope::Repository(other.record.id.clone()),
        "other",
    )
    .await;
    let path = crate::RepoPath::try_from("a.bin".to_string()).unwrap();
    game.service
        .checkout(&path, &alice.user, None)
        .await
        .unwrap();

    let types_of = async |id: i64| {
        let mut due = hooks
            .claim_due(1000, Duration::minutes(1), t0() + Duration::hours(1))
            .await
            .unwrap();
        due.retain(|d| d.subscription.id == id);
        due.into_iter()
            .map(|d| d.event.event_type)
            .collect::<Vec<_>>()
    };
    assert_eq!(types_of(on_game.id).await, ["lock.acquired"]);
    assert!(types_of(on_other.id).await.is_empty());
    let server = hooks
        .list_subscriptions(&crate::WebhookScope::Server)
        .await
        .unwrap();
    assert_eq!(server.len(), 1, "the world's own server subscription");
    let queued = hooks
        .claim_due(1000, Duration::minutes(1), t0() + Duration::hours(2))
        .await
        .unwrap();
    assert!(
        queued
            .iter()
            .all(|d| d.subscription.scope != crate::WebhookScope::Server
                || !d.event.event_type.starts_with("lock.")),
        "a server subscription receives no lock event"
    );

    let scope = crate::WebhookScope::Repository(game.record.id.clone());
    assert_eq!(hooks.count_subscriptions(&scope).await.unwrap(), 1);
    assert_eq!(
        hooks
            .count_subscriptions_in(&[game.record.id.clone(), other.record.id.clone()])
            .await
            .unwrap(),
        2
    );
    let (direct, delivery) = hooks
        .append_direct_event(on_game.id, "ping", "{}", t0())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(delivery.subscription_id, on_game.id);
    assert_eq!(delivery.event_id, direct.id);
    assert!(
        hooks
            .append_direct_event(i64::MAX, "ping", "{}", t0())
            .await
            .unwrap()
            .is_none()
    );

    // The creator going away leaves a repository webhook on; deleting the repository removes it.
    access_store
        .set_disabled(&alice.user, Some((t0(), None)))
        .await
        .unwrap();
    assert!(
        hooks
            .get_subscription(on_game.id)
            .await
            .unwrap()
            .unwrap()
            .enabled
    );
    access_store.set_disabled(&alice.user, None).await.unwrap();
    w.repos.delete(&alice, &game.record).await.unwrap();
    assert!(hooks.get_subscription(on_game.id).await.unwrap().is_none());
    assert!(hooks.get_subscription(on_other.id).await.unwrap().is_some());
}

/// An organization's webhooks hear the events about that organization and its repositories only, survive their
/// creator, and go with the organization.
pub async fn organization_events_reach_only_their_organization(
    meta: Store,
    access_store: Access,
    hooks: Webhooks,
) {
    let w = world(meta, access_store.clone(), hooks.clone()).await;
    let (root, alice, bob) = (who("root"), who("alice"), who("bob"));
    for user in ["root", "alice", "bob"] {
        access_store
            .ensure_user(&UserId::new(user), t0())
            .await
            .unwrap();
    }
    access_store.set_admin(&root.user, true).await.unwrap();
    let acme = w.access.create_org(&alice, "acme").await.unwrap();
    let globex = w.access.create_org(&bob, "globex").await.unwrap();
    let subscribe = async |scope: crate::WebhookScope| {
        hooks
            .create_subscription(
                NewSubscription {
                    scope,
                    name: "org".into(),
                    url: "https://example.test/hook".into(),
                    event_types: vec![],
                    enabled: true,
                    created_by: alice.user.clone(),
                },
                t0(),
            )
            .await
            .unwrap()
    };
    let acme_scope = crate::WebhookScope::Organization(acme.id.clone());
    let on_acme = subscribe(acme_scope.clone()).await;
    let on_globex = subscribe(crate::WebhookScope::Organization(globex.id.clone())).await;
    assert_eq!(
        hooks.list_subscriptions(&acme_scope).await.unwrap(),
        std::slice::from_ref(&on_acme)
    );
    assert_eq!(hooks.count_subscriptions(&acme_scope).await.unwrap(), 1);
    assert_eq!(
        hooks
            .count_subscriptions(&crate::WebhookScope::Server)
            .await
            .unwrap(),
        1,
        "the world's own server subscription"
    );

    for (who, owner, name) in [
        (&alice, &acme.user, "game"),
        (&bob, &globex.user, "tool"),
        (&alice, &alice.user, "own"),
    ] {
        w.repos.create(who, owner, name, None, None).await.unwrap();
    }
    let game = w.repos.open("acme", "game").await.unwrap();
    let path = crate::RepoPath::try_from("a.bin".to_string()).unwrap();
    game.service
        .checkout(&path, &alice.user, None)
        .await
        .unwrap();
    for owner in [&acme.user, &alice.user] {
        let change = LimitsChange {
            repositories: Some(Some(30)),
            ..Default::default()
        };
        w.access
            .set_owner_limits(&root, owner, change)
            .await
            .unwrap();
    }
    w.access
        .freeze_owner(&root, &acme.user, "review")
        .await
        .unwrap();
    w.access.unfreeze_owner(&root, &acme.user).await.unwrap();
    hooks
        .append_limit_reached(&acme.user, &acme.id, "members", "{}", t0())
        .await
        .unwrap()
        .unwrap();
    w.repos
        .update(
            &alice,
            &game.record,
            RepoUpdate {
                name: Some("game2".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let game = w.repos.open("acme", "game2").await.unwrap().record;
    w.repos.delete(&alice, &game).await.unwrap();

    let due = hooks
        .claim_due(1000, Duration::minutes(1), t0() + Duration::hours(1))
        .await
        .unwrap();
    let types_of = |id: i64| {
        let mut events: Vec<_> = due.iter().filter(|d| d.subscription.id == id).collect();
        events.sort_by_key(|d| d.event.id);
        events
            .into_iter()
            .map(|d| d.event.event_type.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        types_of(on_acme.id),
        [
            "repository.created",
            "owner.limits_changed",
            "owner.frozen",
            "owner.unfrozen",
            "owner.limit_reached",
            "repository.renamed",
            "repository.deleted",
        ]
    );
    assert_eq!(types_of(on_globex.id), ["repository.created"]);

    let (direct, delivery) = hooks
        .append_direct_event(on_acme.id, "ping", "{}", t0())
        .await
        .unwrap()
        .expect("an organization webhook takes a ping");
    assert_eq!(delivery.event_id, direct.id);
    assert!(hooks.get_delivery(&delivery.id).await.unwrap().is_some());

    access_store
        .set_disabled(&alice.user, Some((t0(), None)))
        .await
        .unwrap();
    access_store
        .disable_account(&alice.user, t0(), None)
        .await
        .unwrap();
    assert!(
        hooks
            .get_subscription(on_acme.id)
            .await
            .unwrap()
            .unwrap()
            .enabled,
        "its creator being disabled leaves it on"
    );

    let tool = w.repos.open("globex", "tool").await.unwrap().record;
    w.repos.delete(&bob, &tool).await.unwrap();
    w.access.delete_org(&bob, &globex.user).await.unwrap();
    assert!(
        hooks
            .get_subscription(on_globex.id)
            .await
            .unwrap()
            .is_none()
    );
    let again = w.access.create_org(&bob, "globex").await.unwrap();
    assert_ne!(again.id, globex.id);
    assert!(
        hooks
            .list_subscriptions(&crate::WebhookScope::Organization(again.id))
            .await
            .unwrap()
            .is_empty(),
        "a new organization of the same name starts with none"
    );
    assert!(hooks.get_subscription(on_acme.id).await.unwrap().is_some());
}

/// Branch moves, policy changes and membership changes reach the repository's webhooks, watchers hear the moves but
/// never the membership, and a server subscription hears none of them.
pub async fn revisions_policy_and_membership_reach_the_repository_webhooks(
    meta: Store,
    access_store: Access,
    hooks: Webhooks,
) {
    use super::push::{Files, build, objects, set};
    use crate::merge::{FastForward, MergeRequest};
    let rules =
        Rules::from_toml("[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n")
            .unwrap();
    let w = world_with(meta, access_store.clone(), hooks.clone(), rules).await;
    let (alice, bob, dave) = (who("alice"), who("bob"), who("dave"));
    for user in ["alice", "bob", "dave"] {
        access_store
            .ensure_user(&UserId::new(user), t0())
            .await
            .unwrap();
    }
    let mut ids = Vec::new();
    for name in ["game", "pushed"] {
        let record = w
            .repos
            .create(&alice, &alice.user, name, None, None)
            .await
            .unwrap();
        let sub = hooks
            .create_subscription(
                NewSubscription {
                    scope: crate::WebhookScope::Repository(record.id.clone()),
                    name: name.into(),
                    url: "https://example.test/hook".into(),
                    event_types: vec![],
                    enabled: true,
                    created_by: alice.user.clone(),
                },
                t0(),
            )
            .await
            .unwrap();
        ids.push((record, sub.id));
    }
    let (game, game_hook) = ids[0].clone();
    let (pushed, pushed_hook) = ids[1].clone();
    for (u, level) in [(&bob, WatchLevel::Locks), (&dave, WatchLevel::All)] {
        access_store
            .set_role(&game.id, &u.user, Role::Writer)
            .await
            .unwrap();
        access_store
            .set_watch(&game.id, &u.user, level, t0())
            .await
            .unwrap();
    }

    let svc = w.repos.open("alice", "game").await.unwrap().service;
    let admin = w.access.principal(&game.id, &alice.user).await.unwrap();
    let put = async |branch: &str, p: &str, text: &str| {
        let content = svc.upload_blob(text.as_bytes().to_vec()).await.unwrap();
        svc.checkin_on(
            branch,
            &admin,
            &crate::RepoPath::try_from(p.to_string()).unwrap(),
            content,
            crate::FileMode::Regular,
            None,
            "x".into(),
        )
        .await
        .unwrap()
    };
    put("main", "Source/a.txt", "one").await;
    let policy = svc
        .upload_blob(
            b"[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n".to_vec(),
        )
        .await
        .unwrap();
    svc.checkin(
        &admin,
        &crate::RepoPath::try_from(".pyn/pyn.toml".to_string()).unwrap(),
        policy,
        None,
        "policy".into(),
    )
    .await
    .unwrap();

    let exclusive = crate::RepoPath::try_from("Content/x.umap".to_string()).unwrap();
    svc.checkout(&exclusive, &alice.user, None).await.unwrap();
    let v1 = svc.upload_blob(b"v1".to_vec()).await.unwrap();
    let r1 = svc
        .checkin(&admin, &exclusive, v1, None, "v1".into())
        .await
        .unwrap();
    svc.checkout(&exclusive, &alice.user, Some(r1.id))
        .await
        .unwrap();
    let v2 = svc.upload_blob(b"v2".to_vec()).await.unwrap();
    let r2 = svc
        .checkin(&admin, &exclusive, v2, Some(r1.id), "v2".into())
        .await
        .unwrap();
    svc.checkout(&exclusive, &alice.user, Some(r2.id))
        .await
        .unwrap();
    svc.restore(
        &admin,
        &exclusive,
        r1.id,
        r2.id,
        &format!("Content/x.umap@r{}", r2.id),
        None,
    )
    .await
    .unwrap();

    svc.create_branch(&admin, "feature", Some("main"))
        .await
        .unwrap();
    put("feature", "Source/b.txt", "b").await;
    let merge = |source: &str| MergeRequest {
        source: source.into(),
        target: Some("main".into()),
        fast_forward: FastForward::Allow,
        message: None,
        expect_target: None,
        resolutions: Vec::new(),
    };
    svc.merge(&admin, merge("feature")).await.unwrap();
    svc.create_branch(&admin, "side", Some("main"))
        .await
        .unwrap();
    put("side", "Source/c.txt", "c").await;
    put("main", "Source/d.txt", "d").await;
    svc.merge(&admin, merge("side")).await.unwrap();

    w.access
        .set_user_role(&admin, &game.id, &UserId::new("bob"), Role::Reader)
        .await
        .unwrap();
    w.access
        .set_user_role(&admin, &game.id, &UserId::new("bob"), Role::Writer)
        .await
        .unwrap();

    svc.rename_branch(&admin, "feature", "feat2").await.unwrap();
    svc.delete_branch(&admin, "side", false).await.unwrap();
    svc.create_branch(&admin, "topic", Some("main"))
        .await
        .unwrap();
    put("topic", "Source/t.txt", "t").await;
    let pull = svc
        .open_pull(
            &admin,
            crate::service::OpenPull {
                title: "Topic".into(),
                body: String::new(),
                draft: false,
                base: None,
                head: "topic".into(),
            },
        )
        .await
        .unwrap();
    svc.submit_review(
        &admin,
        pull.number,
        crate::service::SubmitReview {
            state: crate::review::ReviewState::Comment,
            body: "ok".into(),
            commit: None,
            comments: Vec::new(),
        },
    )
    .await
    .unwrap();
    svc.close_pull(&admin, pull.number).await.unwrap();
    svc.reopen_pull(&admin, pull.number).await.unwrap();
    svc.merge_pull(&admin, pull.number, crate::service::MergePull::default())
        .await
        .unwrap();

    let other = w.repos.open("alice", "pushed").await.unwrap().service;
    let mut files = Files::new();
    let p = other.upload_blob(b"p".to_vec()).await.unwrap();
    set(&mut files, "Source/p.txt", p);
    let first = build(&files, None, "first", 1);
    let padmin = w.access.principal(&pushed.id, &alice.user).await.unwrap();
    other
        .push_commits(&padmin, "fresh", objects(&[&first]))
        .await
        .unwrap();

    let due = hooks
        .claim_due(1000, Duration::minutes(1), t0() + Duration::days(1))
        .await
        .unwrap();
    let by_hook = |id: i64| {
        let mut events: Vec<_> = due
            .iter()
            .filter(|d| d.subscription.id == id)
            .map(|d| (d.event.id, d.event.event_type.clone()))
            .collect();
        events.sort();
        events
            .into_iter()
            .map(|(_, t)| t)
            .filter(|t| !t.starts_with("lock."))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        by_hook(game_hook),
        [
            "revision.created", // a.txt
            "revision.created", // policy
            "policy.changed",
            "revision.created", // v1
            "revision.created", // v2
            "revision.created", // restore
            "branch.created",   // feature
            "revision.created", // feature
            "revision.created", // fast-forward
            "branch.created",   // side
            "revision.created", // side
            "revision.created", // main d.txt
            "revision.created", // merge
            "member.changed",
            "member.changed",
            "branch.renamed",
            "branch.deleted",
            "branch.created", // topic
            "revision.created",
            "pull.opened",
            "pull.reviewed",
            "pull.closed",
            "pull.reopened",
            "revision.created", // the pull request's fast-forward
            "pull.merged",
        ]
    );
    assert_eq!(
        by_hook(pushed_hook),
        ["branch.created", "revision.created"],
        "a push to a new branch creates it"
    );
    assert!(
        due.iter()
            .filter(|d| d.subscription.scope == crate::WebhookScope::Server)
            .all(|d| { !is_repository_event(&d.event.event_type) }),
        "a server subscription hears no repository event"
    );

    let dave_types = queued_for(&access_store, "dave").await;
    assert!(dave_types.iter().any(|t| t == "revision.created"));
    assert!(dave_types.iter().any(|t| t == "policy.changed"));
    assert!(
        !dave_types.iter().any(|t| t.starts_with("member.")),
        "watchers never hear membership"
    );
    let bob_types = queued_for(&access_store, "bob").await;
    assert!(
        bob_types.iter().all(|t| t.starts_with("lock.")),
        "{bob_types:?}"
    );
}

/// A membership change and its event are one write: a refused or failed change queues nothing and changes nothing.
pub async fn a_membership_event_is_written_with_its_change_or_not_at_all(
    meta: Store,
    access_store: Access,
    hooks: Webhooks,
) {
    let w = world(meta, access_store.clone(), hooks.clone()).await;
    let (alice, bob) = (who("alice"), UserId::new("bob"));
    for user in ["alice", "bob"] {
        access_store
            .ensure_user(&UserId::new(user), t0())
            .await
            .unwrap();
    }
    let record = w
        .repos
        .create(&alice, &alice.user, "game", None, None)
        .await
        .unwrap();
    let sub = hooks
        .create_subscription(
            NewSubscription {
                scope: crate::WebhookScope::Repository(record.id.clone()),
                name: "repo".into(),
                url: "https://example.test/hook".into(),
                event_types: vec![],
                enabled: true,
                created_by: alice.user.clone(),
            },
            t0(),
        )
        .await
        .unwrap();
    let draft = |change: &str| EventDraft {
        event_type: "member.changed".into(),
        payload: format!("{{\"change\":\"{change}\"}}"),
        at: t0(),
        repo_id: Some(record.id.to_string()),
        owner_id: None,
    };
    let round = std::cell::Cell::new(1);
    let queued = async || {
        round.set(round.get() + 1);
        hooks
            .claim_due(
                100,
                Duration::minutes(1),
                t0() + Duration::days(round.get()),
            )
            .await
            .unwrap()
            .into_iter()
            .filter(|d| d.subscription.id == sub.id)
            .map(|d| d.event.payload)
            .collect::<Vec<_>>()
    };

    let failing = |_: Option<MaybeKnown<Role>>| Err(PynError::InvalidRequest("no event".into()));
    let err = access_store
        .set_role_with_events(&record.id, &bob, Role::Writer, Some(&failing))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::InvalidRequest(_)));
    assert_eq!(access_store.role_of(&record.id, &bob).await.unwrap(), None);
    assert!(queued().await.is_empty());

    let seen = std::sync::Mutex::new(Vec::new());
    let first = |before: Option<MaybeKnown<Role>>| {
        seen.lock().unwrap().push(before);
        Ok(Some(draft("member_added")))
    };
    access_store
        .set_role_with_events(&record.id, &bob, Role::Writer, Some(&first))
        .await
        .unwrap();
    access_store
        .set_role_with_events(&record.id, &bob, Role::Reader, Some(&first))
        .await
        .unwrap();
    assert_eq!(*seen.lock().unwrap(), [None, Some(Role::Writer.into())]);
    assert_eq!(queued().await.len(), 2);

    access_store
        .remove_role_with_events(&record.id, &bob, Role::Reader.into(), Some(&failing))
        .await
        .unwrap_err();
    assert_eq!(
        access_store.role_of(&record.id, &bob).await.unwrap(),
        Some(Role::Reader)
    );
    assert_eq!(queued().await.len(), 2);
    for (expected, removed, left, events) in [
        (Role::Writer, false, Some(Role::Reader), 2),
        (Role::Reader, true, None, 3),
        (Role::Reader, false, None, 3),
    ] {
        let done = access_store
            .remove_role_with_events(&record.id, &bob, expected.into(), Some(&first))
            .await
            .unwrap();
        assert_eq!(done, removed);
        assert_eq!(access_store.role_of(&record.id, &bob).await.unwrap(), left);
        assert_eq!(queued().await.len(), events);
    }
    assert_eq!(
        *seen.lock().unwrap(),
        [None, Some(Role::Writer.into()), Some(Role::Reader.into())]
    );

    let defaults = access_store.role_definitions(&record.id).await.unwrap();
    let granted = defaults.get(Role::Reader).clone();
    let mut wider = granted.clone();
    wider.insert(crate::Permission::Checkin);
    let refused = access_store
        .set_role_permissions_with_events(
            &record.id,
            Role::Reader,
            &wider,
            granted.clone(),
            Some(&|_| Ok(Some(draft("role_permissions_changed")))),
        )
        .await
        .unwrap();
    assert!(!refused, "a stale expectation writes nothing");
    assert_eq!(queued().await.len(), 3, "and queues nothing");
    assert!(
        access_store
            .set_role_permissions_with_events(
                &record.id,
                Role::Reader,
                &granted,
                wider,
                Some(&|_| Ok(Some(draft("role_permissions_changed")))),
            )
            .await
            .unwrap()
    );
    assert_eq!(queued().await.len(), 4);
}

/// A branch or pull request change whose event cannot be built is not written either.
pub async fn a_failing_event_leaves_branch_and_pull_changes_unwritten(
    meta: Store,
    access_store: Access,
    hooks: Webhooks,
) {
    use crate::pull::{NewPull, PullChange, PullTransition};
    let rules = Rules::from_toml("[meta]\ndefault = \"shared\"\n").unwrap();
    let w = world_with(meta.clone(), access_store.clone(), hooks, rules).await;
    let alice = who("alice");
    access_store.ensure_user(&alice.user, t0()).await.unwrap();
    let record = w
        .repos
        .create(&alice, &alice.user, "game", None, None)
        .await
        .unwrap();
    let svc = w.repos.open("alice", "game").await.unwrap().service;
    let admin = w.access.principal(&record.id, &alice.user).await.unwrap();
    let content = svc.upload_blob(b"a".to_vec()).await.unwrap();
    svc.checkin(
        &admin,
        &crate::RepoPath::try_from("a.txt".to_string()).unwrap(),
        content,
        None,
        "a".into(),
    )
    .await
    .unwrap();
    let head = svc.head_of("main").await.unwrap().unwrap();
    let refuse = |_: crate::LockChange<'_>| Err(PynError::InvalidRequest("no event".into()));

    meta.create_branch(&record.id, "f", &head, &alice.user, t0(), Some(&refuse))
        .await
        .unwrap_err();
    assert!(meta.get_branch(&record.id, "f").await.unwrap().is_none());
    meta.create_branch(&record.id, "f", &head, &alice.user, t0(), None)
        .await
        .unwrap();
    meta.rename_branch(&record.id, "f", "g", Some(&refuse))
        .await
        .unwrap_err();
    meta.delete_branch(&record.id, "f", None, Some(&refuse))
        .await
        .unwrap_err();
    assert!(
        meta.get_branch(&record.id, "f").await.unwrap().is_some(),
        "still there, under its name"
    );

    let refuse_pull = |_: PullChange<'_>| Err(PynError::InvalidRequest("no event".into()));
    let new = || NewPull {
        title: "t".into(),
        body: String::new(),
        draft: false,
        base: "main".into(),
        head: "f".into(),
        author: alice.user.clone(),
        acting_admin: None,
        now: t0(),
    };
    meta.pulls()
        .create_pull(&record.id, new(), Some(&refuse_pull))
        .await
        .unwrap_err();
    assert!(
        meta.pulls()
            .get_pull(&record.id, 1)
            .await
            .unwrap()
            .is_none()
    );
    meta.pulls()
        .create_pull(&record.id, new(), None)
        .await
        .unwrap();
    meta.pulls()
        .transition_pull(
            &record.id,
            1,
            PullTransition::Reopen,
            (&alice.user).into(),
            t0(),
            Some(&refuse_pull),
        )
        .await
        .unwrap_err();
    let close = PullTransition::Close { base: head, head };
    meta.pulls()
        .transition_pull(
            &record.id,
            1,
            close,
            (&alice.user).into(),
            t0(),
            Some(&refuse_pull),
        )
        .await
        .unwrap_err();
    let pull = meta.pulls().get_pull(&record.id, 1).await.unwrap().unwrap();
    assert_eq!(
        pull.state,
        crate::pull::PullState::Open,
        "a refused event leaves it open"
    );
}

pub async fn lock_events_read_back_by_repository_and_cursor(
    meta: Store,
    access_store: Access,
    hooks: Webhooks,
) {
    let w = world(meta, access_store.clone(), hooks.clone()).await;
    let alice = who("alice");
    access_store.ensure_user(&alice.user, t0()).await.unwrap();
    for name in ["game", "other"] {
        w.repos
            .create(&alice, &alice.user, name, None, None)
            .await
            .unwrap();
    }
    let game = w.repos.open("alice", "game").await.unwrap();
    let other = w.repos.open("alice", "other").await.unwrap();
    let path = crate::RepoPath::try_from("a.bin".to_string()).unwrap();
    let start = hooks.lock_events_head().await.unwrap();

    game.service
        .checkout(&path, &alice.user, None)
        .await
        .unwrap();
    other
        .service
        .checkout(&path, &alice.user, None)
        .await
        .unwrap();
    game.service.release(&path, &alice.user).await.unwrap();
    other
        .service
        .checkout(&path, &alice.user, None)
        .await
        .unwrap();

    let id = game.record.id.as_str();
    let events = hooks.lock_events_after(id, start, 100).await.unwrap();
    let types: Vec<_> = events.iter().map(|e| e.event_type.as_str()).collect();
    assert_eq!(types, ["lock.acquired", "lock.released"]);
    let (first, second) = (events[0].id, events[1].id);
    assert!(start < first && first < second);
    assert_eq!(
        hooks.lock_events_after(id, first, 100).await.unwrap().len(),
        1
    );
    assert_eq!(
        hooks.lock_events_after(id, start, 1).await.unwrap().len(),
        1
    );
    assert!(
        hooks
            .lock_events_after(id, second, 100)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(hooks.lock_events_head().await.unwrap(), second);

    w.clock.advance(Duration::days(30));
    assert_eq!(w.repos.sweep_expired_locks().await.unwrap().done, 1);
    assert_eq!(w.repos.sweep_expired_locks().await.unwrap().done, 0);
    let swept = hooks
        .lock_events_after(other.record.id.as_str(), start, 100)
        .await
        .unwrap();
    let types: Vec<_> = swept.iter().map(|e| e.event_type.as_str()).collect();
    assert_eq!(types, ["lock.acquired", "lock.expired"]);
    assert!(
        hooks
            .lock_events_after(id, second, 100)
            .await
            .unwrap()
            .is_empty()
    );
}

/// Two server copies sweeping one store raise one `lock.expiring` per lease; a renewal starts a new lease.
pub async fn an_expiring_lease_raises_one_event_across_servers(
    meta: Store,
    access_store: Access,
    hooks: Webhooks,
) {
    let w = world(meta.clone(), access_store.clone(), hooks.clone()).await;
    let alice = who("alice");
    access_store.ensure_user(&alice.user, t0()).await.unwrap();
    w.repos
        .create(&alice, &alice.user, "game", None, None)
        .await
        .unwrap();
    let game = w.repos.open("alice", "game").await.unwrap();
    let copy = Repositories::new(
        meta,
        Arc::new(MemoryObjectStore::new()),
        Arc::new(MemoryAuditStore::new()),
        w.access.clone(),
        w.clock.clone(),
        Rules::empty(),
    );
    let path = crate::RepoPath::try_from("a.bin".to_string()).unwrap();
    let start = hooks.lock_events_head().await.unwrap();
    game.service
        .checkout(&path, &alice.user, None)
        .await
        .unwrap();
    assert_eq!(w.repos.warn_expiring_locks().await.unwrap().done, 0);

    w.clock.advance(Duration::minutes(7 * 60 + 45));
    let (one, two) = tokio::join!(w.repos.warn_expiring_locks(), copy.warn_expiring_locks());
    assert_eq!(
        one.unwrap().done + two.unwrap().done,
        1,
        "one warning per lease"
    );
    assert_eq!(copy.warn_expiring_locks().await.unwrap().done, 0);

    game.service
        .renew(std::slice::from_ref(&path), &alice.user)
        .await
        .unwrap();
    w.clock.advance(Duration::minutes(7 * 60 + 45));
    assert_eq!(copy.warn_expiring_locks().await.unwrap().done, 1);
    w.clock.advance(Duration::hours(1));
    assert_eq!(w.repos.warn_expiring_locks().await.unwrap().done, 0);
    assert_eq!(w.repos.sweep_expired_locks().await.unwrap().done, 1);

    let events = hooks
        .lock_events_after(game.record.id.as_str(), start, 100)
        .await
        .unwrap();
    let types: Vec<_> = events.iter().map(|e| e.event_type.as_str()).collect();
    assert_eq!(
        types,
        [
            "lock.acquired",
            "lock.expiring",
            "lock.expiring",
            "lock.expired"
        ]
    );
}

/// How many events of type `kind` the repository's locks have queued.
async fn lock_events(hooks: &Webhooks, repo: &RepoId, kind: &str) -> usize {
    let events = hooks
        .lock_events_after(repo.as_str(), 0, 5000)
        .await
        .unwrap();
    events.iter().filter(|e| e.event_type == kind).count()
}

/// A repository whose record, policy or one lock fails keeps its own locks for a later pass, more than one page of them
/// too, and no other repository's. `end_agent` leaves the live lock `agent.bin` of an ended agent token in a repository,
/// where the store can hold one, and returns how many it left.
pub async fn one_failing_repository_leaves_the_lock_sweeps_to_the_others(
    meta: Store,
    access_store: Access,
    hooks: Webhooks,
    end_agent: impl AsyncFn(&RepoId, DateTime<Utc>) -> usize,
) {
    let hooked = HookedMeta::over(meta.clone());
    let w = world(hooked.clone(), access_store.clone(), hooks.clone()).await;
    let alice = who("alice");
    access_store.ensure_user(&alice.user, t0()).await.unwrap();
    let mut ids = Vec::new();
    for name in ["bad", "good", "agents"] {
        let made = w.repos.create(&alice, &alice.user, name, None, None).await;
        ids.push(made.unwrap().id);
    }
    let (bad, good, agents) = (&ids[0], &ids[1], &ids[2]);
    let first = path("0.bin");
    // What fails, the failing repository's locks, and those of them the failure does not touch.
    let cases = [
        (Fault::Record, 501_i64, 0_usize),
        (Fault::Policy, 1, 0),
        (Fault::Lock(first.clone()), 2, 1),
    ];
    let (mut rounds, mut bad_total) = (0, 0);
    for (fault, held, free) in cases {
        rounds += 1;
        let now = w.clock.now();
        for n in 0..held {
            let lock = path(&format!("{n}.bin"));
            let until = now + Duration::minutes(10) + Duration::milliseconds(n);
            meta.acquire_lock(bad, &lock, &alice.user, now, until, 1000)
                .await
                .unwrap();
        }
        let until = now + Duration::minutes(20);
        meta.acquire_lock(good, &first, &alice.user, now, until, 1000)
            .await
            .unwrap();
        let ended = end_agent(agents, now).await;
        hooked.fail(Some((bad.clone(), fault.clone())));

        for expected in [1 + free, 0] {
            let warned = w.repos.warn_expiring_locks().await;
            assert!(
                matches!(warned, Ok(p) if p.done == expected && p.failed > 0),
                "{fault:?}: {warned:?}, not {expected}"
            );
        }
        assert_eq!(lock_events(&hooks, good, "lock.expiring").await, rounds);

        w.clock.advance(Duration::hours(1));
        for expected in [1 + free + ended, 0] {
            let swept = w.repos.sweep_expired_locks().await;
            assert!(
                matches!(swept, Ok(p) if p.done == expected && p.failed > 0),
                "{fault:?}: {swept:?}, not {expected}"
            );
        }
        assert_eq!(lock_events(&hooks, good, "lock.expired").await, rounds);

        hooked.fail(None);
        let held = usize::try_from(held).unwrap();
        let left = held - free;
        for expected in [left.min(500), left.saturating_sub(500)] {
            assert_eq!(w.repos.sweep_expired_locks().await.unwrap().done, expected);
        }
        bad_total += held;
        assert_eq!(lock_events(&hooks, bad, "lock.expired").await, bad_total);
    }

    let now = w.clock.now();
    end_agent(agents, now).await;
    hooked
        .lapsed_fail
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let swept = w.repos.sweep_expired_locks().await;
    assert!(matches!(swept, Err(PynError::Storage(_))), "{swept:?}");
    let left = meta.get_lock(agents, &path("agent.bin"), now).await;
    assert_eq!(left.unwrap(), None, "released although the listing failed");
}

/// `leave` stores a lock under a repository that need not be registered and may be deleted.
pub async fn lapsed_locks_of_an_unregistered_repository_go_without_an_event(
    meta: Store,
    access_store: Access,
    hooks: Webhooks,
    leave: impl AsyncFn(&RepoId, Lock),
) {
    let w = world(meta.clone(), access_store.clone(), hooks.clone()).await;
    let alice = who("alice");
    access_store.ensure_user(&alice.user, t0()).await.unwrap();
    let mut made = Vec::new();
    for name in ["game", "gone"] {
        let repo = w.repos.create(&alice, &alice.user, name, None, None).await;
        made.push(repo.unwrap());
    }
    w.repos.delete(&alice, &made[1]).await.unwrap();
    let never = RepoId::new("never");
    let (game, gone, never) = (&made[0].id, &made[1].id, &never);
    let lock = |name: &str, minutes: i64| Lock {
        path: path(name),
        holder: Holder::person(alice.user.clone()),
        acquired_at: t0(),
        expires_at: t0() + Duration::minutes(minutes),
    };
    for n in 0..500 {
        leave(gone, lock(&format!("{n}.bin"), 60)).await;
    }
    leave(never, lock("a.bin", 65)).await;
    leave(never, lock("held.bin", 600)).await;
    leave(game, lock("a.bin", 70)).await;

    w.clock.advance(Duration::minutes(45));
    let warned = w.repos.warn_expiring_locks().await;
    assert!(matches!(warned, Ok(p) if p.done == 1), "{warned:?}");

    w.clock.advance(Duration::hours(1));
    let now = w.clock.now();
    let kept = meta.remove_unregistered_lapsed_locks(game, now).await;
    assert_eq!(kept.unwrap(), 0, "a registered repository keeps its locks");
    for expected in [500, 2, 0] {
        assert_eq!(w.repos.sweep_expired_locks().await.unwrap().done, expected);
    }
    for (repo, expected) in [(game, 1), (gone, 0), (never, 0)] {
        let expired = lock_events(&hooks, repo, "lock.expired").await;
        assert_eq!(expired, expected, "{repo}");
    }
    let held = meta.get_lock(never, &path("held.bin"), now).await.unwrap();
    assert!(held.is_some(), "only a lapsed lock is removed");
}

/// A deletion refused as busy leaves nothing behind it, and a creation that failed asks for its deletion again, ten times.
pub async fn a_busy_store_puts_a_deletion_off_without_a_trace(
    meta: Store,
    access_store: Access,
    hooks: Webhooks,
) {
    use std::sync::atomic::Ordering::SeqCst;
    let hooked = HookedMeta::over(meta.clone());
    let w = world(hooked.clone(), access_store.clone(), hooks).await;
    let alice = who("alice");
    access_store.ensure_user(&alice.user, t0()).await.unwrap();
    let game = w
        .repos
        .create(&alice, &alice.user, "game", None, None)
        .await;
    let game = game.unwrap();
    let before = logged(&w, &game.id).await;
    hooked.busy_deletes.store(1, SeqCst);
    let refused = w.repos.delete(&alice, &game).await;
    assert!(matches!(refused, Err(PynError::ServerBusy)), "{refused:?}");
    assert_eq!(logged(&w, &game.id).await, before);
    w.repos.open("alice", "game").await.unwrap();
    w.repos.delete(&alice, &game).await.unwrap();
    let mut after = logged(&w, &game.id).await;
    assert_eq!(after.remove(0), AuditAction::RepoDeleted);
    assert_eq!(after, before);

    for (busy, left) in [(3, 0), (11, 1)] {
        // The owner is frozen after the creation has checked it and before it checks again.
        let (store, owner) = (access_store.clone(), alice.user.clone());
        hooked.on_create(Box::new(move || {
            Box::pin(async move {
                let frozen = Some((t0(), "late".to_string()));
                let done = store.set_frozen_with_events(&owner, frozen, &[]).await;
                assert!(done.unwrap());
            })
        }));
        hooked.busy_deletes.store(busy, SeqCst);
        let made = w
            .repos
            .create(&alice, &alice.user, "late", None, None)
            .await;
        assert!(
            matches!(made, Err(PynError::OwnerFrozen { .. })),
            "{made:?}"
        );
        assert_eq!(hooked.busy_deletes.load(SeqCst), left);
        let kept = meta.list_repos(None).await.unwrap().len();
        assert_eq!(kept, left, "after {busy} busy answers");
        let thawed = access_store.set_frozen_with_events(&alice.user, None, &[]);
        assert!(thawed.await.unwrap());
    }
    assert_eq!(
        queued(&w.hooks).await,
        [
            "repository.created",
            "repository.deleted",
            "repository.created",
            "repository.deleted",
            "repository.created",
        ]
    );
}

/// A fork whose copy fails goes with its objects; one a busy store does not remove stays registered and keeps them.
pub async fn a_fork_that_cannot_be_undone_keeps_its_objects(
    meta: Store,
    access_store: Access,
    hooks: Webhooks,
) {
    use std::sync::atomic::Ordering::SeqCst;
    let hooked = HookedMeta::over(meta.clone());
    let w = world(hooked.clone(), access_store.clone(), hooks).await;
    let alice = who("alice");
    access_store.ensure_user(&alice.user, t0()).await.unwrap();
    let public = Some(crate::Visibility::Public);
    let game = w
        .repos
        .create(&alice, &alice.user, "game", public, None)
        .await;
    let game = game.unwrap();
    let source = w.repos.open("alice", "game").await.unwrap().service;
    let content = source.upload_blob(b"one".to_vec()).await.unwrap();
    let writer = Principal::unrestricted(alice.user.clone());
    source
        .checkin(&writer, &path("a.txt"), content, None, "one".into())
        .await
        .unwrap();
    // The copy fails on the content the source lost.
    let scope = w.repos.scope_of(&game).await.unwrap();
    let store = w.objects.store(&Space::repo(&scope, Area::Content));
    assert!(store.delete(&content).await.unwrap());

    for (busy, left) in [(3, 0), (11, 1)] {
        hooked.busy_deletes.store(busy, SeqCst);
        hooked.deleted_under.lock().unwrap().clear();
        let fork = w
            .repos
            .fork(&alice, "alice", "game", &alice.user, Some("copy"), false);
        let made = crate::correlation::scope(ids(), fork).await;
        assert!(matches!(made, Err(PynError::ObjectMissing(_))), "{made:?}");
        let under = hooked.deleted_under.lock().unwrap().clone();
        assert!(!under.is_empty());
        assert!(
            under.iter().all(|o| o.as_deref() == Some("op")),
            "{under:?}"
        );
        let copy = meta.find_repo(&alice.user, "copy").await.unwrap();
        assert_eq!(
            usize::from(copy.is_some()),
            left,
            "after {busy} busy answers"
        );
        let removals = access_store.pending_removals(10).await.unwrap();
        assert_eq!(removals.len(), 1, "only the removed fork's objects go");
    }
}

/// `audit` is the log `meta` keeps. `refuse` makes it refuse the entry of a deletion and `mend` undoes that: the
/// repository must then stay, and once mended go with its entry.
pub async fn a_deletion_lands_with_its_audit_entry_or_not_at_all(
    meta: Store,
    access_store: Access,
    hooks: Webhooks,
    audit: Audit,
    refuse: impl AsyncFn(),
    mend: impl AsyncFn(),
) {
    let rules = Rules::empty();
    let w = world_logged(meta.clone(), access_store.clone(), hooks, rules, audit).await;
    let alice = who("alice");
    access_store.ensure_user(&alice.user, t0()).await.unwrap();
    let game = w
        .repos
        .create(&alice, &alice.user, "game", None, None)
        .await;
    let game = game.unwrap();
    let before = logged(&w, &game.id).await;

    refuse().await;
    w.repos.delete(&alice, &game).await.unwrap_err();
    assert!(meta.get_repo(&game.id).await.unwrap().is_some());
    assert_eq!(logged(&w, &game.id).await, before);
    mend().await;

    crate::correlation::scope(ids(), w.repos.delete(&alice, &game))
        .await
        .unwrap();
    assert!(meta.get_repo(&game.id).await.unwrap().is_none());
    let query = AuditQuery {
        operation_id: Some("op".into()),
        limit: 100,
        ..Default::default()
    };
    let scope = AuditScope::Repo(game.id.clone());
    let under = w.audit.list(&scope, &query).await.unwrap();
    assert_eq!(under.len(), 1, "the deletion keeps the caller's ids");
    let mut after = logged(&w, &game.id).await;
    assert_eq!(after.remove(0), AuditAction::RepoDeleted);
    assert_eq!(after, before);
    let events = queued(&w.hooks).await;
    assert_eq!(events, ["repository.created", "repository.deleted"]);
}

pub async fn changes_queue_their_events_in_order(
    meta: Store,
    access_store: Access,
    hooks: Webhooks,
) {
    let w = world(meta, access_store.clone(), hooks).await;
    access_store
        .ensure_user(&UserId::new("root"), t0())
        .await
        .unwrap();
    access_store
        .set_admin(&UserId::new("root"), true)
        .await
        .unwrap();
    let root = who("root");

    let signup = w
        .access
        .register(Registration::new("alice", "correct horse battery"))
        .await
        .unwrap();
    assert_eq!(signup.user, UserId::new("alice"));
    w.access
        .approve_account(&root, &UserId::new("alice"))
        .await
        .unwrap();
    let alice = who("alice");
    w.access.create_org(&alice, "acme").await.unwrap();
    let repo = w
        .repos
        .create(&alice, &alice.user, "game", None, None)
        .await
        .unwrap();
    w.repos
        .update(
            &alice,
            &repo,
            RepoUpdate {
                name: Some("game2".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let repo = w.repos.open("alice", "game2").await.unwrap().record;
    w.repos
        .set_storage_cap(&alice, &UserId::new("alice"), "game2", Some(1 << 30))
        .await
        .unwrap();
    w.repos
        .update(
            &alice,
            &repo,
            RepoUpdate {
                visibility: Some(crate::Visibility::Public),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    w.access
        .set_owner_limits(
            &root,
            &UserId::new("acme"),
            LimitsChange {
                repositories: Some(Some(3)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    w.access
        .freeze_owner(&root, &UserId::new("acme"), "plan lapsed")
        .await
        .unwrap();
    w.access
        .unfreeze_owner(&root, &UserId::new("acme"))
        .await
        .unwrap();
    w.repos.delete(&alice, &repo).await.unwrap();
    w.access
        .disable_account(&root, &UserId::new("alice"), Some("spam"))
        .await
        .unwrap();
    w.access
        .enable_account(&root, &UserId::new("alice"))
        .await
        .unwrap();
    w.access
        .delete_org(&alice, &UserId::new("acme"))
        .await
        .unwrap();

    assert_eq!(
        queued(&w.hooks).await,
        [
            "account.created",
            "account.approved",
            "organization.created",
            "repository.created",
            "repository.renamed",
            "repository.storage_cap_changed",
            "owner.limits_changed",
            "owner.frozen",
            "owner.unfrozen",
            "repository.deleted",
            "account.disabled",
            "account.enabled",
            "organization.deleted",
        ]
    );
}

pub async fn refused_changes_queue_no_event(meta: Store, access_store: Access, hooks: Webhooks) {
    let w = world(meta, access_store.clone(), hooks).await;
    access_store
        .ensure_user(&UserId::new("root"), t0())
        .await
        .unwrap();
    access_store
        .set_admin(&UserId::new("root"), true)
        .await
        .unwrap();
    let root = who("root");
    let alice = who("alice");
    w.access
        .register(Registration::new("alice", "correct horse battery"))
        .await
        .unwrap();
    w.access.approve_account(&root, &alice.user).await.unwrap();
    w.access.create_org(&alice, "acme").await.unwrap();
    let game = w
        .repos
        .create(&alice, &alice.user, "game", None, None)
        .await
        .unwrap();
    w.repos
        .create(&alice, &alice.user, "tool", None, None)
        .await
        .unwrap();
    let before = count(&w.hooks).await;
    assert_eq!(before, 5);

    let taken = |e: PynError| matches!(e, PynError::UserExists(_) | PynError::RepoExists(_));
    assert!(taken(
        w.access
            .register(Registration::new("alice", "correct horse battery"))
            .await
            .unwrap_err()
    ));
    assert!(taken(
        w.access.create_org(&alice, "acme").await.unwrap_err()
    ));
    assert!(taken(
        w.repos
            .create(&alice, &alice.user, "game", None, None)
            .await
            .unwrap_err()
    ));
    assert!(taken(
        w.repos
            .update(
                &alice,
                &game,
                RepoUpdate {
                    name: Some("tool".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err()
    ));
    assert!(w.access.enable_account(&root, &alice.user).await.is_err());
    assert!(w.access.approve_account(&root, &alice.user).await.is_err());
    assert!(
        w.access
            .disable_account(&root, &root.user, None)
            .await
            .is_err()
    );
    assert_eq!(count(&w.hooks).await, before);

    w.access
        .freeze_owner(&root, &alice.user, "plan lapsed")
        .await
        .unwrap();
    let frozen = count(&w.hooks).await;
    assert_eq!(frozen, before + 1);
    let is_frozen = |e: PynError| matches!(e, PynError::OwnerFrozen { .. });
    assert!(is_frozen(
        w.repos
            .create(&alice, &alice.user, "fresh", None, None)
            .await
            .unwrap_err()
    ));
    assert!(is_frozen(
        w.repos
            .update(
                &alice,
                &game,
                RepoUpdate {
                    name: Some("renamed".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err()
    ));
    assert!(is_frozen(w.repos.delete(&alice, &game).await.unwrap_err()));
    assert_eq!(count(&w.hooks).await, frozen);
    w.access.unfreeze_owner(&root, &alice.user).await.unwrap();
    let before = frozen + 1;
    assert_eq!(count(&w.hooks).await, before);
    assert!(
        access_store
            .delete_org_with_events(
                &UserId::new("nobody"),
                chrono::Utc::now(),
                &[draft("organization.deleted")],
            )
            .await
            .map(|deleted| !deleted)
            .unwrap()
    );
    assert!(
        !access_store
            .set_signup_with_events(
                &UserId::new("nobody"),
                crate::SignupStage::Complete,
                &[draft("account.approved")],
            )
            .await
            .unwrap()
    );
    assert_eq!(count(&w.hooks).await, before);
}

fn draft(event_type: &str) -> EventDraft {
    EventDraft {
        event_type: event_type.into(),
        payload: "{}".into(),
        at: t0(),
        repo_id: None,
        owner_id: None,
    }
}

async fn count(hooks: &Webhooks) -> usize {
    let sub = hooks
        .list_subscriptions(&crate::WebhookScope::Server)
        .await
        .unwrap()[0]
        .id;
    hooks
        .list_deliveries(
            sub,
            &DeliveryQuery {
                limit: 1000,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .len()
}

async fn queued_for(access: &Access, name: &str) -> Vec<String> {
    let found = access
        .notifications_of(&UserId::new(name), 0, 1000)
        .await
        .unwrap();
    found.into_iter().map(|n| n.event.event_type).collect()
}

pub async fn watchers_are_queued_the_events_their_level_asks_for(
    meta: Store,
    access_store: Access,
    hooks: Webhooks,
) {
    let w = world(meta, access_store.clone(), hooks).await;
    let (alice, bob, carol, dave) = (who("alice"), who("bob"), who("carol"), who("dave"));
    for user in ["alice", "bob", "carol", "dave"] {
        access_store
            .ensure_user(&UserId::new(user), t0())
            .await
            .unwrap();
    }
    let record = w
        .repos
        .create(&alice, &alice.user, "game", None, None)
        .await
        .unwrap();
    assert_eq!(
        access_store
            .watch_of(&record.id, &alice.user)
            .await
            .unwrap(),
        Some(WatchLevel::All),
        "the creator watches by default"
    );
    for (u, level) in [
        (&bob, WatchLevel::Locks),
        (&carol, WatchLevel::Ignore),
        (&dave, WatchLevel::All),
    ] {
        access_store
            .set_role(&record.id, &u.user, Role::Writer)
            .await
            .unwrap();
        access_store
            .set_watch(&record.id, &u.user, level, t0())
            .await
            .unwrap();
    }

    let svc = w.repos.open("alice", "game").await.unwrap().service;
    let path = crate::RepoPath::try_from("Content/a.umap".to_string()).unwrap();
    svc.checkout(&path, &alice.user, None).await.unwrap();
    svc.release(&path, &alice.user).await.unwrap();
    w.repos
        .update(
            &alice,
            &record,
            RepoUpdate {
                name: Some("game2".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let all = ["lock.acquired", "lock.released", "repository.renamed"];
    assert_eq!(queued_for(&access_store, "alice").await, all);
    assert_eq!(queued_for(&access_store, "dave").await, all);
    assert_eq!(
        queued_for(&access_store, "bob").await,
        ["lock.acquired", "lock.released"]
    );
    assert!(queued_for(&access_store, "carol").await.is_empty());

    let first = access_store
        .notifications_of(&dave.user, 0, 1)
        .await
        .unwrap();
    assert_eq!(first.len(), 1);
    let rest = access_store
        .notifications_of(&dave.user, first[0].id, 10)
        .await
        .unwrap();
    assert_eq!(rest.len(), 2, "a cursor resumes after the last id seen");
    assert!(rest.iter().all(|n| n.repo == record.id));

    let seen = w.repos.notifications(&dave, 0, 10).await.unwrap();
    assert_eq!(seen.len(), 3);
    access_store.delete_repo_access(&record.id).await.unwrap();
    assert!(queued_for(&access_store, "dave").await.is_empty());
}

pub async fn revoked_access_stops_notifications(
    meta: Store,
    access_store: Access,
    hooks: Webhooks,
) {
    let w = world(meta, access_store.clone(), hooks).await;
    let (alice, bob) = (who("alice"), who("bob"));
    for user in ["alice", "bob"] {
        access_store
            .ensure_user(&UserId::new(user), t0())
            .await
            .unwrap();
    }
    let record = w
        .repos
        .create(
            &alice,
            &alice.user,
            "vault",
            Some(crate::Visibility::Public),
            None,
        )
        .await
        .unwrap();
    access_store
        .set_watch(&record.id, &bob.user, WatchLevel::All, t0())
        .await
        .unwrap();
    let svc = w.repos.open("alice", "vault").await.unwrap().service;
    let path = crate::RepoPath::try_from("a.bin".to_string()).unwrap();
    svc.checkout(&path, &alice.user, None).await.unwrap();

    assert_eq!(w.repos.notifications(&bob, 0, 10).await.unwrap().len(), 1);
    assert_eq!(w.repos.watched_by(&bob, None, 50).await.unwrap().0.len(), 1);
    w.repos
        .update(
            &alice,
            &record,
            RepoUpdate {
                visibility: Some(crate::Visibility::Private),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(w.repos.notifications(&bob, 0, 10).await.unwrap().is_empty());
    assert!(
        w.repos
            .watched_by(&bob, None, 50)
            .await
            .unwrap()
            .0
            .is_empty()
    );
    assert_eq!(
        access_store.watch_of(&record.id, &bob.user).await.unwrap(),
        Some(WatchLevel::All),
        "the level is kept, so regained access resumes it"
    );
}

/// A webhook that lands while another is being created counts against the cap it was checked against.
pub async fn a_webhook_created_meanwhile_counts_against_the_cap(
    meta: Store,
    access_store: Access,
    hooks: Webhooks,
) {
    let settings = WebhookSettings {
        secret_key: Some(crate::SecretKey::from_hex(&"01".repeat(32)).unwrap()),
        ..WebhookSettings::default()
    };
    let access = AccessService::new(
        access_store.clone(),
        Arc::new(ManualClock::new(t0())),
        Arc::new(MemoryLimitEvents::new()),
    )
    .with_registry(meta)
    .with_webhooks(hooks.clone(), settings)
    .with_org_webhook_cap(1);
    let alice = who("alice");
    access_store.ensure_user(&alice.user, t0()).await.unwrap();
    let acme = access.create_org(&alice, "acme").await.unwrap();
    let scope = crate::WebhookScope::Organization(acme.id.clone());
    let (other, in_scope) = (hooks.clone(), scope.clone());
    access.interleave_webhook_create(async move {
        let new = NewSubscription {
            scope: in_scope,
            name: "first".into(),
            url: "https://example.test/hook".into(),
            event_types: vec![],
            enabled: true,
            created_by: UserId::new("alice"),
        };
        other.create_subscription(new, t0()).await.unwrap();
    });
    let request = crate::CreateWebhook {
        name: "second".into(),
        url: "https://example.test/hook".into(),
        event_types: vec![],
        enabled: true,
    };
    let err = access
        .create_org_webhook(&alice, &acme.user, request)
        .await
        .unwrap_err();
    assert!(
        matches!(err, crate::PynError::WebhookLimitReached { limit: 1, .. }),
        "{err}"
    );
    assert_eq!(hooks.count_subscriptions(&scope).await.unwrap(), 1);
}

/// The deletion's audit entry is written by a task of its own, and still carries the caller's ids.
pub async fn a_deletion_keeps_the_callers_ids(meta: Store, access_store: Access, hooks: Webhooks) {
    let w = world(meta, access_store.clone(), hooks).await;
    let alice = who("alice");
    access_store.ensure_user(&alice.user, t0()).await.unwrap();
    let game = w
        .repos
        .create(&alice, &alice.user, "game", None, None)
        .await
        .unwrap();
    crate::correlation::scope(ids(), w.repos.delete(&alice, &game))
        .await
        .unwrap();
    let query = AuditQuery {
        operation_id: Some("op".into()),
        limit: 100,
        ..Default::default()
    };
    let scope = AuditScope::Repo(game.id);
    assert_eq!(w.audit.list(&scope, &query).await.unwrap().len(), 1);
}
