//! A release started on a database where a newer one wrote values it does not know.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use pyn_core::{
    AccessMode, AccessService, AccessStore, AuditAction, AuditQuery, AuditScope, AuditStore,
    CreationEffect, CreationRule, CreationScope, CreationSubject, Credential, GrantLevel, Identity,
    MemberCreation, MemoryLimitEvents, MetadataStore, NewAuditEvent, OrgRole, OrgSettingsChange,
    Permission, PynError, RegistrationMode, RepoAccess, RepoId, RestrictionMode, Role,
    ServiceScope, StoredAction, SystemClock, TokenResource, UserId, Visibility, access::token,
    integrity::verify_audit,
};
use pyn_postgres::PgMetadataStore;

async fn store() -> Arc<PgMetadataStore> {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = PgMetadataStore::connect_in_scratch_schema(&url).await;
    Arc::new(store.unwrap())
}

/// Lifts the column checks a newer release would have widened.
async fn allow_new_values(store: &PgMetadataStore) {
    run(
        store,
        &[
            "ALTER TABLE memberships DROP CONSTRAINT memberships_role_check",
            "ALTER TABLE tokens DROP CONSTRAINT tokens_repo_access_check",
            "ALTER TABLE tokens DROP CONSTRAINT tokens_agent_access_check",
            "ALTER TABLE repositories DROP CONSTRAINT repositories_visibility_check",
            "ALTER TABLE repositories DROP CONSTRAINT repositories_restriction_check",
            "ALTER TABLE repo_watches DROP CONSTRAINT repo_watches_level_check",
            "ALTER TABLE org_repo_policy DROP CONSTRAINT org_repo_policy_member_creation_check",
            "ALTER TABLE org_repo_creation_rules DROP CONSTRAINT org_repo_creation_rules_kind_check",
            "ALTER TABLE org_repo_creation_rules DROP CONSTRAINT org_repo_creation_rules_effect_check",
            "ALTER TABLE org_repo_creation_rules DROP CONSTRAINT org_repo_creation_rules_scope_check",
        ],
    )
    .await;
}

