//! Per-owner limits and usage: opt-in, enforced with distinct errors, set by administrators, visible to the owner.

use std::collections::BTreeSet;
use std::sync::Arc;

use chrono::{TimeZone, Utc};
use pyn_core::memory::{
    MemoryAccessStore, MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore,
};
use pyn_core::{
    AccessConfig, AccessService, AuditAction, AuditQuery, AuditScope, AuditStore, Credential,
    Identity, Limits, LimitsChange, ManualClock, OrgRole, PynError, Registration, RegistrationMode,
    RepoPath, Repositories, Rules, ServiceScope, UserId,
};

struct World {
    repos: Repositories,
    access: Arc<AccessService>,
    audit: Arc<MemoryAuditStore>,
}

fn world_with(default_limits: Limits) -> World {
    world_configured(AccessConfig {
        default_limits,
        ..AccessConfig::default()
    })
}

fn world_configured(config: AccessConfig) -> World {
    let clock = Arc::new(ManualClock::new(
        Utc.with_ymd_and_hms(2026, 10, 8, 9, 0, 0).unwrap(),
    ));
    let audit = Arc::new(MemoryAuditStore::new());
    let meta = Arc::new(MemoryMetadataStore::new());
    let objects = Arc::new(MemoryObjectStore::new());
    let access = Arc::new(
        AccessService::new(
            Arc::new(MemoryAccessStore::new()),
            clock.clone(),
            Arc::new(pyn_core::MemoryLimitEvents::new()),
        )
        .with_config(AccessConfig {
            registration: RegistrationMode::Open,
            require_email_verification: false,
            ..config
        })
        .with_registry(meta.clone())
        .with_audit(audit.clone()),
    );
    let repos = Repositories::new(
        meta,
        objects.clone(),
        audit.clone(),
        access.clone(),
        clock,
        Rules::from_toml("[meta]\ndefault = \"shared\"\n").unwrap(),
    );
    World {
        repos,
        access,
        audit,
    }
}

fn world() -> World {
    world_with(Limits::default())
}

