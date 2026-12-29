//! Forks at the store: what is copied, what is not, and the limits checked in the same step.

use super::*;
use super::{checkin, checkin_on};
use std::collections::HashSet;

use sha2::{Digest, Sha256};

use crate::commit_record::{TreeChange, draft_commit, tree_of};
use crate::memory::{MemoryAuditStore, MemoryObjectStore};
use crate::merge::MergeWrite;
use crate::{
    AccessService, AccessSessionReason, AccessSessionRecord, AccountId, AuditAction, AuditQuery,
    AuditScope, ChangesetItem, Credential, ForkCopy, ForkLimits, Identity, ManualClock,
    MemoryLimitEvents, Mode, NewRevision, Person, PushedCommit, PynError, RepoAccess, RepoRecord,
    RepoSettings, RepoUpdate, Repositories, Role, Rules, ServiceCredentialRecord, TokenId,
    TokenRecord, Visibility, WriteGuard,
};

fn fork_record(id: &str, owner: &str, name: &str) -> RepoRecord {
    let mut r = repo_record(id, owner, name);
    r.fork_of = Some(RepoId::new("game"));
    r
}

pub async fn a_fork_copies_history_but_not_locks_and_checks_its_limits(store: Store) {
    store
        .create_repo(repo_record("game", "alice", "game"))
        .await
        .unwrap();
    let h = harness(store.clone());
    let (a, m) = (path("Content/a.umap"), path("Content/m.umap"));
    h.svc.checkout(&a, &user("alice"), None).await.unwrap();
    let c = blob(&h, "int main() {}").await;
    checkin(&h, &who("alice"), &a, c, None, "a".into())
        .await
        .unwrap();
    h.svc.checkout(&m, &user("bob"), None).await.unwrap();

    let refused = |limits: ForkLimits, owner: &'static str| {
        let store = store.clone();
        async move {
            let err = store
                .fork_repo_with_events(
                    fork_record("refused", owner, "game"),
                    &ForkCopy::All,
                    limits,
                    &[],
                )
                .await
                .unwrap_err();
            assert!(
                store
                    .get_repo(&RepoId::new("refused"))
                    .await
                    .unwrap()
                    .is_none()
            );
            err
        }
    };
    let err = refused(
        ForkLimits {
            repositories: Some(0),
            ..ForkLimits::default()
        },
        "bob",
    )
    .await;
    assert!(
        matches!(err, PynError::RepoLimitReached { limit: 0, .. }),
        "{err}"
    );
    let err = refused(
        ForkLimits {
            per_owner: Some(0),
            ..ForkLimits::default()
        },
        "bob",
    )
    .await;
    assert!(
        matches!(err, PynError::ForkLimitReached { limit: 0, .. }),
        "{err}"
    );
    let err = refused(
        ForkLimits {
            storage_bytes: Some(12),
            ..ForkLimits::default()
        },
        "bob",
    )
    .await;
    match err {
        PynError::ForkStorageLimitReached {
            used,
            needed,
            limit,
            ..
        } => {
            assert_eq!((used, needed, limit), (0, 13, 12));
        }
        other => panic!("{other}"),
    }
    let err = refused(
        ForkLimits {
            group: Some(crate::GroupCap {
                id: "rstudio".into(),
                name: "studio".into(),
                max_bytes: 12,
                owners: vec![user("bob")],
            }),
            ..ForkLimits::default()
        },
        "bob",
    )
    .await;
    match err {
        PynError::ForkStorageLimitReached {
            owner,
            limit,
            needed,
            ..
        } => assert_eq!(
            (owner.as_str(), limit, needed),
            ("resource owner studio", 12, 13)
        ),
        other => panic!("{other}"),
    }
    let err = refused(ForkLimits::default(), "alice").await;
    assert!(
        matches!(err, PynError::RepoExists(_)),
        "the name is taken: {err}"
    );

    let fits = ForkLimits {
        repositories: Some(1),
        storage_bytes: Some(13),
        group: None,
        per_repository: Some(1),
        per_owner: Some(1),
    };
    let fork = store
        .fork_repo_with_events(
            fork_record("fork1", "bob", "game"),
            &ForkCopy::All,
            fits.clone(),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(fork.fork_of, Some(RepoId::new("game")));
    assert_eq!(store.get_repo(&fork.id).await.unwrap(), Some(fork.clone()));
    let err = refused(fits, "carol").await;
    assert!(
        matches!(err, PynError::ForkLimitReached { limit: 1, ref what } if what == "alice/game"),
        "{err}"
    );

    let counted = |id: RepoId| {
        let store = store.clone();
        async move {
            let used = store.repo_usage(&id).await.unwrap();
            (used.files, used.revisions)
        }
    };
    assert_eq!(counted(fork.id.clone()).await, (1, 1));

    h.copy_to_fork(&fork.id).await;
    let f = harness_on(store.clone(), h.objects.clone(), fork.id.clone(), RULES);
    let files: Vec<_> = f.svc.files(None, 100).await.unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, a);
    let (_, bytes) = f.svc.read(&a, None).await.unwrap();
    assert_eq!(
        bytes, b"int main() {}",
        "the content is reachable and verifies"
    );
    assert!(
        store
            .list_locks(&fork.id, h.clock.now())
            .await
            .unwrap()
            .is_empty(),
        "no locks"
    );
    assert_eq!(
        store
            .list_locks(&RepoId::new("game"), h.clock.now())
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(store.count_forks(&RepoId::new("game")).await.unwrap(), 1);
    let ids = ["game", "absent"].map(RepoId::new);
    let counts = store.fork_counts(&ids).await.unwrap();
    assert_eq!(counts.get(&ids[0]), Some(&1));
    assert_eq!(counts.get(&ids[1]).copied().unwrap_or(0), 0);
    assert_eq!(
        store.list_forks(&RepoId::new("game")).await.unwrap(),
        std::slice::from_ref(&fork)
    );
    let usage = store.owner_usage(&user("bob")).await.unwrap();
    assert_eq!(usage.stored_bytes, 13, "counted in full for the forker");

    let c = blob(&h, "int main() { return 1; }").await;
    h.svc
        .checkout(&a, &user("alice"), Some(RevisionId(1)))
        .await
        .unwrap();
    checkin(
        &h,
        &who("alice"),
        &a,
        c,
        Some(RevisionId(1)),
        "later".into(),
    )
    .await
    .unwrap();
    assert_eq!(f.svc.files(None, 100).await.unwrap().len(), 1);
    assert_eq!(
        store.history(&fork.id, &a, None).await.unwrap().len(),
        1,
        "later source commits stay in the source"
    );

    assert!(super::delete_repo(&store, &RepoId::new("game")).await);
    let orphan = store.get_repo(&fork.id).await.unwrap().unwrap();
    assert_eq!(orphan.fork_of, None, "the link goes with the source");
    assert_eq!(
        f.svc.files(None, 100).await.unwrap().len(),
        1,
        "the copy stays"
    );
}

