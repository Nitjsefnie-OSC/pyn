use std::collections::BTreeSet;
use std::sync::Arc;

use chrono::{TimeZone, Utc};
use pyn_core::memory::{
    MemoryAccessStore, MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore,
};
use pyn_core::{
    AccessService, AuditAction, AuditQuery, AuditStore, ChangesetItem, ConflictKind, Credential,
    FastForward, Identity, ManualClock, MergeRequest, MetadataStore, Mode, NewRevision, ObjectId,
    Permission, Principal, PynError, RepoPath, RepoService, Repositories, RevisionId, Rules,
    UserId,
};

const POLICY: &str = ".pyn/pyn.toml";
const SHARES_ITSELF: &str = "[meta]\ndefault = \"shared\"\n[shared]\npaths = [\".pyn/pyn.toml\"]\n";
const SHARED_POLICY_ALL: &str = "[meta]\ndefault = \"shared\"\n";
const EXCLUSIVE_POLICY: &str =
    "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n";

struct World {
    meta: Arc<MemoryMetadataStore>,
    objects: Arc<MemoryObjectStore>,
    audit: Arc<MemoryAuditStore>,
    access: Arc<AccessService>,
    clock: Arc<ManualClock>,
    repos: Repositories,
}

fn build(w: &World, fallback: Rules) -> Repositories {
    Repositories::new(
        w.meta.clone(),
        w.objects.clone(),
        w.audit.clone(),
        w.access.clone(),
        w.clock.clone(),
        fallback,
    )
}

fn world() -> World {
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
        .with_audit(audit.clone()),
    );
    let meta = Arc::new(MemoryMetadataStore::new());
    let objects = Arc::new(MemoryObjectStore::new());
    let repos = Repositories::new(
        meta.clone(),
        objects.clone(),
        audit.clone(),
        access.clone(),
        clock.clone(),
        Rules::empty(),
    );
    World {
        meta,
        objects,
        audit,
        access,
        clock,
        repos,
    }
}

fn path(s: &str) -> RepoPath {
    RepoPath::new(s).unwrap()
}

fn admin(name: &str) -> Principal {
    Principal::unrestricted(UserId::new(name))
}

fn writer(name: &str) -> Principal {
    Principal {
        user: UserId::new(name),
        permissions: BTreeSet::from([Permission::Read, Permission::Lock, Permission::Checkin]),
        email: None,
        acting_admin: None,
        outsider: false,
        narrowed: false,
        agent: None,
    }
}

async fn open(w: &World, repo: &str) -> Arc<RepoService> {
    w.repos.open("alice", repo).await.unwrap().service
}

async fn make_repo(w: &World, repo: &str) -> Arc<RepoService> {
    let alice = Identity {
        user: UserId::new("alice"),
        credential: Credential::Session,
    };
    w.repos
        .create(&alice, &UserId::new("alice"), repo, None, None)
        .await
        .unwrap();
    open(w, repo).await
}

async fn blob(svc: &RepoService, text: &str) -> ObjectId {
    svc.upload_blob(text.as_bytes().to_vec()).await.unwrap()
}

/// A policy revision written straight to the store, as one from before a rule.
fn stored_policy(content: ObjectId) -> NewRevision {
    NewRevision {
        path: path(POLICY),
        content,
        file_mode: pyn_core::FileMode::Regular,
        author: UserId::new("alice"),
        person: pyn_core::Person::for_user(&UserId::new("alice"), None),
        message: "stored".into(),
        created_at: Utc::now(),
        restored_from: None,
        mode: Mode::Exclusive,
        deleted: false,
        size: 0,
        changeset: None,
        from_client: false,
        pieces: Vec::new(),
    }
}

async fn put_policy(
    svc: &RepoService,
    who: &Principal,
    text: &str,
    base: Option<u64>,
) -> Result<pyn_core::Revision, PynError> {
    let c = blob(svc, text).await;
    svc.checkin(who, &path(POLICY), c, base.map(RevisionId), "policy".into())
        .await
}

#[tokio::test]
async fn the_first_policy_file_is_accepted_without_a_lock_and_applies_at_once() {
    let w = world();
    let svc = make_repo(&w, "game").await;
    assert_eq!(svc.mode_for(&path("Source/a.cpp")), Mode::Exclusive);

    let rev = put_policy(&svc, &admin("alice"), EXCLUSIVE_POLICY, None)
        .await
        .unwrap();
    assert_eq!(rev.id, RevisionId(1));
    assert_eq!(rev.mode, Some(Mode::Exclusive));
    assert_eq!(svc.mode_for(&path("Source/a.cpp")), Mode::Shared);
    assert_eq!(svc.mode_for(&path("Content/a.umap")), Mode::Exclusive);
    assert_eq!(svc.mode_for(&path(POLICY)), Mode::Exclusive);
}