async fn signup(w: &World, name: &str) {
    w.access
        .register(Registration::new(name, "correct horse battery"))
        .await
        .unwrap();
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

async fn admin(w: &World) -> Identity {
    w.access.admin_for_tests(&user("root")).await.unwrap();
    session("root")
}

async fn service(w: &World, scopes: &[ServiceScope]) -> Identity {
    let root = admin(w).await;
    let (_, secret) = w
        .access
        .create_service_credential(
            &root,
            "billing",
            scopes.iter().copied().collect::<BTreeSet<_>>(),
        )
        .await
        .unwrap();
    w.access.identify(&secret).await.unwrap()
}

fn change(
    repos: Option<Option<u64>>,
    members: Option<Option<u64>>,
    bytes: Option<Option<u64>>,
) -> LimitsChange {
    LimitsChange {
        repositories: repos,
        members,
        owned_orgs: None,
        storage_bytes: bytes,
    }
}

async fn create(w: &World, who: &str, name: &str) -> Result<pyn_core::RepoRecord, PynError> {
    w.repos
        .create(&session(who), &user(who), name, None, None)
        .await
}

async fn checkin(w: &World, who: &str, repo: &str, path: &str, body: &str) -> Result<(), PynError> {
    let open = w.repos.open(who, repo).await.unwrap();
    let principal = w
        .access
        .principal_in(&open.record.id, &session(who))
        .await
        .unwrap();
    let content = open
        .service
        .upload_blob(body.as_bytes().to_vec())
        .await
        .unwrap();
    open.service
        .checkin(
            &principal,
            &RepoPath::new(path).unwrap(),
            content,
            None,
            "m".into(),
        )
        .await
        .map(|_| ())
}

#[tokio::test]
async fn with_no_limits_configured_nothing_is_limited() {
    let w = world();
    for i in 0..12 {
        create(&w, "alice", &format!("r{i}")).await.unwrap();
    }
    checkin(&w, "alice", "r0", "big.bin", &"x".repeat(100_000))
        .await
        .unwrap();
    w.access
        .create_org(&session("alice"), "acme")
        .await
        .unwrap();
    for i in 0..20 {
        let name = format!("u{i}");
        signup(&w, &name).await;
        w.access
            .add_org_member(
                &session("alice"),
                &user("acme"),
                &user(&name),
                OrgRole::Member,
            )
            .await
            .unwrap();
        w.access
            .accept_org_invitation(&session(&name), &user("acme"))
            .await
            .unwrap();
    }

    let report = w
        .repos
        .owner_report(&session("alice"), &user("alice"))
        .await
        .unwrap();
    assert_eq!(report.limits.effective, Limits::default());
    assert_eq!(report.limits.own, Limits::default());
    assert_eq!(report.usage.repositories, 12);
    assert_eq!(report.usage.stored_bytes, 100_000);
    assert_eq!(report.usage.members, None);
    let org = w
        .repos
        .owner_report(&session("alice"), &user("acme"))
        .await
        .unwrap();
    assert_eq!(org.usage.members, Some(21));
    assert!(
        w.access
            .list_owner_limits(&admin(&w).await)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(w.access.default_limits(), Limits::default());
}

#[tokio::test]
async fn the_repository_limit_stops_creation_and_shrinking_deletes_nothing() {
    let w = world();
    let root = admin(&w).await;
    create(&w, "alice", "one").await.unwrap();
    create(&w, "alice", "two").await.unwrap();
    w.access
        .set_owner_limits(&root, &user("alice"), change(Some(Some(3)), None, None))
        .await
        .unwrap();
    create(&w, "alice", "three").await.unwrap();
    let err = create(&w, "alice", "four").await.unwrap_err();
    assert!(
        matches!(err, PynError::RepoLimitReached { limit: 3, .. }),
        "{err}"
    );
    assert_eq!(err.code(), "repo_limit_reached");
    create(&w, "bob", "one").await.unwrap();

    w.access
        .set_owner_limits(&root, &user("alice"), change(Some(Some(1)), None, None))
        .await
        .unwrap();
    assert_eq!(
        w.repos
            .list(&session("alice"), None, None, None, 200)
            .await
            .unwrap()
            .0
            .len(),
        3
    );
    assert!(matches!(
        create(&w, "alice", "four").await.unwrap_err(),
        PynError::RepoLimitReached { limit: 1, .. }
    ));
    let open = w.repos.open("alice", "one").await.unwrap();
    w.repos
        .delete(&session("alice"), &open.record)
        .await
        .unwrap();
    for name in ["two", "three"] {
        let open = w.repos.open("alice", name).await.unwrap();
        w.repos
            .delete(&session("alice"), &open.record)
            .await
            .unwrap();
    }
    create(&w, "alice", "again").await.unwrap();

    w.access
        .set_owner_limits(&root, &user("alice"), change(Some(None), None, None))
        .await
        .unwrap();
    create(&w, "alice", "unbounded").await.unwrap();
}

#[tokio::test]
async fn the_server_default_applies_until_an_owner_has_its_own() {
    let w = world_with(Limits {
        repositories: Some(1),
        members: None,
        owned_orgs: None,
        storage_bytes: Some(10),
    });
    let root = admin(&w).await;
    create(&w, "alice", "one").await.unwrap();
    assert!(matches!(
        create(&w, "alice", "two").await.unwrap_err(),
        PynError::RepoLimitReached { limit: 1, .. }
    ));
    let view = w
        .access
        .owner_limits(&session("alice"), &user("alice"))
        .await
        .unwrap();
    assert_eq!(view.own, Limits::default());
    assert_eq!(view.effective.repositories, Some(1));

    w.access
        .set_owner_limits(&root, &user("alice"), change(Some(Some(5)), None, None))
        .await
        .unwrap();
    create(&w, "alice", "two").await.unwrap();
    let view = w
        .access
        .owner_limits(&session("alice"), &user("alice"))
        .await
        .unwrap();
    assert_eq!(view.own.repositories, Some(5));
    assert_eq!(
        view.effective.storage_bytes,
        Some(10),
        "unset fields keep the default"
    );

    let err = checkin(&w, "alice", "one", "a.bin", "12345678901")
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            PynError::StorageLimitReached {
                limit: 10,
                used: 0,
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(err.code(), "storage_limit_reached");
}

#[tokio::test]
async fn storage_is_capped_per_owner_across_repositories_and_never_shrunk() {
    let w = world();
    let root = admin(&w).await;
    create(&w, "alice", "one").await.unwrap();
    create(&w, "alice", "two").await.unwrap();
    checkin(&w, "alice", "one", "a", "123456").await.unwrap();
    w.access
        .set_owner_limits(&root, &user("alice"), change(None, None, Some(Some(10))))
        .await
        .unwrap();
    assert!(matches!(
        checkin(&w, "alice", "two", "b", "abcdefg")
            .await
            .unwrap_err(),
        PynError::StorageLimitReached {
            limit: 10,
            used: 6,
            ..
        }
    ));
    checkin(&w, "alice", "two", "b", "abcd").await.unwrap();

    w.access
        .set_owner_limits(&root, &user("alice"), change(None, None, Some(Some(1))))
        .await
        .unwrap();
    let report = w.repos.owner_report(&root, &user("alice")).await.unwrap();
    assert_eq!(
        report.usage.stored_bytes, 10,
        "lowering the cap removes nothing"
    );
    assert!(checkin(&w, "alice", "two", "c", "zz").await.is_err());
    let per_repo: Vec<_> = report
        .repositories
        .iter()
        .map(|(r, u)| (r.address(), u.stored_bytes, u.files))
        .collect();
    assert_eq!(
        per_repo,
        [("alice/one".into(), 6, 1), ("alice/two".into(), 4, 1)]
    );
}

#[tokio::test]
async fn an_organization_member_limit_applies_to_organizations_only() {
    let w = world();
    let root = admin(&w).await;
    for name in ["bob", "carol"] {
        signup(&w, name).await;
    }
    w.access
        .create_org(&session("alice"), "acme")
        .await
        .unwrap();
    w.access
        .set_owner_limits(&root, &user("acme"), change(None, Some(Some(3)), None))
        .await
        .unwrap();
    w.access
        .add_org_member(
            &session("alice"),
            &user("acme"),
            &user("bob"),
            OrgRole::Member,
        )
        .await
        .unwrap();
    w.access
        .accept_org_invitation(&session("bob"), &user("acme"))
        .await
        .unwrap();
    w.access
        .add_org_member(
            &session("alice"),
            &user("acme"),
            &user("carol"),
            OrgRole::Member,
        )
        .await
        .unwrap();
    w.access
        .set_owner_limits(&root, &user("acme"), change(None, Some(Some(2)), None))
        .await
        .unwrap();
    let err = w
        .access
        .accept_org_invitation(&session("carol"), &user("acme"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::MemberLimitReached { limit: 2, .. }),
        "{err}"
    );
    assert_eq!(err.code(), "member_limit_reached");

    let err = w
        .access
        .set_owner_limits(&root, &user("alice"), change(None, Some(Some(2)), None))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    let user_view = w
        .access
        .owner_limits(&session("alice"), &user("alice"))
        .await
        .unwrap();
    assert_eq!(user_view.effective.members, None);
}

#[tokio::test]
async fn an_invitation_that_could_not_be_accepted_is_refused() {
    let w = world();
    let root = admin(&w).await;
    for name in ["bob", "carol"] {
        signup(&w, name).await;
    }
    let (alice, acme) = (session("alice"), user("acme"));
    w.access.create_org(&alice, "acme").await.unwrap();
    w.access
        .set_owner_limits(&root, &acme, change(None, Some(Some(2)), None))
        .await
        .unwrap();
    let invite = |name: &'static str| {
        let (access, alice, acme) = (w.access.clone(), alice.clone(), acme.clone());
        async move {
            access
                .add_org_member(&alice, &acme, &user(name), OrgRole::Member)
                .await
        }
    };
    invite("bob").await.unwrap();
    let err = invite("carol").await.unwrap_err();
    assert_eq!(err.code(), "member_limit_reached", "{err}");
    assert!(
        w.access
            .my_org_invitations(&session("carol"))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn limits_are_validated_and_unknown_owners_are_refused() {
    let w = world();
    let root = admin(&w).await;
    signup(&w, "alice").await;
    let err = w
        .access
        .set_owner_limits(
            &root,
            &user("alice"),
            change(Some(Some(u64::MAX)), None, None),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    let err = w
        .access
        .set_owner_limits(&root, &user("ghost"), change(Some(Some(1)), None, None))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::UserNotFound(_)), "{err}");
    w.access
        .set_owner_limits(&root, &user("alice"), change(Some(Some(0)), None, None))
        .await
        .unwrap();
    assert!(matches!(
        create(&w, "alice", "x").await.unwrap_err(),
        PynError::RepoLimitReached { limit: 0, .. }
    ));
}

#[tokio::test]
async fn only_administrators_and_scoped_service_credentials_change_limits() {
    let w = world();
    let root = admin(&w).await;
    w.access
        .create_org(&session("alice"), "acme")
        .await
        .unwrap();
    let set = |who: Identity| {
        let access = w.access.clone();
        async move {
            access
                .set_owner_limits(&who, &user("alice"), change(Some(Some(9)), None, None))
                .await
        }
    };
    assert!(matches!(
        set(session("alice")).await.unwrap_err(),
        PynError::ServerAdminRequired
    ));
    let wrong = service(&w, &[ServiceScope::ManageAccounts]).await;
    assert!(matches!(
        set(wrong).await.unwrap_err(),
        PynError::ServiceScopeRequired(ServiceScope::ManageLimits)
    ));
    w.access
        .revoke_service_credential(&root, "billing")
        .await
        .unwrap();
    let billing = service_named(&w, "limits", &[ServiceScope::ManageLimits]).await;
    set(billing.clone()).await.unwrap();
    set(root.clone()).await.unwrap();
    assert_eq!(w.access.list_owner_limits(&billing).await.unwrap().len(), 1);
}

async fn service_named(w: &World, name: &str, scopes: &[ServiceScope]) -> Identity {
    let root = admin(w).await;
    let (_, secret) = w
        .access
        .create_service_credential(&root, name, scopes.iter().copied().collect::<BTreeSet<_>>())
        .await
        .unwrap();
    w.access.identify(&secret).await.unwrap()
}

#[tokio::test]
async fn limits_and_usage_are_visible_to_the_owner_and_to_administrators_only() {
    let w = world();
    let root = admin(&w).await;
    signup(&w, "bob").await;
    w.access
        .create_org(&session("alice"), "acme")
        .await
        .unwrap();
    w.access
        .add_org_member(
            &session("alice"),
            &user("acme"),
            &user("bob"),
            OrgRole::Member,
        )
        .await
        .unwrap();
    w.access
        .accept_org_invitation(&session("bob"), &user("acme"))
        .await
        .unwrap();
    w.access
        .set_owner_limits(&root, &user("acme"), change(Some(Some(4)), None, None))
        .await
        .unwrap();

    let seen = w
        .access
        .owner_limits(&session("alice"), &user("acme"))
        .await
        .unwrap();
    assert_eq!(seen.effective.repositories, Some(4));
    for outsider in ["bob", "mallory"] {
        let err = w
            .access
            .owner_limits(&session(outsider), &user("acme"))
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                PynError::NotOrgOwner(_) | PynError::NotNamespaceOwner(_)
            ),
            "{outsider}: {err}"
        );
    }
    let err = w
        .access
        .owner_limits(&session("bob"), &user("alice"))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::NotNamespaceOwner(_)), "{err}");
    w.access.owner_limits(&root, &user("acme")).await.unwrap();

    let reader = service_named(&w, "reader", &[ServiceScope::ManageLimits]).await;
    w.repos.owner_report(&reader, &user("acme")).await.unwrap();
    let blind = service_named(&w, "blind", &[ServiceScope::ManageAccounts]).await;
    assert!(w.repos.owner_report(&blind, &user("acme")).await.is_err());
}