async fn lfs_put(h: &Harness, bytes: &[u8]) -> String {
    let oid = hex::encode(Sha256::digest(bytes));
    let body: crate::object::ObjectReader = Box::pin(std::io::Cursor::new(bytes.to_vec()));
    h.svc
        .lfs_upload(&user("alice"), &oid, body, bytes.len() as u64, None)
        .await
        .unwrap();
    oid
}

async fn names<T>(items: Vec<T>, name: impl Fn(&T) -> &str) -> Vec<String> {
    let mut out: Vec<String> = items.iter().map(|i| name(i).to_string()).collect();
    out.sort();
    out
}

pub async fn a_default_branch_fork_copies_only_what_the_default_branch_reaches(store: Store) {
    store
        .create_repo(repo_record("game", "alice", "game"))
        .await
        .unwrap();
    let h = harness(store.clone());
    let (alice, source) = (who("alice"), RepoId::new("game"));
    let (a, b) = (path("Content/a.txt"), path("Source/b.txt"));
    let main_one = blob(&h, "main one").await;
    h.svc.checkout(&a, &alice, None).await.unwrap();
    checkin(&h, &alice, &a, main_one, None, "a1".into())
        .await
        .unwrap();
    h.svc.create_branch(&alice, "feature", None).await.unwrap();
    let regular = crate::FileMode::Regular;
    let only = blob(&h, "feature only file").await;
    checkin_on(&h, "feature", &alice, &b, only, regular, None, "b1".into())
        .await
        .unwrap();
    let side = blob(&h, "feature edit").await;
    let one = Some(RevisionId(1));
    let person = user("alice");
    h.svc
        .checkout_on("feature", &a, &person, one)
        .await
        .unwrap();
    checkin_on(
        &h,
        "feature",
        &alice,
        &a,
        side,
        regular,
        Some(RevisionId(1)),
        "a2".into(),
    )
    .await
    .unwrap();
    let main_two = blob(&h, "main two").await;
    h.svc.checkout(&a, &person, one).await.unwrap();
    checkin(&h, &alice, &a, main_two, Some(RevisionId(1)), "a3".into())
        .await
        .unwrap();
    h.svc.create_tag(&alice, "v1", None, None).await.unwrap();
    h.svc
        .create_tag(&alice, "f1", Some("feature"), None)
        .await
        .unwrap();
    let (main_asset, side_asset) = (
        lfs_put(&h, b"main asset bytes").await,
        lfs_put(&h, b"side asset").await,
    );
    let head = store
        .get_branch(&source, "main")
        .await
        .unwrap()
        .unwrap()
        .head;
    let later = blob(&h, "main three").await;
    h.svc
        .checkout(&a, &person, Some(RevisionId(3)))
        .await
        .unwrap();
    checkin(&h, &alice, &a, later, Some(RevisionId(3)), "a4".into())
        .await
        .unwrap();

    let contents: HashSet<_> = store
        .fork_contents(&source, head.as_ref().unwrap())
        .await
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(
        contents,
        HashSet::from([(main_one, 8), (side, 12), (main_two, 8)]),
        "a's revisions 1 to 3, the side one included"
    );

    let copy = ForkCopy::DefaultBranch {
        name: "main".to_string(),
        head,
        lfs: vec![main_asset.clone()],
    };
    let limits = |bytes| ForkLimits {
        storage_bytes: Some(bytes),
        ..ForkLimits::default()
    };
    let err = store
        .fork_repo_with_events(
            fork_record("refused", "bob", "game"),
            &copy,
            limits(43),
            &[],
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::ForkStorageLimitReached { needed: 44, .. }),
        "{err}"
    );
    assert!(
        store
            .get_repo(&RepoId::new("refused"))
            .await
            .unwrap()
            .is_none()
    );
    let fork = store
        .fork_repo_with_events(fork_record("fork1", "bob", "game"), &copy, limits(44), &[])
        .await
        .unwrap();

    let branches = store.list_branches(&fork.id).await.unwrap();
    assert_eq!(names(branches.clone(), |b| &b.name).await, ["main"]);
    assert_eq!(branches[0].head, head, "the head read before the copy");
    let tags = store.list_tags(&fork.id).await.unwrap();
    assert_eq!(names(tags, |t| &t.name).await, ["v1"]);
    h.copy_to_fork(&fork.id).await;
    let f = harness_on(store.clone(), h.objects.clone(), fork.id.clone(), RULES);
    let files = f.svc.files(None, 100).await.unwrap();
    assert_eq!(files.iter().map(|r| &r.path).collect::<Vec<_>>(), [&a]);
    let (_, bytes) = f.svc.read(&a, None).await.unwrap();
    assert_eq!(bytes, b"main two");
    let history = f.svc.history(&a).await.unwrap();
    assert_eq!(history.len(), 3, "the revision chain stays whole");
    let said = f
        .svc
        .commit_messages(history.iter().map(|r| r.commit))
        .await
        .unwrap();
    let said: Vec<_> = said.iter().map(|(_, m)| m.as_str()).collect();
    assert_eq!(
        said,
        ["a1", "a2", "a3"],
        "the side commit's record comes along"
    );
    let report = f.svc.verify(None, false).await.unwrap();
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert!(store.history(&fork.id, &b, None).await.unwrap().is_empty());
    let on_head = |repo: RepoId| {
        let store = store.clone();
        async move {
            store
                .commits(&repo, head.as_ref(), None, 100)
                .await
                .unwrap()
                .len()
        }
    };
    assert_eq!(
        store
            .commits(&fork.id, None, None, 100)
            .await
            .unwrap()
            .len(),
        on_head(source.clone()).await + 2,
        "the default branch's commits, and the side commit a kept revision names with its own ancestor"
    );
    assert!(
        store
            .lfs_object(&fork.id, &main_asset)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .lfs_object(&fork.id, &side_asset)
            .await
            .unwrap()
            .is_none()
    );
    let usage = store.owner_usage(&user("bob")).await.unwrap();
    assert_eq!((usage.stored_bytes, usage.lfs_bytes), (28, 16));
    assert_eq!(store.unreferenced_bytes(&fork.id).await.unwrap(), 0);

    let all = store
        .fork_repo_with_events(
            fork_record("fork2", "carol", "game"),
            &ForkCopy::All,
            ForkLimits::default(),
            &[],
        )
        .await
        .unwrap();
    let branches = store.list_branches(&all.id).await.unwrap();
    assert_eq!(names(branches, |b| &b.name).await, ["feature", "main"]);
    let tags = store.list_tags(&all.id).await.unwrap();
    assert_eq!(names(tags, |t| &t.name).await, ["f1", "v1"]);
    let usage = store.owner_usage(&user("carol")).await.unwrap();
    assert_eq!((usage.stored_bytes, usage.lfs_bytes), (55, 26));
}

