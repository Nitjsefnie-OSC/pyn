//! A repository's own default branch, every `MetadataStore` and access store pair through `Repositories` (#2055).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{TimeZone, Utc};

use super::push::{Files, build_merge, objects};
use super::{Access, HookedMeta, Store};
use crate::branch::Branch;
use crate::enforce::{WriteGuard, WritePath};
use crate::memory::{MemoryAuditStore, MemoryObjectStore};
use crate::merge::{FastForward, MergeRequest, MergeWrite, Resolution};
use crate::service::OpenPull;
use crate::{
    AccessService, AuditAction, AuditQuery, AuditScope, AuditStore, Credential, FileMode, Identity,
    ManualClock, MemoryLimitEvents, Mode, Permission, Person, Principal, PynError, RepoAbout,
    RepoPath, RepoRecord, RepoService, RepoUpdate, Repositories, Revision, RevisionId, Rules,
    UserId, Visibility,
};

const POLICY: &str = ".pyn/pyn.toml";
const SHARED: &str = "[meta]\ndefault = \"shared\"\n";
const LOCKED_TXT: &str = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"a.txt\"]\n";

struct World {
    meta: Store,
    repos: Arc<Repositories>,
    audit: Arc<MemoryAuditStore>,
}

fn alice() -> Identity {
    Identity {
        user: UserId::new("alice"),
        credential: Credential::Session,
    }
}

fn who() -> Principal {
    Principal::unrestricted(alice().user)
}

fn path(s: &str) -> RepoPath {
    RepoPath::new(s).unwrap()
}

async fn world(meta: Store, access_store: Access) -> World {
    let at = Utc.with_ymd_and_hms(2030, 1, 1, 12, 0, 0).unwrap();
    let clock = Arc::new(ManualClock::new(at));
    for name in ["alice", "bob"] {
        access_store
            .ensure_user(&UserId::new(name), at)
            .await
            .unwrap();
    }
    let access = Arc::new(
        AccessService::new(
            access_store,
            clock.clone(),
            Arc::new(MemoryLimitEvents::new()),
        )
        .with_registry(meta.clone()),
    );
    let audit = Arc::new(MemoryAuditStore::new());
    let repos = Arc::new(Repositories::new(
        meta.clone(),
        Arc::new(MemoryObjectStore::new()),
        audit.clone(),
        access,
        clock,
        Rules::empty(),
    ));
    World { meta, repos, audit }
}

impl World {
    async fn create(
        &self,
        default: Option<&str>,
        starter: Option<Mode>,
    ) -> (RepoRecord, Arc<RepoService>) {
        self.create_named("game", default, starter).await
    }

    async fn create_named(
        &self,
        name: &str,
        default: Option<&str>,
        starter: Option<Mode>,
    ) -> (RepoRecord, Arc<RepoService>) {
        let record = self
            .repos
            .create_with_starter(
                &alice(),
                &alice().user,
                name,
                None,
                None,
                starter,
                RepoAbout::default(),
                default,
                None,
            )
            .await
            .unwrap();
        let service = self.repos.open("alice", name).await.unwrap().service;
        (record, service)
    }

    /// A merge of `side` into main that keeps main's policy revision, as one made while the file could be shared.
    async fn merge_keeping_main(&self, record: &RepoRecord, svc: &RepoService, side: &str) {
        let head = async |branch: &str| svc.head_of(branch).await.unwrap().unwrap();
        let merge = MergeWrite {
            expected_head: head("main").await,
            other: head(side).await,
            adopted: Vec::new(),
            items: Vec::new(),
            author: Person::for_user(&alice().user, None),
            message: "keep main's policy".into(),
        };
        let (now, guard) = (Utc::now(), WriteGuard::unchecked(&alice().user));
        self.meta
            .commit_merge_on(&record.id, "main", merge, now, None, &guard, None)
            .await
            .unwrap();
    }