#[tokio::test]
async fn changes_are_recorded_in_the_server_and_organization_logs() {
    let w = world();
    let root = admin(&w).await;
    w.access
        .create_org(&session("alice"), "acme")
        .await
        .unwrap();
    w.access
        .set_owner_limits(
            &root,
            &user("acme"),
            change(Some(Some(4)), None, Some(Some(1000))),
        )
        .await
        .unwrap();
    w.access
        .set_owner_limits(&root, &user("alice"), change(Some(Some(2)), None, None))
        .await
        .unwrap();
    let query = AuditQuery {
        limit: 10,
        ..Default::default()
    };
    let server = w.audit.list(&AuditScope::Server, &query).await.unwrap();
    let limit_events: Vec<_> = server
        .iter()
        .filter(|e| e.action == AuditAction::OwnerLimitsChanged)
        .map(|e| (e.actor.to_string(), e.detail.clone()))
        .collect();
    assert_eq!(
        limit_events,
        [
            (
                "root".into(),
                "alice: repositories 2, members default, owned organizations default, storage bytes default".into()
            ),
            (
                "root".into(),
                "acme: repositories 4, members default, owned organizations default, storage bytes 1000".into()
            ),
        ]
    );
    let org = w
        .audit
        .list(&AuditScope::Org(user("acme")), &query)
        .await
        .unwrap();
    assert!(
        org.iter()
            .any(|e| e.action == AuditAction::OwnerLimitsChanged)
    );
    let alice = w
        .audit
        .list(&AuditScope::Org(user("alice")), &query)
        .await
        .unwrap();
    assert!(alice.is_empty(), "a user has no log of their own");
}

