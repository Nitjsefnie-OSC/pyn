//! Repository creation can make the first commit hold the starter policy.

use std::sync::Arc;

use chrono::{TimeZone, Utc};

use super::{Access, Store};
use crate::memory::{MemoryAuditStore, MemoryObjectStore};
use crate::rules::starter_policy;
use crate::{
    AccessService, Credential, FileMode, Identity, ManualClock, MemoryLimitEvents, Mode, PynError,
    RepoPath, Repositories, Rules, UserId,
};

fn alice() -> Identity {
    Identity {
        user: UserId::new("alice"),
        credential: Credential::Session,
    }
}

async fn repositories(meta: Store, access_store: Access) -> (Repositories, Arc<AccessService>) {
    let at = Utc.with_ymd_and_hms(2030, 1, 1, 12, 0, 0).unwrap();
    let clock = Arc::new(ManualClock::new(at));
    access_store
        .ensure_user(&UserId::new("alice"), at)
        .await
        .unwrap();
    let access = Arc::new(
        AccessService::new(
            access_store,
            clock.clone(),
            Arc::new(MemoryLimitEvents::new()),
        )
        .with_registry(meta.clone()),
    );
    let repos = Repositories::new(
        meta,
        Arc::new(MemoryObjectStore::new()),
        Arc::new(MemoryAuditStore::new()),
        access.clone(),
        clock,
        Rules::empty(),
    );
    (repos, access)
}

pub async fn a_starter_creation_commits_the_policy_file_first(meta: Store, access_store: Access) {
    let (repos, _) = repositories(meta, access_store).await;
    let who = alice();
    for (name, default) in [("shared", Mode::Shared), ("locked", Mode::Exclusive)] {
        repos
            .create_with_starter(
                &who,
                &who.user,
                name,
                None,
                None,
                Some(default),
                crate::RepoAbout::default(),
                None,
                None,
            )
            .await
            .unwrap();
        let svc = repos.open("alice", name).await.unwrap().service;
        let policy = svc.active_policy().await.unwrap();
        assert!(policy.from_file && policy.commit.is_some(), "{name}");
        assert_eq!(
            policy
                .rules
                .mode_for(&RepoPath::new("notes/none.unknown").unwrap()),
            default
        );
        let history = svc
            .history(&RepoPath::new(".pyn/pyn.toml").unwrap())
            .await
            .unwrap();
        assert_eq!(history.len(), 1, "{name}");
        assert_eq!(history[0].author, who.user);
        let text = starter_policy(default).into_bytes();
        let stored = svc.upload_blob(text).await.unwrap();
        assert_eq!(history[0].content, stored, "{name}: the starter text");
    }
}

pub async fn creation_without_a_starter_leaves_the_repository_empty(
    meta: Store,
    access_store: Access,
) {
    let (repos, _) = repositories(meta, access_store).await;
    let who = alice();
    repos
        .create(&who, &who.user, "empty", None, None)
        .await
        .unwrap();
    let svc = repos.open("alice", "empty").await.unwrap().service;
    let policy = svc.active_policy().await.unwrap();
    assert!(!policy.from_file && policy.commit.is_none());
    assert!(
        svc.history(&RepoPath::new(".pyn/pyn.toml").unwrap())
            .await
            .unwrap()
            .is_empty()
    );
}

pub async fn an_import_policy_lasts_until_the_default_branch_has_a_policy_file(
    meta: Store,
    access_store: Access,
) {
    const INITIAL: &str = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"**/*.png\"]\n";
    const IMPORT: &str = "[meta]\ndefault = \"shared\"\n";
    const FILED: &str = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"b.txt\"]\n";
    let at = Utc.with_ymd_and_hms(2030, 1, 1, 12, 0, 0).unwrap();
    let clock = Arc::new(ManualClock::new(at));
    access_store
        .ensure_user(&UserId::new("alice"), at)
        .await
        .unwrap();
    let access = Arc::new(
        AccessService::new(
            access_store,
            clock.clone(),
            Arc::new(MemoryLimitEvents::new()),
        )
        .with_registry(meta.clone()),
    );
    let objects = Arc::new(MemoryObjectStore::new());
    // Each call has its own service cache, as another server copy would.
    let server = || {
        Repositories::new(
            meta.clone(),
            objects.clone(),
            Arc::new(MemoryAuditStore::new()),
            access.clone(),
            clock.clone(),
            Rules::empty(),
        )
        .with_initial_policy(INITIAL)
        .unwrap()
    };
    let repos = server();
    let who = alice();
    let create = |name: &'static str, starter: Option<Mode>, import: &'static str| {
        repos.create_with_starter(
            &who,
            &who.user,
            name,
            None,
            None,
            starter,
            crate::RepoAbout::default(),
            None,
            Some(import.to_string()),
        )
    };
    let invalid = create("bad", None, "not [toml").await;
    assert!(matches!(invalid, Err(PynError::InvalidRules(_))));
    let both = create("both", Some(Mode::Shared), IMPORT).await;
    assert!(matches!(both, Err(PynError::InvalidRequest(_))));
    assert!(repos.open("alice", "bad").await.is_err());
    assert!(repos.open("alice", "both").await.is_err());

    let record = create("moved", None, IMPORT).await.unwrap();
    let open = repos.open("alice", "moved").await.unwrap().service;
    let admin = access.principal(&record.id, &who.user).await.unwrap();
    let png = RepoPath::new("a.png").unwrap();
    let first = open.upload_blob(b"one".to_vec()).await.unwrap();
    let rev = open
        .checkin(&admin, &png, first, None, "import".into())
        .await
        .unwrap();
    open.create_branch(&admin, "old", None).await.unwrap();
    let second = open.upload_blob(b"two".to_vec()).await.unwrap();
    let on_old = open
        .checkin_based(
            "old",
            &admin,
            &png,
            second,
            FileMode::Regular,
            &crate::Base::Commit(rev.commit.to_hex()),
            "import".into(),
        )
        .await
        .unwrap();
    let active = open.active_policy().await.unwrap();
    assert!(!active.from_file);
    assert_eq!(active.rules.mode_for(&png), Mode::Shared);

    let filed = open.upload_blob(FILED.as_bytes().to_vec()).await.unwrap();
    let policy_path = RepoPath::new(".pyn/pyn.toml").unwrap();
    open.checkin(&admin, &policy_path, filed, None, "policy".into())
        .await
        .unwrap();
    let third = open.upload_blob(b"three".to_vec()).await.unwrap();
    for repos in [&repos, &server()] {
        let svc = repos.open("alice", "moved").await.unwrap().service;
        assert_eq!(svc.mode_for(&png), Mode::Shared, "the file's rules");
        let refused = svc
            .checkin_based(
                "old",
                &admin,
                &png,
                third,
                FileMode::Regular,
                &crate::Base::Commit(on_old.revision.commit.to_hex()),
                "late".into(),
            )
            .await;
        assert!(
            matches!(refused, Err(PynError::LockRequired(_))),
            "{refused:?}"
        );
    }
}