    async fn make_default(&self, record: &RepoRecord, to: &str) -> crate::Result<RepoRecord> {
        let update = RepoUpdate {
            default_branch: Some(to.to_string()),
            ..RepoUpdate::default()
        };
        self.repos.update(&alice(), record, update).await
    }
}

async fn put(
    svc: &RepoService,
    branch: &str,
    file: &str,
    text: &str,
    base: Option<u64>,
) -> crate::Result<Revision> {
    let content = svc.upload_blob(text.as_bytes().to_vec()).await?;
    if file == POLICY && base.is_some() {
        let (file, holder) = (path(file), alice().user);
        let lock = svc.checkout_on(branch, &file, &holder, base.map(RevisionId));
        lock.await?;
    }
    svc.checkin_on(
        branch,
        &who(),
        &path(file),
        content,
        FileMode::Regular,
        base.map(RevisionId),
        "change".into(),
    )
    .await
}

async fn fork_branch(svc: &RepoService, name: &str, start: &str) -> Branch {
    svc.create_branch(&who(), name, Some(start)).await.unwrap()
}

async fn names(svc: &RepoService) -> Vec<(String, bool)> {
    let all = svc.branches().await.unwrap();
    all.into_iter().map(|b| (b.name, b.default)).collect()
}

fn merge_of(source: &str, target: &str, resolutions: Vec<Resolution>) -> MergeRequest {
    MergeRequest {
        source: source.to_string(),
        target: Some(target.to_string()),
        fast_forward: FastForward::Allow,
        message: None,
        expect_target: None,
        resolutions,
    }
}

pub async fn a_repository_takes_the_default_branch_it_is_created_with(
    meta: Store,
    access_store: Access,
) {
    let w = world(meta, access_store).await;
    let refused = w
        .repos
        .create_with_starter(
            &alice(),
            &alice().user,
            "bad",
            None,
            None,
            None,
            RepoAbout::default(),
            Some("a..b"),
            None,
        )
        .await;
    assert!(matches!(refused, Err(PynError::InvalidBranchName(_))));
    assert!(w.repos.open("alice", "bad").await.is_err());

    let (_, svc) = w.create(Some("trunk"), Some(Mode::Shared)).await;
    assert_eq!(names(&svc).await, [("trunk".to_string(), true)]);
    assert!(svc.head_of("trunk").await.unwrap().is_some());
    assert!(matches!(
        svc.head_of("main").await,
        Err(PynError::BranchNotFound(_))
    ));
    assert!(svc.active_policy().await.unwrap().from_file);
    assert_eq!(svc.summary(0).await.unwrap().default_branch, "trunk");
    assert_eq!(svc.read_at(None, None).await.unwrap().name, "trunk");

    let art = path("art/a.png");
    svc.checkout(&art, &alice().user, None).await.unwrap();
    svc.release(&art, &alice().user).await.unwrap();

    fork_branch(&svc, "feature", "trunk").await;
    put(&svc, "feature", "notes.txt", "x\n", None)
        .await
        .unwrap();
    let feature = svc.branch("feature").await.unwrap();
    let status = svc
        .branch_status(&feature, chrono::Duration::days(1))
        .await
        .unwrap();
    assert_eq!((status.ahead, status.behind), (1, 0));
    assert!(matches!(
        svc.delete_branch(&who(), "feature", false).await,
        Err(PynError::BranchNotMerged(_))
    ));
    assert!(matches!(
        svc.delete_branch(&who(), "trunk", true).await,
        Err(PynError::InvalidRequest(_))
    ));
    assert!(matches!(
        svc.rename_branch(&who(), "trunk", "other").await,
        Err(PynError::InvalidRequest(_))
    ));
    let pull = OpenPull {
        title: "Notes".into(),
        body: String::new(),
        draft: false,
        base: None,
        head: "feature".into(),
    };
    assert_eq!(svc.open_pull(&who(), pull).await.unwrap().base, "trunk");

    let open = w.repos.open("alice", "game").await.unwrap().record;
    let forkable = RepoUpdate {
        visibility: Some(Visibility::Public),
        ..RepoUpdate::default()
    };
    w.repos.update(&alice(), &open, forkable).await.unwrap();
    let fork = w
        .repos
        .fork(&alice(), "alice", "game", &alice().user, Some("copy"), true)
        .await
        .unwrap();
    let copy = w.repos.open("alice", &fork.name).await.unwrap().service;
    assert_eq!(names(&copy).await, [("trunk".to_string(), true)]);
}