#[tokio::test]
async fn limits_and_usage_answer_alike_for_a_missing_a_user_and_an_organization() {
    let w = world();
    let root = admin(&w).await;
    signup(&w, "bob").await;
    signup(&w, "carol").await;
    w.access
        .create_org(&session("alice"), "acme")
        .await
        .unwrap();
    let mallory = session("mallory");
    let describe =
        |name: &str, err: PynError| (err.code(), err.to_string().replace(name, "<owner>"));
    let mut seen = Vec::new();
    for name in ["ghost", "carol", "acme"] {
        let a = w.access.owner_limits(&mallory, &user(name)).await;
        let b = w.access.require_limits_view(&mallory, &user(name)).await;
        seen.push(describe(name, a.unwrap_err()));
        seen.push(describe(name, b.unwrap_err()));
    }
    assert!(seen.windows(2).all(|p| p[0] == p[1]), "{seen:?}");
    assert_eq!(seen[0].0, "not_namespace_owner");

    let err = w
        .access
        .owner_limits(&root, &user("ghost"))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::UserNotFound(_)), "{err}");
    let err = w
        .access
        .owner_limits(&session("bob"), &user("ghost"))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::NotNamespaceOwner(_)), "{err}");
    w.access
        .owner_limits(&session("carol"), &user("carol"))
        .await
        .unwrap();
}