#[tokio::test]
async fn the_first_policy_file_that_leaves_itself_unlisted_is_recorded_exclusive() {
    let w = world();
    let svc = make_repo(&w, "game").await;
    let rev = put_policy(&svc, &admin("alice"), EXCLUSIVE_POLICY, None)
        .await
        .unwrap();
    assert_eq!(rev.mode, Some(Mode::Exclusive));
    assert_eq!(svc.mode_for(&path(POLICY)), Mode::Exclusive);
}

#[tokio::test]
async fn changing_policy_needs_the_policy_permission() {
    let w = world();
    let svc = make_repo(&w, "game").await;
    let err = put_policy(&svc, &writer("bob"), EXCLUSIVE_POLICY, None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::Forbidden(Permission::EditPolicy)),
        "{err}"
    );
    assert!(svc.head(&path(POLICY)).await.unwrap().is_none());

    put_policy(&svc, &admin("alice"), EXCLUSIVE_POLICY, None)
        .await
        .unwrap();
    svc.checkout(&path(POLICY), &UserId::new("bob"), Some(RevisionId(1)))
        .await
        .unwrap();
    let err = put_policy(&svc, &writer("bob"), EXCLUSIVE_POLICY, Some(1))
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::Forbidden(Permission::EditPolicy)),
        "{err}"
    );
    assert_eq!(svc.mode_for(&path("Source/a.cpp")), Mode::Shared);
    assert_eq!(svc.mode_for(&path("Content/a.umap")), Mode::Exclusive);
}

#[tokio::test]
async fn a_policy_that_does_not_parse_is_rejected_and_leaves_nothing_behind() {
    let w = world();
    let svc = make_repo(&w, "game").await;
    for bad in [
        "[exlusive]\npaths = []\n",
        "[exclusive]\npaths = [\"a\"]\n[shared]\npaths = [\"a\"]\n",
        "not = [valid",
    ] {
        let err = put_policy(&svc, &admin("alice"), bad, None)
            .await
            .unwrap_err();
        assert!(matches!(err, PynError::InvalidRules(_)), "{bad}: {err}");
    }
    let c = svc.upload_blob(vec![0xff, 0xfe]).await.unwrap();
    let err = svc
        .checkin(&admin("alice"), &path(POLICY), c, None, "bytes".into())
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::InvalidRules(_)), "{err}");
    assert!(svc.head(&path(POLICY)).await.unwrap().is_none());
    assert_eq!(svc.mode_for(&path("Source/a.cpp")), Mode::Exclusive);

    put_policy(&svc, &admin("alice"), EXCLUSIVE_POLICY, None)
        .await
        .unwrap();
    svc.checkout(&path(POLICY), &UserId::new("alice"), Some(RevisionId(1)))
        .await
        .unwrap();
    let err = put_policy(&svc, &admin("alice"), "[meta]\ndefault = 3\n", Some(1))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::InvalidRules(_)), "{err}");
    assert_eq!(
        svc.head(&path(POLICY)).await.unwrap().unwrap().id,
        RevisionId(1)
    );
    assert_eq!(
        svc.locks().await.unwrap().len(),
        1,
        "the lock is kept for a retry"
    );
    assert_eq!(svc.mode_for(&path("Source/a.cpp")), Mode::Shared);
}

#[tokio::test]
async fn later_revisions_of_an_exclusive_policy_file_need_the_lock() {
    let w = world();
    let svc = make_repo(&w, "game").await;
    let alice = admin("alice");
    put_policy(&svc, &alice, EXCLUSIVE_POLICY, None)
        .await
        .unwrap();

    let err = put_policy(&svc, &alice, EXCLUSIVE_POLICY, Some(1))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::LockRequired(_)), "{err}");
    assert_eq!(svc.mode_for(&path("Source/a.cpp")), Mode::Shared);

    svc.checkout(&path(POLICY), &alice.user, Some(RevisionId(1)))
        .await
        .unwrap();
    let rev = put_policy(
        &svc,
        &alice,
        "[exclusive]\npaths = [\"Source/\"]\n",
        Some(1),
    )
    .await
    .unwrap();
    assert_eq!(rev.mode, Some(Mode::Exclusive));
    assert_eq!(svc.mode_for(&path("Source/a.cpp")), Mode::Exclusive);
    assert_eq!(svc.mode_for(&path(POLICY)), Mode::Exclusive);
}

#[tokio::test]
async fn a_new_policy_that_shares_itself_is_refused() {
    let w = world();
    let svc = make_repo(&w, "game").await;
    let alice = admin("alice");
    for bad in [SHARES_ITSELF, "[shared]\npaths = [\".pyn/\"]\n"] {
        let err = put_policy(&svc, &alice, bad, None).await.unwrap_err();
        assert_eq!(err.code(), "invalid_rules", "{bad}: {err}");
        let err = svc.preview_policy(&alice, bad).await.unwrap_err();
        assert_eq!(err.code(), "invalid_rules", "{bad}: {err}");
    }
    assert!(svc.head(&path(POLICY)).await.unwrap().is_none());
    // The exact entry decides over the glob.
    let exact = "[shared]\npaths = [\"**/*.toml\"]\n[exclusive]\npaths = [\".pyn/pyn.toml\"]\n";
    put_policy(&svc, &alice, exact, None).await.unwrap();
}