pub async fn a_forks_audit_entry_names_only_a_public_source(
    meta: Store,
    access_store: Access,
    audit: Audit,
) {
    let clock = Arc::new(ManualClock::new(chrono::Utc::now()));
    let [alice, bob] = ["alice", "bob"].map(|name| Identity {
        user: user(name),
        credential: Credential::Session,
    });
    for who in [&alice, &bob] {
        access_store
            .ensure_user(&who.user, chrono::Utc::now())
            .await
            .unwrap();
    }
    let access = Arc::new(
        AccessService::new(
            access_store.clone(),
            clock.clone(),
            Arc::new(MemoryLimitEvents::new()),
        )
        .with_registry(meta.clone()),
    );
    let repos = Repositories::new(
        meta,
        Arc::new(MemoryObjectStore::new()),
        audit.clone(),
        access,
        clock,
        Rules::empty(),
    );
    for (name, visibility, from) in [
        ("open", Visibility::Public, "alice/open"),
        ("secret", Visibility::Private, "a private repository"),
    ] {
        let source = repos
            .create(&alice, &alice.user, name, Some(visibility), None)
            .await
            .unwrap();
        access_store
            .set_role(&source.id, &bob.user, Role::Reader)
            .await
            .unwrap();
        let update = RepoUpdate {
            settings: Some(RepoSettings {
                allow_private_forks: true,
                ..source.settings
            }),
            ..RepoUpdate::default()
        };
        repos.update(&alice, &source, update).await.unwrap();
        let fork = repos
            .fork(&bob, "alice", name, &bob.user, None, false)
            .await
            .unwrap();
        let created = AuditQuery {
            action: Some(AuditAction::RepoCreated),
            limit: 10,
            ..AuditQuery::default()
        };
        let events = audit
            .list(&AuditScope::Repo(fork.id), &created)
            .await
            .unwrap();
        let details: Vec<_> = events.into_iter().map(|e| e.detail).collect();
        assert_eq!(
            details,
            [format!("forked {from} to bob/{name} ({visibility})")]
        );
        let in_source = audit
            .list(
                &AuditScope::Repo(source.id),
                &AuditQuery {
                    limit: 100,
                    ..AuditQuery::default()
                },
            )
            .await
            .unwrap();
        assert!(
            in_source.iter().all(|e| !e.detail.contains("bob/")),
            "the source's log does not name the fork"
        );
    }
}