fn token_of(
    name: &str,
    permissions: &[pyn_core::Permission],
    repos: Vec<pyn_core::RepoId>,
) -> Identity {
    Identity {
        user: user(name),
        credential: Credential::Token(pyn_core::fixtures::token_record(
            "aaaaaaaaaaaa",
            name,
            permissions,
            repos,
            Utc::now(),
        )),
    }
}

#[tokio::test]
async fn owner_limits_and_usage_need_a_full_scope_credential() {
    use pyn_core::Permission;
    let w = world();
    let root = admin(&w).await;
    signup(&w, "bob").await;
    w.access
        .create_org(&session("alice"), "acme")
        .await
        .unwrap();
    w.access
        .add_org_member(
            &session("alice"),
            &user("acme"),
            &user("bob"),
            OrgRole::Member,
        )
        .await
        .unwrap();
    w.access
        .accept_org_invitation(&session("bob"), &user("acme"))
        .await
        .unwrap();
    create(&w, "alice", "vault").await.unwrap();
    let open = create(&w, "alice", "game").await.unwrap();
    let org_repo = w
        .repos
        .create(&session("alice"), &user("acme"), "plans", None, None)
        .await
        .unwrap();

    let full = sign_in_of("alice");
    let scoped = token_of("alice", &Permission::ALL, vec![open.id.clone()]);
    let reader = token_of("alice", &[Permission::Read], vec![]);
    let org_owner_scoped = token_of("alice", &Permission::ALL, vec![org_repo.id.clone()]);
    let org_member_scoped = token_of("bob", &Permission::ALL, vec![org_repo.id.clone()]);

    let report = w.repos.owner_report(&full, &user("alice")).await.unwrap();
    let names: Vec<_> = report
        .repositories
        .iter()
        .map(|(r, _)| r.address())
        .collect();
    assert_eq!(names, ["alice/game", "alice/vault"]);
    w.repos
        .owner_report(&session("alice"), &user("alice"))
        .await
        .unwrap();
    w.repos.owner_report(&full, &user("acme")).await.unwrap();
    w.repos.owner_report(&root, &user("alice")).await.unwrap();
    w.repos
        .owner_report(&sign_in_of("root"), &user("alice"))
        .await
        .unwrap();

    for (who, owner) in [
        (&scoped, "alice"),
        (&reader, "alice"),
        (&org_owner_scoped, "acme"),
        (&org_member_scoped, "acme"),
        (&scoped, "nobody"),
    ] {
        let err = w.repos.owner_report(who, &user(owner)).await.unwrap_err();
        assert!(
            matches!(err, PynError::Forbidden(_) | PynError::FullSignInRequired),
            "{owner}: {err}"
        );
        assert_eq!(err.code(), "forbidden");
        let err = w.access.owner_limits(who, &user(owner)).await.unwrap_err();
        assert!(
            matches!(err, PynError::Forbidden(_) | PynError::FullSignInRequired),
            "{owner}: {err}"
        );
    }

    let blind = service_named(&w, "blind", &[ServiceScope::ManageFreeze]).await;
    assert!(w.repos.owner_report(&blind, &user("alice")).await.is_err());
    let seer = service_named(&w, "seer", &[ServiceScope::ManageLimits]).await;
    w.repos.owner_report(&seer, &user("alice")).await.unwrap();
}

fn sign_in_of(name: &str) -> Identity {
    Identity {
        user: user(name),
        credential: Credential::Token(pyn_core::fixtures::sign_in_record(
            "aaaaaaaaaaaa",
            name,
            Utc::now(),
        )),
    }
}

fn owned_orgs(n: u64) -> LimitsChange {
    LimitsChange {
        owned_orgs: Some(Some(n)),
        ..LimitsChange::default()
    }
}