#[tokio::test]
async fn a_stored_policy_that_shares_itself_opens_with_the_file_exclusive() {
    let w = world();
    make_repo(&w, "game").await;
    let svc = open(&w, "game").await;
    let rec = w
        .meta
        .find_repo(&UserId::new("alice"), "game")
        .await
        .unwrap()
        .unwrap();
    let shared = |content| NewRevision {
        mode: Mode::Shared,
        ..stored_policy(content)
    };
    let stored = shared(blob(&svc, SHARES_ITSELF).await);
    w.meta
        .commit_revision(&rec.id, stored, None, None, Utc::now())
        .await
        .unwrap();
    // A branch with its own version, made while the file could still be shared.
    let alice = admin("alice");
    svc.create_branch(&alice, "old", None).await.unwrap();
    let own = format!("# old\n{SHARES_ITSELF}");
    let item = ChangesetItem {
        revision: shared(blob(&svc, &own).await),
        expected_head: Some(RevisionId(1)).into(),
        lock_holder: None,
    };
    w.meta
        .commit_changeset_on(&rec.id, "old", vec![item], Utc::now(), None)
        .await
        .unwrap();

    let copy = build(&w, Rules::empty());
    let svc = copy.open("alice", "game").await.unwrap().service;
    let active = svc.active_policy().await.unwrap();
    assert!(active.from_file && active.warning.is_none());
    assert_eq!(svc.mode_for(&path("Source/a.cpp")), Mode::Shared);
    assert_eq!(svc.mode_for(&path(POLICY)), Mode::Exclusive);

    let main = svc.head_of("main").await.unwrap();
    let merge = MergeRequest {
        source: "old".to_string(),
        target: Some("main".to_string()),
        fast_forward: FastForward::Allow,
        message: None,
        expect_target: None,
        resolutions: Vec::new(),
    };
    let err = svc.merge(&alice, merge.clone()).await.unwrap_err();
    assert_eq!(err.code(), "invalid_rules", "{err}");
    assert_eq!(svc.head_of("main").await.unwrap(), main);

    let err = put_policy(&svc, &alice, EXCLUSIVE_POLICY, Some(1))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::LockRequired(_)), "{err}");
    svc.checkout(&path(POLICY), &alice.user, Some(RevisionId(1)))
        .await
        .unwrap();
    let rev = put_policy(&svc, &alice, EXCLUSIVE_POLICY, Some(1))
        .await
        .unwrap();
    assert_eq!(rev.mode, Some(Mode::Exclusive));

    let preview = svc.merge_preview(&merge).await.unwrap();
    let kinds: Vec<_> = preview.conflicts.iter().map(|c| c.kind).collect();
    assert_eq!(kinds, [ConflictKind::ExclusiveConversion]);
}

#[tokio::test]
async fn the_bootstrap_only_applies_while_no_revision_exists() {
    let w = world();
    let svc = make_repo(&w, "game").await;
    put_policy(&svc, &admin("alice"), EXCLUSIVE_POLICY, None)
        .await
        .unwrap();
    let err = put_policy(&svc, &admin("alice"), EXCLUSIVE_POLICY, None)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::StaleBase { .. }), "{err}");
}