pub async fn changing_the_default_branch_keeps_locks_and_moves_the_policy_source(
    meta: Store,
    access_store: Access,
) {
    let w = world(meta, access_store).await;
    let (record, svc) = w.create(None, Some(Mode::Shared)).await;
    fork_branch(&svc, "trunk", "main").await;
    let art = path("art/a.png");
    let held = svc.checkout(&art, &alice().user, None).await.unwrap();
    assert!(matches!(
        w.repos
            .update(
                &Identity {
                    user: UserId::new("bob"),
                    credential: Credential::Session,
                },
                &record,
                RepoUpdate {
                    default_branch: Some("trunk".into()),
                    ..RepoUpdate::default()
                },
            )
            .await,
        Err(PynError::NotNamespaceOwner(_))
    ));
    assert!(matches!(
        w.make_default(&record, "nowhere").await,
        Err(PynError::BranchNotFound(_))
    ));

    w.make_default(&record, "trunk").await.unwrap();
    assert_eq!(
        names(&svc).await,
        [("trunk".to_string(), true), ("main".to_string(), false)]
    );
    assert_eq!(svc.lock_of(&art).await.unwrap(), Some(held));
    let log = w
        .audit
        .list(
            &AuditScope::Repo(record.id.clone()),
            &AuditQuery {
                action: Some(AuditAction::RepoUpdated),
                limit: 5,
                ..AuditQuery::default()
            },
        )
        .await
        .unwrap();
    assert!(
        log[0].detail.contains("default branch main -> trunk"),
        "{}",
        log[0].detail
    );

    let before = svc.head_of("main").await.unwrap();
    let notes = path("a.txt");
    let content = svc.upload_blob(b"one\n".to_vec()).await.unwrap();
    svc.checkin(&who(), &notes, content, None, "unnamed branch".into())
        .await
        .unwrap();
    assert_eq!(svc.head_of("main").await.unwrap(), before);

    put(&svc, "trunk", POLICY, LOCKED_TXT, Some(1))
        .await
        .unwrap();
    assert_eq!(svc.mode_for(&notes), Mode::Exclusive);

    svc.delete_branch(&who(), "main", false).await.unwrap();
}

pub async fn a_default_change_that_would_change_policy_is_refused(
    meta: Store,
    access_store: Access,
) {
    let w = world(meta, access_store).await;
    let (record, svc) = w.create(None, None).await;
    put(&svc, "main", POLICY, SHARED, None).await.unwrap();
    for name in ["behind", "own"] {
        fork_branch(&svc, name, "main").await;
    }
    put(&svc, "main", POLICY, LOCKED_TXT, Some(1))
        .await
        .unwrap();

    let update = RepoUpdate {
        default_branch: Some("behind".into()),
        description: Some(Some("new".into())),
        ..RepoUpdate::default()
    };
    let err = w.repos.update(&alice(), &record, update).await.unwrap_err();
    assert_eq!(err.code(), "default_branch_policy_differs", "{err}");
    let unchanged = w.repos.open("alice", "game").await.unwrap().record;
    assert_eq!(unchanged.about.description, None);
    assert_eq!(svc.default_branch_name().await.unwrap(), "main");

    put(
        &svc,
        "own",
        POLICY,
        "[meta]\ndefault = \"exclusive\"\n",
        Some(1),
    )
    .await
    .unwrap();
    assert!(matches!(
        w.make_default(&record, "own").await,
        Err(PynError::DefaultBranchPolicy { stale: None, .. })
    ));

    svc.merge(&who(), merge_of("main", "behind", Vec::new()))
        .await
        .unwrap();
    w.make_default(&record, "behind").await.unwrap();
    assert_eq!(svc.mode_for(&path("a.txt")), Mode::Exclusive);
    w.make_default(&record, "main").await.unwrap();
}