/// A fork names its source only where the caller's credential may know of it, as `open_visible` judges.
pub async fn a_fork_names_its_source_only_to_a_caller_who_may_know_of_it(
    meta: Store,
    access_store: Access,
) {
    let now = at(0);
    for name in ["alice", "bob", "carol"] {
        access_store.ensure_user(&user(name), now).await.unwrap();
    }
    let mut source = repo_record("game", "alice", "game");
    meta.create_repo(source.clone()).await.unwrap();
    let mut fork = fork_record("fork", "bob", "game");
    fork.visibility = Visibility::Public;
    meta.create_repo(fork.clone()).await.unwrap();
    access_store
        .set_role(&source.id, &user("bob"), Role::Reader)
        .await
        .unwrap();

    let clock = Arc::new(ManualClock::new(now));
    let events = Arc::new(crate::MemoryLimitEvents::new());
    let access =
        AccessService::new(access_store, clock.clone(), events).with_registry(meta.clone());
    let repos = Repositories::new(
        meta.clone(),
        Arc::new(MemoryObjectStore::new()),
        Arc::new(MemoryAuditStore::new()),
        Arc::new(access),
        clock,
        Rules::empty(),
    );

    let token = |owner: &str, repo_access: RepoAccess, covered: &[&RepoRecord], sign_in: bool| {
        Credential::Token(TokenRecord {
            id: TokenId("t".into()),
            user: user("bob"),
            name: "token".into(),
            description: None,
            secret_hash: "00".repeat(32),
            owner: user(owner),
            owner_id: None,
            repo_access,
            repos: covered.iter().map(|r| r.id.clone()).collect(),
            grants: TokenRecord::full_grants(),
            created_at: now,
            expires_at: None,
            revoked_at: None,
            last_used_at: None,
            sign_in,
            agent: None,
            agents_blocked_by: Default::default(),
            unusable: false,
        })
    };
    let access_session = |name: &str| {
        Credential::AccessSession(AccessSessionRecord {
            id: TokenId("s".into()),
            secret_hash: "00".repeat(32),
            admin_session: "11".repeat(32),
            admin_id: AccountId::new("u-root"),
            admin: user("root"),
            account_id: AccountId::new("u-any"),
            user: user(name),
            reason: AccessSessionReason::Other,
            notes: None,
            started_at: now,
            expires_at: at(60),
            ended_at: None,
            end: None,
        })
    };
    let service = Credential::Service(ServiceCredentialRecord {
        id: TokenId("c".into()),
        name: "service".into(),
        secret_hash: "00".repeat(32),
        scopes: Default::default(),
        created_by: user("root"),
        created_at: now,
        revoked_at: None,
        last_used_at: None,
        last_used_from: None,
        expires_at: None,
        allowed_sources: Vec::new(),
        rate_limit_per_minute: None,
    });
    use RepoAccess::{All, Public, Selected};
    let callers = [
        ("anonymous", "", None, false),
        ("session", "bob", Some(Credential::Session), true),
        ("no role", "carol", Some(Credential::Session), false),
        ("development", "carol", Some(Credential::Unrestricted), true),
        ("access session", "bob", Some(access_session("bob")), true),
        (
            "access session without a role",
            "carol",
            Some(access_session("carol")),
            false,
        ),
        ("sign-in", "bob", Some(token("bob", All, &[], true)), true),
        (
            "selected, source covered",
            "bob",
            Some(token("alice", Selected, &[&source], false)),
            true,
        ),
        (
            "selected, source not covered",
            "bob",
            Some(token("alice", Selected, &[], false)),
            false,
        ),
        (
            "selected, fork only",
            "bob",
            Some(token("bob", Selected, &[&fork], false)),
            false,
        ),
        (
            "another resource owner",
            "bob",
            Some(token("bob", All, &[], false)),
            false,
        ),
        (
            "public repositories only",
            "bob",
            Some(token("alice", Public, &[], false)),
            false,
        ),
        ("service", "bob", Some(service), false),
    ];
    let callers = callers.map(|(case, name, credential, named)| {
        let who = credential.map(|credential| Identity {
            user: user(name),
            credential,
        });
        (case, who, named)
    });

    let source_of = async |who: Option<&Identity>| {
        let facts = repos.facts(std::slice::from_ref(&fork), who).await.unwrap();
        facts[0].fork_of.as_ref().map(RepoRecord::address)
    };
    for (case, who, named) in &callers {
        let found = source_of(who.as_ref()).await;
        assert_eq!(found.is_some(), *named, "private source, {case}");
        let readable = repos.open_visible("alice", "game", who.as_ref()).await;
        assert_eq!(readable.is_ok(), *named, "by address, {case}");
    }

    source = meta
        .update_repo_with_events(
            &source.id,
            RepoUpdate {
                visibility: Some(Visibility::Public),
                ..RepoUpdate::default()
            },
            &[],
        )
        .await
        .unwrap();
    for (case, who, _) in &callers {
        let found = source_of(who.as_ref()).await;
        assert_eq!(found, Some(source.address()), "public source, {case}");
    }
}