#[tokio::test]
async fn making_a_path_shared_releases_its_live_locks_and_audits_it() {
    let w = world();
    let svc = make_repo(&w, "game").await;
    let alice = admin("alice");
    put_policy(&svc, &alice, EXCLUSIVE_POLICY, None)
        .await
        .unwrap();
    let (map, art) = (path("Content/a.umap"), path("Art/b.psd"));
    let bob = UserId::new("bob");
    svc.checkout(&map, &bob, None).await.unwrap();
    svc.checkout(&path(POLICY), &alice.user, Some(RevisionId(1)))
        .await
        .unwrap();
    let both = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\", \"Art/\"]\n";
    put_policy(&svc, &alice, both, Some(1)).await.unwrap();
    svc.checkout(&art, &bob, None).await.unwrap();
    assert_eq!(svc.locks().await.unwrap().len(), 2);

    svc.checkout(&path(POLICY), &alice.user, Some(RevisionId(2)))
        .await
        .unwrap();
    let only_art = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Art/\"]\n";
    put_policy(&svc, &alice, only_art, Some(2)).await.unwrap();

    let locks = svc.locks().await.unwrap();
    assert_eq!(locks.len(), 1, "{locks:?}");
    assert_eq!(
        locks[0].path, art,
        "an unaffected exclusive path keeps its lock"
    );
    assert_eq!(svc.mode_for(&map), Mode::Shared);

    let log = w
        .audit
        .list(
            &pyn_core::AuditScope::Repo(svc.repo().clone()),
            &AuditQuery {
                limit: 100,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let released: Vec<_> = log
        .iter()
        .filter(|e| e.action == AuditAction::ForceUnlock)
        .collect();
    assert_eq!(released.len(), 1);
    assert_eq!(released[0].path.as_ref(), Some(&map));
    assert!(released[0].detail.contains("bob"), "{}", released[0].detail);
    let changes = log
        .iter()
        .filter(|e| e.action == AuditAction::PolicyChanged)
        .count();
    assert_eq!(changes, 3, "the bootstrap and each later revision");
}

#[tokio::test]
async fn every_revision_records_the_mode_it_was_made_under() {
    let w = world();
    let svc = make_repo(&w, "game").await;
    put_policy(&svc, &admin("alice"), EXCLUSIVE_POLICY, None)
        .await
        .unwrap();
    let (src, map) = (path("Source/a.cpp"), path("Content/a.umap"));
    let alice = admin("alice");
    let c = blob(&svc, "x").await;
    let shared = svc
        .checkin(&alice, &src, c, None, "s".into())
        .await
        .unwrap();
    svc.checkout(&map, &alice.user, None).await.unwrap();
    let exclusive = svc
        .checkin(&alice, &map, c, None, "e".into())
        .await
        .unwrap();
    assert_eq!(shared.mode, Some(Mode::Shared));
    assert_eq!(exclusive.mode, Some(Mode::Exclusive));
    assert_eq!(
        svc.head(&map).await.unwrap().unwrap().mode,
        Some(Mode::Exclusive)
    );
}

#[tokio::test]
async fn restoring_an_older_policy_applies_it() {
    let w = world();
    let svc = make_repo(&w, "game").await;
    let alice = admin("alice");
    put_policy(&svc, &alice, EXCLUSIVE_POLICY, None)
        .await
        .unwrap();
    svc.checkout(&path(POLICY), &alice.user, Some(RevisionId(1)))
        .await
        .unwrap();
    put_policy(&svc, &alice, "[meta]\ndefault = \"exclusive\"\n", Some(1))
        .await
        .unwrap();
    assert_eq!(svc.mode_for(&path("Source/a.cpp")), Mode::Exclusive);

    svc.checkout(&path(POLICY), &alice.user, Some(RevisionId(2)))
        .await
        .unwrap();
    let writer = writer("bob");
    let err = svc
        .restore(
            &writer,
            &path(POLICY),
            RevisionId(1),
            RevisionId(2),
            ".pyn/pyn.toml@r2",
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::Forbidden(Permission::EditPolicy)),
        "{err}"
    );
    svc.restore(
        &alice,
        &path(POLICY),
        RevisionId(1),
        RevisionId(2),
        ".pyn/pyn.toml@r2",
        None,
    )
    .await
    .unwrap();
    assert_eq!(svc.mode_for(&path("Source/a.cpp")), Mode::Shared);
}

#[tokio::test]
async fn a_restarted_server_reads_the_policy_from_each_repositorys_head() {
    let w = world();
    let game = make_repo(&w, "game").await;
    let site = make_repo(&w, "site").await;
    put_policy(&game, &admin("alice"), EXCLUSIVE_POLICY, None)
        .await
        .unwrap();

    assert_eq!(game.mode_for(&path("Source/a.cpp")), Mode::Shared);
    assert_eq!(site.mode_for(&path("Source/a.cpp")), Mode::Exclusive);

    let restarted = build(&w, Rules::empty());
    let game = restarted.open("alice", "game").await.unwrap().service;
    let site = restarted.open("alice", "site").await.unwrap().service;
    assert_eq!(game.mode_for(&path("Source/a.cpp")), Mode::Shared);
    assert_eq!(game.mode_for(&path("Content/a.umap")), Mode::Exclusive);
    assert_eq!(site.mode_for(&path("Source/a.cpp")), Mode::Exclusive);
}

#[tokio::test]
async fn the_fallback_applies_only_until_a_policy_file_exists() {
    let w = world();
    make_repo(&w, "game").await;
    let fallback = Rules::from_toml("[meta]\ndefault = \"shared\"\n").unwrap();
    let configured = build(&w, fallback.clone());
    let svc = configured.open("alice", "game").await.unwrap().service;
    assert_eq!(svc.mode_for(&path("Source/a.cpp")), Mode::Shared);
    assert_eq!(svc.mode_for(&path(POLICY)), Mode::Exclusive);

    put_policy(
        &svc,
        &admin("alice"),
        "[meta]\ndefault = \"exclusive\"\n",
        None,
    )
    .await
    .unwrap();
    assert_eq!(svc.mode_for(&path("Source/a.cpp")), Mode::Exclusive);
    let again = build(&w, fallback);
    let svc = again.open("alice", "game").await.unwrap().service;
    assert_eq!(svc.mode_for(&path("Source/a.cpp")), Mode::Exclusive);
}

#[tokio::test]
async fn a_stored_policy_that_no_longer_parses_fails_the_repository_closed() {
    let w = world();
    let svc = make_repo(&w, "game").await;
    let rec = w
        .meta
        .find_repo(&UserId::new("alice"), "game")
        .await
        .unwrap()
        .unwrap();
    let bad = stored_policy(blob(&svc, "[exlusive]\n").await);
    w.meta
        .commit_revision(&rec.id, bad, None, None, Utc::now())
        .await
        .unwrap();
    let restarted = build(&w, Rules::empty());
    let err = restarted.open("alice", "game").await.err().unwrap();
    assert!(matches!(err, PynError::InvalidRules(_)), "{err}");
}

#[tokio::test]
async fn the_active_policy_is_the_file_the_initial_policy_or_the_initial_policy_with_a_warning() {
    let w = world();
    let svc = make_repo(&w, "game").await;
    let none = svc.active_policy().await.unwrap();
    assert!(!none.from_file && none.commit.is_none() && none.warning.is_none());

    put_policy(&svc, &admin("alice"), EXCLUSIVE_POLICY, None)
        .await
        .unwrap();
    let file = svc.active_policy().await.unwrap();
    assert!(file.from_file && file.commit.is_some() && file.warning.is_none());
    assert_eq!(file.rules.entries().len(), 1);

    let rec = w
        .meta
        .find_repo(&UserId::new("alice"), "game")
        .await
        .unwrap()
        .unwrap();
    let bad = stored_policy(blob(&svc, "[exlusive]\n").await);
    w.meta
        .commit_revision(&rec.id, bad, Some(RevisionId(1)), None, Utc::now())
        .await
        .unwrap();
    let invalid = svc.active_policy().await.unwrap();
    assert!(!invalid.from_file && invalid.commit.is_some());
    assert!(invalid.warning.unwrap().contains("invalid"));
    assert!(invalid.rules.entries().is_empty());
}

const LIMIT_POLICY: &str =
    "[meta]\ndefault = \"shared\"\nmax_locks_per_user = 2\n[exclusive]\npaths = [\"Content/\"]\n";

fn alice_session() -> Identity {
    Identity {
        user: UserId::new("alice"),
        credential: Credential::Session,
    }
}

async fn take(svc: &RepoService, name: &str) -> Result<pyn_core::Lock, PynError> {
    svc.checkout(&path(&format!("Content/{name}")), &UserId::new("bob"), None)
        .await
}

#[tokio::test]
async fn the_server_default_limit_applies_until_the_repository_or_policy_sets_one() {
    let w = world();
    let repos = build(&w, Rules::empty()).with_default_max_locks(1).unwrap();
    repos
        .create(&alice_session(), &UserId::new("alice"), "game", None, None)
        .await
        .unwrap();
    let open = repos.open("alice", "game").await.unwrap();
    let limit = open.service.lock_limit();
    assert_eq!((limit.max, limit.from_policy), (1, false));

    take(&open.service, "a").await.unwrap();
    let err = take(&open.service, "b").await.unwrap_err();
    assert!(
        matches!(err, PynError::LockLimitReached { limit: 1 }),
        "{err}"
    );

    let settings = pyn_core::RepoSettings {
        max_locks: Some(3),
        ..Default::default()
    };
    let update = pyn_core::RepoUpdate {
        settings: Some(settings),
        ..Default::default()
    };
    repos
        .update(&alice_session(), &open.record, update)
        .await
        .unwrap();
    let open = repos.open("alice", "game").await.unwrap();
    assert_eq!(
        open.service.lock_limit().max,
        3,
        "the setting beats the server default"
    );
    take(&open.service, "b").await.unwrap();
}

#[tokio::test]
async fn the_policy_limit_wins_over_the_setting_and_cannot_be_changed_as_a_setting() {
    let w = world();
    let svc = make_repo(&w, "game").await;
    let record = w.repos.open("alice", "game").await.unwrap().record;
    let set = |max_locks| pyn_core::RepoUpdate {
        settings: Some(pyn_core::RepoSettings {
            max_locks,
            ..Default::default()
        }),
        ..Default::default()
    };
    let record = w
        .repos
        .update(&alice_session(), &record, set(Some(4)))
        .await
        .unwrap();
    put_policy(&svc, &admin("alice"), LIMIT_POLICY, None)
        .await
        .unwrap();

    let open = w.repos.open("alice", "game").await.unwrap();
    let limit = w.repos.lock_limit(&open.record).await.unwrap();
    assert_eq!((limit.max, limit.from_policy), (2, true));
    assert_eq!(
        open.record.settings.max_locks,
        Some(4),
        "the setting is kept underneath"
    );

    for attempt in [Some(5), None] {
        let err = w
            .repos
            .update(&alice_session(), &record, set(attempt))
            .await
            .unwrap_err();
        assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    }
    w.repos
        .update(&alice_session(), &record, set(Some(4)))
        .await
        .expect("restating the stored value is not a change");

    take(&open.service, "a").await.unwrap();
    take(&open.service, "b").await.unwrap();
    let err = take(&open.service, "c").await.unwrap_err();
    assert!(
        matches!(err, PynError::LockLimitReached { limit: 2 }),
        "{err}"
    );
}

#[tokio::test]
async fn a_policy_change_moves_the_limit_at_once_and_keeps_existing_locks() {
    let w = world();
    let svc = make_repo(&w, "game").await;
    put_policy(&svc, &admin("alice"), LIMIT_POLICY, None)
        .await
        .unwrap();
    take(&svc, "a").await.unwrap();
    take(&svc, "b").await.unwrap();

    svc.checkout(&path(POLICY), &UserId::new("alice"), Some(RevisionId(1)))
        .await
        .unwrap();
    let lower = LIMIT_POLICY.replace("= 2", "= 1");
    put_policy(&svc, &admin("alice"), &lower, Some(1))
        .await
        .unwrap();
    assert_eq!(svc.lock_limit().max, 1);
    assert_eq!(svc.locks().await.unwrap().len(), 2, "no lock is released");
    let err = take(&svc, "c").await.unwrap_err();
    assert!(
        matches!(err, PynError::LockLimitReached { limit: 1 }),
        "{err}"
    );
    take(&svc, "a").await.expect("renewing is always allowed");

    svc.checkout(&path(POLICY), &UserId::new("alice"), Some(RevisionId(2)))
        .await
        .unwrap();
    let dropped = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n";
    put_policy(&svc, &admin("alice"), dropped, Some(2))
        .await
        .unwrap();
    let limit = svc.lock_limit();
    assert_eq!(
        (limit.max, limit.from_policy),
        (5, false),
        "back to the server default"
    );

    let restarted = build(&w, Rules::empty());
    let svc = restarted.open("alice", "game").await.unwrap().service;
    assert!(!svc.lock_limit().from_policy);
}

#[tokio::test]
async fn an_invalid_policy_limit_is_rejected() {
    let w = world();
    let svc = make_repo(&w, "game").await;
    for bad in [
        "[meta]\nmax_locks_per_user = 0\n",
        "[meta]\nmax_locks_per_user = -1\n",
        "[meta]\nmax_locks_per_user = \"five\"\n",
        "max_locks_per_user = 3\n",
    ] {
        let err = put_policy(&svc, &admin("alice"), bad, None)
            .await
            .unwrap_err();
        assert!(matches!(err, PynError::InvalidRules(_)), "{bad}: {err}");
    }
    assert!(svc.head(&path(POLICY)).await.unwrap().is_none());
}

#[tokio::test]
async fn repository_creation_takes_the_limit_and_validates_it() {
    let w = world();
    let made = w
        .repos
        .create(
            &alice_session(),
            &UserId::new("alice"),
            "game",
            None,
            Some(pyn_core::RepoSettings {
                max_locks: Some(7),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    assert_eq!(made.settings.max_locks, Some(7));
    assert_eq!(w.repos.lock_limit(&made).await.unwrap().max, 7);

    for bad in [0, 10_001] {
        let err = w
            .repos
            .create(
                &alice_session(),
                &UserId::new("alice"),
                "other",
                None,
                Some(pyn_core::RepoSettings {
                    max_locks: Some(bad),
                    ..Default::default()
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, PynError::InvalidRequest(_)), "{bad}: {err}");
    }
    assert!(build(&w, Rules::empty()).with_default_max_locks(0).is_err());
}

#[tokio::test]
async fn another_server_copy_sees_a_policy_change_on_its_next_request() {
    let w = world();
    let svc_a = make_repo(&w, "game").await;
    let copy_b = build(&w, Rules::empty());
    let svc_b = copy_b.open("alice", "game").await.unwrap().service;
    assert_eq!(svc_b.mode_for(&path("Source/a.cpp")), Mode::Exclusive);

    put_policy(&svc_a, &admin("alice"), EXCLUSIVE_POLICY, None)
        .await
        .unwrap();
    let svc_b = copy_b.open("alice", "game").await.unwrap().service;
    assert_eq!(svc_b.mode_for(&path("Source/a.cpp")), Mode::Shared);
}

#[tokio::test]
async fn a_preview_lists_conversions_and_released_locks_without_applying_them() {
    let w = world();
    let svc = make_repo(&w, "game").await;
    put_policy(&svc, &admin("alice"), EXCLUSIVE_POLICY, None)
        .await
        .unwrap();
    let map = path("Content/a.umap");
    svc.checkout(&map, &UserId::new("bob"), None).await.unwrap();
    let src = path("Source/a.cpp");
    let c = blob(&svc, "x").await;
    svc.checkin(&admin("alice"), &src, c, None, "add".into())
        .await
        .unwrap();
    let before = svc.locks().await.unwrap().len();

    let preview = svc
        .preview_policy(&admin("alice"), SHARED_POLICY_ALL)
        .await
        .unwrap();
    assert!(preview.to_exclusive.is_empty());
    assert!(preview.to_shared.contains(&map), "{preview:?}");
    assert_eq!(
        preview
            .released_locks
            .iter()
            .map(|l| &l.path)
            .collect::<Vec<_>>(),
        [&map]
    );

    let stricter = svc
        .preview_policy(&admin("alice"), "[meta]\ndefault = \"exclusive\"\n")
        .await
        .unwrap();
    assert!(stricter.to_exclusive.contains(&src), "{stricter:?}");
    assert!(stricter.released_locks.is_empty());

    assert_eq!(svc.locks().await.unwrap().len(), before, "nothing applied");
    assert_eq!(svc.mode_for(&map), Mode::Exclusive);

    let err = svc
        .preview_policy(&writer("bob"), SHARED_POLICY_ALL)
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::Forbidden(Permission::EditPolicy)),
        "{err}"
    );
    let err = svc
        .preview_policy(&admin("alice"), "not toml [")
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::InvalidRules(_)), "{err}");
}

async fn audit_of(
    w: &World,
    svc: &RepoService,
    action: AuditAction,
) -> Vec<(Option<RepoPath>, String)> {
    let query = AuditQuery {
        limit: 200,
        action: Some(action),
        ..Default::default()
    };
    let log = w
        .audit
        .list(&pyn_core::AuditScope::Repo(svc.repo().clone()), &query)
        .await
        .unwrap();
    log.into_iter().rev().map(|e| (e.path, e.detail)).collect()
}

#[tokio::test]
async fn exclusive_to_shared_keeps_history_releases_locks_and_audits_each_path() {
    let w = world();
    let svc = make_repo(&w, "game").await;
    let alice = admin("alice");
    put_policy(&svc, &alice, EXCLUSIVE_POLICY, None)
        .await
        .unwrap();
    let (a, b) = (path("Content/a.umap"), path("Content/b.umap"));
    let bob = admin("bob");
    for (p, text) in [(&a, "1"), (&b, "2")] {
        svc.checkout(p, &bob.user, None).await.unwrap();
        let c = blob(&svc, text).await;
        svc.checkin(&bob, p, c, None, "add".into()).await.unwrap();
    }
    svc.checkout(&a, &bob.user, Some(RevisionId(1)))
        .await
        .unwrap();
    svc.checkout(&path(POLICY), &alice.user, Some(RevisionId(1)))
        .await
        .unwrap();
    put_policy(&svc, &alice, SHARED_POLICY_ALL, Some(1))
        .await
        .unwrap();

    assert_eq!(svc.mode_for(&a), Mode::Shared);
    assert!(svc.locks().await.unwrap().is_empty());
    let history = svc.history(&a).await.unwrap();
    assert_eq!(history.len(), 1, "no conversion revision: history is kept");
    assert_eq!(history[0].mode, Some(Mode::Exclusive));
    let c = blob(&svc, "3").await;
    svc.checkin(&bob, &a, c, Some(RevisionId(1)), "shared now".into())
        .await
        .unwrap();

    let converted = audit_of(&w, &svc, AuditAction::ModeConverted).await;
    let paths: Vec<_> = converted.iter().filter_map(|(p, _)| p.clone()).collect();
    assert!(paths.contains(&a) && paths.contains(&b), "{converted:?}");
    assert!(
        converted
            .iter()
            .all(|(_, d)| d.contains("exclusive -> shared"))
    );
    let released = audit_of(&w, &svc, AuditAction::ForceUnlock).await;
    assert_eq!(released.len(), 1, "{released:?}");
    assert_eq!(released[0].0.as_ref(), Some(&a));
}

#[tokio::test]
async fn shared_to_exclusive_records_a_conversion_revision_and_then_needs_a_lock() {
    let w = world();
    let svc = make_repo(&w, "game").await;
    let alice = admin("alice");
    put_policy(&svc, &alice, SHARED_POLICY_ALL, None)
        .await
        .unwrap();
    let (src, map) = (path("Source/a.cpp"), path("Content/a.umap"));
    let c = blob(&svc, "x").await;
    svc.checkin(&alice, &src, c, None, "add".into())
        .await
        .unwrap();
    svc.checkin(&alice, &map, c, None, "add".into())
        .await
        .unwrap();
    svc.checkout(&path(POLICY), &alice.user, Some(RevisionId(1)))
        .await
        .unwrap();
    put_policy(&svc, &alice, EXCLUSIVE_POLICY, Some(1))
        .await
        .unwrap();

    let history = svc.history(&map).await.unwrap();
    assert_eq!(history.len(), 2);
    let (first, conv) = (&history[0], &history[1]);
    assert_eq!(first.mode, Some(Mode::Shared));
    assert_eq!(conv.mode, Some(Mode::Exclusive));
    assert_eq!(conv.content, c, "the current content carries over");
    assert_eq!(conv.restored_from, None);
    assert_eq!(
        svc.history(&src).await.unwrap().len(),
        1,
        "unchanged paths get none"
    );

    let c2 = blob(&svc, "y").await;
    let err = svc
        .checkin(&alice, &map, c2, Some(conv.id), "edit".into())
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::LockRequired(_)), "{err}");
    svc.checkout(&map, &alice.user, Some(conv.id))
        .await
        .unwrap();
    svc.checkin(&alice, &map, c2, Some(conv.id), "edit".into())
        .await
        .unwrap();

    let converted = audit_of(&w, &svc, AuditAction::ModeConverted).await;
    let entry = converted
        .iter()
        .find(|(p, _)| p.as_ref() == Some(&map))
        .unwrap();
    assert!(entry.1.contains("shared -> exclusive"), "{entry:?}");
    assert!(entry.1.contains(&format!("r{}", conv.id)), "{entry:?}");
}