async fn set_owned_orgs(w: &World, owner: &str, n: u64) {
    let root = admin(w).await;
    w.access
        .set_owner_limits(&root, &user(owner), owned_orgs(n))
        .await
        .unwrap();
}

fn is_owned_cap(err: &PynError, limit: u64) -> bool {
    matches!(err, PynError::OwnedOrgLimitReached { limit: l, .. } if *l == limit)
}

#[tokio::test]
async fn creating_an_organization_stops_at_the_owned_organization_limit() {
    let w = world();
    signup(&w, "alice").await;
    set_owned_orgs(&w, "alice", 1).await;
    w.access
        .create_org(&session("alice"), "first")
        .await
        .unwrap();
    let err = w
        .access
        .create_org(&session("alice"), "second")
        .await
        .unwrap_err();
    assert!(is_owned_cap(&err, 1), "{err}");
    assert_eq!(err.code(), "owned_org_limit_reached");
    assert!(
        err.to_string()
            .contains("alice may own at most 1 organization"),
        "{err}"
    );
    assert!(
        w.access.org(&user("second")).await.is_err(),
        "nothing left behind"
    );

    let root = admin(&w).await;
    let err = w
        .access
        .admin_create_org(&root, "third", &user("alice"))
        .await
        .unwrap_err();
    assert!(
        is_owned_cap(&err, 1),
        "an administrator creating for the user counts: {err}"
    );

    let view = w
        .repos
        .owner_report(&session("alice"), &user("alice"))
        .await
        .unwrap();
    assert_eq!(view.usage.owned_orgs, Some(1));
    assert_eq!(view.limits.effective.owned_orgs, Some(1));
}

#[tokio::test]
async fn becoming_an_owner_counts_and_membership_alone_does_not() {
    let w = world();
    for name in ["alice", "bob"] {
        signup(&w, name).await;
    }
    set_owned_orgs(&w, "bob", 1).await;
    w.access.create_org(&session("bob"), "mine").await.unwrap();
    w.access
        .create_org(&session("alice"), "acme")
        .await
        .unwrap();

    w.access
        .add_org_member(
            &session("alice"),
            &user("acme"),
            &user("bob"),
            OrgRole::Member,
        )
        .await
        .unwrap();
    w.access
        .accept_org_invitation(&session("bob"), &user("acme"))
        .await
        .unwrap();
    let err = w
        .access
        .set_org_member_role(
            &session("alice"),
            &user("acme"),
            &user("bob"),
            OrgRole::Owner,
        )
        .await
        .unwrap_err();
    assert!(
        is_owned_cap(&err, 1),
        "a promotion is a transfer of ownership: {err}"
    );

    w.access
        .create_org(&session("alice"), "other")
        .await
        .unwrap();
    w.access
        .add_org_member(
            &session("alice"),
            &user("other"),
            &user("bob"),
            OrgRole::Owner,
        )
        .await
        .unwrap();
    let err = w
        .access
        .accept_org_invitation(&session("bob"), &user("other"))
        .await
        .unwrap_err();
    assert!(is_owned_cap(&err, 1), "{err}");
    assert_eq!(
        w.access
            .my_org_invitations(&session("bob"))
            .await
            .unwrap()
            .len(),
        1,
        "the invitation stays"
    );

    set_owned_orgs(&w, "bob", 2).await;
    w.access
        .accept_org_invitation(&session("bob"), &user("other"))
        .await
        .unwrap();
}

#[tokio::test]
async fn lowering_the_owned_organization_limit_deletes_nothing() {
    let w = world();
    signup(&w, "alice").await;
    for name in ["org-a", "org-b", "org-c"] {
        w.access.create_org(&session("alice"), name).await.unwrap();
    }
    set_owned_orgs(&w, "alice", 1).await;
    assert_eq!(w.access.orgs_of(&user("alice")).await.unwrap().len(), 3);
    let err = w
        .access
        .create_org(&session("alice"), "org-d")
        .await
        .unwrap_err();
    assert!(is_owned_cap(&err, 1), "{err}");
}

#[tokio::test]
async fn the_server_default_applies_to_owned_organizations_and_administrators_are_exempt() {
    let defaults = Limits {
        owned_orgs: Some(1),
        ..Limits::default()
    };
    let w = world_with(defaults);
    signup(&w, "alice").await;
    w.access
        .create_org(&session("alice"), "first")
        .await
        .unwrap();
    assert!(
        w.access
            .create_org(&session("alice"), "second")
            .await
            .is_err()
    );
    let root = admin(&w).await;
    for name in ["r1", "r2", "r3"] {
        w.access.create_org(&root, name).await.unwrap();
    }

    let capped = world_configured(AccessConfig {
        default_limits: defaults,
        owned_orgs_cap_admins: true,
        ..AccessConfig::default()
    });
    let root = admin(&capped).await;
    capped.access.create_org(&root, "r1").await.unwrap();
    let err = capped.access.create_org(&root, "r2").await.unwrap_err();
    assert!(
        is_owned_cap(&err, 1),
        "the setting applies it to administrators: {err}"
    );
}