pub async fn a_default_change_that_would_alter_another_branchs_policy_is_refused(
    meta: Store,
    access_store: Access,
) {
    let w = world(meta, access_store).await;
    let (record, svc) = w.create(None, None).await;
    put(&svc, "main", POLICY, SHARED, None).await.unwrap();
    fork_branch(&svc, "side", "main").await;
    put(&svc, "side", POLICY, LOCKED_TXT, Some(1))
        .await
        .unwrap();
    let kept = "[meta]\ndefault = \"shared\"\n[shared]\npaths = [\"b.txt\"]\n";
    put(&svc, "main", POLICY, kept, Some(1)).await.unwrap();
    fork_branch(&svc, "next", "main").await;
    w.merge_keeping_main(&record, &svc, "side").await;

    let err = w.make_default(&record, "next").await.unwrap_err();
    assert!(
        matches!(&err, PynError::DefaultBranchPolicy { stale: Some(b), .. } if b == "side"),
        "{err}"
    );
    assert_eq!(svc.default_branch_name().await.unwrap(), "main");
}

pub async fn a_repository_with_no_commits_takes_any_default_name(
    meta: Store,
    access_store: Access,
) {
    let w = world(meta, access_store).await;
    let (record, svc) = w.create(None, None).await;
    w.make_default(&record, "trunk").await.unwrap();
    assert_eq!(names(&svc).await, [("trunk".to_string(), true)]);
    svc.checkout(&path("a.txt"), &alice().user, None)
        .await
        .unwrap();
    put(&svc, "trunk", "a.txt", "one\n", None).await.unwrap();
    assert!(svc.head_of("trunk").await.unwrap().is_some());
}

pub async fn a_write_judged_before_the_default_changed_is_refused(
    meta: Store,
    access_store: Access,
) {
    let w = world(meta, access_store).await;
    let (record, svc) = w.create(None, Some(Mode::Shared)).await;
    fork_branch(&svc, "trunk", "main").await;
    let repos = w.repos.clone();
    svc.before_next_write(WritePath::Checkin, async move {
        let update = RepoUpdate {
            default_branch: Some("trunk".into()),
            ..RepoUpdate::default()
        };
        repos.update(&alice(), &record, update).await.unwrap();
    });
    assert!(matches!(
        put(&svc, "trunk", "a.txt", "one\n", None).await,
        Err(PynError::PolicyChanged)
    ));
    put(&svc, "trunk", "a.txt", "one\n", None).await.unwrap();
}

/// A write that brings a policy file to a branch while the default branch moves under it.
#[derive(Debug, Clone, Copy)]
enum Racing {
    /// `trunk` becomes the default while someone without `edit_policy` brings it another policy.
    FastForward,
    Merge,
    Push,
    /// The default moves from `main` to `trunk` while `main` gets a policy releasing a lock.
    CheckinOnDefault,
    MergeIntoDefault,
    /// `trunk` becomes the default while it gets a policy releasing a lock.
    CheckinOnTarget,
}

fn without_edit_policy() -> Principal {
    Principal {
        user: UserId::new("alice"),
        permissions: [Permission::Read, Permission::Checkin].into(),
        email: None,
        acting_admin: None,
        outsider: false,
        narrowed: false,
        agent: None,
    }
}