async fn run(store: &PgMetadataStore, statements: &[&'static str]) {
    for statement in statements {
        sqlx::query(*statement).execute(store.pool()).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn unknown_server_settings_start_at_the_strictest_value_and_can_be_set_again() {
    let pg = store().await;
    run(
        &pg,
        &[
            "ALTER TABLE server_settings DROP CONSTRAINT server_settings_access_mode_check",
            "INSERT INTO server_settings (initialised_at, registration, access_mode) VALUES (now(), 'by_vote', 'members')",
        ],
    )
    .await;
    let events = Arc::new(MemoryLimitEvents::new());
    let access = AccessService::new(pg.clone(), Arc::new(SystemClock), events)
        .with_setup_token("0123456789abcdef0123456789abcdef")
        .unwrap();
    assert!(access.load_setup().await.unwrap());
    assert_eq!(access.access_mode(), AccessMode::Private);
    assert_eq!(access.registration_mode(), RegistrationMode::Closed);

    let old = pg.set_access_mode(AccessMode::Public).await.unwrap();
    assert_eq!(old, Some(AccessMode::Private));
    let old = pg.set_registration_mode(RegistrationMode::Open).await;
    assert_eq!(old.unwrap(), Some(Some(RegistrationMode::Closed)));
    let read = pg.server_settings().await.unwrap().unwrap();
    assert_eq!(
        (read.access_mode, read.registration),
        (AccessMode::Public, Some(RegistrationMode::Open))
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_service_credential_keeps_the_scopes_this_release_knows() {
    let pg = store().await;
    run(
        &pg,
        &["INSERT INTO service_credentials (id, name, secret_hash, scopes, created_by, created_at)
           VALUES ('0123456789ab', 'provisioner', 'x', ARRAY['manage_moons', 'manage_limits'], 'root', now())"],
    )
    .await;
    let all = pg.list_service_credentials().await.unwrap();
    let scopes: Vec<_> = all.iter().flat_map(|c| c.scopes.iter().copied()).collect();
    assert_eq!(scopes, [ServiceScope::ManageLimits]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn an_unknown_audit_action_is_listed_as_stored_and_still_verifies() {
    let pg = store().await;
    let scope = AuditScope::Repo(RepoId::new("game"));
    let at: DateTime<Utc> = "2026-01-01T00:00:00Z".parse().unwrap();
    for _ in 0..2 {
        let event = NewAuditEvent {
            at,
            actor: UserId::new("alice"),
            acting_admin: None,
            action: AuditAction::Checkout,
            path: None,
            detail: String::new(),
            times: Default::default(),
        };
        pg.record(&scope, event).await.unwrap();
    }
    let query = AuditQuery {
        limit: 10,
        ..AuditQuery::default()
    };
    let mut newest = pg.list(&scope, &query).await.unwrap().remove(0);
    newest.action = StoredAction::Other("moon_landed".into());
    sqlx::query("UPDATE audit_events SET action = 'moon_landed', hash = $2 WHERE id = $1")
        .bind(newest.id)
        .bind(newest.expected_hash(&scope))
        .execute(pg.pool())
        .await
        .unwrap();

    let mut listed = pg.list(&scope, &query).await.unwrap();
    let shown: Vec<_> = listed.iter().map(|e| e.action.to_string()).collect();
    assert_eq!(shown, ["moon_landed", "checkout"]);
    let across = pg.list_across(std::slice::from_ref(&scope), &query).await;
    assert_eq!(across.unwrap().len(), 2);
    listed.reverse();
    assert_eq!(verify_audit(&scope, &listed), []);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn an_unknown_grant_is_skipped_and_an_unknown_narrowing_value_refuses_the_token() {
    let pg = store().await;
    allow_new_values(&pg).await;
    let access = AccessService::new(
        pg.clone(),
        Arc::new(SystemClock),
        Arc::new(MemoryLimitEvents::new()),
    );
    run(
        &pg,
        &["INSERT INTO users (id, created_at) VALUES ('ann', now())"],
    )
    .await;
    let secret = "1".repeat(64);
    let hash = token::hash_secret(&secret);
    for (id, repo_access, grants, agent) in [
        (
            "aaaaaaaaaaaa",
            "all",
            "{contents:read,moons:read,locks:orbit,whole}",
            None,
        ),
        ("bbbbbbbbbbbb", "some_day", "{contents:read}", None),
        ("cccccccccccc", "all", "{contents:read}", Some("supervised")),
    ] {
        sqlx::query(
            "INSERT INTO tokens (id, user_id, name, secret_hash, owner, repo_access, grants, repos, created_at, agent_access, agent_secret_hash)
             VALUES ($1, 'ann', $1, $2, 'ann', $3, $4::text[], '{}', now(), $5, CASE WHEN $5::text IS NULL THEN NULL ELSE $2 END)",
        )
        .bind(id)
        .bind(&hash)
        .bind(repo_access)
        .bind(grants)
        .bind(agent)
        .execute(pg.pool())
        .await
        .unwrap();
    }

    let listed = pg.list_tokens(&UserId::new("ann")).await.unwrap();
    assert_eq!(listed.len(), 3);
    let token_of = |id: &str| listed.iter().find(|t| t.id.0 == id).unwrap();
    let first = token_of("aaaaaaaaaaaa");
    assert_eq!(
        first.grants,
        [(TokenResource::Contents, GrantLevel::Read)].into()
    );
    assert!(!first.unusable);
    assert_eq!(token_of("bbbbbbbbbbbb").repo_access, RepoAccess::Public);
    let identify = |id: &str| {
        let raw = format!("pyn_{id}_{secret}");
        let access = &access;
        async move { access.identify(&raw).await }
    };
    identify("aaaaaaaaaaaa").await.unwrap();
    for id in ["bbbbbbbbbbbb", "cccccccccccc"] {
        assert!(token_of(id).unusable, "{id}");
        assert!(identify(id).await.is_err(), "{id}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn an_unknown_role_or_permission_gives_nothing_and_survives_an_edit() {
    let pg = store().await;
    allow_new_values(&pg).await;
    run(
        &pg,
        &[
            "INSERT INTO users (id, kind, created_at) VALUES ('ann', 'user', now()), ('bob', 'user', now()), ('acme', 'org', now())",
            "INSERT INTO repositories (id, owner, name, visibility, lease_hours, created_at, restriction, restriction_reason, restricted_at)
             VALUES ('game', 'acme', 'game', 'internal', 8, now(), 'quarantined', 'r', now())",
            "INSERT INTO memberships (repo, user_id, role) VALUES ('game', 'ann', 'writer'), ('game', 'bob', 'curator')",
            "INSERT INTO org_members (org, user_id, role) VALUES ('acme', 'ann', 'member'), ('acme', 'bob', 'guest')",
            "INSERT INTO org_settings (org, base_role) VALUES ('acme', 'curator')",
            "INSERT INTO role_permissions (repo, role, permissions) VALUES ('game', 'writer', '{read,teleport}'), ('game', 'curator', '{manage_users}')",
            "INSERT INTO repo_watches (repo, user_id, level, updated_at) VALUES ('game', 'ann', 'digest', now())",
            "INSERT INTO teams (team_id, org, slug, name, description, created_at) VALUES ('t', 'acme', 'art', 'Art', '', now())",
            "INSERT INTO team_repo_roles (repo, org, team, role) VALUES ('game', 'acme', 'art', 'curator')",
            "INSERT INTO repo_base_roles (repo, org, role) VALUES ('game', 'acme', 'curator')",
            "INSERT INTO org_invitations (org, user_id, role, invited_by, created_at, expires_at)
             VALUES ('acme', 'bob', 'guest', 'ann', now(), now() + interval '1 day')",
            "INSERT INTO invites (id, secret_hash, repo, role, created_by, created_at, expires_at)
             VALUES ('i', 'x', 'game', 'curator', 'ann', now(), now() + interval '1 day')",
        ],
    )
    .await;
    let (game, acme) = (RepoId::new("game"), UserId::new("acme"));
    let (ann, bob) = (UserId::new("ann"), UserId::new("bob"));

    assert_eq!(
        pg.members(&game).await.unwrap(),
        [(ann.clone(), Role::Writer)]
    );
    assert_eq!(pg.role_of(&game, &bob).await.unwrap(), None);
    assert_eq!(
        pg.org_members(&acme).await.unwrap(),
        [(ann.clone(), OrgRole::Member)]
    );
    assert_eq!(pg.org_role(&acme, &bob).await.unwrap(), None);
    assert_eq!(pg.team_grants(&game).await.unwrap(), []);
    assert_eq!(pg.base_role(&game).await.unwrap(), None);
    assert_eq!(pg.org_invitations(&acme).await.unwrap(), []);
    assert_eq!(pg.list_invites(&game).await.unwrap(), []);
    assert_eq!(pg.watch_of(&game, &ann).await.unwrap(), None);
    assert_eq!(pg.watches_of(&ann).await.unwrap(), []);
    let repo = pg.get_repo(&game).await.unwrap().unwrap();
    assert_eq!(repo.visibility, Visibility::Private);
    assert_eq!(repo.restriction.unwrap().mode, RestrictionMode::Disabled);

    let held = pg.role_definitions(&game).await.unwrap();
    let expected = held.get(Role::Writer).clone();
    assert_eq!(expected, [Permission::Read].into());
    let granted = [Permission::Read, Permission::Lock].into();
    assert!(
        pg.set_role_permissions(&game, Role::Writer, &expected, granted)
            .await
            .unwrap()
    );
    let stored: Vec<String> = sqlx::query_scalar(
        "SELECT unnest(permissions) FROM role_permissions WHERE role = 'writer' ORDER BY 1",
    )
    .fetch_all(pg.pool())
    .await
    .unwrap();
    assert_eq!(stored, ["lock", "read", "teleport"]);

    let change = OrgSettingsChange {
        exclusive_read_only: Some(true),
        base_role: None,
        agent_tokens: None,
    };
    pg.set_org_settings(&acme, change, Utc::now(), None)
        .await
        .unwrap();
    let base: String = sqlx::query_scalar("SELECT base_role FROM org_settings")
        .fetch_one(pg.pool())
        .await
        .unwrap();
    assert_eq!(base, "curator");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn an_unreadable_creation_rule_never_allows() {
    let pg = store().await;
    allow_new_values(&pg).await;
    run(
        &pg,
        &[
            "INSERT INTO users (id, kind, created_at) VALUES ('acme', 'org', now())",
            "INSERT INTO org_repo_policy (org, member_creation) VALUES ('acme', 'internal')",
            "INSERT INTO org_repo_creation_rules (org, kind, subject, effect, scope) VALUES
             ('acme', 'user', 'ann', 'allow', 'galaxy'),
             ('acme', 'user', 'bob', 'ask', 'public'),
             ('acme', 'user', 'cat', 'deny', 'galaxy'),
             ('acme', 'user', 'dan', 'allow', 'both')",
        ],
    )
    .await;
    let acme = UserId::new("acme");
    let rule = |user: &str, effect, scope| CreationRule {
        subject: CreationSubject::User(UserId::new(user)),
        effect,
        scope,
    };
    let policy = pg.repo_policy(&acme).await.unwrap();
    assert_eq!(policy.base, MemberCreation::None);
    let denied = [
        rule("bob", CreationEffect::Deny, CreationScope::Public),
        rule("cat", CreationEffect::Deny, CreationScope::Both),
    ];
    let mut expected = denied.to_vec();
    expected.push(rule("dan", CreationEffect::Allow, CreationScope::Both));
    assert_eq!(policy.rules, expected);

    // A deny naming a subject kind this release does not know could be anyone.
    run(
        &pg,
        &[
            "UPDATE org_repo_policy SET member_creation = 'both'",
            "INSERT INTO org_repo_creation_rules (org, kind, subject, effect, scope) VALUES ('acme', 'guild', 'art', 'deny', 'both')",
        ],
    )
    .await;
    let policy = pg.repo_policy(&acme).await.unwrap();
    assert_eq!(policy.base, MemberCreation::None);
    assert_eq!(policy.rules, denied);
}

fn session(name: &str) -> Identity {
    Identity {
        user: UserId::new(name),
        credential: Credential::Session,
    }
}

async fn text(pg: &PgMetadataStore, query: &'static str) -> Vec<String> {
    sqlx::query_scalar(query)
        .fetch_all(pg.pool())
        .await
        .unwrap()
}

/// `ann` owns acme; `mia` administers game and is bound by rank; `cat` holds a role this release does not know.
async fn org_with_newer_roles() -> (Arc<PgMetadataStore>, AccessService) {
    let pg = store().await;
    allow_new_values(&pg).await;
    run(
        &pg,
        &[
            "INSERT INTO users (id, kind, created_at) VALUES ('ann', 'user', now()), ('mia', 'user', now()),
             ('bob', 'user', now()), ('cat', 'user', now()), ('dot', 'user', now()), ('acme', 'org', now())",
            "INSERT INTO repositories (id, owner, name, visibility, lease_hours, created_at)
             VALUES ('game', 'acme', 'game', 'private', 8, now())",
            "INSERT INTO org_members (org, user_id, role) VALUES ('acme', 'ann', 'owner'), ('acme', 'mia', 'member'),
             ('acme', 'bob', 'member'), ('acme', 'cat', 'member'), ('acme', 'dot', 'guest')",
            "INSERT INTO memberships (repo, user_id, role) VALUES ('game', 'mia', 'admin'), ('game', 'cat', 'curator')",
            "INSERT INTO teams (team_id, org, slug, name, description, created_at) VALUES ('t', 'acme', 'art', 'Art', '', now())",
            "INSERT INTO team_members (org, team, user_id) VALUES ('acme', 'art', 'cat')",
            "INSERT INTO team_repo_roles (repo, org, team, role) VALUES ('game', 'acme', 'art', 'curator')",
            "INSERT INTO repo_base_roles (repo, org, role) VALUES ('game', 'acme', 'curator')",
        ],
    )
    .await;
    let access = AccessService::new(
        pg.clone(),
        Arc::new(SystemClock),
        Arc::new(MemoryLimitEvents::new()),
    )
    .with_registry(pg.clone())
    .with_audit(pg.clone());
    (pg, access)
}

async fn audited(pg: &PgMetadataStore, scope: AuditScope) -> Vec<String> {
    let query = AuditQuery {
        limit: 100,
        ..AuditQuery::default()
    };
    let entries = pg.list(&scope, &query).await.unwrap();
    entries.into_iter().map(|e| e.detail).collect()
}

fn refused<T: std::fmt::Debug>(result: Result<T, PynError>) {
    assert!(matches!(result, Err(PynError::Forbidden(_))), "{result:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_role_with_unknown_permissions_is_given_and_changed_only_above_rank() {
    let (pg, access) = org_with_newer_roles().await;
    run(
        &pg,
        &[
            "INSERT INTO role_permissions (repo, role, permissions) VALUES ('game', 'writer', '{read,teleport}')",
        ],
    )
    .await;
    let (game, bob) = (RepoId::new("game"), UserId::new("bob"));
    let mia = access.principal_in(&game, &session("mia")).await.unwrap();
    let ann = access.principal_in(&game, &session("ann")).await.unwrap();
    let read = [Permission::Read, Permission::Lock];

    refused(access.set_user_role(&mia, &game, &bob, Role::Writer).await);
    refused(access.set_base_role(&mia, &game, Some(Role::Writer)).await);
    refused(
        access
            .set_team_access(&mia, &game, "art", Role::Writer)
            .await,
    );
    refused(
        access
            .set_role_permissions(&mia, &game, Role::Writer, read.into())
            .await,
    );
    access
        .set_user_role(&ann, &game, &bob, Role::Writer)
        .await
        .unwrap();
    refused(access.set_user_role(&mia, &game, &bob, Role::Reader).await);
    refused(access.remove_user_role(&mia, &game, &bob).await);
    access
        .set_role_permissions(&ann, &game, Role::Writer, read.into())
        .await
        .unwrap();
    access.remove_user_role(&ann, &game, &bob).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn an_unknown_role_is_replaced_removed_and_recorded_only_above_rank() {
    let (pg, access) = org_with_newer_roles().await;
    let (game, acme) = (RepoId::new("game"), UserId::new("acme"));
    let (cat, dot) = (UserId::new("cat"), UserId::new("dot"));
    let mia = access.principal_in(&game, &session("mia")).await.unwrap();
    let ann = access.principal_in(&game, &session("ann")).await.unwrap();
    let held = "SELECT role FROM memberships WHERE user_id = 'cat'";

    assert_eq!(access.repos_of(&cat).await.unwrap(), []);
    refused(access.set_user_role(&mia, &game, &cat, Role::Reader).await);
    refused(access.remove_user_role(&mia, &game, &cat).await);
    refused(access.set_base_role(&mia, &game, None).await);
    refused(
        access
            .set_team_access(&mia, &game, "art", Role::Reader)
            .await,
    );
    refused(access.remove_team_access(&mia, &game, "art").await);

    access
        .set_user_role(&ann, &game, &cat, Role::Reader)
        .await
        .unwrap();
    assert_eq!(text(&pg, held).await, ["reader"]);
    run(
        &pg,
        &["UPDATE memberships SET role = 'curator' WHERE user_id = 'cat'"],
    )
    .await;
    access.remove_user_role(&ann, &game, &cat).await.unwrap();
    assert_eq!(text(&pg, held).await, [""; 0]);

    access
        .set_base_role(&ann, &game, Some(Role::Reader))
        .await
        .unwrap();
    access.remove_team_access(&ann, &game, "art").await.unwrap();
    access
        .set_org_member_role(&session("ann"), &acme, &dot, OrgRole::Member)
        .await
        .unwrap();

    let repo = audited(&pg, AuditScope::Repo(game)).await;
    for entry in [
        "cat: unknown -> reader",
        "cat removed (was unknown)",
        "base role: unknown -> reader",
        "team art removed (was unknown)",
    ] {
        assert!(repo.iter().any(|d| d == entry), "{entry}: {repo:?}");
    }
    let org = audited(&pg, AuditScope::Org(acme)).await;
    assert!(org.iter().any(|d| d == "dot: unknown -> member"), "{org:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn deleting_a_team_with_an_unknown_role_is_recorded_on_the_repository() {
    let (pg, access) = org_with_newer_roles().await;
    let (game, acme) = (RepoId::new("game"), UserId::new("acme"));

    access
        .delete_team(&session("ann"), &acme, "art")
        .await
        .unwrap();

    let repo = audited(&pg, AuditScope::Repo(game)).await;
    let entry = "team art removed with the team (was unknown)";
    assert!(repo.iter().any(|d| d == entry), "{repo:?}");
    let events = "SELECT event_type FROM webhook_events";
    assert_eq!(text(&pg, events).await, ["member.changed"]);
}