/// pyn#2495: a fork starts with its source's policy applied, so no copy of the server owes it a change of policy.
pub async fn a_fork_starts_with_its_sources_policy_applied(store: Store) {
    store
        .create_repo(repo_record("game", "alice", "game"))
        .await
        .unwrap();
    let h = harness(store.clone());
    let policy = path(crate::rules::POLICY_PATH);
    let text = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Art/\"]\n";
    let content = blob(&h, text).await;
    checkin(&h, &who("alice"), &policy, content, None, "policy".into())
        .await
        .unwrap();
    let mark = store.applied_policy(&h.svc.repo().clone()).await.unwrap();
    assert!(mark.is_some());
    let head = store
        .list_branches(&RepoId::new("game"))
        .await
        .unwrap()
        .into_iter()
        .find(|b| b.default)
        .and_then(|b| b.head);
    let copies = [
        ("fork1", "bob", ForkCopy::All),
        (
            "fork2",
            "carol",
            ForkCopy::DefaultBranch {
                name: "main".to_string(),
                head,
                lfs: Vec::new(),
            },
        ),
    ];
    for (id, owner, copy) in copies {
        let fork = store
            .fork_repo_with_events(
                fork_record(id, owner, "game"),
                &copy,
                Default::default(),
                &[],
            )
            .await
            .unwrap();
        assert_eq!(store.applied_policy(&fork.id).await.unwrap(), mark, "{id}");
        let pending = store.pending_policies(100, &[]).await.unwrap();
        assert!(!pending.contains(&fork.id), "{id}");
    }
}

