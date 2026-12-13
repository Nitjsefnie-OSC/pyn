//! Locks across one owner's repositories: the filtered, paged list and the forced release of what it selects.

use std::sync::Arc;

use chrono::{Duration, TimeZone, Utc};
use pyn_core::memory::{
    MemoryAccessStore, MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore,
};
use pyn_core::{
    AccessConfig, AccessService, AuditAction, AuditQuery, AuditStore, Credential, ExpiringWithin,
    Identity, ManualClock, OwnerLockFilter, PynError, RepoPath, Repositories, Role, Rules, UserId,
    Visibility,
};

struct World {
    repos: Repositories,
    audit: Arc<MemoryAuditStore>,
    clock: Arc<ManualClock>,
}

fn user(name: &str) -> UserId {
    UserId::new(name)
}

fn session(name: &str) -> Identity {
    Identity {
        user: user(name),
        credential: Credential::Session,
    }
}

fn path(p: &str) -> RepoPath {
    RepoPath::new(p).unwrap()
}

/// alice owns `game` and `tools` (private) and `open` (public). bob writes in `game` and administers `tools`; carol
/// writes in `game` only. Locks, oldest first: bob `game/Content/a`, carol `game/Content/b`, bob `tools/Content/c`,
/// carol `open/Content/d`, each taken an hour after the last; leases are eight hours.
async fn world() -> World {
    let clock = Arc::new(ManualClock::new(
        Utc.with_ymd_and_hms(2026, 10, 8, 9, 0, 0).unwrap(),
    ));
    let audit = Arc::new(MemoryAuditStore::new());
    let access = Arc::new(
        AccessService::new(
            Arc::new(MemoryAccessStore::new()),
            clock.clone(),
            Arc::new(pyn_core::MemoryLimitEvents::new()),
        )
        .with_config(AccessConfig {
            require_email_verification: false,
            ..AccessConfig::default()
        })
        .with_audit(audit.clone()),
    );
    let repos = Repositories::new(
        Arc::new(MemoryMetadataStore::new()),
        Arc::new(MemoryObjectStore::new()),
        audit.clone(),
        access.clone(),
        clock.clone(),
        Rules::empty(),
    );
    let alice = session("alice");
    for name in ["bob", "carol", "dave"] {
        access.account_for_tests(&user(name)).await.unwrap();
    }
    let mut ids = Vec::new();
    for (name, visibility) in [
        ("game", None),
        ("tools", None),
        ("open", Some(Visibility::Public)),
    ] {
        let rec = repos
            .create(&alice, &user("alice"), name, visibility, None)
            .await
            .unwrap();
        ids.push(rec.id);
    }
    let root = access.principal_in(&ids[0], &alice).await.unwrap();
    for (who, role) in [("bob", Role::Writer), ("carol", Role::Writer)] {
        access
            .set_user_role(&root, &ids[0], &user(who), role)
            .await
            .unwrap();
    }
    let root = access.principal_in(&ids[1], &alice).await.unwrap();
    access
        .set_user_role(&root, &ids[1], &user("bob"), Role::Admin)
        .await
        .unwrap();
    for (repo, file, holder) in [
        ("game", "Content/a", "bob"),
        ("game", "Content/b", "carol"),
        ("tools", "Content/c", "bob"),
        ("open", "Content/d", "carol"),
    ] {
        let open = repos.open("alice", repo).await.unwrap();
        open.service
            .checkout(&path(file), &user(holder), None)
            .await
            .unwrap();
        clock.advance(Duration::hours(1));
    }
    World {
        repos,
        audit,
        clock,
    }
}

impl World {
    async fn listed(&self, who: &str, filter: &OwnerLockFilter) -> Vec<String> {
        let (found, next) = self
            .repos
            .owner_locks(&session(who), &user("alice"), filter, None, 50)
            .await
            .unwrap();
        assert!(next.is_none());
        found
            .iter()
            .map(|l| {
                format!(
                    "{}/{} {}",
                    l.repo.name,
                    l.lock.path,
                    l.lock.holder.account()
                )
            })
            .collect()
    }
}

#[tokio::test]
async fn the_owner_sees_every_live_lock_by_repository_then_path() {
    let w = world().await;
    assert_eq!(
        w.listed("alice", &OwnerLockFilter::default()).await,
        [
            "game/Content/a bob",
            "game/Content/b carol",
            "open/Content/d carol",
            "tools/Content/c bob",
        ]
    );
    w.clock.advance(Duration::hours(5));
    assert_eq!(
        w.listed("alice", &OwnerLockFilter::default()).await,
        ["open/Content/d carol", "tools/Content/c bob"],
        "lapsed leases are gone"
    );
}