/// One run with the switch placed after the `skip`th branch read; false once the write makes no such read.
async fn raced(w: &World, hooked: &HookedMeta, racing: Racing, skip: usize) -> bool {
    let name = format!("{racing:?}-{skip}").to_lowercase();
    let (record, svc) = w.create_named(&name, None, None).await;
    let escalation = matches!(racing, Racing::FastForward | Racing::Merge | Racing::Push);
    let (before, after) = match escalation {
        true => (SHARED, LOCKED_TXT),
        false => (LOCKED_TXT, SHARED),
    };
    put(&svc, "main", POLICY, before, None).await.unwrap();
    let a = path("a.txt");
    if !escalation {
        svc.checkout(&a, &alice().user, None).await.unwrap();
    }
    fork_branch(&svc, "trunk", "main").await;
    fork_branch(&svc, "change", "main").await;
    if matches!(racing, Racing::Merge | Racing::Push) {
        put(&svc, "trunk", "b.txt", "b\n", None).await.unwrap();
    }
    if matches!(
        racing,
        Racing::FastForward | Racing::Merge | Racing::Push | Racing::MergeIntoDefault
    ) {
        put(&svc, "change", POLICY, after, Some(1)).await.unwrap();
    }
    let target = match racing {
        Racing::CheckinOnDefault | Racing::MergeIntoDefault => "main",
        _ => "trunk",
    };

    let (switched, fired) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let hook = {
        let (repos, svc) = (w.repos.clone(), svc.clone());
        let (switched, fired) = (switched.clone(), fired.clone());
        let head = svc.head_of(target).await.unwrap();
        Box::new(move || {
            Box::pin(async move {
                // A switch after the write has landed is not this race.
                if svc.head_of(target).await.unwrap() != head {
                    return;
                }
                fired.store(true, Ordering::SeqCst);
                let update = RepoUpdate {
                    default_branch: Some("trunk".into()),
                    ..RepoUpdate::default()
                };
                let done = repos.update(&alice(), &record, update).await.is_ok();
                switched.store(done, Ordering::SeqCst);
            }) as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        })
    };
    let pushed = match racing {
        Racing::Push => {
            let tips = [
                svc.head_of("trunk").await.unwrap().unwrap(),
                svc.head_of("change").await.unwrap().unwrap(),
            ];
            let mut files = Files::new();
            for (branch, wanted) in [("trunk", None), ("change", Some(POLICY))] {
                for e in svc.snapshot_on(branch).await.unwrap().entries {
                    if wanted.is_none_or(|p| e.path.as_str() == p) {
                        files.insert(
                            e.path.to_string(),
                            (e.revision.file_mode, e.revision.content),
                        );
                    }
                }
            }
            Some(build_merge(&files, tips.to_vec(), "Merge change", 9))
        }
        _ => None,
    };
    let content = svc.upload_blob(after.as_bytes().to_vec()).await.unwrap();
    hooked.after_branch_read(skip, hook);

    let written = match racing {
        Racing::FastForward | Racing::Merge => svc
            .merge(
                &without_edit_policy(),
                merge_of("change", "trunk", Vec::new()),
            )
            .await
            .map(drop),
        Racing::MergeIntoDefault => svc
            .merge(&who(), merge_of("change", "main", Vec::new()))
            .await
            .map(drop),
        Racing::Push => svc
            .push_commits_recorded(
                &without_edit_policy(),
                "trunk",
                objects(&[pushed.as_ref().unwrap()]),
            )
            .await
            .map(drop),
        Racing::CheckinOnDefault | Racing::CheckinOnTarget => svc
            .checkin_on(
                target,
                &who(),
                &path(POLICY),
                content,
                FileMode::Regular,
                Some(RevisionId(1)),
                "release".into(),
            )
            .await
            .map(drop),
    };
    if !fired.load(Ordering::SeqCst) {
        hooked.after_branch_read(usize::MAX, Box::new(|| Box::pin(async {})));
        return false;
    }
    let switched = switched.load(Ordering::SeqCst);
    if escalation {
        assert!(
            !(switched && written.is_ok()),
            "{racing:?} after read {skip}: a writer without edit_policy changed the policy"
        );
    } else {
        let enforced = svc.active_policy().await.unwrap().rules.mode_for(&a);
        assert_eq!(
            svc.mode_for(&a),
            enforced,
            "{racing:?} after read {skip} ({written:?}): the applied policy is not the default's"
        );
        assert_eq!(
            svc.lock_of(&a).await.unwrap().is_some(),
            enforced == Mode::Exclusive,
            "{racing:?} after read {skip} ({written:?}): the lock does not match the policy"
        );
    }
    true
}