/// pyn#2657: a fork of a head read before a later policy commit is marked at the policy it copied.
pub async fn a_fork_of_an_earlier_head_marks_the_policy_it_copied(store: Store) {
    store
        .create_repo(repo_record("game", "alice", "game"))
        .await
        .unwrap();
    let h = harness(store.clone());
    let source = RepoId::new("game");
    let policy = path(crate::rules::POLICY_PATH);
    let first = blob(&h, "[meta]\ndefault = \"shared\"\n").await;
    let revision = checkin(&h, &who("alice"), &policy, first, None, "policy".into())
        .await
        .unwrap();
    let mark = store.applied_policy(&source).await.unwrap();
    let head = store
        .list_branches(&source)
        .await
        .unwrap()
        .into_iter()
        .find(|b| b.default)
        .and_then(|b| b.head);
    let second = blob(&h, "[meta]\ndefault = \"exclusive\"\n").await;
    h.svc
        .checkout_on("main", &policy, &UserId::new("alice"), Some(revision.id))
        .await
        .unwrap();
    checkin(
        &h,
        &who("alice"),
        &policy,
        second,
        Some(revision.id),
        "later".into(),
    )
    .await
    .unwrap();
    assert_ne!(store.applied_policy(&source).await.unwrap(), mark);
    let copy = ForkCopy::DefaultBranch {
        name: "main".to_string(),
        head,
        lfs: Vec::new(),
    };
    let fork = store
        .fork_repo_with_events(
            fork_record("fork1", "bob", "game"),
            &copy,
            Default::default(),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(store.applied_policy(&fork.id).await.unwrap(), mark);
}

/// pyn#2694: a commit's changed files count in a one-branch fork whether or not they have revisions.
pub async fn a_default_branch_fork_counts_the_versions_without_a_revision(store: Store) {
    store
        .create_repo(repo_record("game", "alice", "game"))
        .await
        .unwrap();
    let repo = RepoId::new("game");
    let (alice, now) = (user("alice"), Utc::now());
    let id = |n: u8| ObjectId::from_bytes(pyn_object::Algorithm::Sha256, &[n; 32]).unwrap();
    let item = |p: &str, n: u8, base: Option<u64>| ChangesetItem {
        revision: NewRevision {
            path: path(p),
            content: id(n),
            file_mode: FileMode::Regular,
            author: user("alice"),
            person: Person::for_user(&user("alice"), None),
            message: "m".into(),
            created_at: now,
            restored_from: None,
            mode: Mode::Shared,
            deleted: false,
            size: 1,
            changeset: None,
            from_client: false,
            pieces: Vec::new(),
        },
        expected_head: base.map(RevisionId).into(),
        lock_holder: None,
    };
    let on = async |branch: &str, items| {
        store
            .commit_changeset_on(&repo, branch, items, now, None)
            .await
            .unwrap()
    };
    let head = async |branch: &str| {
        let found = store.get_branch(&repo, branch).await.unwrap().unwrap();
        found.head.unwrap()
    };
    let start = vec![
        item("a/x", 1, None),
        item("a/y", 2, None),
        item("b", 3, None),
    ];
    on("main", start).await;
    let base = head("main").await;
    on("main", vec![item("a/x", 4, None)]).await;
    store
        .create_branch(&repo, "side", &base, &alice, now, None)
        .await
        .unwrap();
    let side = vec![item("a/y", 5, None), item("c/d/e", 6, None)];
    let adopted = on("side", side).await;
    let merge = MergeWrite {
        expected_head: head("main").await,
        other: head("side").await,
        adopted,
        lines: Vec::new(),
        taken: Vec::new(),
        links: Vec::new(),
        items: Vec::new(),
        author: Person::for_user(&alice, None),
        message: "merge".into(),
    };
    let guard = WriteGuard::unchecked(&alice);
    store
        .commit_merge_on(&repo, "main", merge, now, None, &guard, None)
        .await
        .unwrap();
    on("main", vec![item("b", 7, None)]).await;
    let tip = head("main").await;
    store
        .create_branch(&repo, "left", &tip, &alice, now, None)
        .await
        .unwrap();
    on("left", vec![item("b", 8, None), item("unmerged", 9, None)]).await;

    // A commit changing `b` and adding `n` with no revision of either.
    let files = [("a/x", 4), ("a/y", 5), ("b", 10), ("c/d/e", 6), ("n", 11)];
    let changes = files.map(|(p, n)| TreeChange {
        path: path(p),
        mode: FileMode::Regular,
        id: id(n),
        removed: false,
    });
    let draft = draft_commit(
        vec![tip],
        tree_of(changes.into()).unwrap(),
        &Person::for_user(&alice, None),
        "bare",
        now,
        None,
    )
    .unwrap();
    let tip = draft.record.id;
    let pushed = PushedCommit {
        record: draft.record,
        trees: draft.trees,
        items: Vec::new(),
        unlocked: Vec::new(),
        adopted: Vec::new(),
        lines: Vec::new(),
        taken: Vec::new(),
        known: false,
        side: false,
    };
    store
        .push_commits_on(&repo, "main", vec![pushed], &alice, now, None)
        .await
        .unwrap();

    let copy = ForkCopy::DefaultBranch {
        name: "main".into(),
        head: Some(tip),
        lfs: Vec::new(),
    };
    let fork = store
        .fork_repo_with_events(
            fork_record("fork", "bob", "game"),
            &copy,
            Default::default(),
            &[],
        )
        .await
        .unwrap();
    // a/x and a/y twice, b three times, c/d/e and n once; the merge took the side's files whole.
    let used = store.repo_usage(&fork.id).await.unwrap();
    assert_eq!((used.files, used.revisions), (5, 9));
}