#[tokio::test]
async fn filters_narrow_by_holder_age_expiry_and_repository() {
    let w = world().await;
    let holder = OwnerLockFilter {
        holder: Some(user("BOB")),
        ..Default::default()
    };
    assert_eq!(
        w.listed("alice", &holder).await,
        ["game/Content/a bob", "tools/Content/c bob"]
    );
    let old = OwnerLockFilter {
        older_than: Some(Duration::hours(3)),
        ..Default::default()
    };
    assert_eq!(
        w.listed("alice", &old).await,
        ["game/Content/a bob", "game/Content/b carol"]
    );
    let soon = OwnerLockFilter {
        expiring: Some(ExpiringWithin::Within(Duration::hours(4))),
        ..Default::default()
    };
    assert_eq!(w.listed("alice", &soon).await, ["game/Content/a bob"]);
    w.clock.advance(Duration::hours(4) + Duration::minutes(40));
    let lead = OwnerLockFilter {
        expiring: Some(ExpiringWithin::Lead),
        ..Default::default()
    };
    assert_eq!(
        w.listed("alice", &lead).await,
        ["game/Content/b carol"],
        "the lock.expiring lead, 30 minutes by default"
    );
    let named = OwnerLockFilter {
        repo: Some("Tools".into()),
        holder: Some(user("bob")),
        ..Default::default()
    };
    assert_eq!(w.listed("alice", &named).await, ["tools/Content/c bob"]);
}

#[tokio::test]
async fn a_caller_sees_only_repositories_they_may_read_and_no_holder_filter_on_an_outsider() {
    let w = world().await;
    assert_eq!(
        w.listed("carol", &OwnerLockFilter::default()).await,
        [
            "game/Content/a bob",
            "game/Content/b carol",
            "open/Content/d carol",
        ]
    );
    let (found, _) = w
        .repos
        .owner_locks(
            &session("dave"),
            &user("alice"),
            &OwnerLockFilter::default(),
            None,
            50,
        )
        .await
        .unwrap();
    assert_eq!(found.len(), 1);
    assert!(
        found[0].outsider,
        "dave has no role in the public repository"
    );
    let carols = OwnerLockFilter {
        holder: Some(user("carol")),
        ..Default::default()
    };
    assert!(
        w.listed("dave", &carols).await.is_empty(),
        "a holder filter would name the holder to an outsider"
    );
}

#[tokio::test]
async fn pages_follow_the_cursor_and_a_bad_cursor_is_refused() {
    let w = world().await;
    let alice = session("alice");
    let all = OwnerLockFilter::default();
    let mut after = None;
    let mut seen = Vec::new();
    loop {
        let (found, next) = w
            .repos
            .owner_locks(&alice, &user("alice"), &all, after.as_deref(), 3)
            .await
            .unwrap();
        seen.extend(found.into_iter().map(|l| l.lock.path.to_string()));
        match next {
            Some(n) => after = Some(n),
            None => break,
        }
    }
    assert_eq!(seen, ["Content/a", "Content/b", "Content/d", "Content/c"]);
    assert_eq!(after.as_deref(), Some("alice/open/Content/d"));
    let err = w
        .repos
        .owner_locks(&alice, &user("alice"), &all, Some("alice"), 3)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
}

#[tokio::test]
async fn a_forced_release_goes_where_the_caller_may_and_reports_the_rest() {
    let w = world().await;
    let bob = session("bob");
    let carols = OwnerLockFilter {
        holder: Some(user("carol")),
        ..Default::default()
    };
    for (filter, reason) in [(&carols, " "), (&OwnerLockFilter::default(), "away")] {
        let err = w
            .repos
            .force_unlock_owner_locks(&bob, &user("alice"), filter, reason)
            .await
            .unwrap_err();
        assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    }

    let old = OwnerLockFilter {
        older_than: Some(Duration::hours(1)),
        ..Default::default()
    };
    let done = w
        .repos
        .force_unlock_owner_locks(&bob, &user("alice"), &old, "left the team")
        .await
        .unwrap();
    let released: Vec<_> = done
        .released
        .iter()
        .map(|l| format!("{}/{}", l.repo.name, l.lock.path))
        .collect();
    assert_eq!(released, ["tools/Content/c"], "bob administers tools only");
    let refused: Vec<_> = done
        .refused
        .iter()
        .map(|r| format!("{}/{} {}", r.repo.name, r.path, r.error.code()))
        .collect();
    assert_eq!(
        refused,
        ["game/Content/a forbidden", "game/Content/b forbidden"],
        "a writer may not force; the public repository where bob has no role is not considered"
    );

    let alice = session("alice");
    let done = w
        .repos
        .force_unlock_owner_locks(&alice, &user("alice"), &carols, "on leave")
        .await
        .unwrap();
    assert_eq!(done.released.len(), 2);
    assert!(done.refused.is_empty());
    assert_eq!(
        w.listed("alice", &OwnerLockFilter::default()).await,
        ["game/Content/a bob"]
    );
    for (name, file) in [("game", "Content/b"), ("open", "Content/d")] {
        let open = w.repos.open("alice", name).await.unwrap();
        let log = w
            .audit
            .list(
                &pyn_core::AuditScope::Repo(open.record.id.clone()),
                &AuditQuery {
                    limit: 100,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let forced = log
            .iter()
            .find(|e| e.action == AuditAction::ForceUnlock)
            .unwrap();
        assert_eq!(forced.path.as_ref().map(|p| p.as_str()), Some(file));
        assert!(forced.detail.contains("on leave"), "{}", forced.detail);
    }
}