#[tokio::test]
async fn a_folder_rule_converts_path_by_path() {
    let w = world();
    let svc = make_repo(&w, "game").await;
    let alice = admin("alice");
    let both = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\", \"Art/\"]\n";
    put_policy(&svc, &alice, both, None).await.unwrap();
    let (keep, drop, new) = (path("Art/b.psd"), path("Content/a.umap"), path("Docs/n.md"));
    for p in [&keep, &drop] {
        svc.checkout(p, &alice.user, None).await.unwrap();
        let c = blob(&svc, "x").await;
        svc.checkin(&alice, p, c, None, "add".into()).await.unwrap();
    }
    let c = blob(&svc, "n").await;
    svc.checkin(&alice, &new, c, None, "add".into())
        .await
        .unwrap();

    svc.checkout(&path(POLICY), &alice.user, Some(RevisionId(1)))
        .await
        .unwrap();
    let swapped = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Art/\", \"Docs/\"]\n";
    put_policy(&svc, &alice, swapped, Some(1)).await.unwrap();

    let converted = audit_of(&w, &svc, AuditAction::ModeConverted).await;
    let by_path = |p: &RepoPath| {
        converted
            .iter()
            .find(|(q, _)| q.as_ref() == Some(p))
            .map(|(_, d)| d.clone())
    };
    assert!(by_path(&drop).unwrap().contains("exclusive -> shared"));
    assert!(by_path(&new).unwrap().contains("shared -> exclusive"));
    assert_eq!(by_path(&keep), None, "an unchanged path is not converted");
    assert_eq!(svc.history(&new).await.unwrap().len(), 2);
    assert_eq!(svc.history(&keep).await.unwrap().len(), 1);
    assert_eq!(svc.history(&drop).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_policy_change_that_converts_nothing_audits_no_conversions() {
    let w = world();
    let svc = make_repo(&w, "game").await;
    let alice = admin("alice");
    put_policy(&svc, &alice, EXCLUSIVE_POLICY, None)
        .await
        .unwrap();
    svc.checkout(&path(POLICY), &alice.user, Some(RevisionId(1)))
        .await
        .unwrap();
    let same = format!("{EXCLUSIVE_POLICY}\n# tweak\n");
    put_policy(&svc, &alice, &same, Some(1)).await.unwrap();
    assert!(
        audit_of(&w, &svc, AuditAction::ModeConverted)
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn a_repository_starts_under_its_initial_policy_and_an_older_one_under_the_fallback() {
    let w = world();
    let starter = build(&w, Rules::empty())
        .with_initial_policy("[meta]\ndefault = \"shared\"\n")
        .unwrap();
    let alice = Identity {
        user: UserId::new("alice"),
        credential: Credential::Session,
    };
    let owner = UserId::new("alice");
    starter
        .create(&alice, &owner, "fresh", None, None)
        .await
        .unwrap();
    let record = w.meta.find_repo(&owner, "fresh").await.unwrap().unwrap();
    assert!(record.initial_policy.is_some());
    let fresh = starter.open("alice", "fresh").await.unwrap().service;
    assert_eq!(fresh.mode_for(&path("Source/a.cpp")), Mode::Shared);

    let mut old = record.clone();
    old.id = pyn_core::RepoId::new("old-id");
    old.name = "old".into();
    old.initial_policy = None;
    w.meta.create_repo(old).await.unwrap();
    let old = starter.open("alice", "old").await.unwrap().service;
    assert_eq!(old.mode_for(&path("Source/a.cpp")), Mode::Exclusive);

    put_policy(
        &fresh,
        &admin("alice"),
        "[meta]\ndefault = \"exclusive\"\n",
        None,
    )
    .await
    .unwrap();
    assert_eq!(fresh.mode_for(&path("Source/a.cpp")), Mode::Exclusive);
}

#[test]
fn extensions_match_whatever_their_case_and_names_do_not() {
    let rules = Rules::from_toml(
        "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"**/*.png\", \"**/*.UASSET\", \"Art/Key.psd\", \"Maps/\"]\n",
    )
    .unwrap();
    let mode = |p: &str| rules.mode_for(&RepoPath::new(p).unwrap());
    for exclusive in [
        "Hero.PNG",
        "a/Hero.Png",
        "Level.uasset",
        "Level.UASSET",
        "Art/Key.PSD",
        "Maps/a",
    ] {
        assert_eq!(mode(exclusive), Mode::Exclusive, "{exclusive}");
    }
    for shared in ["art/Key.psd", "Art/key.psd", "maps/a", "Hero.png.bak"] {
        assert_eq!(mode(shared), Mode::Shared, "{shared}");
    }
}