#[tokio::test]
async fn an_owned_organization_limit_applies_to_users_only() {
    let w = world();
    let root = admin(&w).await;
    signup(&w, "alice").await;
    w.access
        .create_org(&session("alice"), "acme")
        .await
        .unwrap();
    let err = w
        .access
        .set_owner_limits(&root, &user("acme"), owned_orgs(1))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    let set = w
        .access
        .set_owner_limits(&root, &user("alice"), owned_orgs(2))
        .await
        .unwrap();
    assert_eq!(set.own.owned_orgs, Some(2));
    let org_view = w
        .access
        .owner_limits(&session("alice"), &user("acme"))
        .await
        .unwrap();
    assert_eq!(org_view.effective.owned_orgs, None);
    let cleared = w
        .access
        .set_owner_limits(
            &root,
            &user("alice"),
            LimitsChange {
                owned_orgs: Some(None),
                ..LimitsChange::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(cleared.own.owned_orgs, None);
}

async fn grouped(w: &World, name: &str, members: &[&str], bytes: Option<u64>) {
    let root = admin(w).await;
    w.access.create_resource_owner(&root, name).await.unwrap();
    for member in members {
        w.access
            .add_to_resource_owner(&root, name, &user(member))
            .await
            .unwrap();
    }
    if bytes.is_some() {
        w.access
            .set_resource_owner_limit(&root, name, bytes)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn members_of_a_resource_owner_share_one_storage_limit() {
    let w = world();
    for name in ["alice", "bob"] {
        signup(&w, name).await;
        create(&w, name, "game").await.unwrap();
    }
    grouped(&w, "studio", &["alice", "bob"], Some(10)).await;
    checkin(&w, "alice", "game", "a", "123456").await.unwrap();
    let err = checkin(&w, "bob", "game", "b", "12345").await.unwrap_err();
    assert_eq!(err.code(), "storage_limit_reached");
    assert!(
        err.to_string()
            .contains("resource owner studio may store at most 10 bytes on this server and uses 6"),
        "{err}"
    );
    checkin(&w, "bob", "game", "b", "1234").await.unwrap();

    let root = admin(&w).await;
    let report = w
        .repos
        .resource_owner_report(&root, "Studio")
        .await
        .unwrap();
    assert_eq!(report.usage.stored_bytes, 10);
    let each: Vec<_> = report
        .members
        .iter()
        .map(|(o, _, u)| (o.to_string(), u.stored_bytes))
        .collect();
    assert_eq!(each, [("alice".into(), 6), ("bob".into(), 4)]);

    let view = w
        .repos
        .owner_report(&session("bob"), &user("bob"))
        .await
        .unwrap();
    assert_eq!(view.limits.resource_owner.unwrap().name, "studio");
    assert_eq!(view.resource_owner_usage.unwrap().stored_bytes, 10);
}

#[tokio::test]
async fn the_stricter_of_the_owner_and_resource_owner_limit_refuses() {
    let w = world();
    let root = admin(&w).await;
    for name in ["alice", "bob"] {
        signup(&w, name).await;
        create(&w, name, "game").await.unwrap();
    }
    grouped(&w, "studio", &["alice", "bob"], Some(100)).await;
    w.access
        .set_owner_limits(&root, &user("bob"), change(None, None, Some(Some(3))))
        .await
        .unwrap();
    let err = checkin(&w, "bob", "game", "b", "1234").await.unwrap_err();
    assert!(
        err.to_string().contains("bob may store at most 3 bytes"),
        "the owner's own limit is named: {err}"
    );
    w.access
        .set_resource_owner_limit(&root, "studio", Some(2))
        .await
        .unwrap();
    w.access
        .set_owner_limits(&root, &user("bob"), change(None, None, Some(None)))
        .await
        .unwrap();
    let err = checkin(&w, "bob", "game", "b", "123").await.unwrap_err();
    assert!(
        err.to_string().contains("resource owner studio"),
        "the group's limit is named: {err}"
    );
    w.access
        .set_resource_owner_limit(&root, "studio", None)
        .await
        .unwrap();
    checkin(&w, "bob", "game", "b", "123").await.unwrap();
}

#[tokio::test]
async fn a_resource_owner_limit_below_current_use_deletes_nothing() {
    let w = world();
    let root = admin(&w).await;
    for name in ["alice", "bob"] {
        signup(&w, name).await;
        create(&w, name, "game").await.unwrap();
    }
    checkin(&w, "alice", "game", "a", "123456").await.unwrap();
    grouped(&w, "studio", &["alice", "bob"], Some(1)).await;
    let report = w
        .repos
        .resource_owner_report(&root, "studio")
        .await
        .unwrap();
    assert_eq!(
        report.usage.stored_bytes, 6,
        "moving in counts what is there"
    );
    assert!(checkin(&w, "bob", "game", "b", "1").await.is_err());
    let err = checkin(&w, "alice", "game", "a2", "xyz").await.unwrap_err();
    assert_eq!(err.code(), "storage_limit_reached");
}

#[tokio::test]
async fn resource_owners_are_managed_by_operators_only_and_deletion_needs_an_empty_group() {
    let w = world();
    let root = admin(&w).await;
    signup(&w, "alice").await;
    w.access
        .create_org(&session("alice"), "acme")
        .await
        .unwrap();

    let err = w
        .access
        .create_resource_owner(&session("alice"), "studio")
        .await
        .unwrap_err();
    assert_eq!(err.code(), "server_admin_required");
    let narrow = service(&w, &[ServiceScope::ManageFreeze]).await;
    let err = w.access.list_resource_owners(&narrow).await.unwrap_err();
    assert_eq!(err.code(), "service_scope_required");
    w.access
        .create_resource_owner(&root, "Studio")
        .await
        .unwrap();
    let err = w
        .access
        .create_resource_owner(&root, "studio")
        .await
        .unwrap_err();
    assert_eq!(err.code(), "resource_owner_exists");
    let err = w
        .access
        .create_resource_owner(&root, "a b")
        .await
        .unwrap_err();
    assert_eq!(err.code(), "invalid_request");

    w.access
        .add_to_resource_owner(&root, "studio", &user("acme"))
        .await
        .unwrap();
    w.access
        .add_to_resource_owner(&root, "studio", &user("alice"))
        .await
        .unwrap();
    let err = w
        .access
        .add_to_resource_owner(&root, "studio", &user("ghost"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "user_not_found");
    let err = w
        .access
        .delete_resource_owner(&root, "studio")
        .await
        .unwrap_err();
    assert_eq!(err.code(), "resource_owner_not_empty");

    assert!(
        w.access
            .remove_from_resource_owner(&root, "studio", &user("alice"))
            .await
            .unwrap()
    );
    assert!(
        !w.access
            .remove_from_resource_owner(&root, "studio", &user("alice"))
            .await
            .unwrap()
    );
    w.access
        .delete_org(&session("alice"), &user("acme"))
        .await
        .unwrap();
    w.access
        .delete_resource_owner(&root, "studio")
        .await
        .unwrap();
    assert!(
        w.access
            .list_resource_owners(&root)
            .await
            .unwrap()
            .is_empty()
    );

    let log = w
        .audit
        .list(
            &AuditScope::Server,
            &AuditQuery {
                limit: 50,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let actions: BTreeSet<_> = log.iter().map(|e| e.action.as_str()).collect();
    for action in [
        "resource_owner_created",
        "resource_owner_member_set",
        "resource_owner_member_removed",
        "resource_owner_deleted",
    ] {
        assert!(actions.contains(action), "{action} in {actions:?}");
    }
}

#[tokio::test]
async fn an_owner_keeps_its_resource_owner_when_the_user_renames() {
    let w = world();
    let root = admin(&w).await;
    signup(&w, "alice").await;
    grouped(&w, "studio", &["alice"], None).await;
    w.access
        .rename_account(&session("alice"), "alicia", Some("correct horse battery"))
        .await
        .unwrap();
    let (_, members) = w.access.resource_owner(&root, "studio").await.unwrap();
    assert_eq!(members[0].0.as_str(), "alicia");
}

#[tokio::test]
async fn an_upload_that_cannot_fit_the_resource_owner_is_refused_before_it_streams() {
    let w = world();
    for name in ["alice", "bob"] {
        signup(&w, name).await;
        create(&w, name, "game").await.unwrap();
    }
    grouped(&w, "studio", &["alice", "bob"], Some(10)).await;
    checkin(&w, "alice", "game", "a", "123456").await.unwrap();
    let open = w.repos.open("bob", "game").await.unwrap();
    let err = open.service.lfs_admit(5).await.unwrap_err();
    assert_eq!(err.code(), "storage_limit_reached");
    assert!(err.to_string().contains("resource owner studio"), "{err}");
    open.service.lfs_admit(4).await.unwrap();
}