pub async fn a_default_change_anywhere_inside_a_policy_write_is_never_half_seen(
    meta: Store,
    access_store: Access,
) {
    let hooked = HookedMeta::over(meta);
    let w = world(hooked.clone(), access_store).await;
    for racing in [
        Racing::FastForward,
        Racing::Merge,
        Racing::Push,
        Racing::CheckinOnDefault,
        Racing::MergeIntoDefault,
        Racing::CheckinOnTarget,
    ] {
        let mut skip = 0;
        while raced(&w, &hooked, racing, skip).await {
            skip += 1;
        }
        assert!(skip > 0, "{racing:?} read no branch");
    }
}

pub async fn a_branch_made_while_the_default_changes_is_checked_too(
    meta: Store,
    access_store: Access,
) {
    let hooked = HookedMeta::over(meta);
    let w = world(hooked.clone(), access_store).await;
    let (record, svc) = w.create(None, None).await;
    put(&svc, "main", POLICY, SHARED, None).await.unwrap();
    fork_branch(&svc, "side", "main").await;
    put(&svc, "side", POLICY, LOCKED_TXT, Some(1))
        .await
        .unwrap();
    let kept = "[meta]\ndefault = \"shared\"\n[shared]\npaths = [\"b.txt\"]\n";
    put(&svc, "main", POLICY, kept, Some(1)).await.unwrap();
    fork_branch(&svc, "next", "main").await;
    w.merge_keeping_main(&record, &svc, "side").await;
    let side = svc.head_of("side").await.unwrap().unwrap().to_hex();
    svc.delete_branch(&who(), "side", true).await.unwrap();

    let late = svc.clone();
    hooked.on_update(Box::new(move || {
        Box::pin(async move {
            fork_branch(&late, "late", &side).await;
        })
    }));
    let err = w.make_default(&record, "next").await.unwrap_err();
    assert!(matches!(err, PynError::PolicyChanged), "{err}");
    assert_eq!(svc.default_branch_name().await.unwrap(), "main");
    let err = w.make_default(&record, "next").await.unwrap_err();
    assert!(
        matches!(&err, PynError::DefaultBranchPolicy { stale: Some(b), .. } if b == "late"),
        "{err}"
    );
}

pub async fn a_fork_taken_while_the_default_changes_keeps_one_branch(
    meta: Store,
    access_store: Access,
) {
    let hooked = HookedMeta::over(meta);
    let w = world(hooked.clone(), access_store).await;
    let (record, svc) = w.create(None, Some(Mode::Shared)).await;
    fork_branch(&svc, "trunk", "main").await;
    put(&svc, "trunk", "a.txt", "one\n", None).await.unwrap();
    let forkable = RepoUpdate {
        visibility: Some(Visibility::Public),
        ..RepoUpdate::default()
    };
    let record = w.repos.update(&alice(), &record, forkable).await.unwrap();
    let heads = [
        ("main", svc.head_of("main").await.unwrap()),
        ("trunk", svc.head_of("trunk").await.unwrap()),
    ];

    let repos = w.repos.clone();
    hooked.on_fork(Box::new(move || {
        Box::pin(async move {
            let update = RepoUpdate {
                default_branch: Some("trunk".into()),
                ..RepoUpdate::default()
            };
            repos.update(&alice(), &record, update).await.unwrap();
        })
    }));
    w.repos
        .fork(&alice(), "alice", "game", &alice().user, Some("copy"), true)
        .await
        .unwrap();
    assert_eq!(svc.default_branch_name().await.unwrap(), "trunk");
    let copy = w.repos.open("alice", "copy").await.unwrap().service;
    let found = copy.branches().await.unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!((found[0].name.as_str(), found[0].head), heads[0]);
    assert!(found[0].default);
}
