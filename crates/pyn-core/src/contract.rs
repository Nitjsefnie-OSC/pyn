//! Behaviour every `MetadataStore` must satisfy, run against the store passed in.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use chrono::{Duration, TimeZone, Utc};

use crate::access::{
    AccessMode, AccountKind, AccountRecord, AccountStatus, InvitationAccept, InvitationCreate,
    InvitationGrant, InviteId, InviteRecord, MaybeKnown, NewAccount, OrgInvitation, OrgRole,
    Permission, Principal, RegistrationMode, RepoAccess, Role, RoleDefinitions, RoleSource,
    ServerInvitation, ServerSettings, ServiceCredentialRecord, ServiceScope, SessionRecord,
    SignupStage, SshKeyRecord, TeamRecord, TokenId, TokenRecord, VerificationRecord,
};
use crate::clock::Clock;
use crate::fixtures::new_token;
use crate::memory::{MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore};
use crate::ratelimit::RateLimitStore;
use crate::repo_policy::{
    CreationEffect, CreationRule, CreationScope, CreationSubject, MemberCreation, RepoPolicy,
};
use crate::types::{AccountId, TeamId};
use crate::{
    AccessService, AccessStore, Credential, Identity, NewToken, OrgDeleteMark, OrgMemberChange,
    RepoMember, Repositories, TokenExpiry,
};
use crate::{
    AuditAction, AuditQuery, AuditScope, AuditStore, Base, ChangeEntry, FileMode, ManualClock,
    MetadataStore, ObjectId, PynError, RepoId, RepoLink, RepoPath, RepoRecord, RepoService,
    RepoSettings, RepoUpdate, RevisionId, Rules, ServiceConfig, UserId, Visibility,
};
use crate::{ReviewerCandidates, ReviewerSearch};

pub type Store = Arc<dyn MetadataStore>;
pub type Access = Arc<dyn AccessStore>;
pub type Audit = Arc<dyn AuditStore>;
pub type RateLimits = Arc<dyn RateLimitStore>;
pub type Webhooks = Arc<dyn crate::WebhookStore>;

const RULES: &str = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n";

mod merging;
pub use merging::*;
mod compare;
pub use compare::*;
mod diff;
pub use diff::*;
mod pulls;
pub use pulls::*;
mod issues;
pub use issues::*;
mod reviews;
pub use reviews::*;
mod commit_filters;
mod path_log;
pub use commit_filters::*;
pub use path_log::*;
mod tags;
pub use tags::*;
mod read_at;
pub use read_at::*;
mod forks;
pub use forks::*;
mod branch_policy;
pub use branch_policy::*;
mod push;
pub use push::*;
mod submodules;
pub use submodules::*;
mod push_changes;
pub use push_changes::*;
mod fetch;
pub use fetch::*;
mod counting;
mod counts;
mod history;
mod verify;
pub use counting::CountingStore;
pub use counts::{
    a_listing_reads_heads_a_page_at_a_time_and_stops_at_its_bound,
    commit_counts_follow_adds_deletes_modes_branches_and_merges,
    the_summary_counts_exclusive_paths_against_the_live_policy,
    the_summary_counts_exclusive_paths_in_the_snapshot_it_reads,
};
pub use history::*;
mod history_listing;
pub use history_listing::*;
pub use verify::*;
mod deletion;
pub use deletion::*;
mod equal_merge;
mod push_merge;
pub use equal_merge::*;
pub use push_merge::*;
mod first_push;
pub use first_push::*;
mod large_push;
pub use large_push::*;
mod path_events;
pub use path_events::*;
mod file_at;
pub use file_at::*;
mod unnumbered;
pub use unnumbered::*;
mod import_histories;
pub use import_histories::*;
mod pushed_trees;
pub use pushed_trees::*;
mod lock_base;
pub use lock_base::*;
mod lease;
pub use lease::*;
mod namespace_locks;
pub use namespace_locks::*;
mod deleted_writes;
pub use deleted_writes::*;
mod object_record;
pub use object_record::*;
mod uploads;
pub use uploads::*;
mod lfs;
pub use lfs::*;
mod webhooks;
pub use webhooks::*;
mod outbox;
pub use outbox::*;
mod starter;
pub use starter::*;
mod default_branch;
pub use default_branch::*;
mod frozen;
pub use frozen::*;
mod repo_cap;
pub use repo_cap::*;
mod account_deletion;
pub use account_deletion::*;
mod self_service;
pub use self_service::*;
mod profiles;
pub use profiles::*;
mod stars;
pub use stars::*;
mod two_factor;
pub use two_factor::*;
mod watches;
pub use watches::*;
mod object_store;
pub use object_store::*;
mod announcements;
pub use announcements::*;
mod paging;
pub use paging::*;
mod enforcement;
pub use enforcement::*;
mod mode_changes;
pub use mode_changes::*;
mod batch;
mod member_roles;
pub use member_roles::*;
mod folding;
mod new_files;
mod readded;
pub use batch::*;
pub use folding::*;
pub use new_files::*;
pub use readded::*;
mod edited_from;
pub use edited_from::*;
mod base_commit;
pub use base_commit::*;
mod agents;
pub use agents::*;

use crate::ObjectBackend as _;

struct Harness {
    store: Store,
    svc: Arc<RepoService>,
    objects: Arc<MemoryObjectStore>,
    audit: Arc<MemoryAuditStore>,
    clock: Arc<ManualClock>,
    writes: Arc<crate::MemoryOwnerWrites>,
}

impl Harness {
    fn scope(&self) -> crate::RepoScope {
        crate::RepoScope::new(crate::AccountId::new("uowner"), self.svc.repo().clone())
    }

    /// Copies the objects `fork` records name into its space, as forking a repository does.
    async fn copy_to_fork(&self, fork: &RepoId) {
        let to = crate::RepoScope::new(crate::AccountId::new("uowner"), fork.clone());
        crate::repositories::forks::copy_fork_objects(
            self.store.as_ref(),
            self.objects.as_ref(),
            &self.scope(),
            &to,
            fork,
        )
        .await
        .unwrap();
    }

    /// The file content space of another repository of the same owner.
    fn content_of(&self, repo: &str) -> Arc<dyn crate::ObjectStore> {
        let scope = crate::RepoScope::new(crate::AccountId::new("uowner"), RepoId::new(repo));
        self.objects
            .store(&crate::Space::repo(&scope, crate::Area::Content))
    }

    /// The repository's file content space.
    fn content(&self) -> Arc<dyn crate::ObjectStore> {
        self.objects
            .store(&crate::Space::repo(&self.scope(), crate::Area::Content))
    }

    /// The repository's LFS space.
    fn lfs_store(&self) -> Arc<dyn crate::ObjectStore> {
        self.objects
            .store(&crate::Space::repo(&self.scope(), crate::Area::Lfs))
    }
}

/// `MetadataStore::delete_repo`, again while it is refused as busy: tests in one database lock repositories by their ids,
/// and many of them use the same.
pub async fn delete_repo(store: &Store, repo: &RepoId) -> bool {
    loop {
        match store.delete_repo(repo).await {
            Err(PynError::ServerBusy) => {}
            other => return other.unwrap(),
        }
    }
}

fn harness(store: Store) -> Harness {
    harness_with(store, RULES)
}

fn harness_with(store: Store, rules: &str) -> Harness {
    harness_on(
        store,
        Arc::new(MemoryObjectStore::new()),
        RepoId::new("game"),
        rules,
    )
}

fn harness_on(store: Store, objects: Arc<MemoryObjectStore>, repo: RepoId, rules: &str) -> Harness {
    let backend: Arc<dyn crate::ObjectBackend> = objects.clone();
    harness_over(store, objects, backend, repo, rules)
}

/// A harness whose service reaches `objects` through `backend`, a wrapper that may interfere.
fn harness_over(
    store: Store,
    objects: Arc<MemoryObjectStore>,
    backend: Arc<dyn crate::ObjectBackend>,
    repo: RepoId,
    rules: &str,
) -> Harness {
    let audit = Arc::new(MemoryAuditStore::new());
    let clock = Arc::new(ManualClock::new(
        Utc.with_ymd_and_hms(2026, 10, 8, 9, 0, 0).unwrap(),
    ));
    let writes = Arc::new(crate::MemoryOwnerWrites::new());
    let svc = Arc::new(
        RepoService::new(
            repo,
            Rules::from_toml(rules).unwrap(),
            store.clone(),
            backend,
            audit.clone(),
            crate::RepoServiceContext {
                owner: crate::UserId::new("owner"),
                owner_id: crate::AccountId::new("uowner"),
                clock: clock.clone(),
                limit_events: Arc::new(crate::MemoryLimitEvents::new()),
            },
            ServiceConfig::default(),
        )
        .with_owner_writes(writes.clone()),
    );
    Harness {
        store,
        svc,
        objects,
        audit,
        clock,
        writes,
    }
}

fn other_repo(h: &Harness) -> Harness {
    harness_on(
        h.store.clone(),
        h.objects.clone(),
        RepoId::new("other"),
        RULES,
    )
}

fn path(s: &str) -> RepoPath {
    RepoPath::new(s).unwrap()
}

fn user(s: &str) -> UserId {
    UserId::new(s)
}

fn who(s: &str) -> Principal {
    Principal::unrestricted(user(s))
}

async fn blob(h: &Harness, s: &str) -> ObjectId {
    h.svc.upload_blob(s.as_bytes().to_vec()).await.unwrap()
}

/// An exclusive file the default branch already has, at r1.
async fn existing(h: &Harness, p: &RepoPath) {
    let c = blob(h, "seed").await;
    checkin(h, &who("seed"), p, c, None, "seed".into())
        .await
        .unwrap();
}

pub async fn second_user_cannot_take_a_held_lock(store: Store) {
    let h = harness(store);
    let map = path("Content/Dungeon.umap");
    h.svc.checkout(&map, &user("alice"), None).await.unwrap();
    let err = h.svc.checkout(&map, &user("bob"), None).await.unwrap_err();
    assert!(
        matches!(err, PynError::LockHeld { ref owner, .. } if owner == &user("alice")),
        "{err}"
    );
}

pub async fn revisions_keep_the_mode_they_were_made_under(store: Store) {
    let h = harness(store);
    let (src, map) = (path("Source/a.cpp"), path("Content/a.umap"));
    let c = blob(&h, "x").await;
    let shared = checkin(&h, &who("alice"), &src, c, None, "s".into())
        .await
        .unwrap();
    h.svc.checkout(&map, &user("alice"), None).await.unwrap();
    let exclusive = checkin(&h, &who("alice"), &map, c, None, "e".into())
        .await
        .unwrap();
    assert_eq!(shared.mode, Some(crate::Mode::Shared));
    assert_eq!(exclusive.mode, Some(crate::Mode::Exclusive));
    let stored = h.svc.history(&map).await.unwrap();
    assert_eq!(stored[0].mode, Some(crate::Mode::Exclusive));
}

pub async fn racing_checkouts_have_exactly_one_winner(store: Store) {
    let h = harness(store);
    let map = path("Content/Dungeon.umap");
    let tasks: Vec<_> = (0..16)
        .map(|i| {
            let svc = h.svc.clone();
            let map = map.clone();
            tokio::spawn(async move {
                svc.checkout(&map, &user(&format!("u{i}")), None)
                    .await
                    .is_ok()
            })
        })
        .collect();
    let mut wins = 0;
    for t in tasks {
        wins += usize::from(t.await.unwrap());
    }
    assert_eq!(wins, 1);
}

pub async fn holder_can_renew_and_the_lease_moves_forward(store: Store) {
    let h = harness(store);
    let map = path("Content/Dungeon.umap");
    let first = h.svc.checkout(&map, &user("alice"), None).await.unwrap();
    h.clock.advance(Duration::hours(3));
    let renewed = h.svc.checkout(&map, &user("alice"), None).await.unwrap();
    assert_eq!(renewed.acquired_at, first.acquired_at);
    assert_eq!(renewed.expires_at, first.expires_at + Duration::hours(3));
}

pub async fn expired_lease_frees_the_file(store: Store) {
    let h = harness(store);
    let map = path("Content/Dungeon.umap");
    h.svc.checkout(&map, &user("alice"), None).await.unwrap();
    h.clock.advance(Duration::hours(8));
    assert!(h.svc.locks().await.unwrap().is_empty());
    h.svc.checkout(&map, &user("bob"), None).await.unwrap();
}

pub async fn expired_holder_cannot_check_in(store: Store) {
    let h = harness(store);
    let map = path("Content/Dungeon.umap");
    existing(&h, &map).await;
    let base = Some(RevisionId(1));
    h.svc.checkout(&map, &user("alice"), base).await.unwrap();
    h.clock.advance(Duration::hours(9));
    let c = blob(&h, "v1").await;
    let err = checkin(&h, &who("alice"), &map, c, base, "late".into())
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::LockRequired(_)), "{err}");
}

pub async fn exclusive_checkin_requires_the_lock(store: Store) {
    let h = harness(store);
    let map = path("Content/Dungeon.umap");
    existing(&h, &map).await;
    let (c, base) = (blob(&h, "v1").await, Some(RevisionId(1)));
    let err = checkin(&h, &who("alice"), &map, c, base, "sneaky".into())
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::LockRequired(_)), "{err}");

    h.svc.checkout(&map, &user("alice"), base).await.unwrap();
    let err = checkin(&h, &who("bob"), &map, c, base, "bypass".into())
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::LockHeld { .. }), "{err}");
    assert_eq!(
        h.svc.head(&map).await.unwrap().map(|r| r.id),
        base,
        "rejected checkins must not create revisions"
    );
}

pub async fn checkin_creates_a_revision_and_releases_the_lock(store: Store) {
    let h = harness(store);
    let map = path("Content/Dungeon.umap");
    h.svc.checkout(&map, &user("alice"), None).await.unwrap();
    let c1 = blob(&h, "v1").await;
    let r1 = checkin(&h, &who("alice"), &map, c1, None, "first".into())
        .await
        .unwrap();
    assert_eq!(r1.id, RevisionId(1));
    assert!(h.svc.locks().await.unwrap().is_empty());

    h.svc
        .checkout(&map, &user("bob"), Some(RevisionId(1)))
        .await
        .unwrap();
    let c2 = blob(&h, "v2").await;
    let r2 = checkin(
        &h,
        &who("bob"),
        &map,
        c2,
        Some(RevisionId(1)),
        "second".into(),
    )
    .await
    .unwrap();
    assert_eq!(r2.id, RevisionId(2));
    let hist = h.svc.history(&map).await.unwrap();
    assert_eq!(
        hist.iter().map(|r| r.author.as_str()).collect::<Vec<_>>(),
        ["alice", "bob"]
    );
}

pub async fn checkout_from_a_stale_copy_is_refused(store: Store) {
    let h = harness(store);
    let map = path("Content/Dungeon.umap");
    h.svc.checkout(&map, &user("alice"), None).await.unwrap();
    let c = blob(&h, "v1").await;
    checkin(&h, &who("alice"), &map, c, None, "first".into())
        .await
        .unwrap();

    let err = h.svc.checkout(&map, &user("bob"), None).await.unwrap_err();
    assert!(
        matches!(
            err,
            PynError::StaleBase {
                actual: Some(RevisionId(1)),
                ..
            }
        ),
        "{err}"
    );
    assert!(
        h.svc.locks().await.unwrap().is_empty(),
        "a refused checkout must not take the lock"
    );
}

pub async fn shared_paths_cannot_be_checked_out_and_reject_stale_checkins(store: Store) {
    let h = harness(store);
    let src = path("Source/Player.cpp");
    let err = h
        .svc
        .checkout(&src, &user("alice"), None)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::NotExclusive(_)), "{err}");

    let c1 = blob(&h, "a").await;
    checkin(&h, &who("alice"), &src, c1, None, "a".into())
        .await
        .unwrap();
    let c2 = blob(&h, "b").await;
    let err = h
        .svc
        .checkin(&who("bob"), &src, c2, None, "b".into())
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::StaleBase { .. }), "{err}");
}

pub async fn release_is_holder_only(store: Store) {
    let h = harness(store);
    let map = path("Content/Dungeon.umap");
    h.svc.checkout(&map, &user("alice"), None).await.unwrap();
    assert!(matches!(
        h.svc.release(&map, &user("bob")).await,
        Err(PynError::NotLockHolder(_))
    ));
    h.svc.release(&map, &user("alice")).await.unwrap();
    h.svc.checkout(&map, &user("bob"), None).await.unwrap();
}

pub async fn checkin_of_unknown_content_is_refused(store: Store) {
    let h = harness(store);
    let src = path("Source/a.cpp");
    let ghost = ObjectId::from_hex(pyn_object::Algorithm::Sha256, &"00".repeat(32)).unwrap();
    let err = checkin(&h, &who("alice"), &src, ghost, None, "x".into())
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::ObjectMissing(_)), "{err}");
}

pub async fn files_lists_heads_and_locks(store: Store) {
    let h = harness(store);
    let (a, m, n) = (
        path("Source/a.cpp"),
        path("Content/m.umap"),
        path("Content/n.umap"),
    );
    for (i, text) in ["one", "two"].into_iter().enumerate() {
        let c = blob(&h, text).await;
        let base = (i > 0).then_some(RevisionId(i as u64));
        checkin(&h, &who("alice"), &a, c, base, text.into())
            .await
            .unwrap();
    }
    h.svc.checkout(&n, &user("bob"), None).await.unwrap();
    let c = blob(&h, "n").await;
    checkin(&h, &who("bob"), &n, c, None, "n".into())
        .await
        .unwrap();
    h.svc.checkout(&m, &user("alice"), None).await.unwrap();

    let files = h.svc.files(None, 100).await.unwrap();
    let summary: Vec<_> = files
        .iter()
        .map(|f| {
            (
                f.path.as_str(),
                f.revision.map(|r| r.0),
                f.lock.as_ref().map(|l| l.holder.account().as_str()),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            ("Content/m.umap", None, Some("alice")),
            ("Content/n.umap", Some(1), None),
            ("Source/a.cpp", None, None),
        ]
    );

    let page = h.svc.files(Some(&path("Content/m.umap")), 1).await.unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].path.as_str(), "Content/n.umap");
}

fn rules_with_mixed_folder() -> Rules {
    Rules::from_toml(
        "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\", \"Mixed/lock.bin\"]\n",
    )
    .unwrap()
}

fn tree_service(store: &Store, h: &Harness) -> RepoService {
    RepoService::new(
        RepoId::new("game"),
        rules_with_mixed_folder(),
        store.clone(),
        h.objects.clone(),
        h.audit.clone(),
        crate::RepoServiceContext {
            owner: crate::UserId::new("owner"),
            owner_id: crate::AccountId::new("uowner"),
            clock: h.clock.clone(),
            limit_events: Arc::new(crate::MemoryLimitEvents::new()),
        },
        ServiceConfig::default(),
    )
}

pub async fn tree_lists_a_directory_with_last_change_mode_and_lock(store: Store) {
    let h = harness(store.clone());
    let svc = tree_service(&store, &h);
    assert!(svc.tree(None).await.unwrap().is_empty());

    for (p, text, by) in [
        ("README.md", "r", "alice"),
        ("Source/a.cpp", "a", "alice"),
        ("Source/deep/b.cpp", "b", "bob"),
        ("Mixed/lock.bin", "l", "bob"),
        ("Mixed/free.bin", "f", "bob"),
    ] {
        let p = path(p);
        let c = blob(&h, text).await;
        if svc.mode_for(&p) == crate::Mode::Exclusive {
            svc.checkout(&p, &user(by), None).await.unwrap();
        }
        svc.checkin(&who(by), &p, c, None, format!("add {text}"))
            .await
            .unwrap();
        h.clock.advance(Duration::minutes(1));
    }
    for (p, by, base) in [
        ("Content/m.umap", "carol", None),
        ("Content/deep/n.umap", "carol", None),
        ("Mixed/lock.bin", "bob", Some(RevisionId(1))),
    ] {
        svc.checkout(&path(p), &user(by), base).await.unwrap();
    }

    let root = svc.tree(None).await.unwrap();
    let mut said_by = std::collections::HashMap::new();
    for e in &root {
        if let Some(c) = e.last_commit {
            let commit = svc.get_commit(&c).await.unwrap();
            said_by.insert(e.name.clone(), commit.message.trim().to_string());
        }
    }
    let summary: Vec<_> = root
        .iter()
        .map(|e| {
            (
                e.name.as_str(),
                e.kind,
                e.mode,
                said_by.get(&e.name).map(String::as_str),
                e.lock.as_ref().map(|l| l.holder.account().as_str()),
                e.locked_count,
            )
        })
        .collect();
    use crate::tree::{EntryKind::*, EntryMode::*};
    assert_eq!(
        summary,
        [
            ("Content", Folder, Exclusive, None, None, Some(2)),
            ("Mixed", Folder, Mixed, Some("add f"), None, Some(1)),
            ("Source", Folder, Shared, Some("add b"), None, Some(0)),
            ("README.md", File, Shared, Some("add r"), None, None),
        ]
    );

    let source = svc.tree(Some(&path("Source"))).await.unwrap();
    let names: Vec<_> = source.iter().map(|e| (e.path.as_str(), e.kind)).collect();
    assert_eq!(names, [("Source/deep", Folder), ("Source/a.cpp", File)]);

    let content = svc.tree(Some(&path("Content"))).await.unwrap();
    let counts: Vec<_> = content
        .iter()
        .map(|e| (e.name.as_str(), e.locked_count, e.lock.is_some()))
        .collect();
    assert_eq!(counts, [("deep", Some(1), false), ("m.umap", None, true)]);
    assert_eq!(
        content[1].lock.as_ref().unwrap().holder.account(),
        &user("carol")
    );
    assert!(content[1].last_change.is_none());

    let mixed = svc.tree(Some(&path("Mixed"))).await.unwrap();
    let modes: Vec<_> = mixed.iter().map(|e| (e.name.as_str(), e.mode)).collect();
    assert_eq!(modes, [("free.bin", Shared), ("lock.bin", Exclusive)]);

    // The last commit of an entry is git's: a locked file the tree does not hold has none.
    let none = [None];
    assert_eq!(committed(&svc, &content).await[1..], none);
    let added = committed(&svc, &root).await;
    assert_eq!(added[0], None);
    let messages: Vec<_> = added[1..].iter().map(Option::as_deref).collect();
    assert_eq!(messages, [Some("add f"), Some("add b"), Some("add r")]);
    assert_eq!(
        committed(&svc, &source).await,
        [Some("add b".to_string()), Some("add a".to_string())]
    );

    // A removal changes the folder, though no file under it holds the removing commit.
    let dropped = path("Source/deep/b.cpp");
    let head = svc.head_of("main").await.unwrap().unwrap().to_hex();
    let based = std::collections::BTreeMap::from([(dropped.clone(), head)]);
    let gone = crate::Deletion {
        path: dropped,
        base: None,
    };
    let bob = who("bob");
    svc.checkin_changes_from("main", &bob, vec![], vec![gone], &based, "drop b".into())
        .await
        .unwrap();
    let root = svc.tree(None).await.unwrap();
    assert_eq!(committed(&svc, &root).await[2].as_deref(), Some("drop b"));

    // The mode is the tree's, on files only.
    for (p, mode) in [
        ("Bin/link", FileMode::Symlink),
        ("Bin/run.sh", FileMode::Executable),
    ] {
        let c = blob(&h, p).await;
        svc.checkin_as(&who("alice"), &path(p), c, mode, None, p.into())
            .await
            .unwrap();
    }
    let bin = svc.tree(Some(&path("Bin"))).await.unwrap();
    assert_eq!(
        file_modes(&bin),
        [Some(FileMode::Symlink), Some(FileMode::Executable)]
    );
    let root = svc.tree(None).await.unwrap();
    let regular = Some(FileMode::Regular);
    assert_eq!(file_modes(&root), [None, None, None, None, regular]);
    let content = svc.tree(Some(&path("Content"))).await.unwrap();
    assert_eq!(file_modes(&content), [None, None]);
}

fn file_modes(entries: &[crate::TreeEntry]) -> Vec<Option<FileMode>> {
    entries.iter().map(|e| e.file_mode).collect()
}

/// The message of each entry's `last_commit`.
async fn committed(svc: &crate::RepoService, entries: &[crate::TreeEntry]) -> Vec<Option<String>> {
    let mut out = Vec::new();
    for e in entries {
        out.push(match e.last_commit {
            Some(c) => Some(svc.commit_messages([c]).await.unwrap().remove(0).1),
            None => None,
        });
    }
    out
}

pub async fn tree_rejects_missing_directories_and_files(store: Store) {
    let h = harness(store);
    let c = blob(&h, "a").await;
    checkin(
        &h,
        &who("alice"),
        &path("Source/a.cpp"),
        c,
        None,
        "a".into(),
    )
    .await
    .unwrap();
    let missing = h.svc.tree(Some(&path("Nope"))).await.unwrap_err();
    assert!(matches!(missing, PynError::PathNotFound(_)), "{missing}");
    let file = h.svc.tree(Some(&path("Source/a.cpp"))).await.unwrap_err();
    assert!(matches!(file, PynError::InvalidRequest(_)), "{file}");
}

pub async fn languages_count_bytes_at_the_default_head_and_follow_new_commits(store: Store) {
    let h = harness(store);
    assert!(
        h.svc.languages().await.unwrap().is_empty(),
        "an empty repository"
    );
    for (p, text) in [
        ("Source/a.cpp", "int main() {}"),
        ("Source/b.rs", "fn main() {}\n"),
        ("README.md", "words that are not code"),
    ] {
        let c = blob(&h, text).await;
        checkin(&h, &who("alice"), &path(p), c, None, p.into())
            .await
            .unwrap();
    }
    let shares: Vec<_> = h
        .svc
        .languages()
        .await
        .unwrap()
        .iter()
        .map(|l| (l.name.clone(), l.bytes))
        .collect();
    assert_eq!(shares, [("C++".to_string(), 13), ("Rust".to_string(), 13)]);

    let c = blob(&h, "fn main() { let x = 1; }\n").await;
    checkin(
        &h,
        &who("alice"),
        &path("Source/b.rs"),
        c,
        Some(RevisionId(1)),
        "longer".into(),
    )
    .await
    .unwrap();
    let top = h.svc.languages().await.unwrap()[0].clone();
    assert_eq!(
        (top.name.as_str(), top.bytes),
        ("Rust", 25),
        "a new head recomputes"
    );
}

pub async fn content_sizes_report_the_recorded_length_of_known_contents(store: Store) {
    let h = harness(store);
    let c = blob(&h, "twelve bytes").await;
    checkin(
        &h,
        &who("alice"),
        &path("Source/a.txt"),
        c,
        None,
        "a".into(),
    )
    .await
    .unwrap();
    let unknown = blob(&h, "never checked in").await;
    let sizes = h
        .store
        .content_sizes(h.svc.repo(), &[c, unknown])
        .await
        .unwrap();
    assert_eq!(sizes.len(), 1, "{sizes:?}");
    assert_eq!(sizes.get(&c), Some(&12));
}

pub async fn summary_counts_files_locks_and_file_activity(store: Store) {
    let h = harness(store);
    let (a, m) = (path("Source/a.cpp"), path("Content/m.umap"));
    let fresh = h.svc.summary(10).await.unwrap();
    assert_eq!((fresh.files, fresh.updated_at), (0, None));
    assert_eq!(fresh.default_branch, "main");

    let c = blob(&h, "a").await;
    checkin(&h, &who("alice"), &a, c, None, "a".into())
        .await
        .unwrap();
    h.clock.advance(Duration::minutes(1));
    h.svc.checkout(&m, &user("bob"), None).await.unwrap();
    let c = blob(&h, "m").await;
    checkin(&h, &who("bob"), &m, c, None, "m".into())
        .await
        .unwrap();
    h.clock.advance(Duration::minutes(1));
    h.svc
        .checkout(&m, &user("bob"), Some(RevisionId(1)))
        .await
        .unwrap();
    h.svc.force_unlock(&m, &user("maya"), "away").await.unwrap();
    h.svc
        .checkout(&m, &user("carol"), Some(RevisionId(1)))
        .await
        .unwrap();

    let s = h.svc.summary(3).await.unwrap();
    assert_eq!((s.files, s.exclusive_files, s.shared_files), (2, 1, 1));
    assert_eq!(s.branch_count, 1);
    assert_eq!(s.updated_at, Some(h.clock.now() - Duration::minutes(1)));
    let locks: Vec<_> = s
        .locks
        .iter()
        .map(|l| (l.path.as_str(), l.holder.account().as_str()))
        .collect();
    assert_eq!(locks, [("Content/m.umap", "carol")]);
    let acts: Vec<_> = s
        .activity
        .iter()
        .map(|e| (e.actor.as_str(), e.action.known().unwrap()))
        .collect();
    assert_eq!(
        acts,
        [
            ("carol", AuditAction::Checkout),
            ("maya", AuditAction::ForceUnlock),
            ("bob", AuditAction::Checkout),
        ]
    );
}

pub async fn revisions_form_a_hash_chain_per_path(store: Store) {
    let h = harness(store);
    let a = path("Content/a.umap");
    let b = path("Content/b.umap");
    commit(&h, &a, "one").await;
    commit(&h, &b, "other").await;
    commit(&h, &a, "two").await;
    h.clock.advance(chrono::Duration::nanoseconds(1_234_567));
    commit(&h, &a, "three").await;

    let revs = h.svc.history(&a).await.unwrap();
    assert_eq!(revs.len(), 3);
    assert_eq!(revs[0].previous, None);
    assert_eq!(revs[1].previous.as_ref(), Some(&revs[0].hash));
    assert_eq!(revs[2].previous.as_ref(), Some(&revs[1].hash));
    for r in &revs {
        assert_eq!(r.hash, r.expected_hash(), "{r:?}");
        assert_eq!(r.hash.as_str().len(), 64);
    }
    let other = h.svc.history(&b).await.unwrap();
    assert_eq!(other[0].previous, None, "chains are per path");
    assert_ne!(other[0].hash, revs[0].hash);
}

pub async fn a_restore_is_chained_and_its_source_is_covered(store: Store) {
    let h = harness(store);
    let a = path("Content/a.umap");
    exclusive_history(&h, &a, &["one", "two"]).await;
    h.svc
        .checkout(&a, &user("alice"), Some(RevisionId(2)))
        .await
        .unwrap();
    let restored = h
        .svc
        .restore(
            &who("alice"),
            &a,
            RevisionId(1),
            RevisionId(2),
            "Content/a.umap@r2",
            None,
        )
        .await
        .unwrap();
    let revs = h.svc.history(&a).await.unwrap();
    assert_eq!(restored.previous.as_ref(), Some(&revs[1].hash));
    assert_eq!(restored.restored_from, Some(RevisionId(1)));
    let mut forged = restored.clone();
    forged.restored_from = Some(RevisionId(2));
    assert_ne!(forged.expected_hash(), restored.hash);
}

pub async fn a_changeset_chains_each_of_its_paths(store: Store) {
    let h = harness(store);
    let (a, b) = (path("Content/a.umap"), path("Content/b.umap"));
    commit(&h, &a, "one").await;
    h.svc
        .checkout(&a, &user("alice"), Some(RevisionId(1)))
        .await
        .unwrap();
    h.svc.checkout(&b, &user("alice"), None).await.unwrap();
    let entries = vec![
        ChangeEntry {
            path: a.clone(),
            content: blob(&h, "two").await,
            file_mode: FileMode::Regular,
            base: Some(RevisionId(1)),
        },
        ChangeEntry {
            path: b.clone(),
            content: blob(&h, "new").await,
            file_mode: FileMode::Regular,
            base: None,
        },
    ];
    let revs = changeset(&h, &who("alice"), entries, "both".into())
        .await
        .unwrap();
    let first = h.svc.history(&a).await.unwrap();
    assert_eq!(revs[0].previous.as_ref(), Some(&first[0].hash));
    assert_eq!(revs[1].previous, None);
    let report = h.svc.verify(None, true).await.unwrap();
    assert!(report.problems.is_empty(), "{report:?}");
    assert_eq!((report.paths, report.revisions), (2, 3));
}

pub async fn old_revisions_can_be_read_back(store: Store) {
    let h = harness(store);
    let a = path("Content/a.umap");
    for (i, text) in ["one", "two", "three"].into_iter().enumerate() {
        let c = blob(&h, text).await;
        let base = (i > 0).then_some(RevisionId(i as u64));
        h.svc.checkout(&a, &user("alice"), base).await.unwrap();
        checkin(&h, &who("alice"), &a, c, base, text.into())
            .await
            .unwrap();
    }

    let (rev, bytes) = h.svc.read(&a, Some(RevisionId(1))).await.unwrap();
    assert_eq!(
        (rev.number(), bytes),
        (Some(RevisionId(1)), b"one".to_vec())
    );
    let (rev, bytes) = h.svc.read(&a, None).await.unwrap();
    assert_eq!(
        (rev.number(), bytes),
        (Some(RevisionId(3)), b"three".to_vec())
    );
    let err = h.svc.read(&a, Some(RevisionId(9))).await.unwrap_err();
    assert!(matches!(err, PynError::RevisionNotFound { .. }), "{err}");
}

async fn exclusive_history(h: &Harness, path: &RepoPath, texts: &[&str]) {
    for (i, text) in texts.iter().enumerate() {
        let base = (i > 0).then_some(RevisionId(i as u64));
        h.svc.checkout(path, &user("alice"), base).await.unwrap();
        let c = blob(h, text).await;
        checkin(h, &who("alice"), path, c, base, (*text).into())
            .await
            .unwrap();
    }
}

async fn commit(h: &Harness, p: &RepoPath, text: &str) {
    let number = h.svc.head(p).await.unwrap().map(|r| r.id);
    if h.svc.mode_for(p) == crate::Mode::Exclusive {
        h.svc.checkout(p, &user("alice"), number).await.unwrap();
    }
    let branch = h.svc.default_branch_name().await.unwrap();
    put_on(h, &branch, "alice", p, text, number.map(|n| n.0)).await;
}

/// Commits across paths; the first two share a timestamp.
async fn seed_repo_history(h: &Harness) {
    for (p, text, tick) in [
        ("Source/a.ts", "a1", false),
        ("Content/m.umap", "m1", false),
        ("Source/deep/b.ts", "b1", true),
        ("Source/a.ts", "a2", true),
        ("README.md", "r1", true),
        ("Content/m.umap", "m2", true),
    ] {
        if tick {
            h.clock.advance(Duration::minutes(1));
        }
        commit(h, &path(p), text).await;
    }
}

/// Each listed version as its path and the message of its commit, which names a shared one too.
async fn labels(h: &Harness, listed: &[crate::HistoryEntry]) -> Vec<String> {
    let mut out = Vec::new();
    for v in listed {
        let commit = h.svc.get_commit(&v.commit()).await.unwrap();
        let said = commit.message.trim().trim_end_matches(" on main");
        out.push(format!("{}:{said}", v.path()));
    }
    out
}

pub async fn repo_history_is_newest_first_across_paths(store: Store) {
    let h = harness(store);
    seed_repo_history(&h).await;
    let page = h.svc.repo_history(None, None, None).await.unwrap();
    assert_eq!(
        labels(&h, &page.revisions).await,
        [
            "Content/m.umap:m2",
            "README.md:r1",
            "Source/a.ts:a2",
            "Source/deep/b.ts:b1",
            "Content/m.umap:m1",
            "Source/a.ts:a1"
        ],
        "equal timestamps keep the order of the commits"
    );
    assert!(page.next.is_none());
    let other = h.svc.history(&path("Content/m.umap")).await.unwrap();
    let ids: Vec<u64> = other.iter().map(|r| r.id.0).collect();
    assert_eq!(ids, [1, 2], "one path stays oldest first");
}

pub async fn repo_history_never_lists_a_parent_above_its_child(store: Store) {
    let h = harness(store);
    // The child is stamped before its parent, as a pushed commit with whole seconds or a slow clock is.
    for (p, text, minutes) in [
        ("z.ts", "one", 0),
        ("a.ts", "two", -5),
        ("m.ts", "three", 1),
    ] {
        h.clock.advance(Duration::minutes(minutes));
        commit(&h, &path(p), text).await;
    }
    let all = ["m.ts:three", "a.ts:two", "z.ts:one"];
    let first = h.svc.repo_history(None, None, Some(1)).await.unwrap();
    let rest = h
        .svc
        .repo_history(None, first.next.as_ref(), None)
        .await
        .unwrap();
    assert_eq!(labels(&h, &first.revisions).await, all[..1]);
    assert_eq!(labels(&h, &rest.revisions).await, all[1..]);
}

pub async fn repo_history_filters_by_glob(store: Store) {
    let h = harness(store);
    seed_repo_history(&h).await;
    for (pattern, want) in [
        (
            "*.ts",
            vec!["Source/a.ts:a2", "Source/deep/b.ts:b1", "Source/a.ts:a1"],
        ),
        ("Source/*.ts", vec!["Source/a.ts:a2", "Source/a.ts:a1"]),
        (
            "Source/**",
            vec!["Source/a.ts:a2", "Source/deep/b.ts:b1", "Source/a.ts:a1"],
        ),
        (
            "Content/*.umap",
            vec!["Content/m.umap:m2", "Content/m.umap:m1"],
        ),
        ("*.nothing", vec![]),
    ] {
        let f = crate::PathFilter::new(pattern).unwrap();
        let page = h.svc.repo_history(Some(&f), None, None).await.unwrap();
        assert_eq!(labels(&h, &page.revisions).await, want, "{pattern}");
    }
}

pub async fn repo_history_pages_without_gaps_or_repeats(store: Store) {
    let h = harness(store);
    seed_repo_history(&h).await;
    let whole = h.svc.repo_history(None, None, None).await.unwrap();
    let all = labels(&h, &whole.revisions).await;
    for size in [1, 2, 4] {
        let mut seen = Vec::new();
        let mut cursor = None;
        loop {
            let page = h
                .svc
                .repo_history(None, cursor.as_ref(), Some(size))
                .await
                .unwrap();
            assert!(page.revisions.len() <= size);
            seen.extend(labels(&h, &page.revisions).await);
            match page.next {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        assert_eq!(seen, all, "page size {size}");
    }

    let f = crate::PathFilter::new("*.ts").unwrap();
    let first = h.svc.repo_history(Some(&f), None, Some(2)).await.unwrap();
    assert_eq!(
        labels(&h, &first.revisions).await,
        ["Source/a.ts:a2", "Source/deep/b.ts:b1"]
    );
    let second = h
        .svc
        .repo_history(Some(&f), first.next.as_ref(), Some(2))
        .await
        .unwrap();
    assert_eq!(labels(&h, &second.revisions).await, ["Source/a.ts:a1"]);
    assert!(second.next.is_none());
}

pub async fn repo_history_filters_by_author_and_time(store: Store) {
    use crate::HistoryBy;
    let h = harness(store);
    let t0 = h.clock.now();
    let put = async |who_: &str, p: &str, text: &str, minutes: i64| {
        h.clock.advance(Duration::minutes(minutes));
        let p = path(p);
        let base = h.svc.head(&p).await.unwrap().map(|r| r.id);
        let c = blob(&h, text).await;
        checkin(&h, &who(who_), &p, c, base, text.into())
            .await
            .unwrap();
    };
    put("alice", "a.ts", "a1", 1).await;
    put("bob", "b.ts", "b1", 1).await;
    put("alice", "c.ts", "c1", 1).await;
    put("bob", "a.ts", "a2", 1).await;
    let list = async |by: HistoryBy| {
        let page = h.svc.repo_history_by_on("main", &by, None, None).await;
        labels(&h, &page.unwrap().revisions).await
    };
    let by = |authors: &[&str]| HistoryBy {
        authors: authors.iter().map(|a| a.to_string()).collect(),
        ..Default::default()
    };
    assert_eq!(list(by(&["bob"])).await, ["a.ts:a2", "b.ts:b1"]);
    assert_eq!(
        list(by(&["bob", "alice"])).await.len(),
        4,
        "several authors are alternatives"
    );
    assert!(list(by(&["carol"])).await.is_empty());
    let at = |m: i64| Some(t0 + Duration::minutes(m));
    let window = HistoryBy {
        since: at(2),
        until: at(3),
        ..Default::default()
    };
    assert_eq!(
        list(window).await,
        ["c.ts:c1", "b.ts:b1"],
        "both ends inclusive"
    );
    let both = HistoryBy {
        authors: vec!["bob".into()],
        since: at(3),
        ..Default::default()
    };
    assert_eq!(list(both).await, ["a.ts:a2"]);
    let authors = h.svc.history_authors_on("main").await.unwrap();
    assert_eq!(authors, ["alice", "bob"]);
    assert!(h.svc.history_authors_on("nope").await.is_err());
}

pub async fn repo_history_is_per_repository(store: Store) {
    let h = harness(store.clone());
    let other = service_in(&store, &h, "other");
    seed_repo_history(&h).await;
    assert!(
        other
            .repo_history(None, None, None)
            .await
            .unwrap()
            .revisions
            .is_empty()
    );
    assert_eq!(
        h.svc
            .repo_history(None, None, None)
            .await
            .unwrap()
            .revisions
            .len(),
        6
    );
}

pub async fn restore_appends_a_checkpoint_with_the_old_content(store: Store) {
    let h = harness(store);
    let m = path("Content/m.umap");
    exclusive_history(&h, &m, &["one", "two", "three"]).await;

    h.svc
        .checkout(&m, &user("bob"), Some(RevisionId(3)))
        .await
        .unwrap();
    let r = h
        .svc
        .restore(
            &who("bob"),
            &m,
            RevisionId(1),
            RevisionId(3),
            "Content/m.umap@r3",
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        (r.id, r.restored_from, r.author.as_str()),
        (RevisionId(4), Some(RevisionId(1)), "bob")
    );

    let hist = h.svc.history(&m).await.unwrap();
    assert_eq!(
        hist.iter().map(|r| r.id.0).collect::<Vec<_>>(),
        [1, 2, 3, 4]
    );
    assert_eq!(hist[3].content, hist[0].content);
    assert_eq!(hist[2].restored_from, None);
    assert_eq!(h.svc.read(&m, None).await.unwrap().1, b"one");
    assert!(
        h.svc.locks().await.unwrap().is_empty(),
        "a restore releases the lock like a checkin"
    );

    h.svc
        .checkout(&m, &user("alice"), Some(RevisionId(4)))
        .await
        .unwrap();
    let c = blob(&h, "four").await;
    let next = checkin(&h, &who("alice"), &m, c, Some(RevisionId(4)), "edit".into())
        .await
        .unwrap();
    assert_eq!(
        (next.id, next.restored_from),
        (RevisionId(5), None),
        "edits build on the restore"
    );
}

pub async fn restore_needs_the_lock_and_the_right_confirmation(store: Store) {
    let h = harness(store);
    let m = path("Content/m.umap");
    exclusive_history(&h, &m, &["one", "two"]).await;
    let restore = |name: &str, confirm: &str| {
        let (svc, by, confirm) = (h.svc.clone(), who(name), confirm.to_string());
        let m = m.clone();
        async move {
            svc.restore(&by, &m, RevisionId(1), RevisionId(2), &confirm, None)
                .await
        }
    };

    let err = restore("bob", "Content/m.umap@r2").await.unwrap_err();
    assert!(matches!(err, PynError::LockRequired(_)), "{err}");

    h.svc
        .checkout(&m, &user("alice"), Some(RevisionId(2)))
        .await
        .unwrap();
    let err = restore("bob", "Content/m.umap@r2").await.unwrap_err();
    assert!(
        matches!(err, PynError::LockHeld { .. }),
        "someone else's lock: {err}"
    );

    for wrong in ["", "Content/m.umap", "Content/m.umap@r1", "Source/x@r2"] {
        let err = restore("alice", wrong).await.unwrap_err();
        assert!(
            matches!(err, PynError::ConfirmationRequired { ref expected } if expected == "Content/m.umap@r2"),
            "{wrong:?}: {err}"
        );
    }
    assert_eq!(
        h.svc.head(&m).await.unwrap().unwrap().id,
        RevisionId(2),
        "refused restores change nothing"
    );
}

pub async fn restore_is_for_exclusive_paths_and_real_older_revisions(store: Store) {
    let h = harness(store);
    let s = path("Source/a.cpp");
    for (i, text) in ["one", "two"].into_iter().enumerate() {
        let c = blob(&h, text).await;
        let base = (i > 0).then_some(RevisionId(i as u64));
        checkin(&h, &who("alice"), &s, c, base, text.into())
            .await
            .unwrap();
    }
    let err = h
        .svc
        .restore(
            &who("alice"),
            &s,
            RevisionId(1),
            RevisionId(2),
            "Source/a.cpp@r2",
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::NotExclusive(_)), "{err}");

    let m = path("Content/m.umap");
    exclusive_history(&h, &m, &["one", "two"]).await;
    h.svc
        .checkout(&m, &user("alice"), Some(RevisionId(2)))
        .await
        .unwrap();
    let err = h
        .svc
        .restore(
            &who("alice"),
            &m,
            RevisionId(9),
            RevisionId(2),
            "Content/m.umap@r2",
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::RevisionNotFound { .. }), "{err}");
    let err = h
        .svc
        .restore(
            &who("alice"),
            &m,
            RevisionId(2),
            RevisionId(2),
            "Content/m.umap@r2",
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::InvalidRequest(_)),
        "the head itself: {err}"
    );
}

pub async fn lock_path_locks_exclusive_at_head_and_leaves_shared_paths_advisory(store: Store) {
    let h = harness(store);
    let (ex, sh) = (path("Content/x.umap"), path("Source/s.cpp"));
    h.svc.checkout(&ex, &user("alice"), None).await.unwrap();
    put_on(&h, "main", "alice", &ex, "v1", None).await;

    let lock = h.svc.lock_path(&ex, &user("bob")).await.unwrap();
    assert_eq!(lock.holder.account(), &user("bob"));
    assert_eq!(h.svc.lock_of(&ex).await.unwrap(), Some(lock));
    let err = h.svc.lock_path(&ex, &user("alice")).await.unwrap_err();
    assert!(matches!(err, PynError::LockHeld { .. }), "{err}");

    h.svc.lock_path(&sh, &user("alice")).await.unwrap();
    put_on(&h, "main", "bob", &sh, "s1", None).await;
    let err = h.svc.lock_path(&sh, &user("bob")).await.unwrap_err();
    assert!(matches!(err, PynError::LockHeld { .. }), "{err}");
    h.svc.release(&sh, &user("alice")).await.unwrap();
    assert_eq!(h.svc.lock_of(&sh).await.unwrap(), None);
}

pub async fn a_folder_cannot_be_locked_but_a_missing_path_and_an_old_folder_lock_can(store: Store) {
    let h = harness(store);
    let (ex, sh) = (path("Content/art/a.umap"), path("Source/dir/s.cpp"));
    h.svc.checkout(&ex, &user("alice"), None).await.unwrap();
    put_on(&h, "main", "alice", &ex, "v1", None).await;
    put_on(&h, "main", "alice", &sh, "s1", None).await;

    for dir in ["Content/art", "Source/dir"] {
        let dir = path(dir);
        let err = h.svc.lock_path(&dir, &user("bob")).await.unwrap_err();
        assert!(matches!(err, PynError::PathIsFolder(_)), "{err}");
        let err = h.svc.checkout(&dir, &user("bob"), None).await.unwrap_err();
        match dir.as_str().starts_with("Content") {
            true => assert!(matches!(err, PynError::PathIsFolder(_)), "{err}"),
            false => assert!(matches!(err, PynError::NotExclusive(_)), "{err}"),
        }
    }
    let err = h
        .svc
        .checkout_on("main", &path("Content"), &user("bob"), None)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::NotExclusive(_)), "{err}");

    let late = path("Source/late");
    h.svc.lock_path(&late, &user("bob")).await.unwrap();
    put_on(&h, "main", "alice", &path("Source/late/x.cpp"), "x", None).await;
    assert!(h.svc.lock_of(&late).await.unwrap().is_some());
    assert!(h.svc.locks().await.unwrap().iter().any(|l| l.path == late));
    h.svc.lock_path(&late, &user("bob")).await.unwrap();
    h.svc
        .renew(std::slice::from_ref(&late), &user("bob"))
        .await
        .unwrap();
    h.svc.release(&late, &user("bob")).await.unwrap();
    assert_eq!(h.svc.lock_of(&late).await.unwrap(), None);

    let held = path("Content/late");
    h.svc.lock_path(&held, &user("bob")).await.unwrap();
    let inner = path("Content/late/x.umap");
    h.svc.checkout(&inner, &user("alice"), None).await.unwrap();
    put_on(&h, "main", "alice", &inner, "x", None).await;
    h.svc.lock_path(&held, &user("bob")).await.unwrap();
    h.svc.checkout(&held, &user("bob"), None).await.unwrap();
    h.svc
        .renew(std::slice::from_ref(&held), &user("bob"))
        .await
        .unwrap();
    h.svc.release(&held, &user("bob")).await.unwrap();
    let err = h.svc.lock_path(&held, &user("bob")).await.unwrap_err();
    assert!(matches!(err, PynError::PathIsFolder(_)), "{err}");

    for spelling in ["content/art", "Content/ART", "CONTENT/Art"] {
        let err = h
            .svc
            .lock_path(&path(spelling), &user("bob"))
            .await
            .unwrap_err();
        assert!(
            matches!(err, PynError::PathIsFolder(_)),
            "{spelling}: {err}"
        );
    }
    let err = h
        .svc
        .checkout(&path("Content/ART"), &user("bob"), None)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::PathIsFolder(_)), "{err}");
    h.svc
        .lock_path(&path("Content/art2"), &user("bob"))
        .await
        .unwrap();

    let file = path("Source/DIR");
    put_on(&h, "main", "alice", &file, "f", None).await;
    h.svc.lock_path(&file, &user("bob")).await.unwrap();
    let err = h
        .svc
        .lock_path(&path("Source/Dir"), &user("bob"))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::PathIsFolder(_)), "{err}");

    h.svc.lock_path(&sh, &user("bob")).await.unwrap();
    // Sibling spelled with the folder's name as a prefix is a file, not a folder.
    h.svc
        .lock_path(&path("Source/dir2"), &user("bob"))
        .await
        .unwrap();
}

pub async fn force_unlock_removes_a_live_lock_and_says_why(store: Store) {
    let h = harness(store);
    let m = path("Content/m.umap");
    h.svc.checkout(&m, &user("alice"), None).await.unwrap();

    let err = h
        .svc
        .force_unlock(&m, &user("maya"), "  ")
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::InvalidRequest(_)),
        "a reason is required: {err}"
    );
    assert_eq!(
        h.svc.locks().await.unwrap().len(),
        1,
        "a refused unlock changes nothing"
    );

    let removed = h
        .svc
        .force_unlock(&m, &user("maya"), "alice is on leave")
        .await
        .unwrap();
    assert_eq!(removed.holder.account(), &user("alice"));
    assert!(h.svc.locks().await.unwrap().is_empty());
    h.svc.checkout(&m, &user("bob"), None).await.unwrap();

    let err = h
        .svc
        .force_unlock(&path("Content/free.umap"), &user("maya"), "x")
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::NotLocked(_)), "{err}");
    h.clock.advance(Duration::hours(9));
    let err = h
        .svc
        .force_unlock(&m, &user("maya"), "x")
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::NotLocked(_)),
        "an expired lock is already gone: {err}"
    );

    let log = h
        .svc
        .audit(&AuditQuery {
            action: Some(AuditAction::ForceUnlock),
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(
        (
            log[0].actor.as_str(),
            log[0].path.as_ref().map(|p| p.as_str())
        ),
        ("maya", Some("Content/m.umap"))
    );
    assert!(
        log[0].detail.contains("alice") && log[0].detail.contains("alice is on leave"),
        "{}",
        log[0].detail
    );
}

fn limited_service(store: &Store, h: &Harness, id: &str, max_locks: u32) -> Arc<RepoService> {
    Arc::new(RepoService::new(
        RepoId::new(id),
        Rules::from_toml(RULES).unwrap(),
        store.clone(),
        h.objects.clone(),
        h.audit.clone(),
        crate::RepoServiceContext {
            owner: crate::UserId::new("owner"),
            owner_id: crate::AccountId::new("uowner"),
            clock: h.clock.clone(),
            limit_events: Arc::new(crate::MemoryLimitEvents::new()),
        },
        ServiceConfig {
            max_locks,
            ..ServiceConfig::default()
        },
    ))
}

pub async fn checkout_past_the_lock_limit_is_refused_until_a_slot_frees(store: Store) {
    let h = harness(store.clone());
    let svc = limited_service(&store, &h, "game", 2);
    let (a, b, c) = (path("Content/a"), path("Content/b"), path("Content/c"));
    let alice = user("alice");
    svc.checkout(&a, &alice, None).await.unwrap();
    svc.checkout(&b, &alice, None).await.unwrap();

    let err = svc.checkout(&c, &alice, None).await.unwrap_err();
    assert!(
        matches!(err, PynError::LockLimitReached { limit: 2 }),
        "{err}"
    );
    assert_eq!(
        svc.locks().await.unwrap().len(),
        2,
        "a refusal locks nothing"
    );
    svc.checkout(&a, &alice, None).await.unwrap();
    svc.checkout(&c, &user("bob"), None).await.unwrap();
    let held = svc.checkout(&c, &alice, None).await.unwrap_err();
    assert!(
        matches!(held, PynError::LockHeld { .. }),
        "a held path reports the holder: {held}"
    );

    svc.release(&a, &alice).await.unwrap();
    svc.checkout(&a, &alice, None).await.unwrap();
    svc.force_unlock(&b, &user("maya"), "reassigned")
        .await
        .unwrap();
    svc.checkout(&b, &alice, None).await.unwrap();

    h.clock.advance(Duration::hours(9));
    svc.checkout(&c, &alice, None).await.unwrap();
    svc.checkout(&a, &alice, None).await.unwrap();
    let again = svc.checkout(&b, &alice, None).await.unwrap_err();
    assert!(
        matches!(again, PynError::LockLimitReached { .. }),
        "{again}"
    );
}

pub async fn the_lock_limit_counts_one_repository_at_a_time(store: Store) {
    let h = harness(store.clone());
    let game = limited_service(&store, &h, "game", 1);
    let other = limited_service(&store, &h, "other", 1);
    let alice = user("alice");
    game.checkout(&path("Content/a"), &alice, None)
        .await
        .unwrap();
    other
        .checkout(&path("Content/a"), &alice, None)
        .await
        .unwrap();
    let err = other
        .checkout(&path("Content/b"), &alice, None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::LockLimitReached { limit: 1 }),
        "{err}"
    );
}

pub async fn racing_checkouts_cannot_exceed_the_lock_limit(store: Store) {
    let h = harness(store.clone());
    let svc = limited_service(&store, &h, "game", 3);
    let tasks: Vec<_> = (0..10)
        .map(|i| {
            let svc = svc.clone();
            tokio::spawn(async move {
                svc.checkout(&path(&format!("Content/{i}")), &user("alice"), None)
                    .await
            })
        })
        .collect();
    let mut won = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(_) => won += 1,
            Err(e) => assert!(matches!(e, PynError::LockLimitReached { .. }), "{e}"),
        }
    }
    assert_eq!(won, 3);
    assert_eq!(svc.locks().await.unwrap().len(), 3);
}

pub async fn operations_are_recorded_in_the_audit_log(store: Store) {
    let h = harness(store);
    let m = path("Content/m.umap");
    h.svc.checkout(&m, &user("alice"), None).await.unwrap();
    let c = blob(&h, "one").await;
    checkin(&h, &who("alice"), &m, c, None, "first".into())
        .await
        .unwrap();
    h.svc
        .checkout(&m, &user("alice"), Some(RevisionId(1)))
        .await
        .unwrap();
    h.svc.release(&m, &user("alice")).await.unwrap();

    let log = h
        .svc
        .audit(&AuditQuery {
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    let actions: Vec<_> = log
        .iter()
        .map(|e| (e.action.known().unwrap(), e.actor.as_str()))
        .collect();
    assert_eq!(
        actions,
        [
            (AuditAction::Release, "alice"),
            (AuditAction::Checkout, "alice"),
            (AuditAction::Checkin, "alice"),
            (AuditAction::Checkout, "alice"),
        ]
    );
    assert!(
        log[2].detail.contains("r1") && log[2].detail.contains("first"),
        "{}",
        log[2].detail
    );
    assert!(
        h.audit
            .list(
                &AuditScope::Repo(RepoId::new("game")),
                &AuditQuery {
                    limit: 100,
                    ..Default::default()
                }
            )
            .await
            .unwrap()
            .len()
            == 4
    );

    let failed = h
        .svc
        .checkout(&path("Source/a.cpp"), &user("alice"), None)
        .await;
    assert!(failed.is_err());
    assert_eq!(
        h.svc
            .audit(&AuditQuery {
                limit: 100,
                ..Default::default()
            })
            .await
            .unwrap()
            .len(),
        4,
        "failures are not events"
    );
}

fn repo_record(id: &str, owner: &str, name: &str) -> RepoRecord {
    RepoRecord {
        id: RepoId::new(id),
        owner: user(owner),
        name: name.to_string(),
        visibility: Visibility::Private,
        settings: RepoSettings::default(),
        storage_cap: None,
        object_format: Default::default(),
        initial_policy: None,
        import_policy: None,
        created_at: at(0),
        about: Default::default(),
        fork_of: None,
        restriction: None,
    }
}

pub async fn repositories_are_registered_found_and_listed_in_order(store: Store) {
    let mut public = repo_record("r2", "alice", "zeta");
    public.visibility = Visibility::Public;
    public.settings = RepoSettings {
        lease_hours: 2,
        ..RepoSettings::default()
    };
    for r in [
        public.clone(),
        repo_record("r1", "alice", "alpha"),
        repo_record("r3", "bob", "alpha"),
    ] {
        assert_eq!(store.create_repo(r.clone()).await.unwrap(), r);
    }

    assert_eq!(
        store.find_repo(&user("alice"), "zeta").await.unwrap(),
        Some(public.clone())
    );
    assert_eq!(
        store
            .get_repo(&RepoId::new("r3"))
            .await
            .unwrap()
            .unwrap()
            .owner,
        user("bob")
    );
    assert_eq!(store.find_repo(&user("alice"), "nope").await.unwrap(), None);
    assert_eq!(store.get_repo(&RepoId::new("nope")).await.unwrap(), None);

    let all: Vec<_> = store
        .list_repos(None)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.address())
        .collect();
    assert_eq!(all, ["alice/alpha", "alice/zeta", "bob/alpha"]);
    let alices = store.list_repos(Some(&user("alice"))).await.unwrap();
    assert_eq!(alices.len(), 2);
}

pub async fn a_repository_and_its_fork_keep_the_object_format(store: Store) {
    let record = repo_record("r1", "alice", "game");
    store.create_repo(record.clone()).await.unwrap();
    let mut fork = repo_record("r2", "bob", "game");
    fork.fork_of = Some(record.id.clone());
    store
        .fork_repo_with_events(fork, &crate::ForkCopy::All, Default::default(), &[])
        .await
        .unwrap();
    for id in ["r1", "r2"] {
        let found = store.get_repo(&RepoId::new(id)).await.unwrap().unwrap();
        assert_eq!(found.object_format, crate::ObjectFormat::Sha256, "{id}");
    }
}

pub async fn a_repository_and_its_fork_keep_the_import_policy(store: Store) {
    let mut moved = repo_record("r1", "alice", "moved");
    moved.import_policy = Some("[meta]\ndefault = \"shared\"\n".to_string());
    store.create_repo(moved.clone()).await.unwrap();
    let mut fork = repo_record("r2", "bob", "moved");
    fork.fork_of = Some(moved.id.clone());
    fork.import_policy = moved.import_policy.clone();
    store
        .fork_repo_with_events(fork, &crate::ForkCopy::All, Default::default(), &[])
        .await
        .unwrap();
    store
        .create_repo(repo_record("r3", "alice", "plain"))
        .await
        .unwrap();
    for (id, kept) in [("r1", true), ("r2", true), ("r3", false)] {
        let found = store.get_repo(&RepoId::new(id)).await.unwrap().unwrap();
        let want = moved.import_policy.clone().filter(|_| kept);
        assert_eq!(found.import_policy, want, "{id}");
        assert_eq!(found.initial_policy, None, "{id}");
    }
}

pub async fn a_repository_keeps_its_initial_policy_or_none(store: Store) {
    let mut starter = repo_record("r1", "alice", "new");
    starter.initial_policy = Some("[meta]\ndefault = \"shared\"\n".to_string());
    store.create_repo(starter.clone()).await.unwrap();
    store
        .create_repo(repo_record("r2", "alice", "old"))
        .await
        .unwrap();
    let found = store.get_repo(&RepoId::new("r1")).await.unwrap().unwrap();
    assert_eq!(found.initial_policy, starter.initial_policy);
    let found = store
        .find_repo(&user("alice"), "old")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.initial_policy, None);
    let listed = store.list_repos(Some(&user("alice"))).await.unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|r| r.initial_policy.is_some())
            .collect::<Vec<_>>(),
        [true, false]
    );
}

pub async fn repositories_are_read_by_id_in_one_call(store: Store) {
    for (id, name) in [("r1", "alpha"), ("r2", "beta"), ("r3", "gamma")] {
        store
            .create_repo(repo_record(id, "alice", name))
            .await
            .unwrap();
    }
    let mut found: Vec<String> = store
        .repos_by_id(&[RepoId::new("r3"), RepoId::new("gone"), RepoId::new("r1")])
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.name)
        .collect();
    found.sort();
    assert_eq!(found, ["alpha", "gamma"]);
    assert!(store.repos_by_id(&[]).await.unwrap().is_empty());
}

pub async fn an_owners_repositories_are_listed_whatever_their_visibility(store: Store) {
    for (id, owner, name, visibility) in [
        ("r1", "alice", "open", Visibility::Public),
        ("r2", "alice", "closed", Visibility::Private),
        ("r3", "alice-corp", "open", Visibility::Public),
        ("r4", "bob", "open", Visibility::Public),
    ] {
        let mut r = repo_record(id, owner, name);
        r.visibility = visibility;
        store.create_repo(r).await.unwrap();
    }
    let listed = store.list_repos(Some(&user("alice"))).await.unwrap();
    let found: Vec<_> = listed
        .into_iter()
        .map(|r| (r.address(), r.visibility))
        .collect();
    assert_eq!(
        found,
        [
            ("alice/closed".to_string(), Visibility::Private),
            ("alice/open".to_string(), Visibility::Public),
        ]
    );
    assert!(
        store
            .list_repos(Some(&user("carol")))
            .await
            .unwrap()
            .is_empty()
    );
}

pub async fn public_repositories_are_listed_in_pages_after_an_address(store: Store) {
    for (id, owner, name, public) in [
        ("r1", "alice", "alpha", true),
        ("r2", "alice", "beta", false),
        ("r3", "alice", "gamma", true),
        ("r4", "bob", "alpha", true),
        ("r5", "carol", "alpha", false),
        ("r6", "dave", "alpha", true),
    ] {
        let mut r = repo_record(id, owner, name);
        if public {
            r.visibility = Visibility::Public;
        }
        store.create_repo(r).await.unwrap();
    }
    let addresses = |repos: Vec<RepoRecord>| -> Vec<String> {
        repos.into_iter().map(|r| r.address()).collect()
    };

    let all = store.list_public_repos(None, 10).await.unwrap();
    assert!(all.iter().all(|r| r.visibility == Visibility::Public));
    assert_eq!(
        addresses(all),
        ["alice/alpha", "alice/gamma", "bob/alpha", "dave/alpha"]
    );
    let first = store.list_public_repos(None, 2).await.unwrap();
    assert_eq!(addresses(first), ["alice/alpha", "alice/gamma"]);
    let after = store
        .list_public_repos(Some((&user("alice"), "gamma")), 2)
        .await
        .unwrap();
    assert_eq!(addresses(after), ["bob/alpha", "dave/alpha"]);
    let skipped = store
        .list_public_repos(Some((&user("alice"), "beta")), 10)
        .await
        .unwrap();
    assert_eq!(
        skipped.len(),
        3,
        "a cursor need not name a listed repository"
    );
    let end = store
        .list_public_repos(Some((&user("dave"), "alpha")), 10)
        .await
        .unwrap();
    assert!(end.is_empty());
}

pub async fn every_repository_is_listed_in_pages_with_a_name_filter(store: Store) {
    for (id, owner, name, public) in [
        ("r1", "alice", "alpha", true),
        ("r2", "alice", "Beta", false),
        ("r3", "bob", "alpha", false),
        ("r4", "carol", "gamma", true),
    ] {
        let mut r = repo_record(id, owner, name);
        if public {
            r.visibility = Visibility::Public;
        }
        store.create_repo(r).await.unwrap();
    }
    let addresses = |repos: Vec<RepoRecord>| -> Vec<String> {
        repos.into_iter().map(|r| r.address()).collect()
    };

    let all = store.list_repos_page(None, None, 10).await.unwrap();
    assert_eq!(
        addresses(all),
        ["alice/Beta", "alice/alpha", "bob/alpha", "carol/gamma"],
        "private ones too, in byte order"
    );
    let first = store.list_repos_page(None, None, 2).await.unwrap();
    assert_eq!(addresses(first), ["alice/Beta", "alice/alpha"]);
    let after = store
        .list_repos_page(None, Some((&user("alice"), "alpha")), 10)
        .await
        .unwrap();
    assert_eq!(addresses(after), ["bob/alpha", "carol/gamma"]);
    let found = store.list_repos_page(Some("alph"), None, 10).await.unwrap();
    assert_eq!(addresses(found), ["alice/alpha", "bob/alpha"]);
    let found = store.list_repos_page(Some("beta"), None, 10).await.unwrap();
    assert_eq!(addresses(found), ["alice/Beta"], "case-insensitive");
    let found = store.list_repos_page(Some("bob/"), None, 10).await.unwrap();
    assert_eq!(addresses(found), ["bob/alpha"], "the owner is searched too");
}

pub async fn a_repository_name_is_unique_per_owner(store: Store) {
    store
        .create_repo(repo_record("r1", "alice", "game"))
        .await
        .unwrap();
    let err = store
        .create_repo(repo_record("r2", "alice", "game"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::RepoExists(ref a) if a == "alice/game"),
        "{err}"
    );
    store
        .create_repo(repo_record("r3", "bob", "game"))
        .await
        .unwrap();
    assert_eq!(store.list_repos(None).await.unwrap().len(), 2);
}

pub async fn repository_names_are_case_insensitive(store: Store) {
    store
        .create_repo(repo_record("r1", "alice", "Game"))
        .await
        .unwrap();
    let err = store
        .create_repo(repo_record("r2", "alice", "game"))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::RepoExists(_)), "{err}");
    let found = store
        .find_repo(&user("alice"), "GAME")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.name, "Game", "the stored case is returned");
    store
        .create_repo(repo_record("r3", "alice", "Other"))
        .await
        .unwrap();

    let clash = store
        .update_repo(
            &RepoId::new("r3"),
            RepoUpdate {
                name: Some("GAME".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(clash, PynError::RepoExists(_)), "{clash}");
    let recased = store
        .update_repo(
            &RepoId::new("r1"),
            RepoUpdate {
                name: Some("GAME".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(recased.name, "GAME");
    assert_eq!(
        store.find_repo(&user("alice"), "game").await.unwrap(),
        Some(recased)
    );
}

pub async fn updating_a_repository_keeps_its_id(store: Store) {
    store
        .create_repo(repo_record("r1", "alice", "game"))
        .await
        .unwrap();
    store
        .create_repo(repo_record("r2", "alice", "taken"))
        .await
        .unwrap();

    let renamed = store
        .update_repo(
            &RepoId::new("r1"),
            RepoUpdate {
                name: Some("engine".into()),
                visibility: Some(Visibility::Public),
                settings: Some(RepoSettings {
                    lease_hours: 4,
                    ..RepoSettings::default()
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(renamed.id, RepoId::new("r1"));
    assert_eq!(renamed.address(), "alice/engine");
    assert_eq!(renamed.visibility, Visibility::Public);
    assert_eq!(renamed.settings.lease_hours, 4);
    assert_eq!(store.find_repo(&user("alice"), "game").await.unwrap(), None);
    assert_eq!(
        store.find_repo(&user("alice"), "engine").await.unwrap(),
        Some(renamed.clone())
    );

    let untouched = store
        .update_repo(&RepoId::new("r1"), RepoUpdate::default())
        .await
        .unwrap();
    assert_eq!(untouched, renamed);

    let clash = store
        .update_repo(
            &RepoId::new("r1"),
            RepoUpdate {
                name: Some("taken".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(clash, PynError::RepoExists(_)), "{clash}");
    assert_eq!(
        store
            .get_repo(&RepoId::new("r1"))
            .await
            .unwrap()
            .unwrap()
            .name,
        "engine",
        "a rejected rename changes nothing"
    );

    let missing = store
        .update_repo(&RepoId::new("nope"), RepoUpdate::default())
        .await
        .unwrap_err();
    assert!(matches!(missing, PynError::RepoNotFound(_)), "{missing}");
}

pub async fn a_repository_stores_its_lock_limit_and_can_clear_it(store: Store) {
    let mut record = repo_record("r1", "alice", "game");
    record.settings.max_locks = Some(3);
    let created = store.create_repo(record).await.unwrap();
    let found = store.get_repo(&created.id).await.unwrap().unwrap();
    assert_eq!(found.settings.max_locks, Some(3));

    let renamed = store
        .update_repo(
            &created.id,
            RepoUpdate {
                name: Some("engine".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(renamed.settings.max_locks, Some(3), "other updates keep it");

    let cleared = store
        .update_repo(
            &created.id,
            RepoUpdate {
                settings: Some(RepoSettings::default()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(cleared.settings.max_locks, None);
    let listed = store.list_repos(None).await.unwrap();
    assert_eq!(listed[0].settings.max_locks, None);
}

pub async fn a_repository_stores_its_about_block_and_can_clear_it(store: Store) {
    let docs = RepoLink {
        name: "Docs".into(),
        url: "https://example.com/docs".into(),
    };
    let site = RepoLink {
        name: "Website".into(),
        url: "https://example.com".into(),
    };
    let mut record = repo_record("r1", "alice", "game");
    record.about.description = Some("A small game".into());
    record.about.topics = vec!["rust".into(), "game".into()];
    let created = store.create_repo(record).await.unwrap();
    let found = store.get_repo(&created.id).await.unwrap().unwrap();
    assert_eq!(found.about.description.as_deref(), Some("A small game"));
    assert!(found.about.links.is_empty());
    assert_eq!(found.about.topics, ["rust", "game"], "kept in order");

    let set = store
        .update_repo(
            &created.id,
            RepoUpdate {
                links: Some(vec![docs.clone(), site.clone()]),
                topics: Some(Vec::new()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        set.about.description.as_deref(),
        Some("A small game"),
        "other fields stay"
    );
    assert_eq!(
        set.about.links,
        [docs.clone(), site.clone()],
        "kept in order"
    );
    assert!(set.about.topics.is_empty());

    let cleared = store
        .update_repo(
            &created.id,
            RepoUpdate {
                description: Some(None),
                name: Some("engine".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(cleared.about.description, None);
    assert_eq!(cleared.about.links, [docs, site]);
    assert_eq!(
        store.list_repos(None).await.unwrap()[0].about,
        cleared.about
    );
    let unlinked = store
        .update_repo(
            &created.id,
            RepoUpdate {
                links: Some(Vec::new()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(unlinked.about.links.is_empty());
}

pub async fn a_repository_icon_is_stored_kept_by_other_edits_and_cleared(store: Store) {
    use crate::profile::{Avatar, ImageKind};
    let icon = |byte: u8, kind| Avatar {
        content: ObjectId::from_bytes(pyn_object::Algorithm::Sha256, &[byte; 32]).unwrap(),
        kind,
        size: u64::from(byte) + 10,
    };
    let created = store
        .create_repo(repo_record("r1", "alice", "game"))
        .await
        .unwrap();
    assert_eq!(created.about.icon, None);

    let set = store
        .update_repo(
            &created.id,
            RepoUpdate {
                icon: Some(Some(icon(1, ImageKind::Png))),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(set.about.icon, Some(icon(1, ImageKind::Png)));
    let found = store.get_repo(&created.id).await.unwrap().unwrap();
    assert_eq!(found.about.icon, Some(icon(1, ImageKind::Png)));

    let renamed = store
        .update_repo(
            &created.id,
            RepoUpdate {
                name: Some("engine".into()),
                description: Some(Some("A game".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        renamed.about.icon,
        Some(icon(1, ImageKind::Png)),
        "other edits keep it"
    );

    let replaced = store
        .update_repo(
            &created.id,
            RepoUpdate {
                icon: Some(Some(icon(2, ImageKind::Webp))),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(replaced.about.icon, Some(icon(2, ImageKind::Webp)));

    let cleared = store
        .update_repo(
            &created.id,
            RepoUpdate {
                icon: Some(None),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(cleared.about.icon, None);
    assert_eq!(cleared.about.description.as_deref(), Some("A game"));
    assert_eq!(store.list_repos(None).await.unwrap()[0].about.icon, None);
}

fn service_in(store: &Store, h: &Harness, id: &str) -> RepoService {
    RepoService::new(
        RepoId::new(id),
        Rules::from_toml(RULES).unwrap(),
        store.clone(),
        h.objects.clone(),
        h.audit.clone(),
        crate::RepoServiceContext {
            owner: crate::UserId::new("owner"),
            owner_id: crate::AccountId::new("uowner"),
            clock: h.clock.clone(),
            limit_events: Arc::new(crate::MemoryLimitEvents::new()),
        },
        ServiceConfig::default(),
    )
}

pub async fn repositories_do_not_share_locks_or_revisions(store: Store) {
    let h = harness(store.clone());
    let other = service_in(&store, &h, "other");
    let map = path("Content/Dungeon.umap");
    h.svc.checkout(&map, &user("alice"), None).await.unwrap();
    other.checkout(&map, &user("bob"), None).await.unwrap();
    let c = blob(&h, "one").await;
    checkin(&h, &who("alice"), &map, c, None, "first".into())
        .await
        .unwrap();
    assert!(other.head(&map).await.unwrap().is_none());
    assert_eq!(other.locks().await.unwrap().len(), 1);
    assert_eq!(h.svc.locks().await.unwrap().len(), 0);
}

pub async fn a_users_live_locks_are_listed_across_repositories(store: Store) {
    let h = harness(store.clone());
    let other = service_in(&store, &h, "other");
    let (a, b) = (path("Content/a.umap"), path("Content/b.umap"));
    other.checkout(&b, &user("alice"), None).await.unwrap();
    h.svc.checkout(&b, &user("alice"), None).await.unwrap();
    h.svc.checkout(&a, &user("alice"), None).await.unwrap();
    h.svc
        .checkout(&path("Content/c.umap"), &user("bob"), None)
        .await
        .unwrap();

    let now = h.clock.now();
    let mine = store
        .list_locks_of(&crate::Holder::person(user("alice")), now)
        .await
        .unwrap();
    let listed: Vec<_> = mine
        .iter()
        .map(|(r, l)| (r.as_str(), l.path.as_str()))
        .collect();
    assert_eq!(
        listed,
        [
            ("game", "Content/a.umap"),
            ("game", "Content/b.umap"),
            ("other", "Content/b.umap")
        ]
    );
    assert!(
        mine.iter()
            .all(|(_, l)| l.holder.account() == &user("alice"))
    );
    assert!(
        store
            .list_locks_of(&crate::Holder::person(user("carol")), now)
            .await
            .unwrap()
            .is_empty()
    );

    h.clock.advance(Duration::hours(9));
    let later = h.clock.now();
    assert!(
        store
            .list_locks_of(&crate::Holder::person(user("alice")), later)
            .await
            .unwrap()
            .is_empty()
    );
}

pub async fn deleting_a_repository_removes_only_its_own_data(store: Store) {
    let h = harness(store.clone());
    let other = service_in(&store, &h, "other");
    store
        .create_repo(repo_record("game", "alice", "game"))
        .await
        .unwrap();
    store
        .create_repo(repo_record("other", "alice", "other"))
        .await
        .unwrap();
    let map = path("Content/Dungeon.umap");
    for svc in [&h.svc, &other] {
        svc.checkout(&map, &user("alice"), None).await.unwrap();
        let c = svc.upload_blob(b"one".to_vec()).await.unwrap();
        svc.checkin(&who("alice"), &map, c, None, "first".into())
            .await
            .unwrap();
        svc.checkout(&map, &user("alice"), Some(RevisionId(1)))
            .await
            .unwrap();
    }

    assert!(delete_repo(&store, &RepoId::new("game")).await);
    assert!(!delete_repo(&store, &RepoId::new("game")).await);
    assert_eq!(store.find_repo(&user("alice"), "game").await.unwrap(), None);
    assert!(h.svc.head(&map).await.unwrap().is_none());
    assert!(h.svc.locks().await.unwrap().is_empty());
    assert!(other.head(&map).await.unwrap().is_some());
    assert_eq!(other.locks().await.unwrap().len(), 1);
    assert!(
        store
            .find_repo(&user("alice"), "other")
            .await
            .unwrap()
            .is_some()
    );

    store
        .create_repo(repo_record("again", "alice", "game"))
        .await
        .unwrap();
}

struct FixedCap(Option<u64>);

#[async_trait::async_trait]
impl crate::StorageCaps for FixedCap {
    async fn storage_cap(&self, _owner: &UserId) -> crate::Result<Option<u64>> {
        Ok(self.0)
    }
}

fn capped_service(store: &Store, h: &Harness, id: &str, cap: Option<u64>) -> RepoService {
    service_in(store, h, id).with_storage_caps(user("alice"), Arc::new(FixedCap(cap)))
}

pub async fn repository_creation_stops_at_the_owners_cap(store: Store) {
    let create = |id: &'static str, owner: &'static str, cap: Option<u64>| {
        let store = store.clone();
        async move {
            store
                .create_repo_capped(repo_record(id, owner, id), cap)
                .await
        }
    };
    create("a1", "alice", Some(2)).await.unwrap();
    create("a2", "alice", Some(2)).await.unwrap();
    let err = create("a3", "alice", Some(2)).await.unwrap_err();
    assert!(
        matches!(err, PynError::RepoLimitReached { ref owner, limit: 2 } if owner == "alice"),
        "{err}"
    );
    assert!(
        store
            .find_repo(&user("alice"), "a3")
            .await
            .unwrap()
            .is_none()
    );
    create("b1", "bob", Some(2)).await.unwrap();
    create("a3", "alice", None).await.unwrap();

    let err = create("c1", "carol", Some(0)).await.unwrap_err();
    assert!(
        matches!(err, PynError::RepoLimitReached { limit: 0, .. }),
        "{err}"
    );

    assert!(delete_repo(&store, &RepoId::new("a1")).await);
    create("a4", "alice", Some(3)).await.unwrap();
    let err = create("a5", "alice", Some(3)).await.unwrap_err();
    assert!(
        matches!(err, PynError::RepoLimitReached { limit: 3, .. }),
        "{err}"
    );
}

pub async fn racing_repository_creations_cannot_exceed_the_cap(store: Store) {
    let tasks: Vec<_> = (0..10)
        .map(|i| {
            let store = store.clone();
            tokio::spawn(async move {
                let id = format!("r{i}");
                store
                    .create_repo_capped(repo_record(&id, "alice", &id), Some(3))
                    .await
            })
        })
        .collect();
    let mut won = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(_) => won += 1,
            Err(e) => assert!(matches!(e, PynError::RepoLimitReached { .. }), "{e}"),
        }
    }
    assert_eq!(won, 3);
    assert_eq!(
        store.list_repos(Some(&user("alice"))).await.unwrap().len(),
        3
    );
}

pub async fn usage_counts_distinct_content_once_per_repository(store: Store) {
    let h = harness(store.clone());
    let other = service_in(&store, &h, "other");
    for (id, owner) in [("game", "alice"), ("other", "alice"), ("theirs", "bob")] {
        store.create_repo(repo_record(id, owner, id)).await.unwrap();
    }
    let empty = store.owner_usage(&user("alice")).await.unwrap();
    assert_eq!(
        (empty.repositories, empty.stored_bytes, empty.members),
        (2, 0, None)
    );

    let (a, b) = (path("Source/a.txt"), path("Source/b.txt"));
    let (five, three) = (blob(&h, "12345").await, blob(&h, "123").await);
    checkin(&h, &who("alice"), &a, five, None, "a".into())
        .await
        .unwrap();
    checkin(&h, &who("alice"), &b, five, None, "same content".into())
        .await
        .unwrap();
    checkin(
        &h,
        &who("alice"),
        &a,
        three,
        Some(RevisionId(1)),
        "a2".into(),
    )
    .await
    .unwrap();
    let usage = store.repo_usage(&RepoId::new("game")).await.unwrap();
    assert_eq!(
        (usage.stored_bytes, usage.files, usage.revisions),
        (8, 2, 3),
        "old revisions keep their content"
    );

    let five = other.upload_blob(b"12345".to_vec()).await.unwrap();
    other
        .checkin(&who("alice"), &a, five, None, "a".into())
        .await
        .unwrap();
    let theirs = service_in(&store, &h, "theirs");
    let three = theirs.upload_blob(b"123".to_vec()).await.unwrap();
    theirs
        .checkin(&who("bob"), &a, three, None, "a".into())
        .await
        .unwrap();
    assert_eq!(
        store
            .owner_usage(&user("alice"))
            .await
            .unwrap()
            .stored_bytes,
        13
    );
    assert_eq!(
        store.owner_usage(&user("bob")).await.unwrap().stored_bytes,
        3
    );
    assert_eq!(
        store
            .repo_usage(&RepoId::new("other"))
            .await
            .unwrap()
            .stored_bytes,
        5
    );

    let ids = ["game", "other", "absent"].map(RepoId::new);
    let together = store.repo_usages(&ids).await.unwrap();
    for id in &ids {
        let single = store.repo_usage(id).await.unwrap();
        assert_eq!(
            together.get(id).copied().unwrap_or_default(),
            single,
            "{id}"
        );
    }

    assert!(delete_repo(&store, &RepoId::new("game")).await);
    let after = store.owner_usage(&user("alice")).await.unwrap();
    assert_eq!((after.repositories, after.stored_bytes), (1, 5));
    assert_eq!(
        store.repo_usage(&RepoId::new("game")).await.unwrap(),
        Default::default()
    );
}

fn entry(p: &RepoPath, content: &ObjectId, base: Option<u64>) -> ChangeEntry {
    ChangeEntry {
        path: p.clone(),
        content: *content,
        file_mode: FileMode::Regular,
        base: base.map(RevisionId),
    }
}

pub async fn every_write_is_one_commit_and_a_changeset_is_one(store: Store) {
    let h = harness(store);
    let (a, b, map) = (
        path("Source/a.cpp"),
        path("Source/b.cpp"),
        path("Content/a.umap"),
    );
    assert_eq!(h.svc.head_commit().await.unwrap(), None);
    let (c1, c2) = (blob(&h, "one").await, blob(&h, "two").await);
    let first = checkin(&h, &who("alice"), &a, c1, None, "first".into())
        .await
        .unwrap();
    h.svc.checkout(&map, &user("bob"), None).await.unwrap();
    let both = changeset(
        &h,
        &who("bob"),
        vec![entry(&b, &c1, None), entry(&map, &c2, None)],
        "pair".into(),
    )
    .await
    .unwrap();
    let third = checkin(
        &h,
        &who("alice"),
        &a,
        c2,
        Some(RevisionId(1)),
        "third".into(),
    )
    .await
    .unwrap();
    assert_eq!(both[0].commit, both[1].commit);
    let ids = [first.commit, both[0].commit, third.commit];
    assert_eq!(
        ids.iter().collect::<std::collections::HashSet<_>>().len(),
        3
    );
    assert_eq!(h.svc.head_commit().await.unwrap(), Some(third.commit));

    let pair = h.svc.get_commit(&both[0].commit).await.unwrap();
    assert_eq!(pair.message, "pair");
    assert_eq!(&*pair.author.name, "bob");
    assert_eq!(pair.parents, vec![first.commit]);
    assert_eq!(pair.changeset, both[0].changeset);
    let paths: Vec<_> = pair.revisions.iter().map(|r| r.path.clone()).collect();
    assert_eq!(paths, vec![map], "only an exclusive path has a revision");
    let root = h.svc.get_commit(&first.commit).await.unwrap();
    assert!(root.parents.is_empty());

    let page = h.svc.commits(None, Some(2)).await.unwrap();
    let got: Vec<_> = page.commits.iter().map(|c| c.id).collect();
    assert_eq!((got, page.next), (vec![ids[2], ids[1]], Some(ids[1])));
    let rest = h.svc.commits(page.next.as_ref(), Some(2)).await.unwrap();
    let got: Vec<_> = rest.commits.iter().map(|c| c.id).collect();
    assert_eq!((got, rest.next), (vec![ids[0]], None));

    let unknown = ObjectId::from_hex(crate::REPO_ALGORITHM, &"0".repeat(64)).unwrap();
    let err = h.svc.get_commit(&unknown).await.unwrap_err();
    assert!(matches!(err, PynError::CommitNotFound(_)), "{err}");

    let found = h
        .svc
        .commits_by_id(&[ids[2], unknown, ids[1]])
        .await
        .unwrap();
    let mut want = pair.clone();
    want.revisions.clear();
    assert_eq!(found.len(), 2);
    assert!(found.contains(&want));
    assert!(
        found
            .iter()
            .any(|c| c.id == ids[2] && c.revisions.is_empty())
    );
    assert!(h.svc.commits_by_id(&[]).await.unwrap().is_empty());
}

pub async fn a_commit_is_a_real_git_commit_over_a_git_tree(store: Store) {
    use pyn_object::{Algorithm, Kind, TreeEntry, encode_tree, hash_object};
    let h = harness(store);
    let (src, nested) = (path("Source/a.cpp"), path("Source/deep/b.cpp"));
    let (c1, c2) = (blob(&h, "one").await, blob(&h, "two").await);
    h.svc
        .checkin_as(
            &who("alice"),
            &src,
            c1,
            FileMode::Executable,
            None,
            "one".into(),
        )
        .await
        .unwrap();
    let rev = h
        .svc
        .checkin_as(
            &who("alice"),
            &nested,
            c2,
            FileMode::Symlink,
            None,
            "two".into(),
        )
        .await
        .unwrap();
    assert_eq!(rev.file_mode, FileMode::Symlink);

    let tree = |entries: Vec<TreeEntry>| {
        let body = encode_tree(Algorithm::Sha256, &entries).unwrap();
        hash_object(Algorithm::Sha256, Kind::Tree, &body).unwrap()
    };
    let deep = tree(vec![TreeEntry {
        mode: FileMode::Symlink,
        name: b"b.cpp".to_vec(),
        id: c2,
    }]);
    let source = tree(vec![
        TreeEntry {
            mode: FileMode::Executable,
            name: b"a.cpp".to_vec(),
            id: c1,
        },
        TreeEntry {
            mode: FileMode::Tree,
            name: b"deep".to_vec(),
            id: deep,
        },
    ]);
    let root = tree(vec![TreeEntry {
        mode: FileMode::Tree,
        name: b"Source".to_vec(),
        id: source,
    }]);

    let commit = h.svc.get_commit(&rev.commit).await.unwrap();
    assert_eq!(commit.tree, root);
    let first = commit.parents[0];
    let by_hand = pyn_object::Commit {
        tree: root,
        parents: vec![first],
        author: pyn_object::Signature {
            name: b"alice".to_vec(),
            email: b"alice@pyn.invalid".to_vec(),
            time: commit.created_at.timestamp(),
            offset_minutes: 0,
        },
        committer: pyn_object::Signature {
            name: b"alice".to_vec(),
            email: b"alice@pyn.invalid".to_vec(),
            time: commit.created_at.timestamp(),
            offset_minutes: 0,
        },
        extra_headers: vec![],
        message: b"two\n".to_vec(),
    };
    assert_eq!(by_hand.id(Algorithm::Sha256).unwrap(), commit.id);
    commit.verify().unwrap();
    assert_eq!(rev.person, None, "the author is the commit's");
    assert_eq!(&*commit.author.email, "alice@pyn.invalid");
    let report = h.svc.verify(None, false).await.unwrap();
    assert!(report.problems.is_empty(), "{report:?}");
    assert_eq!(report.commits, 2);
}

pub async fn a_file_cannot_become_a_folder_or_back(store: Store) {
    let h = harness(store);
    let c = blob(&h, "x").await;
    checkin(&h, &who("alice"), &path("Source/a"), c, None, "file".into())
        .await
        .unwrap();
    let err = checkin(
        &h,
        &who("alice"),
        &path("Source/a/b"),
        c,
        None,
        "folder".into(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    assert!(h.svc.head(&path("Source/a/b")).await.unwrap().is_none());
    let err = checkin(&h, &who("alice"), &path("Source"), c, None, "file".into())
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
}

pub async fn a_commit_keeps_its_exact_bytes_and_altered_bytes_fail_verify(store: Store) {
    let h = harness(store);
    let c = blob(&h, "x").await;
    let rev = checkin(
        &h,
        &who("alice"),
        &path("Source/a.cpp"),
        c,
        None,
        "one".into(),
    )
    .await
    .unwrap();
    let commit = h.svc.get_commit(&rev.commit).await.unwrap();
    assert_eq!(
        commit.raw,
        commit.git_commit().encode(commit.id.algorithm()).unwrap()
    );
    let algorithm = commit.id.algorithm();
    assert_eq!(
        pyn_object::hash_object(algorithm, pyn_object::Kind::Commit, &commit.raw).unwrap(),
        commit.id
    );
    let derived = crate::Commit::from_raw(algorithm, commit.raw.clone(), None).unwrap();
    assert_eq!(
        (derived.tree, &derived.parents),
        (commit.tree, &commit.parents)
    );
    assert_eq!(derived.message, format!("{}\n", commit.message));
    commit.verify().unwrap();

    let mut flipped = commit.clone();
    *flipped.raw.last_mut().unwrap() ^= 1;
    assert!(flipped.verify().is_err());
    let mut other_offset = commit.clone();
    let at = other_offset.committer.offset_minutes + 60;
    other_offset.raw = pyn_object::Commit {
        committer: pyn_object::Signature {
            offset_minutes: at,
            ..pyn_object::Commit::parse(algorithm, &commit.raw)
                .unwrap()
                .committer
        },
        ..pyn_object::Commit::parse(algorithm, &commit.raw).unwrap()
    }
    .encode(algorithm)
    .unwrap();
    assert!(other_offset.verify().is_err(), "bytes that hash elsewhere");
}

pub async fn a_commit_is_found_by_a_unique_prefix(store: Store) {
    let h = harness(store);
    let c = blob(&h, "x").await;
    let mut ids = Vec::new();
    for i in 0..40 {
        let p = path(&format!("Source/f{i}.cpp"));
        let r = checkin(&h, &who("alice"), &p, c, None, format!("m{i}"))
            .await
            .unwrap();
        ids.push(r.commit);
    }
    for id in &ids {
        let hex = id.to_hex();
        assert_eq!(h.svc.resolve_commit(&hex).await.unwrap(), *id);
        assert_eq!(h.svc.resolve_commit(&hex[..40]).await.unwrap(), *id);
    }
    let err = h.svc.resolve_commit("").await.unwrap_err();
    assert!(matches!(err, PynError::CommitNotFound(_)), "{err}");
    let err = h.svc.resolve_commit("abc").await.unwrap_err();
    assert!(matches!(err, PynError::CommitNotFound(_)), "{err}");
    let err = h.svc.resolve_commit("zzzz").await.unwrap_err();
    assert!(matches!(err, PynError::CommitNotFound(_)), "{err}");
    let shared = ids.iter().map(|i| i.to_hex()[..1].to_string()).find(|p| {
        ids.iter()
            .filter(|i| i.to_hex().starts_with(p.as_str()))
            .count()
            > 1
    });
    if let Some(p) = shared.filter(|p| p.len() >= 4) {
        let err = h.svc.resolve_commit(&p).await.unwrap_err();
        assert!(matches!(err, PynError::AmbiguousCommit(_)), "{err}");
    }
}

pub async fn a_snapshots_modes_come_from_the_policy_file_at_that_commit(store: Store) {
    let h = harness(store);
    let map = path("Content/a.umap");
    let c = blob(&h, "v1").await;
    h.svc.checkout(&map, &user("alice"), None).await.unwrap();
    let before = checkin(&h, &who("alice"), &map, c, None, "map".into())
        .await
        .unwrap();
    let shared = blob(&h, "[meta]\ndefault = \"shared\"\n").await;
    let policy = path(".pyn/pyn.toml");
    let after = checkin(&h, &who("alice"), &policy, shared, None, "policy".into())
        .await
        .unwrap();

    let old = h.svc.snapshot(Some(&before.commit)).await.unwrap();
    assert_eq!(old.entries[0].mode, crate::Mode::Exclusive);
    let new = h.svc.snapshot(Some(&after.commit)).await.unwrap();
    let modes: Vec<_> = new
        .entries
        .iter()
        .map(|e| (e.path.clone(), e.mode))
        .collect();
    assert_eq!(
        modes,
        vec![(policy, crate::Mode::Exclusive), (map, crate::Mode::Shared)]
    );
}

pub async fn a_rejected_write_makes_no_commit(store: Store) {
    let h = harness(store);
    let (a, b) = (path("Source/a.cpp"), path("Source/b.cpp"));
    let c = blob(&h, "v1").await;
    let one = checkin(&h, &who("alice"), &a, c, None, "one".into())
        .await
        .unwrap();
    h.svc
        .checkin(&who("alice"), &a, c, None, "stale".into())
        .await
        .unwrap_err();
    h.svc
        .checkin_changeset(
            &who("alice"),
            vec![entry(&b, &c, None), entry(&a, &c, None)],
            "stale pair".into(),
        )
        .await
        .unwrap_err();
    assert_eq!(h.svc.head_commit().await.unwrap(), Some(one.commit));
    assert_eq!(h.svc.commits(None, None).await.unwrap().commits.len(), 1);
    let next = checkin(&h, &who("alice"), &b, c, None, "two".into())
        .await
        .unwrap();
    let commit = h.svc.get_commit(&next.commit).await.unwrap();
    assert_eq!(commit.parents, vec![one.commit]);
}

pub async fn a_snapshot_is_every_path_as_of_a_commit(store: Store) {
    let h = harness(store);
    let empty = h.svc.snapshot(None).await.unwrap();
    assert_eq!((empty.commit, empty.entries.len()), (None, 0));

    let (src, map) = (path("Source/a.cpp"), path("Content/a.umap"));
    let (c1, c2, c3) = (
        blob(&h, "one").await,
        blob(&h, "two").await,
        blob(&h, "three").await,
    );
    let mut commits = Vec::new();
    commits.push(
        checkin(&h, &who("alice"), &src, c1, None, "src".into())
            .await
            .unwrap()
            .commit,
    );
    h.svc.checkout(&map, &user("alice"), None).await.unwrap();
    commits.push(
        checkin(&h, &who("alice"), &map, c1, None, "map".into())
            .await
            .unwrap()
            .commit,
    );
    commits.push(
        checkin(
            &h,
            &who("alice"),
            &src,
            c2,
            Some(RevisionId(1)),
            "src 2".into(),
        )
        .await
        .unwrap()
        .commit,
    );
    h.svc
        .checkout(&map, &user("alice"), Some(RevisionId(1)))
        .await
        .unwrap();
    commits.push(
        checkin(
            &h,
            &who("alice"),
            &map,
            c3,
            Some(RevisionId(1)),
            "map 2".into(),
        )
        .await
        .unwrap()
        .commit,
    );

    let one = h.svc.snapshot(Some(&commits[0])).await.unwrap();
    assert_eq!(one.commit, Some(commits[0]));
    assert_eq!(one.entries.len(), 1);
    assert_eq!(one.entries[0].path, src);
    assert_eq!(one.entries[0].content, c1);

    let three = h.svc.snapshot(Some(&commits[2])).await.unwrap();
    let got: Vec<_> = three
        .entries
        .iter()
        .map(|e| {
            (
                e.path.clone(),
                e.revision.as_ref().map_or(RevisionId::NONE, |r| r.id),
                e.content,
                e.mode,
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            (map.clone(), RevisionId(1), c1, crate::Mode::Exclusive),
            (src.clone(), RevisionId::NONE, c2, crate::Mode::Shared),
        ]
    );

    let head = h.svc.snapshot(None).await.unwrap();
    assert_eq!(head.commit, Some(commits[3]));
    let by_path: Vec<_> = head
        .entries
        .iter()
        .map(|e| {
            (
                e.path.clone(),
                e.revision.as_ref().map_or(RevisionId::NONE, |r| r.id),
            )
        })
        .collect();
    assert_eq!(by_path, vec![(map, RevisionId(2)), (src, RevisionId::NONE)]);
    assert_eq!(head.entries[0].content, c3);

    let unknown = ObjectId::from_hex(crate::REPO_ALGORITHM, &"1".repeat(64)).unwrap();
    let err = h.svc.snapshot(Some(&unknown)).await.unwrap_err();
    assert!(matches!(err, PynError::CommitNotFound(_)), "{err}");
}

pub async fn a_changeset_lands_every_path_as_one_commit(store: Store) {
    let h = harness(store);
    let (src, map) = (path("Source/a.cpp"), path("Content/a.umap"));
    h.svc.checkout(&map, &user("alice"), None).await.unwrap();
    let (c1, c2) = (blob(&h, "one").await, blob(&h, "two").await);
    let revs = changeset(
        &h,
        &who("alice"),
        vec![entry(&src, &c1, None), entry(&map, &c2, None)],
        "both".into(),
    )
    .await
    .unwrap();
    assert_eq!(revs.len(), 2);
    assert!(revs[0].changeset.is_some());
    assert_eq!(revs[0].changeset, revs[1].changeset);
    for r in &revs {
        assert_eq!(said(&h.svc, r).await, "both");
    }
    assert_eq!(
        h.svc.history(&map).await.unwrap()[0].changeset,
        revs[1].changeset
    );
    assert!(h.svc.locks().await.unwrap().is_empty());
    let single = checkin(
        &h,
        &who("alice"),
        &src,
        c2,
        Some(RevisionId(1)),
        "solo".into(),
    )
    .await
    .unwrap();
    assert_eq!(single.changeset, None);
}

pub async fn a_changeset_with_a_stale_path_applies_nothing(store: Store) {
    let h = harness(store);
    let (a, b) = (path("Source/a.cpp"), path("Source/b.cpp"));
    let c = blob(&h, "v1").await;
    checkin(&h, &who("alice"), &b, c, None, "seed".into())
        .await
        .unwrap();
    let err = h
        .svc
        .checkin_changeset(
            &who("alice"),
            vec![entry(&a, &c, None), entry(&b, &c, None)],
            "stale".into(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::StaleBase { ref path, .. } if path == &b),
        "{err}"
    );
    assert!(h.svc.read(&a, None).await.is_err());
    assert!(h.svc.read(&b, None).await.is_ok());
}

pub async fn a_changeset_without_a_lock_applies_nothing_and_keeps_other_locks(store: Store) {
    let h = harness(store);
    let (src, held, free) = (
        path("Source/a.cpp"),
        path("Content/held.umap"),
        path("Content/free.umap"),
    );
    h.svc.checkout(&held, &user("alice"), None).await.unwrap();
    h.svc.checkout(&free, &user("bob"), None).await.unwrap();
    let c = blob(&h, "v1").await;
    let err = changeset(
        &h,
        &who("alice"),
        vec![
            entry(&src, &c, None),
            entry(&held, &c, None),
            entry(&free, &c, None),
        ],
        "no lock".into(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, PynError::LockHeld { .. }), "{err}");
    for p in [&src, &held, &free] {
        assert!(h.svc.head(p).await.unwrap().is_none(), "{p}");
    }
    let locks = h.svc.locks().await.unwrap();
    assert_eq!(locks.len(), 2, "a refused changeset releases no lock");
}

pub async fn a_changeset_rejects_empty_duplicate_policy_and_unknown_content(store: Store) {
    let h = harness(store);
    let a = path("Source/a.cpp");
    let c = blob(&h, "v1").await;
    let who = who("alice");
    let call = |entries: Vec<ChangeEntry>| changeset(&h, &who, entries, "m".into());
    let err = call(vec![]).await.unwrap_err();
    assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    let err = call(vec![entry(&a, &c, None), entry(&a, &c, None)])
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    let err = call(vec![entry(&path(".pyn/pyn.toml"), &c, None)])
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    let missing = ObjectId::from_hex(pyn_object::Algorithm::Sha256, &"0".repeat(64)).unwrap();
    let err = call(vec![entry(&a, &missing, None)]).await.unwrap_err();
    assert!(matches!(err, PynError::ObjectMissing(_)), "{err}");
    assert!(h.svc.head(&a).await.unwrap().is_none());
}

pub async fn a_changeset_past_the_storage_cap_applies_nothing(store: Store) {
    let h = harness(store.clone());
    let svc = capped_service(&store, &h, "game", Some(10));
    store
        .create_repo(repo_record("game", "alice", "game"))
        .await
        .unwrap();
    let (a, b) = (path("Source/a"), path("Source/b"));
    let (six, other) = (blob(&h, "123456").await, blob(&h, "abcdef").await);
    let err = svc
        .checkin_changeset(
            &who("alice"),
            vec![entry(&a, &six, None), entry(&b, &other, None)],
            "big".into(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::StorageLimitReached { .. }), "{err}");
    assert!(svc.head(&a).await.unwrap().is_none());
    svc.checkin(&who("alice"), &a, six, None, "fits".into())
        .await
        .unwrap();
}

pub async fn checkin_past_the_storage_cap_is_refused_unless_it_adds_nothing(store: Store) {
    let h = harness(store.clone());
    let game = capped_service(&store, &h, "game", Some(10));
    let other = capped_service(&store, &h, "other", Some(10));
    for id in ["game", "other"] {
        store
            .create_repo(repo_record(id, "alice", id))
            .await
            .unwrap();
    }
    let (a, b, c) = (path("Source/a"), path("Source/b"), path("Source/c"));
    let six = blob(&h, "123456").await;
    game.checkin(&who("alice"), &a, six, None, "a".into())
        .await
        .unwrap();

    let err = game
        .checkin(
            &who("alice"),
            &b,
            game.upload_blob(b"abcdef".to_vec()).await.unwrap(),
            None,
            "b".into(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            PynError::StorageLimitReached {
                limit: 10,
                used: 6,
                ..
            }
        ),
        "{err}"
    );
    assert!(
        game.head(&b).await.unwrap().is_none(),
        "a refused checkin leaves no revision"
    );

    game.checkin(&who("alice"), &b, six, None, "same bytes".into())
        .await
        .unwrap();
    let err = other
        .checkin(
            &who("alice"),
            &a,
            other.upload_blob(b"abcde".to_vec()).await.unwrap(),
            None,
            "c".into(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::StorageLimitReached { used: 6, .. }),
        "{err}"
    );
    other
        .checkin(
            &who("alice"),
            &a,
            other.upload_blob(b"abcd".to_vec()).await.unwrap(),
            None,
            "fits".into(),
        )
        .await
        .unwrap();

    // Lowering the cap below use deletes nothing and still allows writes that add no bytes.
    let shrunk = capped_service(&store, &h, "game", Some(1));
    shrunk
        .checkin(&who("alice"), &c, six, None, "no new bytes".into())
        .await
        .unwrap();
    assert_eq!(
        store
            .owner_usage(&user("alice"))
            .await
            .unwrap()
            .stored_bytes,
        10
    );

    let unlimited = capped_service(&store, &h, "game", None);
    let big = blob(&h, "x".repeat(100).as_str()).await;
    checkin_over(&unlimited, &who("alice"), &c, big, "big".into())
        .await
        .unwrap();
}

pub async fn racing_checkins_cannot_exceed_the_storage_cap(store: Store) {
    let h = harness(store.clone());
    store
        .create_repo(repo_record("game", "alice", "game"))
        .await
        .unwrap();
    let svc = Arc::new(capped_service(&store, &h, "game", Some(12)));
    let mut tasks = Vec::new();
    for i in 0..10 {
        let content = blob(&h, &format!("{i:04}")).await;
        let svc = svc.clone();
        tasks.push(tokio::spawn(async move {
            svc.checkin(
                &who("alice"),
                &path(&format!("Source/{i}")),
                content,
                None,
                "x".into(),
            )
            .await
        }));
    }
    let mut won = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(_) => won += 1,
            Err(e) => assert!(matches!(e, PynError::StorageLimitReached { .. }), "{e}"),
        }
    }
    assert_eq!(won, 3);
    assert_eq!(
        store
            .owner_usage(&user("alice"))
            .await
            .unwrap()
            .stored_bytes,
        12
    );
}

struct GroupedCap(u64, Vec<&'static str>);

#[async_trait::async_trait]
impl crate::StorageCaps for GroupedCap {
    async fn storage_cap(&self, _owner: &UserId) -> crate::Result<Option<u64>> {
        Ok(None)
    }

    async fn group_cap(&self, _owner: &UserId) -> crate::Result<Option<crate::GroupCap>> {
        Ok(Some(crate::GroupCap {
            id: "rstudio".into(),
            name: "studio".into(),
            max_bytes: self.0,
            owners: self.1.iter().map(|o| user(o)).collect(),
        }))
    }
}

fn grouped_service(store: &Store, h: &Harness, id: &str, owner: &str, cap: u64) -> RepoService {
    service_in(store, h, id)
        .with_storage_caps(user(owner), Arc::new(GroupedCap(cap, vec!["alice", "bob"])))
}

pub async fn a_resource_owner_cap_counts_every_members_bytes(store: Store) {
    let h = harness(store.clone());
    for (id, owner) in [("agame", "alice"), ("bgame", "bob")] {
        store
            .create_repo(repo_record(id, owner, "game"))
            .await
            .unwrap();
    }
    let alice = grouped_service(&store, &h, "agame", "alice", 10);
    let bob = grouped_service(&store, &h, "bgame", "bob", 10);
    let put = async |svc: &RepoService, who_: &str, name: &str, body: &str| {
        let content = svc.upload_blob(body.as_bytes().to_vec()).await.unwrap();
        svc.checkin(&who(who_), &path(name), content, None, "m".into())
            .await
    };
    put(&alice, "alice", "a", "123456").await.unwrap();
    let err = put(&bob, "bob", "b", "12345").await.unwrap_err();
    match err {
        PynError::StorageLimitReached { owner, limit, used } => {
            assert_eq!(owner, "resource owner studio");
            assert_eq!((limit, used), (10, 6));
        }
        other => panic!("{other}"),
    }
    assert_eq!(
        store.owner_usage(&user("bob")).await.unwrap().stored_bytes,
        0
    );
    put(&bob, "bob", "b", "1234").await.unwrap();
    put(&bob, "bob", "same", "123456")
        .await
        .expect_err("distinct content is per repository, so bob's copy counts");

    // A write that adds no bytes to the repository is never refused.
    let again = bob.upload_blob(b"1234".to_vec()).await.unwrap();
    bob.checkin(&who("bob"), &path("copy"), again, None, "same bytes".into())
        .await
        .unwrap();
}

pub async fn racing_checkins_of_two_owners_cannot_exceed_the_resource_owner_cap(store: Store) {
    let h = harness(store.clone());
    for (id, owner) in [("agame", "alice"), ("bgame", "bob")] {
        store
            .create_repo(repo_record(id, owner, "game"))
            .await
            .unwrap();
    }
    let alice = Arc::new(grouped_service(&store, &h, "agame", "alice", 12));
    let bob = Arc::new(grouped_service(&store, &h, "bgame", "bob", 12));
    let mut tasks = Vec::new();
    for i in 0..10 {
        let (svc, name) = if i % 2 == 0 {
            (alice.clone(), "alice")
        } else {
            (bob.clone(), "bob")
        };
        tasks.push(tokio::spawn(async move {
            let content = svc
                .upload_blob(format!("{i:04}").into_bytes())
                .await
                .unwrap();
            svc.checkin(
                &who(name),
                &path(&format!("Source/{i}")),
                content,
                None,
                "x".into(),
            )
            .await
        }));
    }
    let mut won = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(_) => won += 1,
            Err(e) => assert!(matches!(e, PynError::StorageLimitReached { .. }), "{e}"),
        }
    }
    assert_eq!(won, 3);
    let total = store
        .owner_usage(&user("alice"))
        .await
        .unwrap()
        .stored_bytes
        + store.owner_usage(&user("bob")).await.unwrap().stored_bytes;
    assert_eq!(total, 12);
}

fn restricted(name: &str, permissions: &[Permission]) -> Principal {
    Principal {
        user: user(name),
        permissions: permissions.iter().copied().collect(),
        email: None,
        acting_admin: None,
        outsider: false,
        narrowed: false,
        agent: None,
    }
}

/// How messages and the audit log name revision `n` of the policy file: by its commit.
async fn policy_named(svc: &crate::RepoService, n: u64) -> String {
    let file = crate::RepoPath::new(crate::rules::POLICY_PATH).unwrap();
    let all = svc.history(&file).await.unwrap();
    let made = all.iter().find(|r| r.id.0 == n);
    made.map_or_else(
        || "not recorded".to_string(),
        |r| r.commit.to_hex()[..12].to_string(),
    )
}

/// The message of `r`'s commit, as the revision was recorded.
async fn said(svc: &crate::RepoService, r: &crate::Revision) -> String {
    svc.commit_messages([r.commit]).await.unwrap().remove(0).1
}

async fn put_on(
    h: &Harness,
    branch: &str,
    who_: &str,
    p: &RepoPath,
    text: &str,
    base: Option<u64>,
) -> crate::Revision {
    let c = blob(h, text).await;
    let base = base_of(h, branch, p, base.map(RevisionId)).await;
    h.svc
        .checkin_based(
            branch,
            &who(who_),
            p,
            c,
            FileMode::Regular,
            &base,
            format!("{text} on {branch}"),
        )
        .await
        .unwrap()
        .revision
}

// The service's writes, naming the head commit as base for paths that have no number.

async fn checkin(
    h: &Harness,
    who: &Principal,
    p: &RepoPath,
    content: ObjectId,
    base: Option<RevisionId>,
    message: String,
) -> crate::Result<crate::Revision> {
    let branch = h.svc.default_branch_name().await?;
    let mode = FileMode::Regular;
    checkin_on(h, &branch, who, p, content, mode, base, message).await
}

#[allow(clippy::too_many_arguments)]
async fn checkin_on(
    h: &Harness,
    branch: &str,
    who: &Principal,
    p: &RepoPath,
    content: ObjectId,
    file_mode: FileMode,
    base: Option<RevisionId>,
    message: String,
) -> crate::Result<crate::Revision> {
    let base = base_of(h, branch, p, base).await;
    let done = h
        .svc
        .checkin_based(branch, who, p, content, file_mode, &base, message)
        .await;
    done.map(|r| r.revision)
}

async fn changeset(
    h: &Harness,
    who: &Principal,
    entries: Vec<crate::ChangeEntry>,
    message: String,
) -> crate::Result<Vec<crate::Revision>> {
    let branch = h.svc.default_branch_name().await?;
    changes_on(h, &branch, who, entries, Vec::new(), message).await
}

async fn changeset_on(
    h: &Harness,
    branch: &str,
    who: &Principal,
    entries: Vec<crate::ChangeEntry>,
    message: String,
) -> crate::Result<Vec<crate::Revision>> {
    changes_on(h, branch, who, entries, Vec::new(), message).await
}

async fn changes_on(
    h: &Harness,
    branch: &str,
    who: &Principal,
    entries: Vec<crate::ChangeEntry>,
    deletions: Vec<crate::Deletion>,
    message: String,
) -> crate::Result<Vec<crate::Revision>> {
    let paths = entries.iter().map(|e| &e.path);
    let mut commits = std::collections::BTreeMap::new();
    for p in paths.chain(deletions.iter().map(|d| &d.path)) {
        if let Base::Commit(head) = base_of(h, branch, p, None).await {
            commits.insert(p.clone(), head);
        }
    }
    h.svc
        .checkin_changes_from(branch, who, entries, deletions, &commits, message)
        .await
}

/// A write over the default branch's head, naming its commit as base.
async fn checkin_over(
    svc: &RepoService,
    who: &Principal,
    p: &RepoPath,
    content: ObjectId,
    message: String,
) -> crate::Result<crate::Revision> {
    let branch = svc.default_branch_name().await?;
    let head = svc.head_of(&branch).await?.map(|h| h.to_hex());
    let base = head.map_or(Base::Revision(None), Base::Commit);
    let mode = FileMode::Regular;
    let done = svc
        .checkin_based(&branch, who, p, content, mode, &base, message)
        .await;
    done.map(|r| r.revision)
}

/// What a client holding `branch`'s head passes as base: the number, or for a file without one the head's commit.
async fn base_of(h: &Harness, branch: &str, p: &RepoPath, number: Option<RevisionId>) -> Base {
    if matches!(h.svc.revision_on(branch, p).await, Ok(None))
        && let Ok(Some(head)) = h.svc.head_of(branch).await
    {
        return Base::Commit(head.to_hex());
    }
    Base::Revision(number)
}

pub async fn a_branch_starts_at_a_commit_and_moves_only_by_committing(store: Store) {
    let h = harness(store);
    let (a, b) = (path("Source/a.cpp"), path("Source/b.cpp"));
    let err = h
        .svc
        .create_branch(&who("alice"), "feature", None)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    let branches = h.svc.branches().await.unwrap();
    assert_eq!(
        branches
            .iter()
            .map(|b| (&*b.name, b.default, b.head))
            .collect::<Vec<_>>(),
        vec![("main", true, None)]
    );

    let first = put_on(&h, "main", "alice", &a, "one", None).await;
    let made = h
        .svc
        .create_branch(&who("bob"), "feature", None)
        .await
        .unwrap();
    assert_eq!(
        (made.head, made.default, made.created_by),
        (Some(first.commit), false, user("bob"))
    );
    let on_feature = put_on(&h, "feature", "bob", &b, "two", None).await;
    let on_main = put_on(&h, "main", "alice", &a, "three", Some(1)).await;

    let heads: Vec<_> = h
        .svc
        .branches()
        .await
        .unwrap()
        .into_iter()
        .map(|b| (b.name, b.head))
        .collect();
    assert_eq!(
        heads,
        vec![
            ("main".to_string(), Some(on_main.commit)),
            ("feature".to_string(), Some(on_feature.commit)),
        ]
    );
    let feature = h.svc.get_commit(&on_feature.commit).await.unwrap();
    assert_eq!(feature.parents, vec![first.commit]);
    let main = h.svc.get_commit(&on_main.commit).await.unwrap();
    assert_eq!(main.parents, vec![first.commit]);
    assert_ne!(feature.tree, main.tree);

    let log = |branch: &'static str| {
        let svc = h.svc.clone();
        async move {
            svc.commits_on(branch, None, None)
                .await
                .unwrap()
                .commits
                .into_iter()
                .map(|c| c.id)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(log("main").await, vec![on_main.commit, first.commit]);
    assert_eq!(log("feature").await, vec![on_feature.commit, first.commit]);

    let state = |branch: &'static str| {
        let svc = h.svc.clone();
        async move {
            svc.snapshot_on(branch)
                .await
                .unwrap()
                .entries
                .into_iter()
                .map(|e| {
                    (
                        e.path.to_string(),
                        e.revision.as_ref().map_or(RevisionId::NONE, |r| r.id).0,
                    )
                })
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(state("main").await, vec![("Source/a.cpp".to_string(), 0)]);
    assert_eq!(
        state("feature").await,
        vec![
            ("Source/a.cpp".to_string(), 0),
            ("Source/b.cpp".to_string(), 0)
        ]
    );
    let files: Vec<_> = h
        .svc
        .files_on("feature", None, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|f| f.path.to_string())
        .collect();
    assert_eq!(files, vec!["Source/a.cpp", "Source/b.cpp"]);
    let top: Vec<_> = h
        .svc
        .tree_on("main", None)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(top, vec!["Source"]);
    assert_eq!(
        h.svc
            .tree_on("main", Some(&path("Source")))
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        h.svc
            .tree_on("feature", Some(&path("Source")))
            .await
            .unwrap()
            .len(),
        2
    );
    let (rev, bytes) = h.svc.read_on("main", &a, None).await.unwrap();
    assert_eq!((rev.number(), bytes), (None, b"three".to_vec()));
    let (rev, bytes) = h.svc.read_on("feature", &a, None).await.unwrap();
    assert_eq!((rev.number(), bytes), (None, b"one".to_vec()));
    assert_eq!(h.svc.summary(5).await.unwrap().branch_count, 2);
}

pub async fn branch_names_are_validated_unique_and_never_a_folder_of_another(store: Store) {
    let h = harness(store);
    let a = path("Source/a.cpp");
    let first = put_on(&h, "main", "alice", &a, "one", None).await;
    let make = |name: &'static str, start: Option<&'static str>| {
        let svc = h.svc.clone();
        async move { svc.create_branch(&who("alice"), name, start).await }
    };
    for bad in ["", "a b", "-x", "a..b", "x.lock", "HEAD", "a~1"] {
        let err = make(bad, None).await.unwrap_err();
        assert!(
            matches!(err, PynError::InvalidBranchName(_)),
            "{bad}: {err}"
        );
    }
    make("topic/one", None).await.unwrap();
    for taken in ["topic/one", "main", "topic", "topic/one/deeper"] {
        let err = make(taken, None).await.unwrap_err();
        assert!(matches!(err, PynError::BranchExists(_)), "{taken}: {err}");
    }
    make("topic/two", Some("topic/one")).await.unwrap();
    let hex = first.commit.to_hex();
    let by_hex = h
        .svc
        .create_branch(&who("alice"), "from-hex", Some(&hex[..8]))
        .await
        .unwrap();
    assert_eq!(by_hex.head, Some(first.commit));
    let err = make("elsewhere", Some("0000deadbeef")).await.unwrap_err();
    assert!(matches!(err, PynError::CommitNotFound(_)), "{err}");
    let err = h
        .svc
        .create_branch(&restricted("eve", &[Permission::Read]), "denied", None)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::Forbidden(_)), "{err}");
    assert_eq!(h.svc.branches().await.unwrap().len(), 4);
}

pub async fn deleting_a_branch_needs_it_merged_unless_forced_and_never_the_default(store: Store) {
    let h = harness(store);
    let (a, b) = (path("Source/a.cpp"), path("Source/b.cpp"));
    put_on(&h, "main", "alice", &a, "one", None).await;
    for name in ["same", "ahead"] {
        h.svc
            .create_branch(&who("alice"), name, None)
            .await
            .unwrap();
    }
    let ahead = put_on(&h, "ahead", "alice", &b, "two", None).await;

    let err = h
        .svc
        .delete_branch(&who("alice"), "main", true)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    let err = h
        .svc
        .delete_branch(&who("alice"), "nope", false)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::BranchNotFound(_)), "{err}");
    let err = h
        .svc
        .delete_branch(&who("alice"), "ahead", false)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::BranchNotMerged(_)), "{err}");
    h.svc
        .delete_branch(&who("alice"), "same", false)
        .await
        .unwrap();
    h.svc
        .delete_branch(&who("alice"), "ahead", true)
        .await
        .unwrap();

    let names: Vec<_> = h
        .svc
        .branches()
        .await
        .unwrap()
        .into_iter()
        .map(|b| b.name)
        .collect();
    assert_eq!(names, vec!["main"]);
    let kept = h.svc.get_commit(&ahead.commit).await.unwrap();
    assert_eq!(kept.message.trim(), "two on ahead");
    let err = checkin_on(
        &h,
        "ahead",
        &who("alice"),
        &b,
        blob(&h, "x").await,
        FileMode::Regular,
        None,
        "x".into(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, PynError::BranchNotFound(_)), "{err}");
}

pub async fn a_branch_can_be_renamed_except_the_default(store: Store) {
    let h = harness(store);
    put_on(&h, "main", "alice", &path("Source/a.cpp"), "one", None).await;
    for name in ["old", "other"] {
        h.svc
            .create_branch(&who("alice"), name, None)
            .await
            .unwrap();
    }
    let renamed = h
        .svc
        .rename_branch(&who("alice"), "old", "new/name")
        .await
        .unwrap();
    assert_eq!(renamed.name, "new/name");
    for (from, to) in [("main", "x"), ("missing", "x"), ("other", "new/name")] {
        assert!(
            h.svc.rename_branch(&who("alice"), from, to).await.is_err(),
            "{from} to {to}"
        );
    }
    let err = h
        .svc
        .rename_branch(&who("alice"), "other", "new")
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::BranchExists(_)), "{err}");
    let err = h
        .svc
        .rename_branch(&who("alice"), "other", "bad name")
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::InvalidBranchName(_)), "{err}");
    let names: Vec<_> = h
        .svc
        .branches()
        .await
        .unwrap()
        .into_iter()
        .map(|b| b.name)
        .collect();
    assert_eq!(names, vec!["main", "new/name", "other"]);
}

pub async fn exclusive_revisions_form_a_tree_judged_against_each_branchs_pointer(store: Store) {
    let h = harness(store);
    let map = path("Content/a.umap");
    h.svc.checkout(&map, &user("alice"), None).await.unwrap();
    let r1 = put_on(&h, "main", "alice", &map, "v1", None).await;
    assert_eq!(r1.base, None);
    h.svc
        .create_branch(&who("alice"), "feature", None)
        .await
        .unwrap();

    h.svc
        .checkout_on("feature", &map, &user("bob"), Some(RevisionId(1)))
        .await
        .unwrap();
    let r2 = put_on(&h, "feature", "bob", &map, "v2", Some(1)).await;
    assert_eq!(
        (r2.id, r2.base, r2.previous.clone()),
        (RevisionId(2), Some(RevisionId(1)), Some(r1.hash.clone()))
    );

    // main's pointer is still r1: the feature's revision does not move it.
    let stale = h
        .svc
        .checkout(&map, &user("alice"), Some(RevisionId(2)))
        .await
        .unwrap_err();
    assert!(
        matches!(
            stale,
            PynError::StaleBase {
                actual: Some(RevisionId(1)),
                ..
            }
        ),
        "{stale}"
    );
    h.svc
        .checkout(&map, &user("alice"), Some(RevisionId(1)))
        .await
        .unwrap();
    let r3 = put_on(&h, "main", "alice", &map, "v3", Some(1)).await;
    assert_eq!(
        (r3.id, r3.base, r3.previous.clone()),
        (RevisionId(3), Some(RevisionId(1)), Some(r2.hash.clone()))
    );

    // the feature's own pointer is r2: r1 is stale there and r3 is not its base.
    h.svc
        .checkout_on("feature", &map, &user("bob"), Some(RevisionId(1)))
        .await
        .unwrap_err();
    h.svc
        .checkout_on("feature", &map, &user("bob"), Some(RevisionId(3)))
        .await
        .unwrap_err();
    h.svc
        .checkout_on("feature", &map, &user("bob"), Some(RevisionId(2)))
        .await
        .unwrap();
    let blocked = checkin_on(
        &h,
        "feature",
        &who("bob"),
        &map,
        blob(&h, "v4").await,
        FileMode::Regular,
        Some(RevisionId(3)),
        "stale".into(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            blocked,
            PynError::StaleBase {
                expected: Some(RevisionId(3)),
                actual: Some(RevisionId(2)),
                ..
            }
        ),
        "{blocked}"
    );
    let r4 = put_on(&h, "feature", "bob", &map, "v4", Some(2)).await;
    assert_eq!((r4.id, r4.base), (RevisionId(4), Some(RevisionId(2))));

    let numbers = |revs: Vec<crate::Revision>| revs.iter().map(|r| r.id.0).collect::<Vec<_>>();
    assert_eq!(
        numbers(h.svc.history(&map).await.unwrap()),
        vec![1, 2, 3, 4]
    );
    assert_eq!(
        numbers(h.svc.history_on("main", &map).await.unwrap()),
        vec![1, 3]
    );
    assert_eq!(
        numbers(h.svc.history_on("feature", &map).await.unwrap()),
        vec![1, 2, 4]
    );
    let pointer = |branch: &'static str| {
        let svc = h.svc.clone();
        let map = map.clone();
        async move { svc.revision_on(branch, &map).await.unwrap().unwrap().id.0 }
    };
    assert_eq!((pointer("main").await, pointer("feature").await), (3, 4));
    assert!(h.svc.verify(None, true).await.unwrap().problems.is_empty());
}

pub async fn a_single_branch_exclusive_path_is_a_line(store: Store) {
    let h = harness(store);
    let map = path("Content/a.umap");
    let mut ids = Vec::new();
    for (i, text) in ["a", "b", "c"].into_iter().enumerate() {
        let base = (i > 0).then_some(i as u64);
        h.svc
            .checkout(&map, &user("alice"), base.map(RevisionId))
            .await
            .unwrap();
        let r = put_on(&h, "main", "alice", &map, text, base).await;
        ids.push((r.id.0, r.base.map(|b| b.0)));
    }
    assert_eq!(ids, vec![(1, None), (2, Some(1)), (3, Some(2))]);
    let err = h
        .svc
        .checkout(&map, &user("alice"), Some(RevisionId(1)))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::StaleBase { .. }), "{err}");
}

pub async fn a_shared_path_can_diverge_on_two_branches(store: Store) {
    let h = harness(store);
    let a = path("Source/a.cpp");
    put_on(&h, "main", "alice", &a, "base", None).await;
    h.svc
        .create_branch(&who("alice"), "feature", None)
        .await
        .unwrap();
    let before = h.svc.head_of("feature").await.unwrap().unwrap().to_hex();
    let on_feature = put_on(&h, "feature", "bob", &a, "feature edit", Some(1)).await;
    let on_main = put_on(&h, "main", "alice", &a, "main edit", Some(1)).await;
    assert!(!on_feature.numbered() && !on_main.numbered());

    let again = blob(&h, "again").await;
    let (bob, based) = (who("bob"), Base::Commit(before));
    let stale = h
        .svc
        .checkin_based(
            "feature",
            &bob,
            &a,
            again,
            FileMode::Regular,
            &based,
            "x".into(),
        )
        .await
        .unwrap_err();
    assert!(matches!(stale, PynError::StaleBase { .. }), "{stale}");
    let ahead = put_on(&h, "feature", "bob", &a, "second", Some(2)).await;
    assert!(!ahead.numbered());
    let content = |branch: &'static str| {
        let svc = h.svc.clone();
        let a = a.clone();
        async move { svc.read_on(branch, &a, None).await.unwrap().1 }
    };
    assert_eq!(content("main").await, b"main edit".to_vec());
    assert_eq!(content("feature").await, b"second".to_vec());
    assert!(h.svc.verify(None, true).await.unwrap().problems.is_empty());
}

pub async fn a_changeset_on_a_branch_is_one_commit_there_and_atomic(store: Store) {
    let h = harness(store);
    let (a, b, map) = (
        path("Source/a.cpp"),
        path("Source/b.cpp"),
        path("Content/a.umap"),
    );
    put_on(&h, "main", "alice", &a, "one", None).await;
    h.svc
        .create_branch(&who("alice"), "feature", None)
        .await
        .unwrap();
    let before = h.svc.head_of("feature").await.unwrap();
    h.svc.checkout(&map, &user("bob"), None).await.unwrap();
    let (c1, c2) = (blob(&h, "x").await, blob(&h, "y").await);

    let err = h
        .svc
        .checkin_changeset_on(
            "feature",
            &who("bob"),
            vec![entry(&b, &c1, None), entry(&a, &c2, None)],
            "bad".into(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::StaleBase { .. }), "{err}");
    assert_eq!(h.svc.head_of("feature").await.unwrap(), before);
    assert_eq!(h.svc.history(&b).await.unwrap().len(), 0);

    let revs = changeset_on(
        &h,
        "feature",
        &who("bob"),
        vec![
            entry(&b, &c1, None),
            entry(&map, &c2, None),
            entry(&a, &c2, Some(1)),
        ],
        "good".into(),
    )
    .await
    .unwrap();
    assert_eq!(revs.len(), 3);
    assert_eq!(
        h.svc.head_of("feature").await.unwrap(),
        Some(revs[0].commit)
    );
    let main_paths: Vec<_> = h
        .svc
        .snapshot_on("main")
        .await
        .unwrap()
        .entries
        .iter()
        .map(|e| e.path.to_string())
        .collect();
    assert_eq!(main_paths, vec!["Source/a.cpp"]);
    let on_feature = h.svc.commits_on("feature", None, None).await.unwrap();
    let changed = h.svc.commit_versions(&on_feature.commits[..1]).await;
    assert_eq!(changed.unwrap()[0].len(), 3);
}

pub async fn a_policy_file_on_another_branch_is_not_policy(store: Store) {
    let h = harness(store);
    let (a, policy) = (path("Source/a.cpp"), path(".pyn/pyn.toml"));
    put_on(&h, "main", "alice", &a, "one", None).await;
    put_on(
        &h,
        "main",
        "alice",
        &policy,
        "[meta]\ndefault = \"shared\"\n",
        None,
    )
    .await;
    h.svc
        .create_branch(&who("alice"), "feature", None)
        .await
        .unwrap();

    let wide = blob(&h, "[meta]\ndefault = \"exclusive\"\n").await;
    h.svc
        .checkout(&policy, &user("alice"), Some(RevisionId(1)))
        .await
        .unwrap();
    let on_feature = checkin_on(
        &h,
        "feature",
        &who("alice"),
        &policy,
        wide,
        FileMode::Regular,
        Some(RevisionId(1)),
        "policy".into(),
    )
    .await
    .unwrap();
    h.svc.load_policy().await.unwrap();
    assert_eq!(h.svc.mode_for(&a), crate::Mode::Shared);
    let snap = h.svc.snapshot(Some(&on_feature.commit)).await.unwrap();
    assert!(
        snap.entries
            .iter()
            .any(|e| e.path == a && e.mode == crate::Mode::Shared)
    );
    let on_main = h.svc.snapshot_on("main").await.unwrap();
    assert!(on_main.entries.iter().all(|e| {
        e.revision
            .as_ref()
            .is_none_or(|r| r.commit != on_feature.commit)
    }));

    let broken = blob(&h, "not = [valid").await;
    let err = checkin_on(
        &h,
        "feature",
        &who("alice"),
        &policy,
        broken,
        FileMode::Regular,
        Some(RevisionId(2)),
        "bad".into(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, PynError::InvalidRules(_)), "{err}");
    let weak = restricted("eve", &[Permission::Read, Permission::Checkin]);
    let err = checkin_on(
        &h,
        "feature",
        &weak,
        &policy,
        wide,
        FileMode::Regular,
        Some(RevisionId(2)),
        "x".into(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, PynError::Forbidden(Permission::EditPolicy)),
        "{err}"
    );
}

pub async fn a_conversion_on_the_default_branch_reaches_a_branch_when_it_picks_up_the_policy(
    store: Store,
) {
    let h = harness(store);
    let (a, policy) = (path("Source/a.cpp"), path(".pyn/pyn.toml"));
    put_on(&h, "main", "alice", &a, "base", None).await;
    h.svc
        .create_branch(&who("alice"), "feature", None)
        .await
        .unwrap();
    let diverged = put_on(&h, "feature", "bob", &a, "feature edit", Some(1)).await;

    let exclusive = blob(
        &h,
        "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Source/\"]\n",
    )
    .await;
    checkin(
        &h,
        &who("alice"),
        &policy,
        exclusive,
        None,
        "Source is exclusive".into(),
    )
    .await
    .unwrap();
    let line = h.svc.history(&a).await.unwrap();
    let conversion = line.last().unwrap();
    assert_eq!(conversion.mode, Some(crate::Mode::Exclusive));
    assert!(diverged.id < conversion.id);

    let pick = |s: &crate::Snapshot| {
        s.entries
            .iter()
            .find(|e| e.path == a)
            .map(|e| {
                (
                    e.revision.as_ref().map_or(RevisionId::NONE, |r| r.id),
                    e.mode,
                )
            })
            .unwrap()
    };
    let main = h.svc.snapshot_on("main").await.unwrap();
    let feature = h.svc.snapshot_on("feature").await.unwrap();
    assert_eq!(pick(&main), (conversion.id, crate::Mode::Exclusive));
    assert_eq!(
        pick(&feature),
        (diverged.id, crate::Mode::Shared),
        "the branch keeps its policy until it picks up the policy commit"
    );

    let later = put_on(&h, "feature", "bob", &a, "more", Some(diverged.id.0)).await;
    assert_eq!(later.mode, Some(crate::Mode::Shared));
    assert!(
        !later.numbered(),
        "a shared write after the conversion has no number"
    );

    let preview = h
        .svc
        .merge_preview(&crate::MergeRequest {
            source: "main".into(),
            target: Some("feature".into()),
            fast_forward: crate::FastForward::Allow,
            message: None,
            expect_target: None,
            resolutions: Vec::new(),
        })
        .await
        .unwrap();
    assert_eq!(preview.conflicts.len(), 1);
    assert_eq!(
        preview.conflicts[0].kind,
        crate::ConflictKind::ExclusiveConversion
    );
}

pub async fn a_policy_change_converts_its_paths_in_one_commit(store: Store) {
    let h = harness(store);
    let (a, b, policy) = (
        path("Source/a.cpp"),
        path("Source/b.cpp"),
        path(".pyn/pyn.toml"),
    );
    put_on(&h, "main", "alice", &a, "a", None).await;
    put_on(&h, "main", "alice", &b, "b", None).await;
    h.svc
        .create_branch(&who("alice"), "one", None)
        .await
        .unwrap();
    h.svc
        .create_branch(&who("alice"), "two", None)
        .await
        .unwrap();
    put_on(&h, "one", "bob", &b, "b on one", Some(1)).await;
    put_on(&h, "two", "bob", &b, "b on two", Some(1)).await;
    put_on(&h, "two", "bob", &a, "a on two", Some(1)).await;

    let text = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Source/\"]\n";
    let preview = h.svc.preview_policy(&who("alice"), text).await.unwrap();
    let stranded: Vec<(String, &str)> = preview
        .stranded
        .iter()
        .map(|v| (v.path.to_string(), v.branch.as_str()))
        .collect();
    assert_eq!(
        stranded,
        vec![
            ("Source/a.cpp".to_string(), "two"),
            ("Source/b.cpp".to_string(), "one"),
            ("Source/b.cpp".to_string(), "two"),
        ]
    );

    let exclusive = blob(&h, text).await;
    checkin(
        &h,
        &who("alice"),
        &policy,
        exclusive,
        None,
        "exclusive".into(),
    )
    .await
    .unwrap();
    let converted_a = h.svc.history(&a).await.unwrap().pop().unwrap();
    let converted_b = h.svc.history(&b).await.unwrap().pop().unwrap();
    assert_eq!(converted_a.mode, Some(crate::Mode::Exclusive));
    assert_eq!(converted_b.mode, Some(crate::Mode::Exclusive));
    assert_eq!(converted_a.commit, converted_b.commit);
    assert!(converted_a.changeset.is_some());
    assert_eq!(converted_a.changeset, converted_b.changeset);
    let report = h.svc.verify(None, true).await.unwrap();
    assert!(report.problems.is_empty(), "{:?}", report.problems);
}

pub async fn verify_checks_every_branch_and_a_commit_names_its_parent(store: Store) {
    let h = harness(store);
    let (a, b) = (path("Source/a.cpp"), path("Source/b.cpp"));
    put_on(&h, "main", "alice", &a, "one", None).await;
    h.svc
        .create_branch(&who("alice"), "feature", None)
        .await
        .unwrap();
    put_on(&h, "feature", "alice", &b, "two", None).await;
    put_on(&h, "main", "alice", &a, "three", Some(1)).await;
    let report = h.svc.verify(None, true).await.unwrap();
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert_eq!(report.commits, 3);
}

/// Generates one `#[tokio::test]` per contract case for the store built by `$factory`.
#[macro_export]
macro_rules! contract_tests {
    ($factory:expr $(, #[$attr:meta])*) => {
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; new_exclusive_files_need_no_lock_and_no_lock_slot);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; someone_elses_lock_stops_a_new_file_in_any_spelling);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_lock_taken_while_a_new_file_is_written_stops_it);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_added_while_another_adds_it_is_not_overwritten);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_case_only_rename_in_a_changeset_needs_one_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_case_only_rename_in_a_push_needs_one_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_existing_exclusive_file_is_not_changed_through_the_new_file_rule);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_added_earlier_in_the_push_stays_new);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_deleted_file_needs_the_lock_and_one_only_on_another_branch_is_new);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; the_same_file_added_on_two_branches_conflicts_when_merged);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_a_known_commit_brings_in_is_not_new_to_the_commits_after_it);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_a_stored_merge_brings_in_is_not_new_to_the_commits_after_it);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_side_line_sees_the_files_of_a_commit_with_two_children);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_pushed_merge_cannot_change_or_drop_a_file_it_brings_in);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_a_pushed_merge_adopts_is_not_new_to_the_commits_after_it);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_the_push_created_stops_being_its_own_once_a_merge_has_it);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_added_over_one_since_deleted_needs_the_lock_only_where_it_was_deleted);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; someone_elses_lock_stops_a_file_added_over_a_deleted_one);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; merging_a_deletion_does_not_replace_a_live_file_without_a_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_stored_addition_merged_over_a_deletion_needs_the_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_resolution_of_a_file_only_the_source_has_needs_the_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_added_again_needs_the_lock_to_replace_the_default_branches);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_added_again_unchanged_or_off_the_default_branch_needs_no_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_added_again_may_replace_another_branches_without_a_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_added_again_in_another_spelling_needs_the_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_brings_no_file_back_to_a_branch_that_deleted_it_without_the_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_and_a_fast_forward_forget_no_deletion);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_of_stored_merges_forgets_no_deletion);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_of_stored_merges_forgets_no_deletion_without_a_pointer);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_cannot_add_back_what_its_own_merge_brought_in_deleted);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_of_a_deleted_folder_needs_the_lock_to_be_added_back);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_added_back_while_shared_needs_the_lock_once_exclusive);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_added_back_under_a_lock_merges_where_it_was_renamed_and_deleted);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_shared_change_made_and_undone_is_not_stale);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_shared_path_is_stale_when_its_mode_or_presence_differs);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_revision_number_on_a_shared_path_is_compared_by_content);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_deletion_names_its_base_commit);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_numbered_deletion_is_compared_as_a_write_is);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; two_writes_from_one_commit_on_a_shared_path_take_one);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_exclusive_path_is_stale_even_after_a_change_is_undone);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_restore_names_a_version_by_commit);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_base_commit_must_name_a_commit);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_changeset_reads_each_base_commit_once);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_added_where_the_deletion_left_no_pointer_needs_the_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_added_before_a_locked_edit_needs_the_lock_to_replace_it);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_edited_file_merges_into_the_default_branch_without_a_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_claim_older_than_a_deletion_made_while_shared_is_stale);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_resolution_claims_the_target_sides_version);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; second_user_cannot_take_a_held_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_lock_covers_every_spelling_of_its_path);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_lock_covers_a_normalization_variant);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_lock_stops_writes_to_other_spellings);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_advisory_lock_stops_no_write_of_a_shared_spelling);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; names_that_differ_by_case_stay_separate_paths);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; collisions_are_listed_by_key_in_pages);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_new_path_differing_only_in_extension_case_is_refused);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_extension_case_rename_needs_the_same_bytes);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_cannot_bring_a_colliding_pair);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_cannot_respell_a_stored_file_it_leaves);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_cannot_bring_a_colliding_pair);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_takes_sizes_from_the_record);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; racing_spellings_land_once);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; racing_locks_on_two_spellings_have_one_winner);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; the_rule_matrix_drives_every_write_path);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; every_write_path_holds_the_review_rule);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_conversion_follows_its_admitted_policy_commit);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; every_write_path_holds_other_peoples_locks);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_conversion_is_not_stopped_by_a_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; every_write_path_refuses_a_path_no_client_can_write);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_pyn_reads_cannot_be_written_as_a_symbolic_link);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; old_local_state_is_kept_changed_never_and_removed_by_a_push);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; every_write_path_is_judged_under_the_policy_it_writes_with);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; every_write_path_is_judged_under_the_review_state_it_writes_with);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_policy_commit_refuses_writes_to_other_branches_in_flight);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_write_on_a_stale_process_is_judged_under_the_stored_policy);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_policy_loaded_by_another_request_first_still_releases_its_locks);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_policy_change_a_stopped_process_left_owed_is_applied_by_another);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_policy_change_cut_short_repeats_cleanly);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; two_copies_applying_a_policy_change_at_once_apply_it_once);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_policy_release_never_frees_a_newer_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_random_walk_over_changes_of_mode_keeps_every_version_and_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; the_fiftieth_change_of_mode_costs_what_the_first_did);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; policies_pushed_together_take_effect_at_one_moment);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_side_merged_between_two_policies_counts_as_in_three_pushes);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_older_write_of_the_same_content_on_a_side_keeps_the_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_equal_write_already_merged_keeps_the_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_side_write_pushed_with_its_merge_takes_no_number);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_side_write_pushed_with_its_merge_is_reported_and_its_removal_judged);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_into_a_missing_folder_is_not_the_files_history);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_lock_taken_under_a_policy_never_applied_goes_with_the_next);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_policy_after_a_removed_one_starts_from_the_rules_without_a_file);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_import_stopped_after_its_push_owes_no_policy);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_change_left_by_a_stopped_server_is_logged_under_its_author);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_of_many_policies_applies_one_change);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_and_a_conversion_cost_the_same_calls_for_any_number_of_files);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_stale_branchs_later_version_never_replaces_an_exclusive_file_by_itself);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_pushed_merge_takes_the_side_that_changed_an_exclusive_file);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_conversion_cut_short_and_overtaken_by_another_change_settles_in_the_last_mode);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; renames_into_and_out_of_exclusive_paths_respect_locks);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_policy_change_in_the_same_push_applies_to_the_rest_of_it);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; concurrent_pushes_land_one_at_a_time);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_pull_request_merges_the_head_it_was_approved_at);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_rename_moves_repositories_and_locks_and_leaves_redirects);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_rename_carries_authors_and_reviewers_to_the_new_name);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_live_repository_ends_the_redirect_for_its_own_name_only);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_repository_cap_refuses_only_writes_that_add_stored_bytes);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; the_lower_of_the_owner_and_repository_caps_refuses);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_changeset_past_the_repository_cap_applies_nothing);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; racing_checkins_cannot_exceed_the_repository_cap);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_past_the_repository_cap_applies_nothing);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; the_repository_cap_is_stored_and_cleared_with_the_record);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_restriction_is_stored_kept_by_other_updates_and_lifted);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; usage_is_broken_down_by_folder_and_path_counting_content_once);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_frozen_owner_cannot_take_or_renew_a_lock_but_can_release_one);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_frozen_owner_refuses_every_write_and_leaves_nothing_behind);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_frozen_owner_stays_readable_and_unfreezing_restores_writes);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_freeze_that_lands_during_an_upload_refuses_it_and_records_no_object);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; revisions_keep_the_mode_they_were_made_under);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; racing_checkouts_have_exactly_one_winner);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; holder_can_renew_and_the_lease_moves_forward);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; renewing_extends_held_leases_and_takes_no_slot);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; renewing_a_lock_the_caller_does_not_hold_changes_nothing);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; the_policy_cap_stops_renewal_at_the_longest_hold);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_cap_shorter_than_the_lease_shortens_the_first_lease);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_expiring_lease_is_claimed_once_per_lease);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_new_lock_on_a_warned_path_can_be_warned_again);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; expiring_locks_of_a_person_are_counted_as_the_warning_finds_them);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; expired_lease_frees_the_file);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; expired_holder_cannot_check_in);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; exclusive_checkin_requires_the_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; checkin_creates_a_revision_and_releases_the_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; checkout_from_a_stale_copy_is_refused);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_lock_from_an_older_commit_passes_only_if_the_path_is_unchanged_since);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_restore_of_an_older_version_is_a_new_head_to_lock_from);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_that_keeps_a_branchs_older_version_moves_the_base_to_the_merge);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_lock_from_another_branchs_commit_compares_its_revision);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_lock_lists_other_branches_with_a_change_it_does_not_contain);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_deleted_or_not_yet_added_path_is_a_base_like_any_other);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_base_commit_is_checked_after_the_path_branch_and_repository);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_pushed_merge_between_the_base_check_and_the_grant_refuses_the_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_lock_grant_compares_its_base_with_the_branch_in_the_same_step);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; shared_paths_cannot_be_checked_out_and_reject_stale_checkins);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; release_is_holder_only);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; checkin_of_unknown_content_is_refused);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; files_lists_heads_and_locks);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; branch_pages_put_the_default_first_and_follow_names_bytewise);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_empty_repository_pages_its_default_branch);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; lock_pages_follow_paths_bytewise_and_keep_only_what_the_view_asks_for);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_lock_list_narrows_to_one_path_lists_stale_leases_and_counts_live_ones);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; fork_pages_follow_owner_then_name_bytewise);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; tree_lists_a_directory_with_last_change_mode_and_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; tree_rejects_missing_directories_and_files);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; summary_counts_files_locks_and_file_activity);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; languages_count_bytes_at_the_default_head_and_follow_new_commits);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; content_sizes_report_the_recorded_length_of_known_contents);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; old_revisions_can_be_read_back);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; repo_history_is_newest_first_across_paths);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; repo_history_never_lists_a_parent_above_its_child);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; repo_history_filters_by_glob);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; repo_history_pages_without_gaps_or_repeats);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; repo_history_filters_by_author_and_time);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; repo_history_is_per_repository);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; restore_appends_a_checkpoint_with_the_old_content);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; restore_needs_the_lock_and_the_right_confirmation);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; restore_is_for_exclusive_paths_and_real_older_revisions);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; lock_path_locks_exclusive_at_head_and_leaves_shared_paths_advisory);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_folder_cannot_be_locked_but_a_missing_path_and_an_old_folder_lock_can);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; force_unlock_removes_a_live_lock_and_says_why);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; checkout_past_the_lock_limit_is_refused_until_a_slot_frees);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; the_lock_limit_counts_one_repository_at_a_time);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; racing_checkouts_cannot_exceed_the_lock_limit);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; operations_are_recorded_in_the_audit_log);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; revisions_form_a_hash_chain_per_path);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_restore_is_chained_and_its_source_is_covered);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_changeset_chains_each_of_its_paths);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; repositories_are_registered_found_and_listed_in_order);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_repository_keeps_its_initial_policy_or_none);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_repository_and_its_fork_keep_the_import_policy);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_repository_and_its_fork_keep_the_object_format);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_owners_repositories_are_listed_whatever_their_visibility);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; public_repositories_are_listed_in_pages_after_an_address);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; repositories_are_read_by_id_in_one_call);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; every_repository_is_listed_in_pages_with_a_name_filter);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_repository_name_is_unique_per_owner);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; repository_names_are_case_insensitive);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; updating_a_repository_keeps_its_id);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_repository_stores_its_lock_limit_and_can_clear_it);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_repository_stores_its_about_block_and_can_clear_it);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_repository_icon_is_stored_kept_by_other_edits_and_cleared);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_fork_copies_history_but_not_locks_and_checks_its_limits);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_fork_starts_with_its_sources_policy_applied);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_fork_of_an_earlier_head_marks_the_policy_it_copied);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_default_branch_fork_copies_only_what_the_default_branch_reaches);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_default_branch_fork_counts_the_versions_without_a_revision);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; repositories_do_not_share_locks_or_revisions);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_users_live_locks_are_listed_across_repositories);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_namespaces_live_locks_are_listed_across_its_repositories);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; deleting_a_repository_removes_only_its_own_data);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; repository_creation_stops_at_the_owners_cap);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; racing_repository_creations_cannot_exceed_the_cap);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; usage_counts_distinct_content_once_per_repository);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; every_write_is_one_commit_and_a_changeset_is_one);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_rejected_write_makes_no_commit);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_commit_is_a_real_git_commit_over_a_git_tree);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_cannot_become_a_folder_or_back);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_snapshots_modes_come_from_the_policy_file_at_that_commit);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_commit_keeps_its_exact_bytes_and_altered_bytes_fail_verify);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_commit_is_found_by_a_unique_prefix);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_snapshot_is_every_path_as_of_a_commit);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_changeset_lands_every_path_as_one_commit);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_changeset_with_a_stale_path_applies_nothing);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_changeset_without_a_lock_applies_nothing_and_keeps_other_locks);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_changeset_rejects_empty_duplicate_policy_and_unknown_content);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_changeset_past_the_storage_cap_applies_nothing);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; checkin_past_the_storage_cap_is_refused_unless_it_adds_nothing);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; racing_checkins_cannot_exceed_the_storage_cap);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_resource_owner_cap_counts_every_members_bytes);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; racing_checkins_of_two_owners_cannot_exceed_the_resource_owner_cap);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_branch_starts_at_a_commit_and_moves_only_by_committing);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; branch_names_are_validated_unique_and_never_a_folder_of_another);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; deleting_a_branch_needs_it_merged_unless_forced_and_never_the_default);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_branch_can_be_renamed_except_the_default);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; exclusive_revisions_form_a_tree_judged_against_each_branchs_pointer);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_single_branch_exclusive_path_is_a_line);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_shared_path_can_diverge_on_two_branches);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_changeset_on_a_branch_is_one_commit_there_and_atomic);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_policy_file_on_another_branch_is_not_policy);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_conversion_on_the_default_branch_reaches_a_branch_when_it_picks_up_the_policy);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; verify_checks_every_branch_and_a_commit_names_its_parent);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; merge_bases_are_the_lowest_common_ancestors);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_diverged_branch_is_ahead_and_behind_its_merge_base);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; branch_status_reports_author_distance_and_age);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_fast_forwardable_equal_or_merged_branch_has_a_zero_side);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_comparison_names_an_unknown_branch_with_the_usual_error);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_comparison_lists_a_bounded_number_of_paths);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_comparison_caps_its_commit_counts);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_text_diff_has_hunks_counts_and_hidden_line_numbers);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_diff_tells_added_deleted_renamed_and_binary_paths_apart);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_diff_shows_the_mode_and_lock_of_each_path);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_direct_diff_measures_from_the_base_and_a_merge_base_diff_from_the_fork);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_commit_diff_measures_from_the_first_parent_and_a_root_from_nothing);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_too_large_to_diff_is_listed_without_hunks);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; file_lines_are_a_range_of_a_path_at_a_revision);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_pull_request_is_opened_listed_and_found_by_number);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; issues_and_pull_requests_number_apart);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_outsider_sees_nothing_that_is_internal);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; what_happens_to_an_internal_issue_stays_internal_once_published);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_outsider_writes_nothing_internal_and_reads_back_only_their_own_view);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; issue_changes_are_recorded_in_the_timeline);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; issues_are_filtered_and_labels_are_unique);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_issue_search_reads_titles_bodies_and_comments_best_first);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_issue_search_finds_nothing_the_viewer_cannot_read);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; issue_openers_and_the_caps_hold);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; milestones_number_apart_and_keep_titles_unique);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; milestone_counts_and_filters_hide_internal_issues);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_issue_is_in_one_milestone_and_deleting_it_keeps_the_issue);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; pull_activity_lists_changes_newest_first_without_comments);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; pull_requests_are_counted_by_filter_across_pages);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; opening_a_pull_request_is_checked);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; anyone_who_can_read_comments_and_the_events_are_ordered);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_pull_request_is_edited_closed_and_reopened);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_pull_request_merges_by_fast_forward_or_merge_commit);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_pull_request_of_only_empty_commits_merges);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_draft_cannot_merge_until_it_is_ready);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_head_already_in_the_base_merges_without_a_commit);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_conflicted_pull_request_reports_the_paths_and_refuses_to_merge);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; locks_others_hold_on_changed_paths_block_a_merge_unless_overridden);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_force_unlock_holder_unlocks_before_merging);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; renaming_a_branch_keeps_its_pull_requests);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; deleting_a_repository_removes_its_pull_requests);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_review_needs_the_right_permission_and_supersedes_the_reviewers_last);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; the_review_rule_gates_the_merge);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; line_comments_thread_resolve_and_go_outdated);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; review_requests_are_listed_and_cleared_by_a_review);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; reviewers_are_looked_up_by_the_author_or_a_writer_while_the_pull_is_open);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; deleting_a_repository_removes_its_reviews);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_branch_reports_the_committed_time_of_its_head);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; the_summary_of_a_branch_counts_that_branchs_files);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; commit_filters_match_author_time_message_and_path);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; commit_pages_follow_corrected_time_and_never_repeat);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_path_log_follows_git_through_merges_and_deletions);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_path_log_follows_a_merge_whose_folder_equals_the_second_parents);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_path_log_lists_a_commit_reached_only_by_an_older_dated_side_chain);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_path_log_keeps_the_conversion_to_exclusive);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_path_log_with_an_exclude_range_follows_git);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_path_log_with_an_exclude_range_follows_git_when_commits_are_dated_out_of_order);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_tag_points_at_a_commit_and_creating_never_moves_it);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; listing_tags_reads_their_commit_times_in_one_batch);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_tag_moves_only_when_asked_and_both_commits_are_audited);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; tag_names_follow_ref_rules_and_a_tag_must_start_at_a_commit);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_deleted_tag_frees_its_name_and_leaves_the_commit);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; tags_and_branches_keep_separate_names_and_a_tag_can_start_a_branch);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; deleting_a_repository_removes_its_tags);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_ref_resolves_to_a_branch_then_a_tag_then_a_commit);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_read_at_a_tag_sees_its_commit_and_no_locks);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_archive_holds_the_files_at_its_ref_within_its_limits);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; filtered_commit_pages_are_full_while_more_matches_exist);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_revision_range_lists_what_one_commit_has_and_the_other_lacks);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_revision_after_a_merge_is_based_on_the_pointer_the_merge_left);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_fast_forwards_or_is_up_to_date_without_a_new_commit);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_can_insist_on_a_commit_or_refuse_to_make_one);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_of_diverged_branches_makes_a_commit_with_two_parents);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; text_changed_in_different_places_merges_into_a_new_revision);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; overlapping_text_changes_conflict_and_a_resolution_completes_the_merge);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_rejects_a_resolution_for_a_path_it_does_not_touch);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_binary_file_changed_on_both_sides_is_a_whole_file_conflict);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; file_modes_merge_apart_from_content);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_exclusive_path_takes_the_later_revision_without_a_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; diverged_exclusive_pointers_conflict_and_a_person_picks_a_side_under_the_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_branch_that_kept_its_pointer_takes_the_descendant_later);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_shared_version_that_met_a_conversion_is_a_conflict_the_person_decides);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; choosing_the_diverged_version_of_a_converted_path_takes_the_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; updating_a_branch_from_a_conversion_conflicts_the_same_way);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_exclusive_path_converted_to_shared_merges_by_content);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_criss_cross_merge_uses_a_virtual_base);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_computed_on_an_old_head_is_refused);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_needs_the_checkin_permission_and_an_existing_source);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_policy_file_arriving_by_merge_is_policy_on_the_default_branch);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_branch_keeps_the_policy_it_has_until_it_picks_up_a_later_one);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_policy_file_on_a_branch_only_counts_once_it_reaches_the_default_branch);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; shared_to_exclusive_strands_diverged_branches_without_refusing);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_after_a_conversion_shows_what_happened_and_when);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_version_made_on_a_stale_branch_after_the_conversion_is_still_diverged);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_policy_change_converts_its_paths_in_one_commit);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; exclusive_to_shared_releases_locks_and_never_strands);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_policy_arriving_by_merge_reports_the_versions_it_strands);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; merges_racing_into_one_branch_each_land_or_are_told_to_retry);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_on_one_side_and_a_folder_on_the_other_cannot_merge);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_removal_on_the_source_merges_into_an_unchanged_target);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_removal_on_the_target_stays_when_the_source_never_changed_it);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_exclusive_removal_on_the_source_merges);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_exclusive_removal_on_the_target_is_not_undone_by_a_merge);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_fast_forward_lists_the_paths_it_removes);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_removal_against_an_edit_is_still_a_conflict);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_edit_kept_over_a_removal_on_the_source_merges);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_edit_kept_over_a_removal_on_the_target_merges);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_long_message_on_a_commit_of_many_files_is_held_once);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_listing_shows_a_commits_subject_within_its_bound);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_listing_marks_a_paragraph_past_its_read_bound_truncated);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_lands_its_commits_under_their_own_ids);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_pushed_merge_brings_its_side_commits);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_first_push_with_merges_and_exclusive_edits_needs_no_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_first_push_takes_commits_that_change_no_file);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_of_only_empty_commits_is_audited);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; commits_list_in_git_order_whatever_order_they_arrived);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; the_push_after_an_import_is_judged_as_any_push);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_policy_changed_on_a_side_branch_is_in_effect_after_the_import);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_policy_that_does_not_validate_at_the_tip_refuses_the_import);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; unrelated_histories_come_in_one_import);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_import_may_hold_a_root_over_the_commit_cap);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_import_may_hold_more_merges_than_a_push);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_refused_import_leaves_the_repository_empty);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; the_importers_own_lock_is_used_up_by_the_import);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_commit_made_meanwhile_turns_the_import_off);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; two_first_pushes_at_once_leave_one_import);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_policy_deleted_in_the_import_is_no_policy);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; side_roots_take_nothing_from_the_line);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_restore_header_may_name_a_revision_of_the_import);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_of_a_commit_on_the_line_is_accepted);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_removed_policy_decides_no_merge);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_removed_policy_frees_no_path_a_push_merges_it_into);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; the_import_policy_holds_on_every_branch_once_the_policy_is_removed);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_into_the_default_branch_revives_no_removed_policy);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; random_histories_import_cleanly);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_import_is_bound_in_its_paths_and_not_its_messages);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_import_costs_what_its_commits_change);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_import_records_what_pushing_each_commit_records);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_import_accepts_a_restore_numbered_elsewhere);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_judges_its_commits_as_pushing_them_apart_does_seeds_1_to_8);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_judges_its_commits_as_pushing_them_apart_does_seeds_9_to_13);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_judges_its_commits_as_pushing_them_apart_does_seeds_14_to_21);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_judges_its_commits_as_pushing_them_apart_does_seeds_22_on);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_across_a_policy_change_is_judged_alike_in_one_push);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_side_that_merges_a_pushed_policy_is_judged_under_it);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_side_is_judged_under_its_parents_policy_not_a_later_one);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; equal_content_never_seen_does_not_waive_the_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; equal_content_never_seen_is_refused_in_one_push_or_several);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; equal_content_does_not_stand_for_an_unnumbered_file);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_identical_checkin_to_a_shared_path_keeps_its_number);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_clean_merge_in_an_import_records_no_revision);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_import_over_a_limit_is_refused_and_the_message_names_it);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_with_folders_without_end_is_refused);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_folder_path_longer_than_a_path_may_be_is_refused);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_repeated_folder_is_read_once);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_side_revision_the_merge_drops_is_not_reported);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_side_line_that_merged_the_branch_is_taken);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_side_commit_cannot_replace_a_file_through_a_deletion);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; side_commits_a_push_may_not_carry_are_refused);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_pushed_restore_is_recorded_and_checked);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_must_fast_forward_the_branch);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_commit_already_on_another_branch_is_moved_onto_not_duplicated);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; moving_a_branch_onto_a_known_commit_needs_the_locks_a_new_one_would);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_exclusive_path_needs_the_pushers_live_lock_at_push_time);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_lock_is_consumed_after_the_paths_last_revision_in_the_push);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_keeps_the_locks_of_paths_it_does_not_change);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_pushed_exclusive_revision_is_based_on_the_branchs_pointer);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_rejected_push_leaves_nothing_behind);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_refuses_what_it_cannot_record);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_records_commits_that_change_no_file);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_submodule_is_kept_and_is_no_file);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_import_keeps_the_submodules_of_its_history);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_takes_the_side_that_moved_a_submodule);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_submodule_both_sides_moved_is_not_merged);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_lock_stops_a_push_that_writes_a_submodule);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_lock_stops_a_merge_that_writes_a_submodule);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_pull_lists_the_lock_on_a_submodule_it_changes);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_lock_stops_a_fast_forward_that_writes_a_submodule);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_submodule_pushed_during_a_write_is_not_written_over);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_submodule_no_client_can_write_is_refused);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_that_puts_a_file_over_a_submodule_says_so_in_preview);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_turns_a_submodule_into_files_and_back);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_pushed_commit_keeps_its_author_time_and_non_utf8_bytes);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_is_checked_against_its_hashes_trees_and_objects);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_unlisted_path_is_exclusive_in_a_push);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_deletion_is_a_revision_that_leaves_the_branch_without_the_path);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; deleting_an_exclusive_path_needs_the_callers_live_lock_and_consumes_it);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_deleted_exclusive_path_comes_back_by_restoring_an_earlier_revision);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_deleted_shared_path_can_be_added_again);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_pushed_merge_adopts_the_other_sides_pointers_without_a_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; recorded_merges_of_an_exclusive_file_end_as_git_ends_them);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; the_four_histories_of_equal_content_merge_as_git_does_by_every_route);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_that_changes_nothing_keeps_the_revision_and_anothers_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_older_base_of_the_same_version_writes_after_a_fast_forward);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; line_revisions_are_recorded_alike_by_every_route);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_fork_keeps_line_revisions);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_resolution_replacing_an_exclusive_file_needs_the_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_base_the_branch_has_undone_since_stays_stale);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_added_back_and_merged_as_equal_needs_no_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_pushed_merge_of_text_changed_in_different_places_is_a_new_revision);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_pushed_merge_with_diverged_exclusive_pointers_needs_a_resolution_under_the_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_diverged_exclusive_path_is_a_conflict_unless_the_pusher_holds_its_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_branch_from_a_dropped_exclusive_edit_merges_later_without_a_conflict_or_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; the_other_branch_adopts_a_resolution_by_a_pushed_merge_without_a_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_with_a_merge_must_still_contain_the_branch_head);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_pushed_merge_names_commits_the_server_has);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_holds_at_most_a_bounded_number_of_merge_commits);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_pushed_merge_can_delete_a_path_and_is_one_commit_with_two_parents);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_policy_file_a_pushed_merge_adopts_applies_on_the_default_branch);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_cannot_delete_the_policy_file_from_the_default_branch);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_path_that_is_not_there_cannot_be_deleted);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_deletion_is_judged_against_the_branchs_revision);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_changeset_mixes_writes_and_deletions_atomically);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_deletion_on_a_branch_leaves_the_other_branches_alone);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_changeset_refuses_a_path_written_and_deleted_or_a_policy_deletion);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_needs_the_checkin_permission);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_to_an_unknown_branch_creates_it_atomically);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_new_branch_must_start_from_a_commit_the_repository_has);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_refused_push_to_an_unknown_branch_leaves_no_branch);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_new_branch_name_cannot_clash_with_an_existing_branch);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_past_the_storage_cap_applies_nothing);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; racing_pushes_to_one_branch_have_exactly_one_winner);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_blob_is_read_by_id_only_when_a_revision_of_the_repository_names_it);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_object_is_usable_only_by_the_repository_that_uploaded_it);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; uploads_are_reported_missing_per_repository_and_dedup_in_the_store);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_needs_its_blobs_uploaded_to_the_repository);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_resolution_needs_content_the_repository_knows);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; assembling_needs_chunks_the_repository_uploaded);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; unreferenced_uploads_are_capped_per_repository);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_lfs_object_is_recorded_once_and_read_back_by_its_oid);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_upload_in_flight_during_deletion_records_nothing);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_deleted_repository_takes_no_new_records);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_in_pieces_counts_its_pieces_once_and_a_version_adds_the_changed_ones);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; the_same_content_under_two_paths_counts_once);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; content_the_server_made_gets_a_record_and_a_clients_unknown_id_is_refused);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; lfs_pieces_count_once_for_the_repository_and_leftovers_apart);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_full_fork_copies_the_record_as_it_is);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_cap_counts_the_new_pieces_and_never_leftovers);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; folders_add_up_to_the_named_bytes_here_and_in_a_fork);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_default_branch_forks_breakdown_holds_only_what_it_kept);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_unnamed_upload_and_a_piece_cannot_be_read_by_id);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_lfs_upload_that_cannot_fit_is_refused_before_its_body_is_read);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_list_learned_after_the_naming_keeps_the_bytes_named);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_whose_only_piece_is_itself_counts_its_size);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_deleted_repository_takes_no_lock_or_policy_record);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; writes_racing_a_delete_leave_nothing_behind);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; lfs_objects_belong_to_the_repository_that_uploaded_them);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_lfs_upload_that_does_not_hash_to_its_oid_is_refused_and_kept_nowhere);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_lfs_upload_of_another_length_than_declared_is_refused);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_lfs_oid_must_be_lowercase_sha256_hex);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_frozen_owner_cannot_upload_an_lfs_object);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; lfs_objects_count_against_the_storage_caps);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; lfs_bytes_are_reported_and_count_against_the_owner_cap_across_repositories);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_resumable_upload_survives_a_new_service_over_the_same_store);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; the_sweep_drops_lapsed_uploads_and_removes_their_parts);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; finishing_a_resumable_upload_leaves_no_part_behind);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_finished_upload_whose_folder_stays_is_removed_by_a_later_sweep);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_folder_that_could_not_be_removed_is_tried_again_and_does_not_block_others);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_finished_upload_is_counted_once_while_its_folder_waits);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; creating_an_upload_does_not_remove_other_lapsed_folders);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_append_that_outlived_its_lease_leaves_the_folder_of_a_finished_upload);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; the_same_file_uploaded_to_two_repositories_at_once_does_not_disturb_either);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; uploads_of_the_same_bytes_do_not_disturb_each_other);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_cancel_cannot_remove_the_parts_of_an_append_in_flight);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_upload_open_before_folders_keeps_its_parts_where_they_were);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_legacy_upload_that_is_cancelled_keeps_its_bytes_counted);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; failed_uploads_fill_their_own_ceiling_and_never_a_storage_cap);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; cancelled_and_lapsed_resumable_uploads_leave_no_part_and_count_nothing);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_append_holds_the_upload_until_it_ends_or_its_lease_lapses);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; open_resumable_uploads_are_limited_per_user_and_count_against_the_caps);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; racing_lfs_uploads_and_checkins_cannot_exceed_the_owner_cap);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; racing_lfs_uploads_cannot_exceed_the_repository_cap);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; lfs_objects_stay_out_of_the_unreferenced_upload_ceiling);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_text_merge_over_the_cost_bound_is_left_to_a_person);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; upload_reservations_hold_the_budget_until_released_or_expired);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; parallel_uploads_never_pass_the_unreferenced_budget);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_rejected_upload_leaves_its_bytes_unrecorded);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_failed_upload_leaves_what_it_wrote_unrecorded_and_touches_no_copy);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_object_is_recorded_only_for_the_repository_and_area_that_recorded_it);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; every_referenced_object_is_listed_once);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_policy_file_over_the_size_bound_is_refused);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; audit_details_carry_a_bounded_message);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_full_fetch_lists_every_commit_oldest_first_with_the_trees_each_adds);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; haves_leave_out_what_the_client_has_and_unknown_haves_are_ignored);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_fetch_pages_by_cursor_over_the_heads_it_started_with);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_merge_commit_arrives_after_both_parents_with_the_pointers_it_adopted);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_fetch_names_branches_or_takes_all_and_refuses_an_unknown_one);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_fetch_refuses_a_bad_cursor_and_too_many_haves);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; the_work_of_a_fetch_page_does_not_grow_with_the_history);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_walk_past_the_examination_cap_is_refused);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_fetch_over_a_wide_folder_sends_only_the_changed_subtrees);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_pushed_tree_over_the_entry_cap_is_refused);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; merged_history_pages_and_agrees_with_the_records);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_path_that_changes_mode_lists_every_version);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_commit_of_more_files_than_a_page_is_listed_across_pages);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; authors_are_those_of_the_branch_and_its_past);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_authors_record_goes_with_its_branch);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_deleted_repository_takes_no_authors_record);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; revisions_on_another_branch_do_not_hide_older_ones);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_scan_that_spends_its_budget_resumes_from_a_cursor);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_missing_or_applied_policy_file_is_not_searched_for);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; the_versions_of_a_page_of_commits_are_read_in_batches);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; listings_page_in_the_store_and_agree_with_the_whole_listing);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_path_history_pages_by_revision_number_and_ends_exactly);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; verification_in_steps_covers_the_same_ground_at_every_budget);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; head_revisions_page_by_path);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; commit_counts_follow_adds_deletes_modes_branches_and_merges);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; the_summary_counts_exclusive_paths_against_the_live_policy);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; the_summary_counts_exclusive_paths_in_the_snapshot_it_reads);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_listing_reads_heads_a_page_at_a_time_and_stops_at_its_bound);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_deletes_shared_paths_and_whole_folders);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_file_turned_into_a_folder_or_back_deletes_and_adds);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_changeset_turns_a_folder_into_a_file_and_back);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; deleting_an_exclusive_path_in_a_push_needs_the_pushers_live_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; changing_the_mode_of_an_exclusive_path_in_a_push_needs_the_pushers_live_lock);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_policy_commit_on_the_default_branch_is_validated_and_applied);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_policy_commit_changes_the_rules_for_the_commits_after_it);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; an_invalid_policy_refuses_the_whole_push);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; changing_the_policy_in_a_push_needs_the_policy_permission);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; the_policy_file_cannot_be_deleted_by_a_push_to_the_default_branch);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_reports_the_versions_its_policy_strands);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_reports_the_locks_its_policy_releases);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_policy_file_pushed_to_another_branch_is_just_a_file);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_that_leaves_the_policy_file_shared_is_refused);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_commit_changing_more_files_than_the_cap_is_refused_and_leaves_nothing);
        $crate::contract_tests!(@one $factory; [$(#[$attr])*]; a_push_across_the_cap_is_refused_whole);
    };
    (@one $factory:expr; [$(#[$attr:meta])*]; $name:ident) => {
        #[tokio::test(flavor = "multi_thread")]
        $(#[$attr])*
        async fn $name() {
            let store: $crate::contract::Store = ($factory).await;
            $crate::contract::$name(store).await;
        }
    };
}

fn at(minutes: i64) -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 8, 9, 0, 0).unwrap() + Duration::minutes(minutes)
}

fn token(id: &str, owner: &str, created: i64) -> TokenRecord {
    TokenRecord {
        description: Some("a token".into()),
        expires_at: Some(at(created + 60)),
        ..crate::fixtures::token_record(
            id,
            owner,
            &[Permission::Read, Permission::Checkin],
            vec![RepoId::new("game")],
            at(created),
        )
    }
}

pub async fn tokens_round_trip_and_list_newest_first(store: Access) {
    store.ensure_user(&user("alice"), at(0)).await.unwrap();
    store.ensure_user(&user("bob"), at(0)).await.unwrap();
    for (id, owner, created) in [
        ("aaaaaaaaaaaa", "alice", 1),
        ("bbbbbbbbbbbb", "alice", 5),
        ("cccccccccccc", "bob", 3),
    ] {
        store.create_token(token(id, owner, created)).await.unwrap();
    }
    let got = store
        .get_token(&TokenId("aaaaaaaaaaaa".into()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got, token("aaaaaaaaaaaa", "alice", 1));
    assert!(
        store
            .get_token(&TokenId("ffffffffffff".into()))
            .await
            .unwrap()
            .is_none()
    );
    let ids: Vec<_> = store
        .list_tokens(&user("alice"))
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.id.0)
        .collect();
    assert_eq!(ids, ["bbbbbbbbbbbb", "aaaaaaaaaaaa"]);
}

pub async fn revoking_is_recorded_and_harmless_twice(store: Access) {
    store.ensure_user(&user("alice"), at(0)).await.unwrap();
    let id = TokenId("aaaaaaaaaaaa".into());
    store
        .create_token(token("aaaaaaaaaaaa", "alice", 1))
        .await
        .unwrap();
    assert!(store.revoke_token(&id, at(10)).await.unwrap());
    assert!(store.revoke_token(&id, at(20)).await.unwrap());
    assert_eq!(
        store.get_token(&id).await.unwrap().unwrap().revoked_at,
        Some(at(10))
    );
    assert!(
        !store
            .revoke_token(&TokenId("ffffffffffff".into()), at(10))
            .await
            .unwrap()
    );
}

pub async fn touching_a_token_records_last_use(store: Access) {
    store.ensure_user(&user("alice"), at(0)).await.unwrap();
    let id = TokenId("aaaaaaaaaaaa".into());
    store
        .create_token(token("aaaaaaaaaaaa", "alice", 1))
        .await
        .unwrap();
    let last_used = async || store.get_token(&id).await.unwrap().unwrap().last_used_at;
    store.touch_token(&id, at(30)).await.unwrap();
    assert_eq!(last_used().await, Some(at(30)));
    let soon = at(30) + Duration::seconds(59);
    store.touch_token(&id, soon).await.unwrap();
    assert_eq!(last_used().await, Some(at(30)), "within the resolution");
    store.touch_token(&id, at(31)).await.unwrap();
    assert_eq!(last_used().await, Some(at(31)));
}

fn service_credential(id: &str, name: &str, created: i64) -> ServiceCredentialRecord {
    ServiceCredentialRecord {
        id: TokenId(id.to_string()),
        name: name.to_string(),
        secret_hash: "00".repeat(32),
        scopes: [
            ServiceScope::ManageAccounts,
            ServiceScope::ManageOrganizations,
        ]
        .into(),
        created_by: user("root"),
        created_at: at(created),
        revoked_at: None,
        last_used_at: None,
        last_used_from: None,
        expires_at: None,
        allowed_sources: Vec::new(),
        rate_limit_per_minute: None,
    }
}

pub async fn service_credentials_round_trip_list_oldest_first_and_keep_names_unique(store: Access) {
    for (id, name, created) in [
        ("bbbbbbbbbbbb", "billing", 5),
        ("aaaaaaaaaaaa", "provisioner", 1),
    ] {
        assert!(
            store
                .create_service_credential(service_credential(id, name, created))
                .await
                .unwrap()
        );
    }
    assert!(
        !store
            .create_service_credential(service_credential("cccccccccccc", "billing", 9))
            .await
            .unwrap(),
        "a taken name is refused"
    );
    let got = store
        .get_service_credential(&TokenId("aaaaaaaaaaaa".into()))
        .await
        .unwrap();
    assert_eq!(
        got,
        Some(service_credential("aaaaaaaaaaaa", "provisioner", 1))
    );
    assert!(
        store
            .get_service_credential(&TokenId("ffffffffffff".into()))
            .await
            .unwrap()
            .is_none()
    );
    let names: Vec<_> = store
        .list_service_credentials()
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.name)
        .collect();
    assert_eq!(names, ["provisioner", "billing"]);
}

pub async fn revoking_and_touching_a_service_credential_are_recorded(store: Access) {
    let id = TokenId("aaaaaaaaaaaa".into());
    store
        .create_service_credential(service_credential("aaaaaaaaaaaa", "provisioner", 1))
        .await
        .unwrap();
    store
        .touch_service_credential(&id, at(30), Some("192.0.2.9"))
        .await
        .unwrap();
    assert!(
        store
            .revoke_service_credential("provisioner", at(40))
            .await
            .unwrap()
    );
    assert!(
        store
            .revoke_service_credential("provisioner", at(50))
            .await
            .unwrap()
    );
    let got = store.get_service_credential(&id).await.unwrap().unwrap();
    assert_eq!(
        (got.last_used_at, got.revoked_at),
        (Some(at(30)), Some(at(40)))
    );
    assert_eq!(got.last_used_from.as_deref(), Some("192.0.2.9"));
    assert!(
        !store
            .revoke_service_credential("nobody", at(40))
            .await
            .unwrap()
    );
    assert!(
        !store
            .create_service_credential(service_credential("bbbbbbbbbbbb", "provisioner", 60))
            .await
            .unwrap(),
        "a revoked credential keeps its name"
    );
}

pub async fn service_credential_restrictions_and_the_last_source_round_trip(store: Access) {
    let mut c = service_credential("aaaaaaaaaaaa", "provisioner", 1);
    c.expires_at = Some(at(500));
    c.allowed_sources = vec!["10.0.0.0/8".into(), "2001:db8::/32".into()];
    c.rate_limit_per_minute = Some(7);
    assert!(store.create_service_credential(c.clone()).await.unwrap());
    let id = TokenId("aaaaaaaaaaaa".into());
    assert_eq!(store.get_service_credential(&id).await.unwrap(), Some(c));

    store
        .touch_service_credential(&id, at(30), Some("10.1.2.3"))
        .await
        .unwrap();
    let used = async || {
        let got = store.get_service_credential(&id).await.unwrap().unwrap();
        (got.last_used_at, got.last_used_from)
    };
    let soon = |seconds: i64| at(30) + Duration::seconds(seconds);
    store
        .touch_service_credential(&id, soon(10), Some("10.1.2.3"))
        .await
        .unwrap();
    assert_eq!(
        used().await,
        (Some(at(30)), Some("10.1.2.3".into())),
        "same source within the resolution"
    );
    for (seconds, from) in [(20, Some("10.9.9.9")), (30, None), (40, Some("10.1.2.3"))] {
        store
            .touch_service_credential(&id, soon(seconds), from)
            .await
            .unwrap();
        assert_eq!(
            used().await,
            (Some(soon(seconds)), from.map(str::to_string)),
            "a change of source"
        );
    }
    store
        .touch_service_credential(&id, at(31), None)
        .await
        .unwrap();
    let got = store.get_service_credential(&id).await.unwrap().unwrap();
    assert_eq!((got.last_used_at, got.last_used_from), (Some(at(31)), None));
    assert_eq!(got.allowed_sources, ["10.0.0.0/8", "2001:db8::/32"]);
    assert_eq!(got.rate_limit_per_minute, Some(7));
}

fn access_session(id: &str, account: &AccountId, started: i64) -> crate::AccessSessionRecord {
    crate::AccessSessionRecord {
        id: TokenId(id.to_string()),
        secret_hash: "00".repeat(32),
        admin_session: "11".repeat(32),
        admin_id: AccountId::new("u-root"),
        admin: user("root"),
        account_id: account.clone(),
        user: user("alice"),
        reason: crate::AccessSessionReason::Other,
        notes: Some("a report".into()),
        started_at: at(started),
        expires_at: at(started + 60),
        ended_at: None,
        end: None,
    }
}

pub async fn access_sessions_round_trip_list_newest_first_and_end_once(store: Access) {
    store.ensure_user(&user("alice"), at(0)).await.unwrap();
    let alice = store.account(&user("alice")).await.unwrap().unwrap().id;
    assert_eq!(
        store.account_by_id(&alice).await.unwrap().map(|a| a.user),
        Some(user("alice"))
    );
    assert!(
        store
            .account_by_id(&AccountId::new("nobody"))
            .await
            .unwrap()
            .is_none()
    );
    for (id, started) in [("aaaaaaaaaaaa", 1), ("bbbbbbbbbbbb", 5)] {
        store
            .create_access_session(access_session(id, &alice, started))
            .await
            .unwrap();
    }
    let id = TokenId("aaaaaaaaaaaa".into());
    assert_eq!(
        store.get_access_session(&id).await.unwrap(),
        Some(access_session("aaaaaaaaaaaa", &alice, 1))
    );
    let ids: Vec<_> = store
        .list_access_sessions(Some(&alice), 10)
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.id.0)
        .collect();
    assert_eq!(ids, ["bbbbbbbbbbbb", "aaaaaaaaaaaa"]);
    assert!(
        store
            .list_access_sessions(Some(&AccountId::new("other")), 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .end_access_session(&id, at(10), crate::AccessSessionEnd::Ended)
            .await
            .unwrap()
    );
    assert!(
        !store
            .end_access_session(&id, at(11), crate::AccessSessionEnd::Ended)
            .await
            .unwrap(),
        "ending twice changes nothing"
    );
    let open: Vec<_> = store
        .open_access_sessions()
        .await
        .unwrap()
        .into_iter()
        .map(|s| (s.id.0, s.admin_session))
        .collect();
    assert_eq!(open, [("bbbbbbbbbbbb".to_string(), "11".repeat(32))]);
    let got = store.get_access_session(&id).await.unwrap().unwrap();
    assert_eq!(
        (got.ended_at, got.end),
        (Some(at(10)), Some(crate::AccessSessionEnd::Ended))
    );
}

pub async fn expired_access_sessions_are_returned_once_stamped_with_their_expiry(store: Access) {
    store.ensure_user(&user("alice"), at(0)).await.unwrap();
    let alice = store.account(&user("alice")).await.unwrap().unwrap().id;
    for (id, started) in [("aaaaaaaaaaaa", 0), ("bbbbbbbbbbbb", 30)] {
        store
            .create_access_session(access_session(id, &alice, started))
            .await
            .unwrap();
    }
    assert!(
        store
            .expire_access_sessions(at(59))
            .await
            .unwrap()
            .is_empty()
    );
    let first = store.expire_access_sessions(at(70)).await.unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].id.0, "aaaaaaaaaaaa");
    assert_eq!(first[0].ended_at, Some(at(60)), "stamped with the expiry");
    assert_eq!(first[0].end, Some(crate::AccessSessionEnd::Expired));
    assert!(
        store
            .expire_access_sessions(at(70))
            .await
            .unwrap()
            .is_empty(),
        "each expiry is returned once"
    );
    assert!(
        !store
            .end_access_session(&first[0].id, at(71), crate::AccessSessionEnd::Ended)
            .await
            .unwrap()
    );
    assert_eq!(
        store.expire_access_sessions(at(100)).await.unwrap().len(),
        1
    );
}

fn reach(
    method: &str,
    route: &str,
    target: &str,
    refused: bool,
    minute: i64,
) -> crate::AccessSessionReach {
    crate::AccessSessionReach {
        method: method.into(),
        route: route.into(),
        target: target.into(),
        refused,
        count: 1,
        first_at: at(minute),
        last_at: at(minute),
    }
}

pub async fn access_session_reach_counts_each_route_and_bounds_the_itemised_ones(store: Access) {
    use crate::ReachNote::*;
    store.ensure_user(&user("alice"), at(0)).await.unwrap();
    let alice = store.account(&user("alice")).await.unwrap().unwrap().id;
    let id = TokenId("aaaaaaaaaaaa".into());
    store
        .create_access_session(access_session("aaaaaaaaaaaa", &alice, 0))
        .await
        .unwrap();
    let note = |r| {
        let store = store.clone();
        let id = id.clone();
        async move { store.note_access_session_reach(&id, r, 2).await.unwrap() }
    };
    assert_eq!(note(reach("GET", "/files", "a/b", false, 1)).await, First);
    assert_eq!(note(reach("GET", "/files", "a/b", false, 2)).await, Again);
    assert_eq!(
        note(reach("GET", "/files", "a/b", true, 3)).await,
        First,
        "a refusal is its own row"
    );
    assert_eq!(
        note(reach("GET", "/files", "a/c", false, 4)).await,
        Overflowed
    );
    assert_eq!(note(reach("POST", "/locks", "", false, 5)).await, Again);
    assert_eq!(note(reach("GET", "/files", "a/b", false, 6)).await, Again);
    let rows = store.access_session_reach(&id).await.unwrap();
    let summary: Vec<_> = rows
        .iter()
        .map(|r| (r.method.as_str(), r.route.as_str(), r.refused, r.count))
        .collect();
    assert_eq!(
        summary,
        [
            ("GET", "/files", false, 3),
            ("GET", "/files", true, 1),
            ("-", "(further routes)", false, 2),
        ]
    );
    assert_eq!((rows[0].first_at, rows[0].last_at), (at(1), at(6)));
}

pub async fn roles_assign_and_overwrite(store: Access) {
    let repo = RepoId::new("game");
    for u in ["alice", "bob"] {
        store.ensure_user(&user(u), at(0)).await.unwrap();
    }
    assert_eq!(store.role_of(&repo, &user("alice")).await.unwrap(), None);
    store
        .set_role(&repo, &user("alice"), Role::Writer)
        .await
        .unwrap();
    store
        .set_role(&repo, &user("bob"), Role::Reader)
        .await
        .unwrap();
    store
        .set_role(&repo, &user("alice"), Role::Maintainer)
        .await
        .unwrap();
    assert_eq!(
        store.role_of(&repo, &user("alice")).await.unwrap(),
        Some(Role::Maintainer)
    );
    assert_eq!(
        store.members(&repo).await.unwrap(),
        [
            (user("alice"), Role::Maintainer),
            (user("bob"), Role::Reader)
        ]
    );
    assert!(
        store
            .members(&RepoId::new("other"))
            .await
            .unwrap()
            .is_empty()
    );
}

pub async fn role_definitions_apply_overrides_to_defaults(store: Access) {
    let repo = RepoId::new("game");
    assert_eq!(
        store.role_definitions(&repo).await.unwrap(),
        RoleDefinitions::defaults()
    );
    store
        .set_role_permissions(
            &repo,
            Role::Writer,
            RoleDefinitions::defaults().get(Role::Writer),
            [Permission::Read].into(),
        )
        .await
        .unwrap();
    let defs = store.role_definitions(&repo).await.unwrap();
    assert_eq!(defs.get(Role::Writer), &[Permission::Read].into());
    assert_eq!(
        defs.get(Role::Admin),
        RoleDefinitions::defaults().get(Role::Admin)
    );
    assert_eq!(
        store.role_definitions(&RepoId::new("other")).await.unwrap(),
        RoleDefinitions::defaults()
    );
}

pub async fn accounts_hold_a_unique_name_and_a_password(store: Access) {
    assert!(!store.user_exists(&user("alice")).await.unwrap());
    assert!(store.create_user(&user("alice"), at(0)).await.unwrap());
    assert!(
        !store.create_user(&user("alice"), at(1)).await.unwrap(),
        "a name can be taken once"
    );
    assert!(store.user_exists(&user("alice")).await.unwrap());

    assert_eq!(store.password_hash(&user("alice")).await.unwrap(), None);
    store
        .set_password_hash(&user("alice"), "hash-one")
        .await
        .unwrap();
    store
        .set_password_hash(&user("alice"), "hash-two")
        .await
        .unwrap();
    assert_eq!(
        store
            .password_hash(&user("alice"))
            .await
            .unwrap()
            .as_deref(),
        Some("hash-two")
    );
    assert_eq!(store.password_hash(&user("nobody")).await.unwrap(), None);

    let alice = user("alice");
    assert!(
        !store
            .replace_password_hash(&alice, "hash-one", "hash-three")
            .await
            .unwrap(),
        "a hash that has changed since is kept"
    );
    assert!(
        store
            .replace_password_hash(&alice, "hash-two", "hash-three")
            .await
            .unwrap()
    );
    assert_eq!(
        store.password_hash(&alice).await.unwrap().as_deref(),
        Some("hash-three")
    );
    assert!(
        !store
            .replace_password_hash(&user("nobody"), "", "hash")
            .await
            .unwrap()
    );
    assert_eq!(store.password_hash(&user("nobody")).await.unwrap(), None);
}

pub async fn organizations_share_the_account_namespace_and_start_with_their_creator_as_owner(
    store: Access,
) {
    let acme = user("acme");
    assert!(store.create_user(&user("alice"), at(0)).await.unwrap());
    assert!(
        store
            .create_org(&acme, &user("alice"), at(1))
            .await
            .unwrap()
    );
    assert!(
        !store.create_org(&acme, &user("bob"), at(2)).await.unwrap(),
        "a name can be taken once"
    );
    assert!(
        !store
            .create_org(&user("alice"), &user("bob"), at(2))
            .await
            .unwrap(),
        "an organization cannot take a user's name"
    );
    assert!(!store.create_user(&acme, at(3)).await.unwrap());
    assert!(
        !store
            .create_account(new_account("acme", "acme@example.com", 3))
            .await
            .unwrap()
    );
    assert_eq!(store.password_hash(&acme).await.unwrap(), None);

    let record = store.account(&acme).await.unwrap().unwrap();
    assert_eq!(record.kind, AccountKind::Org);
    assert_eq!(record.created_at, at(1));
    assert_eq!(
        store.account(&user("alice")).await.unwrap().unwrap().kind,
        AccountKind::User
    );
    store.ensure_user(&acme, at(9)).await.unwrap();
    assert_eq!(
        store.account(&acme).await.unwrap().unwrap().kind,
        AccountKind::Org,
        "ensuring a name leaves an organization alone"
    );

    assert_eq!(
        store.org_role(&acme, &user("alice")).await.unwrap(),
        Some(OrgRole::Owner)
    );
    assert_eq!(store.org_role(&acme, &user("bob")).await.unwrap(), None);
    assert_eq!(
        store
            .org_role(&user("alice"), &user("alice"))
            .await
            .unwrap(),
        None,
        "a user has no members"
    );

    assert!(
        store
            .create_org(&user("beta"), &user("carol"), at(4))
            .await
            .unwrap()
    );
    assert!(
        store.user_exists(&user("carol")).await.unwrap(),
        "the owner's account is created with the organization"
    );
    assert!(
        store
            .create_org(&user("aaa"), &user("alice"), at(5))
            .await
            .unwrap()
    );
    assert_eq!(
        store.orgs_of(&user("alice")).await.unwrap(),
        [
            (user("aaa"), OrgRole::Owner),
            (user("acme"), OrgRole::Owner)
        ]
    );
    assert!(store.orgs_of(&user("bob")).await.unwrap().is_empty());

    let listed: Vec<_> = store
        .list_accounts(None, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|a| a.user)
        .collect();
    assert_eq!(
        listed,
        [user("alice"), user("carol")],
        "listings hold users only"
    );
}

pub async fn deleting_an_organization_removes_its_members_and_frees_the_name(store: Access) {
    let acme = user("acme");
    store.create_user(&user("alice"), at(0)).await.unwrap();
    store
        .create_org(&acme, &user("alice"), at(1))
        .await
        .unwrap();

    assert!(
        !store.delete_org(&user("alice")).await.unwrap(),
        "a user is not an organization"
    );
    assert!(store.user_exists(&user("alice")).await.unwrap());
    assert!(!store.delete_org(&user("nobody")).await.unwrap());

    assert!(store.delete_org(&acme).await.unwrap());
    assert!(store.account(&acme).await.unwrap().is_none());
    assert_eq!(store.org_role(&acme, &user("alice")).await.unwrap(), None);
    assert!(store.orgs_of(&user("alice")).await.unwrap().is_empty());
    assert!(store.user_exists(&user("alice")).await.unwrap());
    assert!(!store.delete_org(&acme).await.unwrap());

    assert!(
        store.create_user(&acme, at(2)).await.unwrap(),
        "the name is free again"
    );
}

pub async fn organizations_are_listed_by_name_with_member_counts_and_a_filter(store: Access) {
    let (alice, bob) = (user("alice"), user("bob"));
    store.create_user(&alice, at(0)).await.unwrap();
    store.create_user(&bob, at(0)).await.unwrap();
    for (name, tick) in [("zeta", 1), ("acme", 2), ("acorn", 3)] {
        assert!(
            store
                .create_org(&user(name), &alice, at(tick))
                .await
                .unwrap()
        );
    }
    store
        .add_org_member(&user("acme"), &bob, OrgRole::Member)
        .await
        .unwrap();
    let names = |found: Vec<(AccountRecord, u64)>| -> Vec<(String, u64)> {
        found
            .into_iter()
            .map(|(a, n)| (a.user.to_string(), n))
            .collect()
    };

    let all = store.list_orgs(None, None, 10).await.unwrap();
    assert!(all.iter().all(|(a, _)| a.kind == AccountKind::Org));
    assert_eq!(
        names(all),
        [("acme".into(), 2), ("acorn".into(), 1), ("zeta".into(), 1)],
        "users are not listed; the creator counts as a member"
    );
    let first = store.list_orgs(None, None, 2).await.unwrap();
    assert_eq!(names(first).len(), 2);
    let after = store
        .list_orgs(None, Some(&user("acme")), 10)
        .await
        .unwrap();
    assert_eq!(names(after), [("acorn".into(), 1), ("zeta".into(), 1)]);
    let found = store.list_orgs(Some("ac"), None, 10).await.unwrap();
    assert_eq!(names(found), [("acme".into(), 2), ("acorn".into(), 1)]);
    let found = store.list_orgs(Some("ET"), None, 10).await.unwrap();
    assert!(found.is_empty(), "the caller lowercases the term");
    let found = store.list_orgs(Some("et"), None, 10).await.unwrap();
    assert_eq!(names(found), [("zeta".into(), 1)]);
}

type Hook = Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

/// A store that runs a one-shot hook just before it inserts, updates or forks a repository or grants a lock, or just
/// after a chosen branch read, to place another call in that gap.
struct HookedMeta {
    inner: Store,
    after_read: Mutex<Option<(usize, Hook)>>,
    after_repo_read: Mutex<Option<(usize, Hook)>>,
    after_repo_list: Mutex<Option<(usize, Hook)>>,
    before_update: Mutex<Option<Hook>>,
    before_fork: Mutex<Option<Hook>>,
    before_create: Mutex<Option<Hook>>,
    before_acquire: Mutex<Option<Hook>>,
    after_push: Mutex<Option<Hook>>,
    /// Every read of the sizes of contents fails, which a conversion needs.
    sizes_fail: std::sync::atomic::AtomicBool,
    /// Every listing of lapsed locks fails.
    lapsed_fail: std::sync::atomic::AtomicBool,
    /// How many deletions of a repository are refused as busy from now on.
    busy_deletes: std::sync::atomic::AtomicUsize,
    /// The operation id each deletion of a repository ran under.
    deleted_under: Mutex<Vec<Option<String>>>,
    failing: Mutex<Option<(RepoId, Fault)>>,
}

/// What fails for one repository, each time it is asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Fault {
    Record,
    /// The default branch, which the policy is read from.
    Policy,
    /// Removing or warning of the lock on a path.
    Lock(RepoPath),
}

impl HookedMeta {
    fn new() -> Arc<Self> {
        Self::over(Arc::new(MemoryMetadataStore::new()))
    }

    fn over(inner: Store) -> Arc<Self> {
        Arc::new(Self {
            inner,
            after_read: Mutex::new(None),
            after_repo_read: Mutex::new(None),
            after_repo_list: Mutex::new(None),
            before_update: Mutex::new(None),
            before_fork: Mutex::new(None),
            before_create: Mutex::new(None),
            before_acquire: Mutex::new(None),
            after_push: Mutex::new(None),
            sizes_fail: Default::default(),
            lapsed_fail: Default::default(),
            busy_deletes: Default::default(),
            deleted_under: Default::default(),
            failing: Mutex::new(None),
        })
    }

    /// Makes `fault` happen for one repository from now on, in place of the one before; `None` ends it.
    fn fail(&self, fault: Option<(RepoId, Fault)>) {
        *self.failing.lock().unwrap() = fault;
    }

    fn check(&self, repo: &RepoId, fault: &Fault) -> crate::Result<()> {
        let failing = self.failing.lock().unwrap();
        if failing
            .as_ref()
            .is_some_and(|(r, f)| r == repo && f == fault)
        {
            return Err(PynError::Storage("the store is away".into()));
        }
        Ok(())
    }

    /// Runs `hook` once `skip` branch reads have passed and the next one has returned.
    fn after_branch_read(&self, skip: usize, hook: Hook) {
        *self.after_read.lock().unwrap() = Some((skip, hook));
    }

    fn on_update(&self, hook: Hook) {
        *self.before_update.lock().unwrap() = Some(hook);
    }

    fn on_fork(&self, hook: Hook) {
        *self.before_fork.lock().unwrap() = Some(hook);
    }

    /// The same for reads of one repository's record.
    fn after_repo_read(&self, skip: usize, hook: Hook) {
        *self.after_repo_read.lock().unwrap() = Some((skip, hook));
    }

    /// Runs `hook` once the next repository listing has returned.
    fn after_repo_list(&self, hook: Hook) {
        *self.after_repo_list.lock().unwrap() = Some((0, hook));
    }

    async fn branch_read(&self) {
        Self::count_read(&self.after_read).await;
    }

    async fn count_read(slot: &Mutex<Option<(usize, Hook)>>) {
        let hook = {
            let mut slot = slot.lock().unwrap();
            match slot.as_mut() {
                Some((0, _)) => slot.take().map(|(_, hook)| hook),
                Some((skip, _)) => {
                    *skip -= 1;
                    None
                }
                None => None,
            }
        };
        if let Some(hook) = hook {
            hook().await;
        }
    }

    fn on_create(&self, hook: Hook) {
        *self.before_create.lock().unwrap() = Some(hook);
    }

    fn on_pushed(&self, hook: Hook) {
        *self.after_push.lock().unwrap() = Some(hook);
    }

    fn on_acquire(&self, hook: Hook) {
        *self.before_acquire.lock().unwrap() = Some(hook);
    }
}

#[async_trait::async_trait]
impl MetadataStore for HookedMeta {
    fn pulls(&self) -> &dyn crate::pull::PullStore {
        self.inner.pulls()
    }

    fn issues(&self) -> &dyn crate::issue::IssueStore {
        self.inner.issues()
    }

    async fn acquire_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        who: &crate::Claimant,
        now: chrono::DateTime<Utc>,
        expires_at: chrono::DateTime<Utc>,
        max_locks: u32,
        max_hold: Option<chrono::Duration>,
        base: Option<crate::LockBase<'_>>,
        take_over: bool,
        events: Option<crate::LockEventBuilder<'_>>,
        audit: Option<&crate::LockAudit>,
    ) -> crate::Result<crate::LockGrant> {
        let hook = self.before_acquire.lock().unwrap().take();
        if let Some(hook) = hook {
            hook().await;
        }
        self.inner
            .acquire_lock_with_events(
                repo, path, who, now, expires_at, max_locks, max_hold, base, take_over, events,
                audit,
            )
            .await
    }

    async fn renew_locks(
        &self,
        repo: &RepoId,
        who: &crate::Claimant,
        paths: Option<&[RepoPath]>,
        now: chrono::DateTime<Utc>,
        expires_at: chrono::DateTime<Utc>,
        max_hold: Option<chrono::Duration>,
        audit: Option<&crate::LockAudit>,
    ) -> crate::Result<crate::LeaseRenewal> {
        self.inner
            .renew_locks(repo, who, paths, now, expires_at, max_hold, audit)
            .await
    }

    async fn release_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        who: &crate::Claimant,
        now: chrono::DateTime<Utc>,
        events: Option<crate::LockEventBuilder<'_>>,
        audit: Option<&crate::LockAudit>,
    ) -> crate::Result<()> {
        self.inner
            .release_lock_with_events(repo, path, who, now, events, audit)
            .await
    }

    async fn force_release_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: chrono::DateTime<Utc>,
        acquired: Option<chrono::DateTime<Utc>>,
        events: Option<crate::LockEventBuilder<'_>>,
        audit: Option<&crate::LockAudit>,
    ) -> crate::Result<Option<crate::Lock>> {
        self.inner
            .force_release_lock_with_events(repo, path, now, acquired, events, audit)
            .await
    }

    async fn commit_changeset_on_with_events(
        &self,
        repo: &RepoId,
        branch: &str,
        items: Vec<crate::ChangesetItem>,
        now: chrono::DateTime<Utc>,
        cap: Option<crate::StorageCap>,
        events: Option<crate::LockEventBuilder<'_>>,
        guard: &crate::WriteGuard,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner
            .commit_changeset_on_with_events(repo, branch, items, now, cap, events, guard)
            .await
    }

    async fn push_commits_on_with_events(
        &self,
        repo: &RepoId,
        branch: &str,
        commits: Vec<crate::PushedCommit>,
        pusher: &crate::Claimant,
        now: chrono::DateTime<Utc>,
        cap: Option<crate::StorageCap>,
        events: Option<crate::LockEventBuilder<'_>>,
        guard: &crate::WriteGuard,
    ) -> crate::Result<crate::PushWritten> {
        let written = self
            .inner
            .push_commits_on_with_events(repo, branch, commits, pusher, now, cap, events, guard)
            .await;
        let hook = self.after_push.lock().unwrap().take();
        if let Some(hook) = hook {
            hook().await;
        }
        written
    }

    async fn acquire_lock(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        owner: &UserId,
        now: chrono::DateTime<Utc>,
        expires_at: chrono::DateTime<Utc>,
        max_locks: u32,
    ) -> crate::Result<crate::Lock> {
        self.inner
            .acquire_lock(repo, path, owner, now, expires_at, max_locks)
            .await
    }

    async fn release_lock(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        owner: &UserId,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<()> {
        self.inner.release_lock(repo, path, owner, now).await
    }

    async fn force_release_lock(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<Option<crate::Lock>> {
        self.inner.force_release_lock(repo, path, now).await
    }

    async fn get_lock(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<Option<crate::Lock>> {
        self.inner.get_lock(repo, path, now).await
    }

    async fn list_locks(
        &self,
        repo: &RepoId,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<Vec<crate::Lock>> {
        self.inner.list_locks(repo, now).await
    }

    async fn lapsed_locks(
        &self,
        now: chrono::DateTime<Utc>,
        limit: u32,
        except: &[RepoId],
    ) -> crate::Result<Vec<(RepoId, crate::Lock)>> {
        if self.lapsed_fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(PynError::Storage("the store is away".into()));
        }
        self.inner.lapsed_locks(now, limit, except).await
    }

    async fn remove_unregistered_lapsed_locks(
        &self,
        repo: &RepoId,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<u64> {
        self.inner.remove_unregistered_lapsed_locks(repo, now).await
    }

    async fn expire_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: chrono::DateTime<Utc>,
        events: Option<crate::LockEventBuilder<'_>>,
    ) -> crate::Result<Option<crate::Lock>> {
        self.check(repo, &Fault::Lock(path.clone()))?;
        self.inner
            .expire_lock_with_events(repo, path, now, events)
            .await
    }

    async fn expiring_locks(
        &self,
        now: chrono::DateTime<Utc>,
        lead: chrono::Duration,
        limit: u32,
        except: &[RepoId],
    ) -> crate::Result<Vec<(RepoId, crate::Lock)>> {
        self.inner.expiring_locks(now, lead, limit, except).await
    }

    async fn warn_expiring_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: chrono::DateTime<Utc>,
        lead: chrono::Duration,
        events: Option<crate::LockEventBuilder<'_>>,
    ) -> crate::Result<Option<crate::Lock>> {
        self.check(repo, &Fault::Lock(path.clone()))?;
        self.inner
            .warn_expiring_lock_with_events(repo, path, now, lead, events)
            .await
    }

    async fn count_expiring_locks_of(
        &self,
        holder: &crate::Holder,
        repos: &[RepoId],
        now: chrono::DateTime<Utc>,
        lead: chrono::Duration,
    ) -> crate::Result<u64> {
        self.inner
            .count_expiring_locks_of(holder, repos, now, lead)
            .await
    }

    async fn list_locks_of(
        &self,
        holder: &crate::Holder,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<Vec<(RepoId, crate::Lock)>> {
        self.inner.list_locks_of(holder, now).await
    }

    async fn list_locks_in_namespace(
        &self,
        namespace: &UserId,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<Vec<(RepoId, crate::Lock)>> {
        self.inner.list_locks_in_namespace(namespace, now).await
    }

    async fn head_revision(
        &self,
        repo: &RepoId,
        path: &RepoPath,
    ) -> crate::Result<Option<crate::Revision>> {
        self.inner.head_revision(repo, path).await
    }

    async fn commit_changeset_on(
        &self,
        repo: &RepoId,
        branch: &str,
        items: Vec<crate::ChangesetItem>,
        now: chrono::DateTime<Utc>,
        cap: Option<crate::StorageCap>,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner
            .commit_changeset_on(repo, branch, items, now, cap)
            .await
    }

    async fn push_commits_on(
        &self,
        repo: &RepoId,
        branch: &str,
        commits: Vec<crate::PushedCommit>,
        pusher: &UserId,
        now: chrono::DateTime<Utc>,
        cap: Option<crate::StorageCap>,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner
            .push_commits_on(repo, branch, commits, pusher, now, cap)
            .await
    }

    async fn commit_merge_on(
        &self,
        repo: &RepoId,
        branch: &str,
        merge: crate::merge::MergeWrite,
        now: chrono::DateTime<Utc>,
        cap: Option<crate::StorageCap>,
        guard: &crate::WriteGuard,
        events: Option<crate::LockEventBuilder<'_>>,
    ) -> crate::Result<crate::merge::MergeWritten> {
        self.inner
            .commit_merge_on(repo, branch, merge, now, cap, guard, events)
            .await
    }

    async fn fast_forward_branch(
        &self,
        repo: &RepoId,
        branch: &str,
        from: Option<&ObjectId>,
        to: &ObjectId,
        now: chrono::DateTime<Utc>,
        guard: &crate::WriteGuard,
        events: Option<crate::LockEventBuilder<'_>>,
    ) -> crate::Result<()> {
        self.inner
            .fast_forward_branch(repo, branch, from, to, now, guard, events)
            .await
    }

    async fn queue_detached(&self, events: &[crate::EventDraft]) -> crate::Result<()> {
        self.inner.queue_detached(events).await
    }

    async fn merge_bases(
        &self,
        repo: &RepoId,
        a: &ObjectId,
        b: &ObjectId,
    ) -> crate::Result<Vec<ObjectId>> {
        self.inner.merge_bases(repo, a, b).await
    }

    async fn list_branches(&self, repo: &RepoId) -> crate::Result<Vec<crate::Branch>> {
        self.inner.list_branches(repo).await
    }

    async fn default_branch(&self, repo: &RepoId) -> crate::Result<Option<crate::Branch>> {
        self.check(repo, &Fault::Policy)?;
        let found = self.inner.default_branch(repo).await;
        self.branch_read().await;
        found
    }

    async fn get_branch(&self, repo: &RepoId, name: &str) -> crate::Result<Option<crate::Branch>> {
        let found = self.inner.get_branch(repo, name).await;
        self.branch_read().await;
        found
    }

    async fn create_branch(
        &self,
        repo: &RepoId,
        name: &str,
        at: &ObjectId,
        by: &UserId,
        now: chrono::DateTime<Utc>,
        events: Option<crate::LockEventBuilder<'_>>,
    ) -> crate::Result<crate::Branch> {
        self.inner
            .create_branch(repo, name, at, by, now, events)
            .await
    }

    async fn delete_branch(
        &self,
        repo: &RepoId,
        name: &str,
        expected: Option<&ObjectId>,
        events: Option<crate::LockEventBuilder<'_>>,
    ) -> crate::Result<()> {
        self.inner.delete_branch(repo, name, expected, events).await
    }

    async fn rename_branch(
        &self,
        repo: &RepoId,
        from: &str,
        to: &str,
        events: Option<crate::LockEventBuilder<'_>>,
    ) -> crate::Result<crate::Branch> {
        self.inner.rename_branch(repo, from, to, events).await
    }

    async fn list_tags(&self, repo: &RepoId) -> crate::Result<Vec<crate::Tag>> {
        self.inner.list_tags(repo).await
    }

    async fn get_tag(&self, repo: &RepoId, name: &str) -> crate::Result<Option<crate::Tag>> {
        self.inner.get_tag(repo, name).await
    }

    async fn create_tag(
        &self,
        repo: &RepoId,
        name: &str,
        at: &ObjectId,
        message: Option<&str>,
        by: &UserId,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<crate::Tag> {
        self.inner
            .create_tag(repo, name, at, message, by, now)
            .await
    }

    async fn move_tag(
        &self,
        repo: &RepoId,
        name: &str,
        at: &ObjectId,
        message: Option<&str>,
        by: &UserId,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<crate::Tag> {
        self.inner.move_tag(repo, name, at, message, by, now).await
    }

    async fn delete_tag(&self, repo: &RepoId, name: &str) -> crate::Result<()> {
        self.inner.delete_tag(repo, name).await
    }

    async fn get_commit(
        &self,
        repo: &RepoId,
        id: &ObjectId,
    ) -> crate::Result<Option<crate::Commit>> {
        self.inner.get_commit(repo, id).await
    }

    async fn commits_by_id(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> crate::Result<Vec<crate::Commit>> {
        self.inner.commits_by_id(repo, ids).await
    }

    async fn commit_subjects(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> crate::Result<Vec<crate::CommitSubject>> {
        self.inner.commit_subjects(repo, ids).await
    }

    async fn commit_messages(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> crate::Result<Vec<(ObjectId, String)>> {
        self.inner.commit_messages(repo, ids).await
    }

    async fn commits_by_prefix(
        &self,
        repo: &RepoId,
        prefix: &str,
        limit: usize,
    ) -> crate::Result<Vec<ObjectId>> {
        self.inner.commits_by_prefix(repo, prefix, limit).await
    }

    async fn commits(
        &self,
        repo: &RepoId,
        tip: Option<&ObjectId>,
        before: Option<&ObjectId>,
        limit: usize,
    ) -> crate::Result<Vec<crate::Commit>> {
        self.inner.commits(repo, tip, before, limit).await
    }

    async fn commits_page(
        &self,
        repo: &RepoId,
        tip: Option<&ObjectId>,
        before: Option<&crate::log_order::CommitCursor>,
        filter: &crate::CommitFilter,
        limit: usize,
    ) -> crate::Result<crate::CommitListing> {
        self.inner
            .commits_page(repo, tip, before, filter, limit)
            .await
    }

    async fn missing_commits(
        &self,
        repo: &RepoId,
        tips: &[ObjectId],
        haves: &[ObjectId],
        after: Option<&ObjectId>,
        limit: usize,
        max_examined: usize,
    ) -> crate::Result<Vec<crate::Commit>> {
        self.inner
            .missing_commits(repo, tips, haves, after, limit, max_examined)
            .await
    }

    async fn is_ancestor(
        &self,
        repo: &RepoId,
        ancestor: &ObjectId,
        descendant: &ObjectId,
    ) -> crate::Result<bool> {
        self.inner.is_ancestor(repo, ancestor, descendant).await
    }

    async fn ancestors_among(
        &self,
        repo: &RepoId,
        commits: &[ObjectId],
        descendant: &ObjectId,
    ) -> crate::Result<std::collections::HashSet<ObjectId>> {
        self.inner.ancestors_among(repo, commits, descendant).await
    }

    async fn file_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> crate::Result<Option<crate::FileVersion>> {
        self.inner.file_at(repo, commit, path).await
    }

    async fn last_changes(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        dir: Option<&RepoPath>,
    ) -> crate::Result<std::collections::HashMap<(String, bool), ObjectId>> {
        self.inner.last_changes(repo, commit, dir).await
    }

    async fn removal_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> crate::Result<Option<crate::FileVersion>> {
        self.inner.removal_at(repo, commit, path).await
    }

    async fn revisions_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        paths: &[RepoPath],
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner.revisions_at(repo, commit, paths).await
    }

    async fn path_history(
        &self,
        repo: &RepoId,
        roots: &[ObjectId],
        paths: &[RepoPath],
    ) -> crate::Result<crate::enforce::PathHistory> {
        self.inner.path_history(repo, roots, paths).await
    }

    async fn revision_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> crate::Result<Option<crate::Revision>> {
        self.inner.revision_at(repo, commit, path).await
    }

    async fn line_overrides(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        paths: &[RepoPath],
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner.line_overrides(repo, commit, paths).await
    }

    async fn line_revisions(
        &self,
        repo: &RepoId,
        paths: &[RepoPath],
    ) -> crate::Result<Vec<(RepoPath, crate::RevisionId)>> {
        self.inner.line_revisions(repo, paths).await
    }

    async fn pointed_among(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        commits: &[ObjectId],
    ) -> crate::Result<Vec<crate::RevisionId>> {
        self.inner.pointed_among(repo, path, commits).await
    }

    async fn commit_lines(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
    ) -> crate::Result<Vec<(RepoPath, crate::RevisionId)>> {
        self.inner.commit_lines(repo, commit).await
    }

    async fn commit_pointers(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner.commit_pointers(repo, commit).await
    }

    async fn has_content(&self, repo: &RepoId, content: &ObjectId) -> crate::Result<bool> {
        self.inner.has_content(repo, content).await
    }

    async fn removed_policies(&self) -> crate::Result<crate::RemovedPolicies> {
        self.inner.removed_policies().await
    }

    async fn removed_policy_settled(&self, repo: &RepoId) -> crate::Result<()> {
        self.inner.removed_policy_settled(repo).await
    }

    async fn policy_claim(&self, repo: &RepoId) -> crate::Result<Box<dyn std::any::Any + Send>> {
        self.inner.policy_claim(repo).await
    }

    async fn commit_seq(
        &self,
        repo: &RepoId,
        commit: &crate::ObjectId,
    ) -> crate::Result<Option<u64>> {
        self.inner.commit_seq(repo, commit).await
    }

    async fn applied_policy(&self, repo: &RepoId) -> crate::Result<Option<crate::ObjectId>> {
        self.inner.applied_policy(repo).await
    }

    async fn set_applied_policy(
        &self,
        repo: &RepoId,
        commit: &crate::ObjectId,
    ) -> crate::Result<()> {
        self.inner.set_applied_policy(repo, commit).await
    }

    async fn pending_policies(
        &self,
        limit: usize,
        except: &[RepoId],
    ) -> crate::Result<Vec<RepoId>> {
        self.inner.pending_policies(limit, except).await
    }

    async fn revision_floor(&self) -> crate::Result<u64> {
        self.inner.revision_floor().await
    }

    async fn uploaded_sizes(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> crate::Result<std::collections::HashMap<ObjectId, u64>> {
        self.inner.uploaded_sizes(repo, ids).await
    }

    async fn content_sizes(
        &self,
        repo: &RepoId,
        contents: &[ObjectId],
    ) -> crate::Result<std::collections::HashMap<ObjectId, u64>> {
        if self.sizes_fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(PynError::Storage("the store is away".into()));
        }
        self.inner.content_sizes(repo, contents).await
    }

    async fn record_upload_pieces(
        &self,
        repo: &RepoId,
        id: &ObjectId,
        size: u64,
        pieces: &[(ObjectId, u64)],
        cap: u64,
        reservation: crate::UploadReservation,
    ) -> crate::Result<()> {
        self.inner
            .record_upload_pieces(repo, id, size, pieces, cap, reservation)
            .await
    }

    async fn record_assembled(
        &self,
        repo: &RepoId,
        id: &ObjectId,
        size: u64,
        chunks: &[ObjectId],
        cap: u64,
    ) -> crate::Result<()> {
        self.inner
            .record_assembled(repo, id, size, chunks, cap)
            .await
    }

    async fn record_lfs_object_pieces(
        &self,
        repo: &RepoId,
        object: &crate::LfsObject,
        pieces: &[(ObjectId, u64)],
        cap: Option<crate::StorageCap>,
    ) -> crate::Result<bool> {
        self.inner
            .record_lfs_object_pieces(repo, object, pieces, cap)
            .await
    }

    async fn lfs_object(
        &self,
        repo: &RepoId,
        oid: &str,
    ) -> crate::Result<Option<crate::LfsObject>> {
        self.inner.lfs_object(repo, oid).await
    }

    async fn repo_storage(&self, repo: &RepoId) -> crate::Result<crate::RepoStorage> {
        self.inner.repo_storage(repo).await
    }

    async fn lfs_bytes(&self, repo: &RepoId) -> crate::Result<u64> {
        self.inner.lfs_bytes(repo).await
    }

    async fn tus_session(
        &self,
        repo: &RepoId,
        oid: &str,
    ) -> crate::Result<Option<crate::TusSession>> {
        self.inner.tus_session(repo, oid).await
    }

    async fn tus_open(
        &self,
        session: &crate::TusSession,
        max_open: usize,
    ) -> crate::Result<crate::TusSession> {
        self.inner.tus_open(session, max_open).await
    }

    async fn tus_claim(
        &self,
        repo: &RepoId,
        oid: &str,
        owner: &UserId,
        range: std::ops::Range<u64>,
        now: chrono::DateTime<Utc>,
        busy_until: chrono::DateTime<Utc>,
    ) -> crate::Result<crate::TusClaim> {
        self.inner
            .tus_claim(repo, oid, owner, range, now, busy_until)
            .await
    }

    async fn tus_commit(
        &self,
        repo: &RepoId,
        oid: &str,
        busy_until: chrono::DateTime<Utc>,
        part: Option<(ObjectId, u64)>,
        created: &[ObjectId],
        expires: chrono::DateTime<Utc>,
    ) -> crate::Result<Option<crate::TusSession>> {
        self.inner
            .tus_commit(repo, oid, busy_until, part, created, expires)
            .await
    }

    async fn tus_cancel(
        &self,
        repo: &RepoId,
        oid: &str,
        owner: &UserId,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<crate::TusCancel> {
        self.inner.tus_cancel(repo, oid, owner, now).await
    }

    async fn tus_take_expired(
        &self,
        repo: Option<&RepoId>,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<Vec<crate::TusSession>> {
        self.inner.tus_take_expired(repo, now).await
    }

    async fn record_failed_upload(&self, repo: &RepoId, bytes: u64) -> crate::Result<()> {
        self.inner.record_failed_upload(repo, bytes).await
    }

    async fn reclaim_failed_uploads(
        &self,
        repo: Option<&RepoId>,
        older_than: chrono::Duration,
    ) -> crate::Result<u64> {
        self.inner.reclaim_failed_uploads(repo, older_than).await
    }

    async fn tus_held_bytes(&self, repo: &RepoId) -> crate::Result<u64> {
        self.inner.tus_held_bytes(repo).await
    }

    async fn tus_held_bytes_by_owner(&self, owner: &UserId) -> crate::Result<u64> {
        self.inner.tus_held_bytes_by_owner(owner).await
    }

    async fn tus_removals_due(
        &self,
        repo: Option<&RepoId>,
    ) -> crate::Result<Vec<(RepoId, crate::UploadId)>> {
        self.inner.tus_removals_due(repo).await
    }

    async fn tus_removal_hold(
        &self,
        repo: &RepoId,
        upload: &crate::UploadId,
        hold: chrono::Duration,
    ) -> crate::Result<()> {
        self.inner.tus_removal_hold(repo, upload, hold).await
    }

    async fn tus_removal_pending(
        &self,
        repo: &RepoId,
        upload: &crate::UploadId,
    ) -> crate::Result<bool> {
        self.inner.tus_removal_pending(repo, upload).await
    }

    async fn tus_removal_done(&self, repo: &RepoId, upload: &crate::UploadId) -> crate::Result<()> {
        self.inner.tus_removal_done(repo, upload).await
    }

    async fn tus_owned_uploads(&self) -> crate::Result<Vec<(RepoId, crate::UploadId)>> {
        self.inner.tus_owned_uploads().await
    }

    async fn object_is_recorded(
        &self,
        repo: &RepoId,
        area: crate::Area,
        id: &ObjectId,
    ) -> crate::Result<bool> {
        self.inner.object_is_recorded(repo, area, id).await
    }

    fn referenced_objects(
        &self,
        repo: Option<&RepoId>,
    ) -> futures_util::stream::BoxStream<'_, crate::Result<crate::Referenced>> {
        self.inner.referenced_objects(repo)
    }

    async fn recorded_sizes(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> crate::Result<std::collections::HashMap<ObjectId, u64>> {
        self.inner.recorded_sizes(repo, ids).await
    }

    async fn unknown_objects(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> crate::Result<Vec<ObjectId>> {
        self.inner.unknown_objects(repo, ids).await
    }

    async fn unreferenced_bytes(&self, repo: &RepoId) -> crate::Result<u64> {
        self.inner.unreferenced_bytes(repo).await
    }

    async fn reserve_upload(
        &self,
        repo: &RepoId,
        bytes: u64,
        cap: u64,
        now: chrono::DateTime<chrono::Utc>,
        ttl_secs: i64,
    ) -> crate::Result<crate::UploadReservation> {
        self.inner
            .reserve_upload(repo, bytes, cap, now, ttl_secs)
            .await
    }

    async fn release_upload(
        &self,
        repo: &RepoId,
        reservation: crate::UploadReservation,
    ) -> crate::Result<()> {
        self.inner.release_upload(repo, reservation).await
    }

    async fn get_tree(&self, repo: &RepoId, id: &ObjectId) -> crate::Result<Option<Vec<u8>>> {
        self.inner.get_tree(repo, id).await
    }

    async fn path_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
    ) -> crate::Result<Vec<crate::tree_index::PathEvent>> {
        self.inner.path_events(repo, path).await
    }

    async fn snapshot(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner.snapshot(repo, commit).await
    }

    async fn get_revision(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        id: RevisionId,
    ) -> crate::Result<Option<crate::Revision>> {
        self.inner.get_revision(repo, path, id).await
    }

    async fn snapshot_page(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        prefix: Option<&str>,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner
            .snapshot_page(repo, commit, prefix, after, limit)
            .await
    }

    async fn head_counts(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
    ) -> crate::Result<crate::HeadCounts> {
        self.inner.head_counts(repo, commit).await
    }

    async fn list_head_revisions(
        &self,
        repo: &RepoId,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner.list_head_revisions(repo, after, limit).await
    }

    async fn history(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        within: Option<&ObjectId>,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner.history(repo, path, within).await
    }

    async fn history_page(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        within: Option<&ObjectId>,
        seek: crate::PathSeek,
        limit: usize,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner
            .history_page(repo, path, within, seek, limit)
            .await
    }

    async fn history_commits(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
        numbers: &[u64],
        window: usize,
    ) -> crate::Result<Vec<crate::HistoryCommit>> {
        self.inner.history_commits(repo, ids, numbers, window).await
    }

    async fn history_rows(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        below: Option<&RepoPath>,
        limit: usize,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner.history_rows(repo, commit, below, limit).await
    }

    async fn history_path_rows(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        within: &ObjectId,
        below: Option<u64>,
        limit: usize,
    ) -> crate::Result<Vec<(u64, crate::Revision)>> {
        self.inner
            .history_path_rows(repo, path, within, below, limit)
            .await
    }

    async fn path_last_change(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> crate::Result<Option<ObjectId>> {
        self.inner.path_last_change(repo, commit, path).await
    }

    async fn history_first_parent(
        &self,
        repo: &RepoId,
        from: &ObjectId,
        numbers: &[u64],
    ) -> crate::Result<Option<ObjectId>> {
        self.inner.history_first_parent(repo, from, numbers).await
    }

    async fn author_records(
        &self,
        repo: &RepoId,
        commits: &[ObjectId],
    ) -> crate::Result<std::collections::HashMap<ObjectId, Vec<String>>> {
        self.inner.author_records(repo, commits).await
    }

    async fn put_author_record(
        &self,
        repo: &RepoId,
        branch: &str,
        commit: &ObjectId,
        authors: &[String],
    ) -> crate::Result<()> {
        self.inner
            .put_author_record(repo, branch, commit, authors)
            .await
    }

    async fn fork_repo_with_events(
        &self,
        fork: RepoRecord,
        copy: &crate::ForkCopy,
        limits: crate::ForkLimits,
        events: &[crate::EventDraft],
    ) -> crate::Result<RepoRecord> {
        let hook = self.before_fork.lock().unwrap().take();
        if let Some(hook) = hook {
            hook().await;
        }
        self.inner
            .fork_repo_with_events(fork, copy, limits, events)
            .await
    }

    async fn fork_contents(
        &self,
        repo: &RepoId,
        head: &ObjectId,
    ) -> crate::Result<Vec<(ObjectId, u64)>> {
        self.inner.fork_contents(repo, head).await
    }

    async fn list_forks(&self, source: &RepoId) -> crate::Result<Vec<RepoRecord>> {
        self.inner.list_forks(source).await
    }

    async fn count_forks(&self, source: &RepoId) -> crate::Result<u64> {
        self.inner.count_forks(source).await
    }

    async fn create_repo_capped_with_events(
        &self,
        repo: RepoRecord,
        default_branch: &str,
        max_repos: Option<u64>,
        events: &[crate::EventDraft],
    ) -> crate::Result<RepoRecord> {
        let hook = self.before_create.lock().unwrap().take();
        if let Some(hook) = hook {
            hook().await;
        }
        self.inner
            .create_repo_capped_with_events(repo, default_branch, max_repos, events)
            .await
    }

    async fn find_repo(&self, owner: &UserId, name: &str) -> crate::Result<Option<RepoRecord>> {
        self.inner.find_repo(owner, name).await
    }

    async fn find_repo_redirect(
        &self,
        owner: &UserId,
        name: &str,
    ) -> crate::Result<Option<RepoRecord>> {
        self.inner.find_repo_redirect(owner, name).await
    }

    async fn rename_owner(
        &self,
        old: &UserId,
        new: &UserId,
        now: chrono::DateTime<chrono::Utc>,
    ) -> crate::Result<Vec<RepoRecord>> {
        self.inner.rename_owner(old, new, now).await
    }

    async fn get_repo(&self, id: &RepoId) -> crate::Result<Option<RepoRecord>> {
        self.check(id, &Fault::Record)?;
        let found = self.inner.get_repo(id).await;
        Self::count_read(&self.after_repo_read).await;
        found
    }

    async fn repos_by_id(&self, ids: &[RepoId]) -> crate::Result<Vec<RepoRecord>> {
        self.inner.repos_by_id(ids).await
    }

    async fn list_repos(&self, owner: Option<&UserId>) -> crate::Result<Vec<RepoRecord>> {
        let found = self.inner.list_repos(owner).await;
        Self::count_read(&self.after_repo_list).await;
        found
    }

    async fn list_public_repos(
        &self,
        after: Option<(&UserId, &str)>,
        limit: usize,
    ) -> crate::Result<Vec<RepoRecord>> {
        self.inner.list_public_repos(after, limit).await
    }

    async fn update_repo_with_events(
        &self,
        id: &RepoId,
        update: RepoUpdate,
        events: &[crate::EventDraft],
    ) -> crate::Result<RepoRecord> {
        let hook = self.before_update.lock().unwrap().take();
        if let Some(hook) = hook {
            hook().await;
        }
        self.inner.update_repo_with_events(id, update, events).await
    }

    async fn delete_repo_with_events(
        &self,
        id: &RepoId,
        events: &[crate::EventDraft],
        audit: Option<&crate::NewAuditEvent>,
    ) -> crate::Result<bool> {
        use std::sync::atomic::Ordering::SeqCst;
        let under = crate::correlation::current().map(|c| c.operation_id);
        self.deleted_under.lock().unwrap().push(under);
        let busy = self.busy_deletes.load(SeqCst);
        if busy > 0 {
            self.busy_deletes.store(busy - 1, SeqCst);
            return Err(PynError::ServerBusy);
        }
        self.inner.delete_repo_with_events(id, events, audit).await
    }

    async fn owner_usage(&self, owner: &UserId) -> crate::Result<crate::Usage> {
        self.inner.owner_usage(owner).await
    }

    async fn repo_usage(&self, repo: &RepoId) -> crate::Result<crate::RepoUsage> {
        self.inner.repo_usage(repo).await
    }

    async fn repo_breakdown(&self, repo: &RepoId) -> crate::Result<crate::RepoBreakdown> {
        self.inner.repo_breakdown(repo).await
    }

    async fn author_appears(&self, author: &UserId) -> crate::Result<bool> {
        self.inner.author_appears(author).await
    }
}

const MARK_TTL: Duration = Duration::seconds(crate::access::ORG_DELETE_MARK_SECONDS);

async fn mark_now(store: &Access, org: &UserId, clock: &ManualClock) -> OrgDeleteMark {
    let now = clock.now();
    store
        .mark_org_deleting(org, now, now - MARK_TTL)
        .await
        .unwrap()
}

pub async fn the_deleting_mark_is_set_once_cleared_and_taken_over_when_stale(store: Access) {
    let acme = user("acme");
    store.create_user(&user("alice"), at(0)).await.unwrap();
    store
        .create_org(&acme, &user("alice"), at(0))
        .await
        .unwrap();
    let stale = |now: chrono::DateTime<Utc>| now - MARK_TTL;

    assert_eq!(
        store
            .mark_org_deleting(&acme, at(1), stale(at(1)))
            .await
            .unwrap(),
        OrgDeleteMark::Set
    );
    assert_eq!(
        store.account(&acme).await.unwrap().unwrap().deleting_since,
        Some(at(1))
    );
    let later = at(1) + Duration::seconds(10);
    assert_eq!(
        store
            .mark_org_deleting(&acme, later, stale(later))
            .await
            .unwrap(),
        OrgDeleteMark::Held,
        "a fresh mark is not replaced"
    );
    assert_eq!(
        store.account(&acme).await.unwrap().unwrap().deleting_since,
        Some(at(1)),
        "and keeps its time"
    );

    let expired = at(1) + MARK_TTL + Duration::seconds(1);
    assert_eq!(
        store
            .mark_org_deleting(&acme, expired, stale(expired))
            .await
            .unwrap(),
        OrgDeleteMark::Set,
        "a stale mark is taken over"
    );
    assert_eq!(
        store.account(&acme).await.unwrap().unwrap().deleting_since,
        Some(expired)
    );

    store.clear_org_deleting(&acme).await.unwrap();
    assert_eq!(
        store.account(&acme).await.unwrap().unwrap().deleting_since,
        None
    );
    assert_eq!(
        store
            .mark_org_deleting(&acme, at(2), stale(at(2)))
            .await
            .unwrap(),
        OrgDeleteMark::Set
    );

    for other in ["alice", "nobody"] {
        assert_eq!(
            store
                .mark_org_deleting(&user(other), at(2), stale(at(2)))
                .await
                .unwrap(),
            OrgDeleteMark::NotFound,
            "{other}"
        );
    }
    assert_eq!(
        store
            .account(&user("alice"))
            .await
            .unwrap()
            .unwrap()
            .deleting_since,
        None,
        "users are never marked"
    );
}

pub async fn repository_creation_cannot_slip_in_while_an_organization_is_deleted(store: Access) {
    let meta = HookedMeta::new();
    let clock = Arc::new(ManualClock::new(at(0)));
    let access = Arc::new(
        AccessService::new(
            store.clone(),
            clock.clone(),
            Arc::new(crate::MemoryLimitEvents::new()),
        )
        .with_registry(meta.clone()),
    );
    let repos = Repositories::new(
        meta.clone(),
        Arc::new(MemoryObjectStore::new()),
        Arc::new(MemoryAuditStore::new()),
        access.clone(),
        clock.clone(),
        Rules::empty(),
    );
    let (acme, alice) = (user("acme"), session("alice"));
    access.create_org(&alice, "acme").await.unwrap();

    // The create passed its mark check, then the delete marked before the insert landed.
    let (s, c, o) = (store.clone(), clock.clone(), acme.clone());
    meta.on_create(Box::new(move || {
        Box::pin(async move {
            assert_eq!(mark_now(&s, &o, &c).await, OrgDeleteMark::Set);
        })
    }));
    let err = repos
        .create(&alice, &acme, "game", None, None)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::OrgDeleting(_)), "{err}");
    assert_eq!(err.code(), "org_deleting");
    assert!(
        meta.list_repos(None).await.unwrap().is_empty(),
        "the insert is undone"
    );

    let err = repos
        .create(&alice, &acme, "game", None, None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::OrgDeleting(_)),
        "refused while marked: {err}"
    );
    assert!(meta.list_repos(None).await.unwrap().is_empty());

    // The mark outlives a crash by the fixed time only.
    clock.advance(MARK_TTL + Duration::seconds(1));
    repos
        .create(&alice, &acme, "game", None, None)
        .await
        .unwrap();
    let err = access.delete_org(&alice, &acme).await.unwrap_err();
    assert!(matches!(err, PynError::OrgNotEmpty(_)), "{err}");
    assert_eq!(
        store.account(&acme).await.unwrap().unwrap().deleting_since,
        None,
        "a delete that finds repositories clears its mark"
    );
    repos
        .create(&alice, &acme, "tools", None, None)
        .await
        .expect("creation resumes after the refused delete");
}

pub async fn a_retried_delete_finishes_an_interrupted_one_once_its_mark_is_stale(store: Access) {
    let meta = HookedMeta::new();
    let clock = Arc::new(ManualClock::new(at(0)));
    let access = AccessService::new(
        store.clone(),
        clock.clone(),
        Arc::new(crate::MemoryLimitEvents::new()),
    )
    .with_registry(meta.clone());
    let (acme, alice) = (user("acme"), session("alice"));
    access.create_org(&alice, "acme").await.unwrap();

    assert_eq!(mark_now(&store, &acme, &clock).await, OrgDeleteMark::Set);
    clock.advance(Duration::seconds(10));
    let err = access.delete_org(&alice, &acme).await.unwrap_err();
    assert!(
        matches!(err, PynError::OrgDeleting(_)),
        "a delete in flight is not doubled: {err}"
    );
    assert!(access.is_org(&acme).await.unwrap());

    clock.advance(MARK_TTL);
    access.delete_org(&alice, &acme).await.unwrap();
    assert!(!access.is_org(&acme).await.unwrap());
    assert!(store.account(&acme).await.unwrap().is_none());
}

pub async fn organization_invitations_are_recorded_accepted_expired_and_removed_with_the_organization(
    store: Access,
) {
    let acme = user("acme");
    for name in ["alice", "bob", "carol"] {
        store.create_user(&user(name), at(0)).await.unwrap();
    }
    store
        .create_org(&acme, &user("alice"), at(1))
        .await
        .unwrap();
    let invite = |name: &str, role: OrgRole, minutes: i64| OrgInvitation {
        org: acme.clone(),
        user: user(name),
        role,
        invited_by: user("alice"),
        created_at: at(2),
        expires_at: at(minutes),
    };

    assert_eq!(
        store
            .create_org_invitation(&invite("alice", OrgRole::Member, 60), None)
            .await
            .unwrap(),
        InvitationCreate::AlreadyMember
    );
    let bob = invite("bob", OrgRole::Owner, 60);
    assert_eq!(
        store.create_org_invitation(&bob, None).await.unwrap(),
        InvitationCreate::Created
    );
    assert_eq!(
        store
            .create_org_invitation(&invite("bob", OrgRole::Member, 90), None)
            .await
            .unwrap(),
        InvitationCreate::AlreadyInvited
    );
    let carol = invite("carol", OrgRole::Member, 10);
    store.create_org_invitation(&carol, None).await.unwrap();
    assert_eq!(
        store.org_invitations(&acme).await.unwrap(),
        [bob.clone(), carol.clone()]
    );
    assert_eq!(
        store.org_invitations_for(&user("bob")).await.unwrap(),
        std::slice::from_ref(&bob)
    );
    assert!(store.org_members(&acme).await.unwrap().len() == 1);

    assert!(
        store
            .take_expired_org_invitations(None, Some(&user("bob")), at(30))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .take_expired_org_invitations(Some(&acme), None, at(30))
            .await
            .unwrap(),
        std::slice::from_ref(&carol)
    );
    assert_eq!(
        store
            .accept_org_invitation(&acme, &user("carol"), at(30), None, None)
            .await
            .unwrap(),
        InvitationAccept::Missing
    );

    let capped = store
        .accept_org_invitation(&acme, &user("bob"), at(30), Some(1), None)
        .await
        .unwrap_err();
    assert!(matches!(
        capped,
        PynError::MemberLimitReached { limit: 1, .. }
    ));
    assert_eq!(
        store.org_invitations(&acme).await.unwrap(),
        std::slice::from_ref(&bob)
    );
    assert_eq!(
        store
            .accept_org_invitation(&acme, &user("bob"), at(61), None, None)
            .await
            .unwrap(),
        InvitationAccept::Missing,
        "an expired invitation cannot be accepted"
    );
    assert!(store.org_invitations(&acme).await.unwrap().is_empty());

    store.create_org_invitation(&bob, None).await.unwrap();
    assert_eq!(
        store
            .accept_org_invitation(&acme, &user("bob"), at(30), None, None)
            .await
            .unwrap(),
        InvitationAccept::Joined(OrgRole::Owner)
    );
    assert_eq!(
        store.org_role(&acme, &user("bob")).await.unwrap(),
        Some(OrgRole::Owner)
    );
    assert!(store.org_invitations(&acme).await.unwrap().is_empty());

    store.create_org_invitation(&carol, None).await.unwrap();
    assert_eq!(
        store
            .delete_org_invitation(&acme, &user("carol"))
            .await
            .unwrap(),
        Some(carol.clone())
    );
    assert_eq!(
        store
            .delete_org_invitation(&acme, &user("carol"))
            .await
            .unwrap(),
        None
    );

    store.create_org_invitation(&carol, None).await.unwrap();
    store.delete_org(&acme).await.unwrap();
    assert!(
        store
            .org_invitations_for(&user("carol"))
            .await
            .unwrap()
            .is_empty()
    );
}

pub async fn organization_members_are_added_changed_and_never_left_without_an_owner(store: Access) {
    let acme = user("acme");
    for name in ["alice", "bob", "carol"] {
        store.create_user(&user(name), at(0)).await.unwrap();
    }
    store
        .create_org(&acme, &user("alice"), at(1))
        .await
        .unwrap();
    assert_eq!(
        store.org_members(&acme).await.unwrap(),
        [(user("alice"), OrgRole::Owner)]
    );

    assert!(
        store
            .add_org_member(&acme, &user("carol"), OrgRole::Member)
            .await
            .unwrap()
    );
    assert!(
        !store
            .add_org_member(&acme, &user("carol"), OrgRole::Owner)
            .await
            .unwrap(),
        "adding twice changes nothing"
    );
    assert_eq!(
        store.org_role(&acme, &user("carol")).await.unwrap(),
        Some(OrgRole::Member)
    );
    store
        .add_org_member(&acme, &user("bob"), OrgRole::Member)
        .await
        .unwrap();
    assert_eq!(
        store.org_members(&acme).await.unwrap(),
        [
            (user("alice"), OrgRole::Owner),
            (user("bob"), OrgRole::Member),
            (user("carol"), OrgRole::Member)
        ]
    );
    assert_eq!(
        store.orgs_of(&user("bob")).await.unwrap(),
        [(acme.clone(), OrgRole::Member)]
    );
    assert!(store.org_members(&user("other")).await.unwrap().is_empty());

    assert_eq!(
        store
            .set_org_role(&acme, &user("alice"), OrgRole::Member, None)
            .await
            .unwrap(),
        OrgMemberChange::LastOwner
    );
    assert_eq!(
        store
            .remove_org_member(&acme, &user("alice"), &[])
            .await
            .unwrap(),
        OrgMemberChange::LastOwner
    );
    assert_eq!(
        store.org_role(&acme, &user("alice")).await.unwrap(),
        Some(OrgRole::Owner),
        "a refused change leaves the owner in place"
    );
    assert_eq!(
        store
            .set_org_role(&acme, &user("nobody"), OrgRole::Owner, None)
            .await
            .unwrap(),
        OrgMemberChange::NotMember
    );
    assert_eq!(
        store
            .remove_org_member(&acme, &user("nobody"), &[])
            .await
            .unwrap(),
        OrgMemberChange::NotMember
    );

    assert_eq!(
        store
            .set_org_role(&acme, &user("bob"), OrgRole::Owner, None)
            .await
            .unwrap(),
        OrgMemberChange::Done(OrgRole::Member.into())
    );
    assert_eq!(
        store
            .set_org_role(&acme, &user("alice"), OrgRole::Member, None)
            .await
            .unwrap(),
        OrgMemberChange::Done(OrgRole::Owner.into()),
        "with a second owner the first may step down"
    );
    assert_eq!(
        store
            .remove_org_member(&acme, &user("bob"), &[])
            .await
            .unwrap(),
        OrgMemberChange::LastOwner
    );
    assert_eq!(
        store
            .remove_org_member(&acme, &user("alice"), &[])
            .await
            .unwrap(),
        OrgMemberChange::Done(OrgRole::Member.into())
    );
    assert_eq!(store.org_role(&acme, &user("alice")).await.unwrap(), None);
    assert!(store.user_exists(&user("alice")).await.unwrap());
}

pub async fn removing_an_organization_member_drops_their_roles_in_the_given_repositories(
    store: Access,
) {
    let acme = user("acme");
    store.create_user(&user("alice"), at(0)).await.unwrap();
    store.create_user(&user("bob"), at(0)).await.unwrap();
    store
        .create_org(&acme, &user("alice"), at(1))
        .await
        .unwrap();
    store
        .add_org_member(&acme, &user("bob"), OrgRole::Member)
        .await
        .unwrap();
    let (game, tools, other) = (
        RepoId::new("acme/game"),
        RepoId::new("acme/tools"),
        RepoId::new("alice/own"),
    );
    for repo in [&game, &tools, &other] {
        store
            .set_role(repo, &user("bob"), Role::Writer)
            .await
            .unwrap();
    }
    store
        .set_role(&game, &user("alice"), Role::Admin)
        .await
        .unwrap();

    assert_eq!(
        store
            .remove_org_member(&acme, &user("bob"), &[game.clone(), tools.clone()])
            .await
            .unwrap(),
        OrgMemberChange::Done(OrgRole::Member.into())
    );
    assert_eq!(store.role_of(&game, &user("bob")).await.unwrap(), None);
    assert_eq!(store.role_of(&tools, &user("bob")).await.unwrap(), None);
    assert_eq!(
        store.role_of(&other, &user("bob")).await.unwrap(),
        Some(Role::Writer),
        "grants outside the organization stay"
    );
    assert_eq!(
        store.role_of(&game, &user("alice")).await.unwrap(),
        Some(Role::Admin),
        "other members keep theirs"
    );

    assert_eq!(
        store
            .remove_org_member(&acme, &user("alice"), std::slice::from_ref(&game))
            .await
            .unwrap(),
        OrgMemberChange::LastOwner
    );
    assert_eq!(
        store.role_of(&game, &user("alice")).await.unwrap(),
        Some(Role::Admin),
        "a refused removal drops no grants"
    );
}

fn team(org: &str, slug: &str) -> TeamRecord {
    TeamRecord {
        id: TeamId::new(format!("t{org}/{slug}")),
        org: user(org),
        slug: slug.to_string(),
        name: format!("Team {slug}"),
        description: String::new(),
        created_at: at(0),
    }
}

async fn org_with_members(store: &Access, org: &str, owner: &str, members: &[&str]) {
    store.create_user(&user(owner), at(0)).await.unwrap();
    store
        .create_org(&user(org), &user(owner), at(1))
        .await
        .unwrap();
    for m in members {
        store.create_user(&user(m), at(0)).await.unwrap();
        store
            .add_org_member(&user(org), &user(m), OrgRole::Member)
            .await
            .unwrap();
    }
}

pub async fn teams_hold_members_and_repository_roles_until_removed(store: Access) {
    let acme = user("acme");
    org_with_members(&store, "acme", "alice", &["bob", "carol"]).await;
    let (game, tools) = (RepoId::new("acme/game"), RepoId::new("acme/tools"));

    assert!(store.create_team(team("acme", "art")).await.unwrap());
    assert!(
        !store.create_team(team("acme", "art")).await.unwrap(),
        "a slug is unique in its organization"
    );
    assert!(store.create_team(team("acme", "eng")).await.unwrap());
    store
        .create_org(&user("other"), &user("alice"), at(1))
        .await
        .unwrap();
    assert!(
        store.create_team(team("other", "art")).await.unwrap(),
        "other organizations may reuse a slug"
    );
    let listed = store.teams(&acme).await.unwrap();
    assert_eq!(
        listed.iter().map(|t| t.slug.as_str()).collect::<Vec<_>>(),
        ["art", "eng"]
    );
    let mut renamed = team("acme", "art");
    renamed.name = "Artists".into();
    renamed.description = "pixels".into();
    assert!(store.update_team(&renamed).await.unwrap());
    assert_eq!(store.team(&acme, "art").await.unwrap(), Some(renamed));
    assert!(!store.update_team(&team("acme", "none")).await.unwrap());
    assert_eq!(store.team(&acme, "none").await.unwrap(), None);

    assert!(
        store
            .add_team_member(&acme, "art", &user("bob"))
            .await
            .unwrap()
    );
    assert!(
        !store
            .add_team_member(&acme, "art", &user("bob"))
            .await
            .unwrap(),
        "adding twice reports no change"
    );
    store
        .add_team_member(&acme, "art", &user("carol"))
        .await
        .unwrap();
    store
        .add_team_member(&acme, "eng", &user("bob"))
        .await
        .unwrap();
    assert!(
        store
            .add_team_member(&acme, "art", &user("stranger"))
            .await
            .is_err(),
        "only organization members join teams"
    );
    assert_eq!(
        store.team_members(&acme, "art").await.unwrap(),
        [user("bob"), user("carol")]
    );
    assert_eq!(
        store.teams_of(&acme, &user("bob")).await.unwrap(),
        ["art", "eng"]
    );

    assert_eq!(
        store
            .set_team_role(&game, &acme, "art", Role::Reader)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .set_team_role(&game, &acme, "art", Role::Writer)
            .await
            .unwrap(),
        Some(Role::Reader.into())
    );
    store
        .set_team_role(&game, &acme, "eng", Role::Maintainer)
        .await
        .unwrap();
    store
        .set_team_role(&tools, &acme, "art", Role::Reader)
        .await
        .unwrap();
    assert_eq!(
        store.team_grants(&game).await.unwrap(),
        [
            ("art".to_string(), Role::Writer),
            ("eng".to_string(), Role::Maintainer)
        ]
    );
    assert_eq!(
        store.team_repos(&acme, "art").await.unwrap(),
        [
            (game.clone(), Role::Writer.into()),
            (tools.clone(), Role::Reader.into())
        ]
    );
    assert_eq!(
        store.team_role_of(&game, &user("bob")).await.unwrap(),
        Some(Role::Maintainer),
        "the highest of several teams"
    );
    assert_eq!(
        store.team_role_of(&game, &user("carol")).await.unwrap(),
        Some(Role::Writer)
    );
    assert_eq!(
        store.team_role_of(&game, &user("alice")).await.unwrap(),
        None
    );
    assert_eq!(
        store.team_repos_of(&user("bob")).await.unwrap(),
        [game.clone(), tools.clone()]
    );
    assert!(
        store
            .team_repos_of(&user("alice"))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store.repos_of(&user("carol")).await.unwrap().is_empty(),
        "direct roles are listed apart from team roles"
    );

    assert!(
        store
            .remove_team_member(&acme, "eng", &user("bob"))
            .await
            .unwrap()
    );
    assert!(
        !store
            .remove_team_member(&acme, "eng", &user("bob"))
            .await
            .unwrap()
    );
    assert_eq!(
        store.team_role_of(&game, &user("bob")).await.unwrap(),
        Some(Role::Writer)
    );
    assert_eq!(
        store.remove_team_role(&game, &acme, "eng").await.unwrap(),
        Some(Role::Maintainer.into())
    );
    assert_eq!(
        store.remove_team_role(&game, &acme, "eng").await.unwrap(),
        None
    );

    store
        .remove_org_member(&acme, &user("carol"), std::slice::from_ref(&game))
        .await
        .unwrap();
    assert_eq!(
        store.team_members(&acme, "art").await.unwrap(),
        [user("bob")]
    );
    assert_eq!(
        store.team_role_of(&game, &user("carol")).await.unwrap(),
        None
    );
    assert!(
        store
            .team_repos_of(&user("carol"))
            .await
            .unwrap()
            .is_empty()
    );

    assert!(store.delete_team(&acme, "art").await.unwrap());
    assert!(!store.delete_team(&acme, "art").await.unwrap());
    assert!(store.team_grants(&game).await.unwrap().is_empty());
    assert!(store.team_members(&acme, "art").await.unwrap().is_empty());
    assert_eq!(store.team_role_of(&game, &user("bob")).await.unwrap(), None);
    assert!(
        store.team(&user("other"), "art").await.unwrap().is_some(),
        "another organization's team stays"
    );

    store.create_team(team("acme", "ops")).await.unwrap();
    store
        .add_team_member(&acme, "ops", &user("bob"))
        .await
        .unwrap();
    store
        .set_team_role(&game, &acme, "ops", Role::Admin)
        .await
        .unwrap();
    store.delete_repo_access(&game).await.unwrap();
    assert!(store.team_grants(&game).await.unwrap().is_empty());
    assert!(store.team_repos_of(&user("bob")).await.unwrap().is_empty());
    assert_eq!(
        store.team_members(&acme, "ops").await.unwrap(),
        [user("bob")],
        "forgetting a repository keeps its teams"
    );

    let tools = RepoId::new("tools");
    store
        .set_team_role(&tools, &acme, "ops", Role::Reader)
        .await
        .unwrap();
    assert!(store.delete_org(&acme).await.unwrap());
    assert!(store.teams(&acme).await.unwrap().is_empty());
    assert!(store.team_grants(&tools).await.unwrap().is_empty());
}

pub async fn reviewer_candidates_are_the_active_accounts_whose_role_grants_checkin(store: Access) {
    let meta = Arc::new(MemoryMetadataStore::new());
    let clock = Arc::new(ManualClock::new(at(0)));
    let access = Arc::new(
        AccessService::new(
            store.clone(),
            clock.clone(),
            Arc::new(crate::MemoryLimitEvents::new()),
        )
        .with_registry(meta.clone()),
    );
    let repos = Repositories::new(
        meta.clone(),
        Arc::new(MemoryObjectStore::new()),
        Arc::new(MemoryAuditStore::new()),
        access.clone(),
        clock,
        Rules::empty(),
    );
    let (acme, alice) = (user("acme"), session("alice"));
    for name in ["alice", "bob", "carol", "dora", "erin", "gone", "mallory"] {
        store.create_user(&user(name), at(0)).await.unwrap();
    }
    access.create_org(&alice, "acme").await.unwrap();
    for name in ["bob", "carol", "dora", "erin", "gone", "mallory"] {
        store
            .add_org_member(&acme, &user(name), OrgRole::Member)
            .await
            .unwrap();
    }
    let game = repos
        .create(&alice, &acme, "game", None, None)
        .await
        .unwrap()
        .id;
    let admin = access.principal(&game, &user("alice")).await.unwrap();
    access.set_base_role(&admin, &game, None).await.unwrap();
    for (slug, role, members) in [
        ("art", Role::Writer, &["carol", "gone"][..]),
        ("docs", Role::Reader, &["erin"][..]),
        ("idle", Role::Writer, &[][..]),
    ] {
        access
            .create_team(&alice, &acme, slug, None, None)
            .await
            .unwrap();
        for name in members {
            access
                .add_team_member(&alice, &acme, slug, &user(name))
                .await
                .unwrap();
        }
        access
            .set_team_access(&admin, &game, slug, role)
            .await
            .unwrap();
    }
    for (name, role) in [
        ("bob", Role::Writer),
        ("dora", Role::Maintainer),
        ("erin", Role::Reader),
    ] {
        store.set_role(&game, &user(name), role).await.unwrap();
    }
    for (name, shown, visible) in [("bob", "Robert Stone", true), ("carol", "Quartz", false)] {
        let fields = crate::profile::ProfileFields {
            display_name: Some(shown.into()),
            ..Default::default()
        };
        let visibility = crate::profile::ProfileVisibility {
            display_name: visible,
            ..Default::default()
        };
        store
            .save_profile(&user(name), &fields, Some(&visibility), at(1))
            .await
            .unwrap();
    }
    store
        .set_disabled(&user("gone"), Some((at(1), None)))
        .await
        .unwrap();

    let search = |query, team, after, limit| ReviewerSearch {
        query,
        team,
        after,
        limit,
    };
    let ask = async |who: &str, author: &str, s: ReviewerSearch<'_>| {
        access
            .reviewer_candidates(&session(who), &game, &user(author), s)
            .await
    };
    let names = |c: &ReviewerCandidates| {
        c.reviewers
            .iter()
            .map(|(u, _)| u.to_string())
            .collect::<Vec<_>>()
    };
    let slugs = |c: &ReviewerCandidates| c.teams.iter().map(|t| t.slug.clone()).collect::<Vec<_>>();

    let all = ask("bob", "dora", search(None, None, None, 50))
        .await
        .unwrap();
    assert_eq!(names(&all), ["alice", "bob", "carol"]);
    assert_eq!(slugs(&all), ["art"], "no reader team and no empty one");
    assert_eq!(all.next_after, None);
    assert_eq!(all.reviewers[2].1.fields.display_name, None);

    let first = ask("bob", "dora", search(None, None, None, 2))
        .await
        .unwrap();
    assert_eq!(names(&first), ["alice", "bob"]);
    assert_eq!(first.next_after.as_deref(), Some("bob"));
    let rest = ask("bob", "dora", search(None, None, Some("bob"), 2))
        .await
        .unwrap();
    assert_eq!(
        (names(&rest), rest.next_after),
        (vec!["carol".into()], None)
    );

    for (query, found) in [
        (" ROBERT ", vec!["bob"]),
        ("quartz", vec![]),
        ("aro", vec!["carol"]),
    ] {
        let got = ask("bob", "dora", search(Some(query), None, None, 50))
            .await
            .unwrap();
        assert_eq!(names(&got), found, "{query}");
    }
    let long = "x".repeat(65);
    let err = ask("bob", "dora", search(Some(&long), None, None, 50))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "invalid_request");

    let art = ask("bob", "dora", search(None, Some("art"), None, 50))
        .await
        .unwrap();
    assert_eq!(names(&art), ["carol"]);
    for slug in ["docs", "idle", "nothing"] {
        let err = ask("bob", "dora", search(None, Some(slug), None, 50))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "team_not_found", "{slug}");
    }

    // Someone outside the organization learns no team.
    store.create_user(&user("sam"), at(0)).await.unwrap();
    let outside = ask("sam", "dora", search(None, None, None, 50))
        .await
        .unwrap();
    assert!(outside.teams.is_empty());
    let err = ask("sam", "dora", search(None, Some("art"), None, 50))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "team_not_found");

    access
        .set_base_role(&admin, &game, Some(Role::Writer))
        .await
        .unwrap();
    let based = ask("bob", "bob", search(None, None, None, 50))
        .await
        .unwrap();
    assert_eq!(names(&based), ["alice", "carol", "dora", "erin", "mallory"]);
}

fn session(name: &str) -> Identity {
    Identity {
        user: user(name),
        credential: Credential::Session,
    }
}

fn token_identity(name: &str, permissions: &[Permission]) -> Identity {
    token_identity_of(name, name, permissions)
}

fn token_identity_of(name: &str, owner: &str, permissions: &[Permission]) -> Identity {
    Identity {
        user: user(name),
        credential: Credential::Token(TokenRecord {
            owner: user(owner),
            grants: crate::fixtures::grants_for(permissions),
            repo_access: RepoAccess::All,
            repos: Vec::new(),
            ..token("tk", name, 0)
        }),
    }
}

pub async fn a_team_slug_derived_from_its_name_is_unique_in_the_organization(store: Access) {
    let access = AccessService::new(
        store.clone(),
        Arc::new(ManualClock::new(at(0))),
        Arc::new(crate::MemoryLimitEvents::new()),
    );
    let (acme, alice) = (user("acme"), session("alice"));
    access.create_org(&alice, "acme").await.unwrap();
    let made = access
        .create_team(&alice, &acme, " Level  Design ", None, None)
        .await
        .unwrap();
    assert_eq!(
        (made.team.slug.as_str(), made.team.name.as_str()),
        ("level-design", "Level  Design")
    );
    let stored = store.team(&acme, "level-design").await.unwrap().unwrap();
    assert_eq!(stored.name, "Level  Design");
    assert!(matches!(
        access.create_team(&alice, &acme, "level DESIGN", None, None).await,
        Err(PynError::TeamExists { team, .. }) if team == "level-design"
    ));
    access
        .create_team(&alice, &acme, "Level Design", Some("ld"), None)
        .await
        .unwrap();
}

pub async fn effective_roles_resolve_across_direct_team_and_owner_grants(store: Access) {
    let meta = Arc::new(MemoryMetadataStore::new());
    let clock = Arc::new(ManualClock::new(at(0)));
    let access = AccessService::new(
        store.clone(),
        clock,
        Arc::new(crate::MemoryLimitEvents::new()),
    )
    .with_registry(meta.clone());
    let (acme, alice) = (user("acme"), session("alice"));
    access.create_org(&alice, "acme").await.unwrap();
    for name in ["bob", "carol", "dave", "erin"] {
        store.create_user(&user(name), at(0)).await.unwrap();
    }
    for name in ["bob", "carol", "dave"] {
        store
            .add_org_member(&acme, &user(name), OrgRole::Member)
            .await
            .unwrap();
    }
    let (game, tools) = (RepoId::new("acme/game"), RepoId::new("acme/tools"));
    for (id, name) in [(&game, "game"), (&tools, "tools")] {
        meta.create_repo(repo_record(id.as_str(), "acme", name))
            .await
            .unwrap();
    }
    let admin = access.principal(&game, &user("alice")).await.unwrap();
    for slug in ["art", "eng"] {
        access
            .create_team(&alice, &acme, slug, None, None)
            .await
            .unwrap();
    }
    let role = |who: &'static str, repo: &RepoId| {
        let (access, repo) = (&access, repo.clone());
        async move { access.effective_role(&repo, &user(who)).await.unwrap() }
    };

    assert_eq!(
        role("bob", &game).await,
        None,
        "membership alone grants nothing"
    );
    assert_eq!(
        role("alice", &game).await,
        Some(Role::Admin),
        "owners are admins"
    );

    access
        .set_user_role(&admin, &game, &user("bob"), Role::Reader)
        .await
        .unwrap();
    assert_eq!(role("bob", &game).await, Some(Role::Reader), "direct only");

    access
        .add_team_member(&alice, &acme, "art", &user("carol"))
        .await
        .unwrap();
    access
        .set_team_access(&admin, &game, "art", Role::Writer)
        .await
        .unwrap();
    assert_eq!(role("carol", &game).await, Some(Role::Writer), "team only");
    assert_eq!(
        role("carol", &tools).await,
        None,
        "a team grant is per repository"
    );

    access
        .add_team_member(&alice, &acme, "art", &user("bob"))
        .await
        .unwrap();
    assert_eq!(
        role("bob", &game).await,
        Some(Role::Writer),
        "the team's writer beats the direct reader"
    );
    access
        .set_user_role(&admin, &game, &user("bob"), Role::Maintainer)
        .await
        .unwrap();
    assert_eq!(
        role("bob", &game).await,
        Some(Role::Maintainer),
        "the direct maintainer beats the team's writer"
    );
    access
        .set_user_role(&admin, &game, &user("bob"), Role::Reader)
        .await
        .unwrap();

    access
        .add_team_member(&alice, &acme, "art", &user("dave"))
        .await
        .unwrap();
    access
        .add_team_member(&alice, &acme, "eng", &user("dave"))
        .await
        .unwrap();
    access
        .set_team_access(&admin, &game, "eng", Role::Maintainer)
        .await
        .unwrap();
    assert_eq!(
        role("dave", &game).await,
        Some(Role::Maintainer),
        "several teams give the highest"
    );

    let listed = access.members(&admin, &game).await.unwrap();
    let member = |name: &str, role, source| RepoMember {
        user: user(name),
        role,
        source,
    };
    assert_eq!(
        listed,
        [
            member("alice", Role::Admin, RoleSource::OrgOwner),
            member("bob", Role::Writer, RoleSource::Team),
            member("carol", Role::Writer, RoleSource::Team),
            member("dave", Role::Maintainer, RoleSource::Team),
        ]
    );
    access
        .set_user_role(&admin, &game, &user("carol"), Role::Writer)
        .await
        .unwrap();
    assert_eq!(
        access.members(&admin, &game).await.unwrap()[2],
        member("carol", Role::Writer, RoleSource::Direct),
        "a tie goes to the direct grant"
    );

    assert_eq!(
        access.repos_of(&user("carol")).await.unwrap(),
        std::slice::from_ref(&game)
    );
    assert_eq!(access.repos_of(&user("erin")).await.unwrap(), []);
    assert_eq!(
        access.repos_of(&user("alice")).await.unwrap(),
        [game.clone(), tools.clone()]
    );

    let token = token_identity_of(
        "dave",
        "acme",
        &[
            Permission::Read,
            Permission::Lock,
            Permission::ForceUnlock,
            Permission::ManageUsers,
        ],
    );
    let capped = access.principal_in(&game, &token).await.unwrap();
    assert_eq!(
        capped.permissions,
        [Permission::Read, Permission::Lock, Permission::ForceUnlock].into(),
        "a token gets only what the team role and the token share"
    );
    assert!(
        access
            .principal_in(&tools, &token)
            .await
            .unwrap()
            .permissions
            .is_empty()
    );

    let writer_actor = access.principal(&game, &user("carol")).await.unwrap();
    assert!(
        access
            .set_team_access(&writer_actor, &game, "art", Role::Maintainer)
            .await
            .is_err(),
        "nobody grants a role above their own"
    );
    let reach = Principal {
        user: user("carol"),
        permissions: [
            Permission::ManageUsers,
            Permission::Read,
            Permission::Lock,
            Permission::Checkin,
        ]
        .into(),
        email: None,
        acting_admin: None,
        outsider: false,
        narrowed: false,
        agent: None,
    };
    assert!(matches!(
        access
            .set_team_access(&reach, &game, "eng", Role::Maintainer)
            .await,
        Err(PynError::Forbidden(_))
    ));
    access
        .set_team_access(&reach, &game, "art", Role::Reader)
        .await
        .unwrap();
    assert_eq!(role("bob", &game).await, Some(Role::Reader));
    access
        .set_team_access(&admin, &game, "art", Role::Writer)
        .await
        .unwrap();

    access
        .remove_team_member(&alice, &acme, "eng", &user("dave"))
        .await
        .unwrap();
    assert_eq!(
        role("dave", &game).await,
        Some(Role::Writer),
        "leaving a team drops its grant"
    );
    access
        .remove_team_access(&admin, &game, "art")
        .await
        .unwrap();
    assert_eq!(
        role("carol", &game).await,
        Some(Role::Writer),
        "carol's direct grant remains"
    );
    assert_eq!(
        role("bob", &game).await,
        Some(Role::Reader),
        "bob falls back to the direct grant"
    );
    assert_eq!(role("dave", &game).await, None);
    access.delete_team(&alice, &acme, "eng").await.unwrap();
    assert!(access.repo_teams(&admin, &game).await.unwrap().is_empty());

    access
        .set_team_access(&admin, &game, "art", Role::Writer)
        .await
        .unwrap();
    access
        .add_team_member(&alice, &acme, "art", &user("dave"))
        .await
        .unwrap();
    access
        .remove_org_member(&alice, &acme, &user("dave"))
        .await
        .unwrap();
    assert_eq!(
        role("dave", &game).await,
        None,
        "leaving the organization drops team access"
    );
    assert_eq!(access.repos_of(&user("dave")).await.unwrap(), []);

    store
        .add_org_member(&acme, &user("erin"), OrgRole::Owner)
        .await
        .unwrap();
    assert_eq!(role("erin", &tools).await, Some(Role::Admin));
    access
        .add_team_member(&alice, &acme, "art", &user("erin"))
        .await
        .unwrap();
    access
        .set_org_member_role(&alice, &acme, &user("erin"), OrgRole::Member)
        .await
        .unwrap();
    assert_eq!(
        role("erin", &tools).await,
        None,
        "a demoted owner loses the implicit admin"
    );
    assert_eq!(
        role("erin", &game).await,
        Some(Role::Writer),
        "and keeps what a team gives"
    );
    assert_eq!(
        access.repos_of(&user("erin")).await.unwrap(),
        std::slice::from_ref(&game)
    );
}

fn invite(id: &str, created: i64, expires: i64) -> InviteRecord {
    InviteRecord {
        id: InviteId(id.to_string()),
        secret_hash: "11".repeat(32),
        repo: RepoId::new("game"),
        role: Role::Writer,
        created_by: user("alice"),
        created_at: at(created),
        expires_at: at(expires),
        used_at: None,
        used_by: None,
        revoked_at: None,
    }
}

pub async fn invitations_are_single_use_expire_and_can_be_revoked(store: Access) {
    store.ensure_user(&user("alice"), at(0)).await.unwrap();
    for (id, created, expires) in [
        ("aaaaaaaaaaaa", 1, 60),
        ("bbbbbbbbbbbb", 5, 60),
        ("cccccccccccc", 3, 10),
    ] {
        store
            .create_invite(invite(id, created, expires), None)
            .await
            .unwrap();
    }
    let ids: Vec<_> = store
        .list_invites(&RepoId::new("game"))
        .await
        .unwrap()
        .into_iter()
        .map(|i| i.id.0)
        .collect();
    assert_eq!(
        ids,
        ["bbbbbbbbbbbb", "cccccccccccc", "aaaaaaaaaaaa"],
        "newest first"
    );
    assert!(
        store
            .list_invites(&RepoId::new("other"))
            .await
            .unwrap()
            .is_empty()
    );

    let a = InviteId("aaaaaaaaaaaa".into());
    assert!(store.use_invite(&a, &user("bob"), at(20)).await.unwrap());
    assert!(
        !store.use_invite(&a, &user("carol"), at(21)).await.unwrap(),
        "single use"
    );
    let used = store.get_invite(&a).await.unwrap().unwrap();
    assert_eq!(
        (used.used_at, used.used_by),
        (Some(at(20)), Some(user("bob")))
    );

    let expired = InviteId("cccccccccccc".into());
    assert!(
        !store
            .use_invite(&expired, &user("bob"), at(11))
            .await
            .unwrap(),
        "expired"
    );

    let b = InviteId("bbbbbbbbbbbb".into());
    assert!(store.revoke_invite(&b, at(30)).await.unwrap());
    assert!(store.revoke_invite(&b, at(40)).await.unwrap());
    assert_eq!(
        store.get_invite(&b).await.unwrap().unwrap().revoked_at,
        Some(at(30))
    );
    assert!(
        !store.use_invite(&b, &user("bob"), at(31)).await.unwrap(),
        "revoked"
    );
    assert!(
        !store
            .revoke_invite(&InviteId("ffffffffffff".into()), at(1))
            .await
            .unwrap()
    );
    assert!(
        store
            .get_invite(&InviteId("ffffffffffff".into()))
            .await
            .unwrap()
            .is_none()
    );
}

fn server_invitation(id: &str, created: i64, expires: i64) -> ServerInvitation {
    ServerInvitation {
        id: InviteId(id.to_string()),
        secret_hash: "22".repeat(32),
        email: None,
        grant: None,
        org_id: None,
        created_by: user("alice"),
        created_at: at(created),
        expires_at: at(expires),
        used_at: None,
        used_by: None,
        revoked_at: None,
    }
}

pub async fn a_creator_cannot_hold_more_invitations_than_the_cap(store: Access) {
    store.ensure_user(&user("alice"), at(0)).await.unwrap();
    store.ensure_user(&user("bob"), at(0)).await.unwrap();
    let put = async |id: &str, creator: &str, created: i64, expires: i64| {
        let mut i = invite(id, created, expires);
        i.created_by = user(creator);
        store.create_invite(i, Some(2)).await.unwrap()
    };
    assert!(put("aaaaaaaaaaaa", "alice", 1, 600).await);
    assert!(put("bbbbbbbbbbbb", "alice", 2, 10).await);
    assert!(!put("cccccccccccc", "alice", 3, 600).await, "at the cap");
    assert!(put("dddddddddddd", "bob", 3, 600).await, "per creator");
    assert!(
        put("cccccccccccc", "alice", 20, 600).await,
        "an expired code frees its place"
    );
    assert!(!put("eeeeeeeeeeee", "alice", 21, 600).await);
    assert!(
        store
            .revoke_invite(&InviteId("cccccccccccc".into()), at(22))
            .await
            .unwrap()
    );
    assert!(
        put("eeeeeeeeeeee", "alice", 23, 600).await,
        "so does revoking"
    );
    assert!(
        store
            .use_invite(&InviteId("aaaaaaaaaaaa".into()), &user("bob"), at(24))
            .await
            .unwrap()
    );
    assert!(put("ffffffffffff", "alice", 700, 900).await);
    assert!(
        !put("999999999999", "alice", 701, 900).await,
        "a used code still counts after it expires"
    );
}

pub async fn server_invitations_are_single_use_expire_and_can_be_revoked(store: Access) {
    let mut with_repo = server_invitation("aaaaaaaaaaaa", 1, 60);
    with_repo.email = Some("bob@example.com".into());
    with_repo.grant = Some(InvitationGrant::Repository {
        repo: RepoId::new("game"),
        role: Role::Writer,
    });
    let mut with_org = server_invitation("bbbbbbbbbbbb", 5, 60);
    with_org.grant = Some(InvitationGrant::Organization {
        org: user("studio"),
        role: OrgRole::Member,
    });
    for i in [
        with_repo.clone(),
        with_org.clone(),
        server_invitation("cccccccccccc", 3, 10),
    ] {
        store.create_server_invitation(i, None).await.unwrap();
    }
    let listed = store.list_server_invitations().await.unwrap();
    let ids: Vec<_> = listed.iter().map(|i| i.id.0.as_str()).collect();
    assert_eq!(ids, ["bbbbbbbbbbbb", "cccccccccccc", "aaaaaaaaaaaa"]);
    assert_eq!(listed[0], with_org);
    assert_eq!(listed[2], with_repo);

    let a = InviteId("aaaaaaaaaaaa".into());
    assert!(
        store
            .use_server_invitation(&a, &user("bob"), at(20))
            .await
            .unwrap()
    );
    assert!(
        !store
            .use_server_invitation(&a, &user("carol"), at(21))
            .await
            .unwrap(),
        "single use"
    );
    let used = store.get_server_invitation(&a).await.unwrap().unwrap();
    assert_eq!(
        (used.used_at, used.used_by),
        (Some(at(20)), Some(user("bob")))
    );

    let expired = InviteId("cccccccccccc".into());
    assert!(
        !store
            .use_server_invitation(&expired, &user("bob"), at(11))
            .await
            .unwrap(),
        "expired"
    );

    let b = InviteId("bbbbbbbbbbbb".into());
    assert!(store.revoke_server_invitation(&b, at(30)).await.unwrap());
    assert!(store.revoke_server_invitation(&b, at(40)).await.unwrap());
    assert_eq!(
        store
            .get_server_invitation(&b)
            .await
            .unwrap()
            .unwrap()
            .revoked_at,
        Some(at(30))
    );
    assert!(
        !store
            .use_server_invitation(&b, &user("bob"), at(31))
            .await
            .unwrap(),
        "revoked"
    );
    let missing = InviteId("ffffffffffff".into());
    assert!(
        !store
            .revoke_server_invitation(&missing, at(1))
            .await
            .unwrap()
    );
    assert!(
        store
            .get_server_invitation(&missing)
            .await
            .unwrap()
            .is_none()
    );
}

pub async fn a_password_change_mark_is_set_cleared_and_defaults_off(store: Access) {
    store.ensure_user(&user("alice"), at(0)).await.unwrap();
    assert!(
        !store
            .password_change_required(&user("alice"))
            .await
            .unwrap()
    );
    store
        .set_password_change_required(&user("alice"), true)
        .await
        .unwrap();
    assert!(
        store
            .password_change_required(&user("alice"))
            .await
            .unwrap()
    );
    store
        .set_password_change_required(&user("alice"), false)
        .await
        .unwrap();
    assert!(
        !store
            .password_change_required(&user("alice"))
            .await
            .unwrap()
    );
    assert!(
        !store
            .password_change_required(&user("nobody"))
            .await
            .unwrap()
    );
}

fn ssh_key(id: &str, owner: &str, fingerprint: &str, created: i64) -> SshKeyRecord {
    SshKeyRecord {
        id: id.to_string(),
        user: user(owner),
        title: format!("key {id}"),
        algorithm: "ssh-ed25519".into(),
        public_key: format!("ssh-ed25519 AAAA{id}"),
        fingerprint: fingerprint.to_string(),
        created_at: at(created),
        last_used_at: None,
    }
}

pub async fn sessions_are_found_deleted_and_swept_when_expired(store: Access) {
    store.ensure_user(&user("alice"), at(0)).await.unwrap();
    let session = |hash: &str, expires: i64| SessionRecord {
        id_hash: hash.to_string(),
        user: user("alice"),
        csrf_token: format!("csrf-{hash}"),
        created_at: at(0),
        expires_at: at(expires),
        last_used_at: at(0),
    };
    store.create_session(session("one", 10)).await.unwrap();
    store.create_session(session("two", 20)).await.unwrap();

    assert_eq!(
        store.get_session("one").await.unwrap(),
        Some(session("one", 10))
    );
    assert!(store.get_session("nope").await.unwrap().is_none());

    store.delete_expired_sessions(at(10)).await.unwrap();
    assert!(store.get_session("one").await.unwrap().is_none(), "expired");
    assert!(store.get_session("two").await.unwrap().is_some());

    assert!(store.delete_session("two").await.unwrap());
    assert!(!store.delete_session("two").await.unwrap());
}

pub async fn revoking_everything_ends_sessions_and_sign_ins_and_tokens_only_when_asked(
    store: Access,
) {
    for name in ["alice", "bob"] {
        store.ensure_user(&user(name), at(0)).await.unwrap();
    }
    store
        .create_session(SessionRecord {
            id_hash: "one".into(),
            user: user("alice"),
            csrf_token: "csrf".into(),
            created_at: at(0),
            expires_at: at(100),
            last_used_at: at(0),
        })
        .await
        .unwrap();
    let signed_in = TokenRecord {
        sign_in: true,
        ..token("aaaaaaaaaaaa", "alice", 1)
    };
    let created = token("bbbbbbbbbbbb", "bob", 1);
    store.create_token(signed_in.clone()).await.unwrap();
    store.create_token(created.clone()).await.unwrap();
    store
        .create_server_invitation(server_invitation("cccccccccccc", 0, 100), None)
        .await
        .unwrap();
    store
        .create_invite(invite("dddddddddddd", 0, 100), None)
        .await
        .unwrap();
    let acme = user("acme");
    store
        .create_org(&acme, &user("alice"), at(0))
        .await
        .unwrap();
    store
        .create_org_invitation(
            &OrgInvitation {
                org: acme.clone(),
                user: user("bob"),
                role: OrgRole::Member,
                invited_by: user("alice"),
                created_at: at(0),
                expires_at: at(100),
            },
            None,
        )
        .await
        .unwrap();
    assert!(
        store
            .create_service_credential(ServiceCredentialRecord {
                created_by: user("alice"),
                ..service_credential("eeeeeeeeeeee", "billing", 0)
            })
            .await
            .unwrap()
    );
    store
        .put_verification(verification("link", "alice", 100))
        .await
        .unwrap();
    store
        .put_password_reset(verification("reset", "alice", 100))
        .await
        .unwrap();
    store.put_oidc_flow(flow("state", 100)).await.unwrap();
    store
        .put_challenge(crate::two_factor::ChallengeRecord {
            id: "challenge".into(),
            user: Some(user("alice")),
            purpose: crate::two_factor::ChallengePurpose::Verify,
            challenge: vec![1],
            expires_at: at(100),
        })
        .await
        .unwrap();
    store
        .mark_fresh("session:one", &user("alice"), at(100), at(0))
        .await
        .unwrap();
    assert_eq!(store.device_generation().await.unwrap(), None);

    let mut revoke = crate::RevokeAll {
        now: at(5),
        include_tokens: false,
        device_generation: "first".into(),
        notice: "everything ended".into(),
    };
    let done = store.revoke_all(&revoke).await.unwrap();
    assert_eq!(
        done,
        crate::Revoked {
            web_sessions: 1,
            sign_in_tokens: 1,
            invitations: 3,
            verification_links: 1,
            ..crate::Revoked::default()
        }
    );
    assert!(store.get_session("one").await.unwrap().is_none());
    assert!(store.org_invitations(&acme).await.unwrap().is_empty());
    assert!(store.take_verification("link").await.unwrap().is_none());
    assert!(store.take_password_reset("reset").await.unwrap().is_none());
    assert!(store.take_oidc_flow("state").await.unwrap().is_none());
    let challenge = store.take_challenge("challenge", at(6)).await.unwrap();
    assert!(challenge.is_none());
    assert!(store.fresh_until("session:one").await.unwrap().is_none());
    let revoked_at = async |id: &TokenId| store.get_token(id).await.unwrap().unwrap().revoked_at;
    assert_eq!(revoked_at(&signed_in.id).await, Some(at(5)));
    assert_eq!(revoked_at(&created.id).await, None);
    assert_eq!(
        store.device_generation().await.unwrap().as_deref(),
        Some("first")
    );

    revoke.now = at(6);
    revoke.include_tokens = true;
    revoke.device_generation = "second".into();
    let done = store.revoke_all(&revoke).await.unwrap();
    assert_eq!(
        done,
        crate::Revoked {
            tokens: 1,
            service_credentials: 1,
            ..crate::Revoked::default()
        }
    );
    assert_eq!(revoked_at(&signed_in.id).await, Some(at(5)));
    assert_eq!(revoked_at(&created.id).await, Some(at(6)));
    assert_eq!(
        store.device_generation().await.unwrap().as_deref(),
        Some("second")
    );
    for name in ["alice", "bob"] {
        let notices = store.notices_of(&user(name)).await.unwrap();
        assert_eq!(notices.len(), 1, "one notice, not one per revocation");
        assert_eq!(notices[0].kind, "sessions_revoked");
        assert_eq!(notices[0].created_at, at(6));
    }
}

pub async fn a_credential_is_stored_only_while_the_one_that_asked_still_works(store: Access) {
    use crate::CredentialInsert::{Created, CreatorEnded, NameTaken};
    store.ensure_user(&user("alice"), at(0)).await.unwrap();
    let signed_in = TokenRecord {
        sign_in: true,
        ..token("aaaaaaaaaaaa", "alice", 1)
    };
    store.create_token(signed_in.clone()).await.unwrap();
    let key = format!("token:{}", signed_in.id);
    let made = token("bbbbbbbbbbbb", "alice", 2);
    let service = |id: &str, name: &str| ServiceCredentialRecord {
        created_by: user("alice"),
        ..service_credential(id, name, 2)
    };
    let billing = service("cccccccccccc", "billing");
    assert_eq!(store.create_token_from(made, &key).await.unwrap(), Created);
    for (id, outcome) in [("cccccccccccc", Created), ("dddddddddddd", NameTaken)] {
        let record = service(id, &billing.name);
        let got = store.create_service_credential_from(record, &key).await;
        assert_eq!(got.unwrap(), outcome);
    }

    store.revoke_token(&signed_in.id, at(3)).await.unwrap();
    for key in [key.as_str(), "session:gone", "nonsense"] {
        let late = token("eeeeeeeeeeee", "alice", 4);
        let got = store.create_token_from(late.clone(), key).await.unwrap();
        assert_eq!(got, CreatorEnded, "{key}");
        assert!(store.get_token(&late.id).await.unwrap().is_none());
        let record = service("ffffffffffff", "late");
        let got = store.create_service_credential_from(record, key).await;
        assert_eq!(got.unwrap(), CreatorEnded, "{key}");
    }
    assert_eq!(store.list_service_credentials().await.unwrap().len(), 1);
}

/// Day settings past the calendar saturate expiries at `DateTime::MAX_UTC`; a store keeps that value
/// (to the microsecond, as Postgres does).
pub async fn expiries_saturated_at_the_calendar_end_are_stored_and_still_live(store: Access) {
    let end = chrono::DateTime::<Utc>::MAX_UTC;
    let kept = |t: chrono::DateTime<Utc>| end - t < Duration::microseconds(1);
    let acme = user("acme");
    for name in ["alice", "bob"] {
        store.create_user(&user(name), at(0)).await.unwrap();
    }
    store
        .create_org(&acme, &user("alice"), at(1))
        .await
        .unwrap();
    let session = SessionRecord {
        id_hash: "forever".into(),
        user: user("alice"),
        csrf_token: "csrf".into(),
        created_at: at(0),
        expires_at: end,
        last_used_at: at(0),
    };
    store.create_session(session.clone()).await.unwrap();
    store.delete_expired_sessions(at(10)).await.unwrap();
    let got = store.get_session("forever").await.unwrap().unwrap();
    assert!(kept(got.expires_at));
    assert_eq!(got.user, session.user);

    let invitation = OrgInvitation {
        org: acme.clone(),
        user: user("bob"),
        role: OrgRole::Member,
        invited_by: user("alice"),
        created_at: at(2),
        expires_at: end,
    };
    assert_eq!(
        store
            .create_org_invitation(&invitation, None)
            .await
            .unwrap(),
        InvitationCreate::Created
    );
    assert!(
        store
            .take_expired_org_invitations(Some(&acme), None, at(30))
            .await
            .unwrap()
            .is_empty()
    );
    let got = store.org_invitations(&acme).await.unwrap();
    assert_eq!(got.len(), 1);
    assert!(
        got.iter()
            .all(|i| i.user == invitation.user && kept(i.expires_at))
    );
}

pub async fn ssh_keys_are_unique_across_accounts_and_can_be_found_and_deleted(store: Access) {
    for u in ["alice", "bob"] {
        store.ensure_user(&user(u), at(0)).await.unwrap();
    }
    assert!(
        store
            .add_ssh_key(ssh_key("aaaaaaaaaaaa", "alice", "SHA256:one", 1))
            .await
            .unwrap()
    );
    assert!(
        store
            .add_ssh_key(ssh_key("bbbbbbbbbbbb", "alice", "SHA256:two", 5))
            .await
            .unwrap()
    );
    assert!(
        !store
            .add_ssh_key(ssh_key("cccccccccccc", "bob", "SHA256:one", 6))
            .await
            .unwrap(),
        "another account's key"
    );
    assert!(
        !store
            .add_ssh_key(ssh_key("dddddddddddd", "alice", "SHA256:one", 7))
            .await
            .unwrap(),
        "the same key twice"
    );

    let ids: Vec<_> = store
        .list_ssh_keys(&user("alice"))
        .await
        .unwrap()
        .into_iter()
        .map(|k| k.id)
        .collect();
    assert_eq!(ids, ["bbbbbbbbbbbb", "aaaaaaaaaaaa"], "newest first");
    assert!(store.list_ssh_keys(&user("bob")).await.unwrap().is_empty());

    let found = store.find_ssh_key("SHA256:one").await.unwrap().unwrap();
    assert_eq!((found.user, found.last_used_at), (user("alice"), None));
    store.touch_ssh_key("SHA256:one", at(30)).await.unwrap();
    assert_eq!(
        store
            .find_ssh_key("SHA256:one")
            .await
            .unwrap()
            .unwrap()
            .last_used_at,
        Some(at(30))
    );
    assert!(store.find_ssh_key("SHA256:nope").await.unwrap().is_none());

    assert!(
        !store
            .delete_ssh_key(&user("bob"), "aaaaaaaaaaaa")
            .await
            .unwrap(),
        "not bob's key"
    );
    assert!(
        store
            .delete_ssh_key(&user("alice"), "aaaaaaaaaaaa")
            .await
            .unwrap()
    );
    assert!(
        !store
            .delete_ssh_key(&user("alice"), "aaaaaaaaaaaa")
            .await
            .unwrap()
    );
    assert!(store.find_ssh_key("SHA256:one").await.unwrap().is_none());
    assert!(
        store
            .add_ssh_key(ssh_key("eeeeeeeeeeee", "bob", "SHA256:one", 40))
            .await
            .unwrap(),
        "a removed key can be linked again"
    );
}

pub async fn repos_of_lists_a_users_roles_and_forgetting_a_repo_clears_its_access(store: Access) {
    let (game, other) = (RepoId::new("game"), RepoId::new("other"));
    for u in ["alice", "bob"] {
        store.ensure_user(&user(u), at(0)).await.unwrap();
    }
    store
        .set_role(&game, &user("alice"), Role::Admin)
        .await
        .unwrap();
    store
        .set_role(&other, &user("alice"), Role::Reader)
        .await
        .unwrap();
    store
        .set_role(&game, &user("bob"), Role::Writer)
        .await
        .unwrap();
    store
        .set_role_permissions(
            &game,
            Role::Writer,
            RoleDefinitions::defaults().get(Role::Writer),
            [Permission::Read].into(),
        )
        .await
        .unwrap();
    store
        .create_invite(invite("aaaaaaaaaaaa", 1, 60), None)
        .await
        .unwrap();

    assert_eq!(
        store.repos_of(&user("alice")).await.unwrap(),
        [game.clone(), other.clone()]
    );
    assert_eq!(
        store.repos_of(&user("bob")).await.unwrap(),
        std::slice::from_ref(&game)
    );

    store.delete_repo_access(&game).await.unwrap();
    assert!(store.members(&game).await.unwrap().is_empty());
    assert_eq!(
        store.repos_of(&user("alice")).await.unwrap(),
        std::slice::from_ref(&other)
    );
    assert!(store.repos_of(&user("bob")).await.unwrap().is_empty());
    assert_eq!(
        store.role_definitions(&game).await.unwrap(),
        RoleDefinitions::defaults()
    );
    assert!(store.list_invites(&game).await.unwrap().is_empty());
    assert_eq!(store.members(&other).await.unwrap().len(), 1);
}

fn new_account(name: &str, email: &str, minute: i64) -> NewAccount {
    NewAccount {
        id: AccountId::generate(AccountKind::User).unwrap(),
        user: user(name),
        email: Some(email.to_string()),
        password_hash: format!("hash-{name}"),
        signup: SignupStage::PendingVerification,
        created_at: at(minute),
    }
}

pub async fn self_registered_accounts_start_pending_and_keep_their_password(store: Access) {
    assert!(
        store
            .create_account(new_account("alice", "a@example.org", 0))
            .await
            .unwrap()
    );
    assert!(
        !store
            .create_account(new_account("alice", "other@example.org", 1))
            .await
            .unwrap(),
        "a name can be taken once"
    );
    let account = store.account(&user("alice")).await.unwrap().unwrap();
    assert_eq!(account.email.as_deref(), Some("a@example.org"));
    assert_eq!(account.status(), AccountStatus::PendingVerification);
    assert!(account.email_verified_at.is_none() && !account.is_admin);
    assert_eq!(
        store
            .password_hash(&user("alice"))
            .await
            .unwrap()
            .as_deref(),
        Some("hash-alice")
    );
    assert!(store.account(&user("nobody")).await.unwrap().is_none());

    store.ensure_user(&user("bob"), at(2)).await.unwrap();
    let bob = store.account(&user("bob")).await.unwrap().unwrap();
    assert_eq!(bob.status(), AccountStatus::Active);
    assert!(bob.email.is_none());
}

pub async fn every_account_creation_path_stores_a_distinct_stable_id(store: Access) {
    use crate::ExternalCreate;
    let id_of = |name: &'static str| {
        let store = store.clone();
        async move { store.account(&user(name)).await.unwrap().unwrap().id }
    };
    store.create_user(&user("plain"), at(0)).await.unwrap();
    store
        .create_account(new_account("registered", "r@example.org", 1))
        .await
        .unwrap();
    store.ensure_user(&user("ensured"), at(2)).await.unwrap();
    assert_eq!(
        store
            .create_external_account(external("external", None, "sub-e"))
            .await
            .unwrap(),
        ExternalCreate::Created
    );
    store
        .create_org(&user("acme"), &user("plain"), at(3))
        .await
        .unwrap();
    let names = ["plain", "registered", "ensured", "external", "acme"];
    let mut ids = Vec::new();
    for name in names {
        ids.push(id_of(name).await);
    }
    for (name, id) in names.iter().zip(&ids) {
        let prefix = if *name == "acme" { 'o' } else { 'u' };
        assert!(id.as_str().starts_with(prefix), "{name}: {id}");
        assert_eq!(id.as_str().len(), 25, "{name}: {id}");
    }
    let distinct: std::collections::BTreeSet<_> = ids.iter().collect();
    assert_eq!(distinct.len(), names.len());

    store.ensure_user(&user("ensured"), at(9)).await.unwrap();
    assert!(!store.create_user(&user("plain"), at(9)).await.unwrap());
    assert!(
        !store
            .create_org(&user("acme"), &user("plain"), at(9))
            .await
            .unwrap()
    );
    for (name, id) in names.iter().zip(&ids) {
        assert_eq!(&id_of(name).await, id, "{name} keeps its id");
    }

    let given = AccountId::new("ugiven000000000000000000");
    store
        .create_user_with_events(&user("given"), &given, at(4), &[])
        .await
        .unwrap();
    assert_eq!(id_of("given").await, given);
}

pub async fn an_organization_recreated_under_a_deleted_name_gets_a_new_id(store: Access) {
    store.create_user(&user("alice"), at(0)).await.unwrap();
    assert!(
        store
            .create_org(&user("acme"), &user("alice"), at(1))
            .await
            .unwrap()
    );
    let first = store.account(&user("acme")).await.unwrap().unwrap().id;
    assert!(store.delete_org(&user("acme")).await.unwrap());
    assert!(store.account(&user("acme")).await.unwrap().is_none());
    assert!(
        store
            .create_org(&user("acme"), &user("alice"), at(2))
            .await
            .unwrap()
    );
    let second = store.account(&user("acme")).await.unwrap().unwrap().id;
    assert_ne!(first, second);
}

pub async fn setup_stores_the_administrators_id(store: Access) {
    let admin = new_account("root", "root@example.org", 0);
    let id = admin.id.clone();
    let settings = ServerSettings {
        initialised_at: at(0),
        server_name: None,
        public_url: None,
        registration: None,
        access_mode: AccessMode::Private,
        two_factor: None,
    };
    assert!(store.complete_setup(admin, settings).await.unwrap());
    assert_eq!(store.account(&user("root")).await.unwrap().unwrap().id, id);
}

pub async fn setup_runs_once_and_creates_the_administrator_with_its_settings(store: Access) {
    assert!(store.server_settings().await.unwrap().is_none());
    let settings = ServerSettings {
        initialised_at: at(0),
        server_name: Some("Studio".into()),
        public_url: Some("https://pyn.example".into()),
        registration: Some(RegistrationMode::Closed),
        access_mode: AccessMode::Public,
        two_factor: None,
    };
    let mut admin = new_account("root", "root@example.org", 0);
    admin.signup = SignupStage::Complete;
    assert!(
        store
            .complete_setup(admin.clone(), settings.clone())
            .await
            .unwrap()
    );
    assert_eq!(store.server_settings().await.unwrap(), Some(settings));
    let account = store.account(&user("root")).await.unwrap().unwrap();
    assert!(account.is_admin);
    assert_eq!(account.status(), AccountStatus::Active);
    assert_eq!(
        store.password_hash(&user("root")).await.unwrap().as_deref(),
        Some("hash-root")
    );

    let other = ServerSettings {
        initialised_at: at(1),
        server_name: None,
        public_url: None,
        registration: None,
        access_mode: AccessMode::Private,
        two_factor: None,
    };
    let mut second = new_account("second", "second@example.org", 1);
    second.signup = SignupStage::Complete;
    assert!(!store.complete_setup(second, other).await.unwrap());
    assert!(store.account(&user("second")).await.unwrap().is_none());
    assert_eq!(
        store
            .server_settings()
            .await
            .unwrap()
            .unwrap()
            .server_name
            .as_deref(),
        Some("Studio")
    );
}

pub async fn the_access_mode_is_stored_with_setup_and_changes_after_it(store: Access) {
    let set = |mode| store.set_access_mode(mode);
    assert_eq!(set(AccessMode::Public).await.unwrap(), None);
    let settings = ServerSettings {
        initialised_at: at(0),
        server_name: None,
        public_url: None,
        registration: None,
        access_mode: AccessMode::Private,
        two_factor: None,
    };
    assert!(
        store
            .complete_setup(new_account("root", "root@example.org", 0), settings)
            .await
            .unwrap()
    );
    let mode = || async { store.server_settings().await.unwrap().unwrap().access_mode };
    assert_eq!(mode().await, AccessMode::Private);
    assert_eq!(
        set(AccessMode::Public).await.unwrap(),
        Some(AccessMode::Private)
    );
    assert_eq!(mode().await, AccessMode::Public);
    assert_eq!(
        set(AccessMode::Public).await.unwrap(),
        Some(AccessMode::Public)
    );
    assert_eq!(
        set(AccessMode::Private).await.unwrap(),
        Some(AccessMode::Public)
    );
    assert_eq!(mode().await, AccessMode::Private);
}

pub async fn a_change_of_registration_mode_returns_the_stored_one_it_replaced(store: Access) {
    let set = |mode| store.set_registration_mode(mode);
    assert_eq!(set(RegistrationMode::Open).await.unwrap(), None);
    let settings = ServerSettings {
        initialised_at: at(0),
        server_name: None,
        public_url: None,
        registration: None,
        access_mode: AccessMode::Private,
        two_factor: None,
    };
    assert!(
        store
            .complete_setup(new_account("root", "root@example.org", 0), settings)
            .await
            .unwrap()
    );
    assert_eq!(set(RegistrationMode::Closed).await.unwrap(), Some(None));
    assert_eq!(
        set(RegistrationMode::InviteOnly).await.unwrap(),
        Some(Some(RegistrationMode::Closed))
    );
    let stored = store.server_settings().await.unwrap().unwrap();
    assert_eq!(stored.registration, Some(RegistrationMode::InviteOnly));
    assert_eq!(stored.access_mode, AccessMode::Private);
}

pub async fn a_setup_that_fails_leaves_the_server_uninitialised(store: Access) {
    store.ensure_user(&user("root"), at(0)).await.unwrap();
    let settings = ServerSettings {
        initialised_at: at(1),
        server_name: None,
        public_url: None,
        registration: None,
        access_mode: AccessMode::Private,
        two_factor: None,
    };
    let err = store
        .complete_setup(new_account("root", "root@example.org", 1), settings)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::UserExists(_)));
    assert!(store.server_settings().await.unwrap().is_none());
}

pub async fn a_verified_address_belongs_to_one_account(store: Access) {
    for (name, minute) in [("alice", 0), ("bob", 1)] {
        store
            .create_account(new_account(name, "same@example.org", minute))
            .await
            .unwrap();
    }
    assert_eq!(
        store
            .pending_by_email("same@example.org")
            .await
            .unwrap()
            .len(),
        2,
        "unverified addresses can repeat"
    );
    assert!(
        store
            .verified_email_owner("same@example.org")
            .await
            .unwrap()
            .is_none()
    );

    assert!(
        store
            .complete_verification(&user("alice"), SignupStage::Complete, at(5))
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .verified_email_owner("same@example.org")
            .await
            .unwrap(),
        Some(user("alice"))
    );
    let alice = store.account(&user("alice")).await.unwrap().unwrap();
    assert_eq!(alice.email_verified_at, Some(at(5)));
    assert_eq!(alice.status(), AccountStatus::Active);
    assert!(
        !store
            .complete_verification(&user("bob"), SignupStage::Complete, at(6))
            .await
            .unwrap(),
        "the address is already verified elsewhere"
    );
    let pending = store.pending_by_email("same@example.org").await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].user, user("bob"));
    assert!(
        !store
            .complete_verification(&user("nobody"), SignupStage::Complete, at(6))
            .await
            .unwrap()
    );
}

pub async fn accounts_can_be_approved_disabled_enabled_and_listed(store: Access) {
    for (name, minute) in [("alice", 0), ("bob", 1), ("carol", 2)] {
        store.ensure_user(&user(name), at(minute)).await.unwrap();
    }
    assert!(
        store
            .set_signup(&user("bob"), SignupStage::PendingApproval)
            .await
            .unwrap()
    );
    assert!(
        store
            .set_disabled(&user("carol"), Some((at(9), Some("spam".into()))))
            .await
            .unwrap()
    );
    assert!(
        !store
            .set_disabled(&user("nobody"), Some((at(9), None)))
            .await
            .unwrap()
    );
    store.set_admin(&user("alice"), true).await.unwrap();

    let carol = store.account(&user("carol")).await.unwrap().unwrap();
    assert_eq!(carol.status(), AccountStatus::Disabled);
    assert_eq!(carol.disabled_at, Some(at(9)));
    assert_eq!(carol.disabled_reason.as_deref(), Some("spam"));
    assert!(
        store
            .account(&user("alice"))
            .await
            .unwrap()
            .unwrap()
            .is_admin
    );

    let names = |list: Vec<crate::AccountRecord>| -> Vec<String> {
        list.into_iter().map(|a| a.user.to_string()).collect()
    };
    assert_eq!(
        names(store.list_accounts(None, 10).await.unwrap()),
        ["alice", "bob", "carol"]
    );
    assert_eq!(
        names(
            store
                .list_accounts(Some(AccountStatus::PendingApproval), 10)
                .await
                .unwrap()
        ),
        ["bob"]
    );
    assert_eq!(
        names(
            store
                .list_accounts(Some(AccountStatus::Disabled), 10)
                .await
                .unwrap()
        ),
        ["carol"]
    );
    assert_eq!(
        names(
            store
                .list_accounts(Some(AccountStatus::Active), 10)
                .await
                .unwrap()
        ),
        ["alice"]
    );
    assert_eq!(store.list_accounts(None, 2).await.unwrap().len(), 2);

    assert!(store.set_disabled(&user("carol"), None).await.unwrap());
    let carol = store.account(&user("carol")).await.unwrap().unwrap();
    assert_eq!(carol.status(), AccountStatus::Active);
    assert!(carol.disabled_at.is_none() && carol.disabled_reason.is_none());
}

pub async fn an_owner_freezes_with_a_reason_and_time_and_unfreezes(store: Access) {
    let (alice, acme) = (user("alice"), user("acme"));
    assert!(store.create_org(&acme, &alice, at(0)).await.unwrap());
    for owner in [&alice, &acme] {
        let account = store.account(owner).await.unwrap().unwrap();
        assert!(!account.is_frozen() && account.frozen_reason.is_none());
        assert!(
            store
                .set_frozen_with_events(owner, Some((at(5), "plan lapsed".into())), &[])
                .await
                .unwrap()
        );
        let account = store.account(owner).await.unwrap().unwrap();
        assert_eq!(account.frozen_at, Some(at(5)));
        assert_eq!(account.frozen_reason.as_deref(), Some("plan lapsed"));
        assert_eq!(
            account.status(),
            AccountStatus::Active,
            "sign-in is untouched"
        );

        assert!(
            store
                .set_frozen_with_events(owner, Some((at(6), "abuse".into())), &[])
                .await
                .unwrap()
        );
        let account = store.account(owner).await.unwrap().unwrap();
        assert_eq!(account.frozen_at, Some(at(6)));
        assert_eq!(account.frozen_reason.as_deref(), Some("abuse"));

        assert!(
            store
                .set_frozen_with_events(owner, None, &[])
                .await
                .unwrap()
        );
        let account = store.account(owner).await.unwrap().unwrap();
        assert!(!account.is_frozen() && account.frozen_reason.is_none());
    }
    assert!(
        !store
            .set_frozen_with_events(&user("nobody"), Some((at(1), "x".into())), &[])
            .await
            .unwrap()
    );
}

pub async fn revoking_admin_always_leaves_another_active_administrator(store: Access) {
    use crate::AdminRevoke;

    for name in ["alice", "bob", "carol"] {
        store.ensure_user(&user(name), at(0)).await.unwrap();
    }
    assert_eq!(
        store.revoke_admin(&user("alice")).await.unwrap(),
        AdminRevoke::NotAdmin
    );
    assert_eq!(
        store.revoke_admin(&user("nobody")).await.unwrap(),
        AdminRevoke::NotAdmin
    );
    store.set_admin(&user("alice"), true).await.unwrap();
    assert_eq!(
        store.revoke_admin(&user("alice")).await.unwrap(),
        AdminRevoke::LastAdmin
    );

    store.set_admin(&user("bob"), true).await.unwrap();
    store
        .set_disabled(&user("bob"), Some((at(1), None)))
        .await
        .unwrap();
    assert_eq!(
        store.revoke_admin(&user("alice")).await.unwrap(),
        AdminRevoke::LastAdmin,
        "a disabled administrator does not count"
    );

    store.set_disabled(&user("bob"), None).await.unwrap();
    assert_eq!(
        store.revoke_admin(&user("alice")).await.unwrap(),
        AdminRevoke::Revoked
    );
    assert!(
        !store
            .account(&user("alice"))
            .await
            .unwrap()
            .unwrap()
            .is_admin
    );
    assert_eq!(
        store.revoke_admin(&user("bob")).await.unwrap(),
        AdminRevoke::LastAdmin
    );
    assert!(store.account(&user("bob")).await.unwrap().unwrap().is_admin);
}

pub async fn the_active_administrator_count_skips_disabled_accounts_and_organizations(
    store: Access,
) {
    assert_eq!(store.active_admin_count().await.unwrap(), 0);
    for name in ["alice", "bob", "carol"] {
        store.ensure_user(&user(name), at(0)).await.unwrap();
    }
    store.set_admin(&user("alice"), true).await.unwrap();
    assert_eq!(store.active_admin_count().await.unwrap(), 1);
    store.set_admin(&user("bob"), true).await.unwrap();
    assert_eq!(store.active_admin_count().await.unwrap(), 2);
    store
        .set_disabled(&user("bob"), Some((at(1), None)))
        .await
        .unwrap();
    assert_eq!(store.active_admin_count().await.unwrap(), 1);
    store
        .create_org(&user("acme"), &user("carol"), at(2))
        .await
        .unwrap();
    assert_eq!(store.active_admin_count().await.unwrap(), 1);
}

pub async fn host_recovery_makes_an_administrator_and_ends_the_accounts_credentials(store: Access) {
    const OLD: &str = "the old password";
    const NEW: &str = "a brand new password";
    let svc = AccessService::new(
        store.clone(),
        Arc::new(ManualClock::new(at(0))),
        Arc::new(crate::MemoryLimitEvents::new()),
    )
    .with_audit(Arc::new(MemoryAuditStore::new()));
    let host = user(crate::HOST_RECOVERY_ACTOR);

    // A short password is refused before anything is created.
    assert!(svc.recover_admin("alice", "short").await.is_err());
    assert!(!store.user_exists(&user("alice")).await.unwrap());

    // No such account: it is created as an active administrator who can sign in.
    let done = svc.recover_admin("alice", NEW).await.unwrap();
    assert!(done.created && !done.reenabled);
    let alice = store.account(&user("alice")).await.unwrap().unwrap();
    assert!(alice.is_admin);
    assert_eq!(alice.status(), AccountStatus::Active);
    svc.login("alice", NEW, None).await.unwrap();

    // A disabled, unapproved account with credentials is repaired; others are left alone.
    for name in ["bob", "carol"] {
        let id = AccountId::generate(AccountKind::User).unwrap();
        let account = NewAccount {
            id,
            user: user(name),
            email: None,
            password_hash: crate::access::account::hash_password(OLD).unwrap(),
            signup: SignupStage::PendingApproval,
            created_at: at(0),
        };
        assert!(store.create_account(account).await.unwrap());
    }
    let carol_before = store.account(&user("carol")).await.unwrap().unwrap();
    let carol_hash = store.password_hash(&user("carol")).await.unwrap();
    store
        .set_disabled(&user("bob"), Some((at(1), Some("left".into()))))
        .await
        .unwrap();
    store
        .create_token(token("bob-token", "bob", 0))
        .await
        .unwrap();
    store
        .create_session(SessionRecord {
            id_hash: "bob-session".into(),
            user: user("bob"),
            csrf_token: "csrf".into(),
            created_at: at(0),
            expires_at: at(600),
            last_used_at: at(0),
        })
        .await
        .unwrap();

    let done = svc.recover_admin("bob", NEW).await.unwrap();
    assert!(!done.created && done.reenabled);
    assert_eq!(done.tokens_revoked, 1);
    let bob = store.account(&user("bob")).await.unwrap().unwrap();
    assert!(bob.is_admin && bob.disabled_at.is_none());
    assert_eq!(bob.status(), AccountStatus::Active);
    assert!(store.get_session("bob-session").await.unwrap().is_none());
    let tokens = store.list_tokens(&user("bob")).await.unwrap();
    assert!(tokens.iter().all(|t| t.revoked_at.is_some()));
    assert!(svc.login("bob", OLD, None).await.is_err());
    svc.login("bob", NEW, None).await.unwrap();
    assert_eq!(store.active_admin_count().await.unwrap(), 2);
    assert_eq!(
        store.account(&user("carol")).await.unwrap().unwrap(),
        carol_before
    );
    assert_eq!(
        store.password_hash(&user("carol")).await.unwrap(),
        carol_hash
    );

    // Running it again for an active administrator only resets the password.
    let again = svc
        .recover_admin("bob", "yet another password")
        .await
        .unwrap();
    assert!(!again.created && !again.reenabled);
    assert!(svc.login("bob", NEW, None).await.is_err());

    // An organization name is not a user account.
    store
        .create_org(&user("acme"), &user("alice"), at(3))
        .await
        .unwrap();
    assert!(svc.recover_admin("acme", NEW).await.is_err());
    assert!(
        !store
            .account(&user("acme"))
            .await
            .unwrap()
            .unwrap()
            .is_admin
    );

    // Each recovery is in the server audit log under the host actor.
    let log = svc
        .server_audit(
            &Identity {
                user: user("alice"),
                credential: Credential::Unrestricted,
            },
            &AuditQuery {
                actor: Some(host.clone()),
                limit: 50,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(log.len(), 4, "{log:?}");
    assert!(log.iter().all(|e| e.actor == host));
    assert!(log.iter().any(|e| e.action == AuditAction::AccountEnabled));
    assert!(
        log.iter()
            .any(|e| e.detail.contains("alice") && e.detail.contains("created"))
    );

    // A reserved name is refused for a new account, not for one that already has it.
    assert!(matches!(
        svc.recover_admin("signin", NEW).await,
        Err(PynError::ReservedName(_))
    ));
    let held = new_account("signin", "signin@example.org", 2);
    assert!(store.create_account(held).await.unwrap());
    assert!(!svc.recover_admin("signin", NEW).await.unwrap().created);
    svc.login("signin", NEW, None).await.unwrap();
}

pub async fn racing_revokes_leave_one_administrator(store: Access) {
    use crate::AdminRevoke;

    for name in ["alice", "bob"] {
        store.ensure_user(&user(name), at(0)).await.unwrap();
        store.set_admin(&user(name), true).await.unwrap();
    }
    let (alice, bob) = (user("alice"), user("bob"));
    let (a, b) = tokio::join!(store.revoke_admin(&alice), store.revoke_admin(&bob));
    let mut outcomes = [a.unwrap(), b.unwrap()];
    outcomes.sort_by_key(|o| *o != AdminRevoke::Revoked);
    assert_eq!(outcomes, [AdminRevoke::Revoked, AdminRevoke::LastAdmin]);
}

pub async fn disabling_an_administrator_keeps_another_active_one(store: Access) {
    use crate::AccountDisable;

    for name in ["alice", "bob", "carol"] {
        store.ensure_user(&user(name), at(0)).await.unwrap();
    }
    store.set_admin(&user("alice"), true).await.unwrap();
    assert_eq!(
        store
            .disable_account(&user("nobody"), at(1), None)
            .await
            .unwrap(),
        AccountDisable::NoAccount
    );
    assert_eq!(
        store
            .disable_account(&user("alice"), at(1), None)
            .await
            .unwrap(),
        AccountDisable::LastAdmin
    );
    assert_eq!(
        store
            .disable_account(&user("carol"), at(1), Some("spam".into()))
            .await
            .unwrap(),
        AccountDisable::Disabled
    );
    let carol = store.account(&user("carol")).await.unwrap().unwrap();
    assert_eq!(carol.disabled_at, Some(at(1)));
    assert_eq!(carol.disabled_reason.as_deref(), Some("spam"));

    store.set_admin(&user("bob"), true).await.unwrap();
    assert_eq!(
        store
            .disable_account(&user("alice"), at(2), None)
            .await
            .unwrap(),
        AccountDisable::Disabled
    );
    assert_eq!(
        store
            .disable_account(&user("bob"), at(3), None)
            .await
            .unwrap(),
        AccountDisable::LastAdmin,
        "a disabled administrator does not count"
    );
}

pub async fn racing_disable_and_revoke_leave_one_active_administrator(store: Access) {
    use crate::{AccountDisable, AdminRevoke};

    for name in ["alice", "bob"] {
        store.ensure_user(&user(name), at(0)).await.unwrap();
        store.set_admin(&user(name), true).await.unwrap();
    }
    let (alice, bob) = (user("alice"), user("bob"));
    let (disable, revoke) = tokio::join!(
        store.disable_account(&bob, at(1), None),
        store.revoke_admin(&alice)
    );
    let (disable, revoke) = (disable.unwrap(), revoke.unwrap());
    assert!(
        (disable == AccountDisable::Disabled) != (revoke == AdminRevoke::Revoked),
        "{disable:?} / {revoke:?}"
    );
    let mut active = 0;
    for name in [&alice, &bob] {
        let a = store.account(name).await.unwrap().unwrap();
        active += usize::from(a.is_admin && a.disabled_at.is_none());
    }
    assert_eq!(active, 1);
}

fn verification(hash: &str, name: &str, expires: i64) -> VerificationRecord {
    VerificationRecord {
        token_hash: hash.to_string(),
        user: user(name),
        email: format!("{name}@example.org"),
        expires_at: at(expires),
    }
}

pub async fn verifications_are_single_use_and_replace_earlier_ones(store: Access) {
    store
        .create_account(new_account("alice", "alice@example.org", 0))
        .await
        .unwrap();
    store
        .put_verification(verification("one", "alice", 60))
        .await
        .unwrap();
    store
        .put_verification(verification("two", "alice", 60))
        .await
        .unwrap();
    assert!(
        store.take_verification("one").await.unwrap().is_none(),
        "a new verification replaces the old one"
    );
    assert_eq!(
        store.take_verification("two").await.unwrap(),
        Some(verification("two", "alice", 60))
    );
    assert!(store.take_verification("two").await.unwrap().is_none());
}

pub async fn password_resets_are_single_use_and_replace_earlier_ones(store: Access) {
    store
        .create_account(new_account("alice", "alice@example.org", 0))
        .await
        .unwrap();
    store
        .put_verification(verification("signup", "alice", 60))
        .await
        .unwrap();
    store
        .put_password_reset(verification("one", "alice", 60))
        .await
        .unwrap();
    store
        .put_password_reset(verification("two", "alice", 60))
        .await
        .unwrap();
    assert!(store.take_password_reset("one").await.unwrap().is_none());
    assert!(
        store.take_password_reset("signup").await.unwrap().is_none(),
        "a sign-up link is no reset link"
    );
    assert!(store.take_verification("two").await.unwrap().is_none());
    assert_eq!(
        store.take_password_reset("two").await.unwrap(),
        Some(verification("two", "alice", 60))
    );
    assert!(store.take_password_reset("two").await.unwrap().is_none());
    assert!(store.take_verification("signup").await.unwrap().is_some());
}

pub async fn a_rename_keeps_an_open_password_reset_link(store: Access) {
    store
        .create_account(new_account("alice", "alice@example.org", 0))
        .await
        .unwrap();
    store
        .put_password_reset(verification("reset", "alice", 60))
        .await
        .unwrap();
    let outcome = store
        .rename_account(&user("alice"), &user("alicia"), at(5), &[])
        .await
        .unwrap();
    assert!(matches!(outcome, crate::RenameOutcome::Renamed { .. }));
    assert_eq!(
        store
            .take_password_reset("reset")
            .await
            .unwrap()
            .unwrap()
            .user,
        user("alicia")
    );
}

pub async fn setting_a_password_drops_the_open_reset_link(store: Access) {
    store
        .create_account(new_account("alice", "alice@example.org", 0))
        .await
        .unwrap();
    store
        .put_password_reset(verification("reset", "alice", 60))
        .await
        .unwrap();
    store
        .set_password_hash(&user("alice"), "hash")
        .await
        .unwrap();
    assert!(store.password_reset("reset").await.unwrap().is_none());
}

pub async fn completing_a_reset_uses_the_link_and_ends_sign_ins_together(store: Access) {
    store
        .create_account(new_account("alice", "alice@example.org", 0))
        .await
        .unwrap();
    store
        .set_password_hash(&user("alice"), "old")
        .await
        .unwrap();
    store
        .set_password_change_required(&user("alice"), true)
        .await
        .unwrap();
    store.ensure_user(&user("bob"), at(0)).await.unwrap();
    for (id, name) in [("s-alice", "alice"), ("s-bob", "bob")] {
        store
            .create_session(SessionRecord {
                id_hash: id.into(),
                user: user(name),
                csrf_token: "csrf".into(),
                created_at: at(0),
                expires_at: at(60),
                last_used_at: at(0),
            })
            .await
            .unwrap();
    }
    let mut sign_in = token("aaaaaaaaaaaa", "alice", 0);
    sign_in.sign_in = true;
    store.create_token(sign_in).await.unwrap();
    store
        .create_token(token("bbbbbbbbbbbb", "alice", 0))
        .await
        .unwrap();
    store
        .put_password_reset(verification("reset", "alice", 60))
        .await
        .unwrap();
    assert!(store.password_reset("reset").await.unwrap().is_some());
    assert!(
        store
            .complete_password_reset("reset", "new", at(1))
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .password_hash(&user("alice"))
            .await
            .unwrap()
            .as_deref(),
        Some("new")
    );
    assert!(
        !store
            .password_change_required(&user("alice"))
            .await
            .unwrap()
    );
    assert!(store.get_session("s-alice").await.unwrap().is_none());
    assert!(store.get_session("s-bob").await.unwrap().is_some());
    let revoked = |id: &str| {
        let store = store.clone();
        let id = TokenId(id.into());
        async move { store.get_token(&id).await.unwrap().unwrap().revoked_at }
    };
    assert_eq!(revoked("aaaaaaaaaaaa").await, Some(at(1)));
    assert_eq!(
        revoked("bbbbbbbbbbbb").await,
        None,
        "ordinary tokens stay, as for a password change"
    );
    assert!(
        !store
            .complete_password_reset("reset", "again", at(2))
            .await
            .unwrap(),
        "a link works once"
    );
    assert_eq!(
        store
            .password_hash(&user("alice"))
            .await
            .unwrap()
            .as_deref(),
        Some("new")
    );
}

pub async fn unverified_accounts_with_no_live_verification_are_swept(store: Access) {
    for (name, minute) in [("alice", 0), ("bob", 0), ("carol", 0), ("dave", 0)] {
        store
            .create_account(new_account(name, &format!("{name}@example.org"), minute))
            .await
            .unwrap();
    }
    store
        .put_verification(verification("a", "alice", 10))
        .await
        .unwrap();
    store
        .put_verification(verification("b", "bob", 100))
        .await
        .unwrap();
    store
        .complete_verification(&user("carol"), SignupStage::Complete, at(1))
        .await
        .unwrap();
    store
        .set_disabled(&user("dave"), Some((at(1), None)))
        .await
        .unwrap();
    store.ensure_user(&user("erin"), at(0)).await.unwrap();
    store
        .create_account(new_account("frank", "frank@example.org", 40))
        .await
        .unwrap();
    store
        .create_account(new_account("gina", "gina@example.org", 0))
        .await
        .unwrap();

    store.delete_stale_pending(at(50), at(30)).await.unwrap();
    assert!(store.user_exists(&user("frank")).await.unwrap(), "recent");
    assert!(
        !store.user_exists(&user("gina")).await.unwrap(),
        "old and no verification"
    );
    assert!(!store.user_exists(&user("alice")).await.unwrap(), "expired");
    assert!(store.user_exists(&user("bob")).await.unwrap(), "still live");
    assert!(store.user_exists(&user("carol")).await.unwrap(), "verified");
    assert!(store.user_exists(&user("dave")).await.unwrap(), "disabled");
    assert!(
        store.user_exists(&user("erin")).await.unwrap(),
        "not pending"
    );
    assert!(store.take_verification("a").await.unwrap().is_none());
    assert!(store.take_verification("b").await.unwrap().is_some());
    assert!(
        store.password_hash(&user("alice")).await.unwrap().is_none(),
        "the swept account's password goes with it"
    );
}

pub async fn deleting_an_accounts_sessions_leaves_others(store: Access) {
    for name in ["alice", "bob"] {
        store.ensure_user(&user(name), at(0)).await.unwrap();
        store
            .create_session(SessionRecord {
                id_hash: format!("s-{name}"),
                user: user(name),
                csrf_token: "csrf".into(),
                created_at: at(0),
                expires_at: at(60),
                last_used_at: at(0),
            })
            .await
            .unwrap();
    }
    store.delete_sessions_of(&user("alice")).await.unwrap();
    assert!(store.get_session("s-alice").await.unwrap().is_none());
    assert!(store.get_session("s-bob").await.unwrap().is_some());
}

pub async fn sessions_are_listed_touched_coarsely_and_swept_when_idle(store: Access) {
    for name in ["alice", "bob"] {
        store.ensure_user(&user(name), at(0)).await.unwrap();
    }
    let month = at(0) + Duration::days(30);
    for (id, name, created) in [("old", "alice", 0), ("new", "alice", 5), ("b", "bob", 0)] {
        store
            .create_session(SessionRecord {
                id_hash: id.into(),
                user: user(name),
                csrf_token: "csrf".into(),
                created_at: at(created),
                expires_at: month,
                last_used_at: at(created),
            })
            .await
            .unwrap();
    }
    let listed = store.sessions_of(&user("alice")).await.unwrap();
    let ids: Vec<_> = listed.iter().map(|s| s.id_hash.as_str()).collect();
    assert_eq!(ids, ["new", "old"]);

    let last_used = async || {
        let got = store.get_session("old").await.unwrap().unwrap();
        got.last_used_at
    };
    let soon = at(0) + Duration::seconds(59);
    store.touch_session("old", soon).await.unwrap();
    assert_eq!(last_used().await, at(0), "within the resolution");
    store.touch_session("old", at(10)).await.unwrap();
    assert_eq!(last_used().await, at(10));
    store.touch_session("nope", at(10)).await.unwrap();

    let idle = at(5) + crate::SESSION_IDLE;
    store.delete_expired_sessions(idle).await.unwrap();
    assert!(store.get_session("new").await.unwrap().is_none(), "idle");
    assert!(store.get_session("b").await.unwrap().is_none(), "idle");
    assert!(store.get_session("old").await.unwrap().is_some());
}

/// A provider whose authorization URL is the flow's state, and that vouches for the subject sent as the code.
struct EchoProvider;

#[async_trait::async_trait]
impl crate::OidcProvider for EchoProvider {
    fn display_name(&self) -> &str {
        "echo"
    }

    async fn authorization_url(
        &self,
        request: &crate::AuthorizationRequest<'_>,
    ) -> crate::Result<String> {
        Ok(request.state.to_string())
    }

    async fn exchange(
        &self,
        exchange: &crate::CodeExchange<'_>,
    ) -> crate::Result<crate::ExternalClaims> {
        Ok(crate::ExternalClaims {
            issuer: "https://id.example".into(),
            subject: exchange.code.to_string(),
            email: None,
            email_verified: false,
            username_hint: None,
        })
    }
}

pub async fn a_pending_link_dies_with_the_credential_that_began_it(store: Access) {
    use crate::{Credential, Identity};
    store.ensure_user(&user("alice"), at(0)).await.unwrap();
    let svc = AccessService::new(
        store.clone(),
        Arc::new(ManualClock::new(at(0))),
        Arc::new(crate::MemoryLimitEvents::new()),
    )
    .with_oidc(Arc::new(EchoProvider));
    let open = async |cookie: &str| {
        store
            .create_session(SessionRecord {
                id_hash: crate::session::hash(cookie),
                user: user("alice"),
                csrf_token: "csrf".into(),
                created_at: at(0),
                expires_at: at(60),
                last_used_at: at(0),
            })
            .await
            .unwrap();
    };
    let web = Identity {
        user: user("alice"),
        credential: Credential::Session,
    };
    let mut sign_in = token("aaaaaaaaaaaa", "alice", 0);
    sign_in.sign_in = true;
    store.create_token(sign_in.clone()).await.unwrap();
    let cli = Identity {
        user: user("alice"),
        credential: Credential::Token(sign_in.clone()),
    };
    let begin = async |who: &Identity, cookie: Option<&str>| {
        svc.begin_oidc(crate::OidcStart {
            link: Some(who),
            cookie,
            ..crate::OidcStart::default()
        })
        .await
        .unwrap()
    };
    let finish = async |begun: crate::OidcBegin, subject: &str| {
        svc.finish_oidc(crate::OidcFinish {
            code: subject,
            state: &begun.url,
            binding: Some(&begun.binding),
        })
        .await
    };
    let linked = async || {
        let all = store.list_external_identities(&user("alice")).await;
        all.unwrap().len()
    };

    open("stolen").await;
    open("owner").await;
    let from_session = begin(&web, Some("stolen")).await;
    let from_token = begin(&cli, None).await;
    svc.end_all_sessions(&web).await.unwrap();
    store.revoke_token(&sign_in.id, at(0)).await.unwrap();
    for (begun, subject) in [(from_session, "intruder"), (from_token, "other")] {
        let r = finish(begun, subject).await;
        assert!(matches!(r, Err(PynError::ExternalSignInFailed(_))), "{r:?}");
    }
    assert_eq!(linked().await, 0);

    open("owner").await;
    let begun = begin(&web, Some("owner")).await;
    finish(begun, "mine").await.unwrap();
    assert_eq!(linked().await, 1);
    assert!(svc.find_session("owner").await.unwrap().is_some());
}

pub async fn deleting_other_sessions_keeps_the_named_one(store: Access) {
    for name in ["alice", "bob"] {
        store.ensure_user(&user(name), at(0)).await.unwrap();
    }
    for (id, name) in [("a1", "alice"), ("a2", "alice"), ("b1", "bob")] {
        store
            .create_session(SessionRecord {
                id_hash: id.into(),
                user: user(name),
                csrf_token: "csrf".into(),
                created_at: at(0),
                expires_at: at(60),
                last_used_at: at(0),
            })
            .await
            .unwrap();
    }
    store
        .delete_other_sessions(&user("alice"), "a1")
        .await
        .unwrap();
    assert!(store.get_session("a1").await.unwrap().is_some());
    assert!(store.get_session("a2").await.unwrap().is_none());
    assert!(store.get_session("b1").await.unwrap().is_some());
}

pub async fn rate_windows_count_expire_and_reset(store: RateLimits) {
    let window = Duration::minutes(10);
    assert!(store.state("k", at(0)).await.unwrap().is_none());
    let first = store.hit("k", window, at(0)).await.unwrap();
    assert_eq!((first.count, first.resets_at), (1, at(10)));
    let second = store.hit("k", window, at(4)).await.unwrap();
    assert_eq!(
        (second.count, second.resets_at),
        (2, at(10)),
        "the window keeps its start"
    );
    assert_eq!(store.state("k", at(5)).await.unwrap(), Some(second));
    assert_eq!(store.hit("other", window, at(5)).await.unwrap().count, 1);

    assert!(store.state("k", at(10)).await.unwrap().is_none(), "ended");
    let again = store.hit("k", window, at(10)).await.unwrap();
    assert_eq!((again.count, again.resets_at), (1, at(20)));

    store.reset("k").await.unwrap();
    assert!(store.state("k", at(11)).await.unwrap().is_none());
    store.reset("k").await.unwrap();

    store.sweep(at(15)).await.unwrap();
    assert!(store.state("other", at(11)).await.unwrap().is_none());
}

pub async fn racing_hits_are_all_counted(store: RateLimits) {
    let tasks: Vec<_> = (0..20)
        .map(|_| {
            let store = store.clone();
            tokio::spawn(async move {
                store
                    .hit("race", Duration::minutes(10), at(0))
                    .await
                    .unwrap()
            })
        })
        .collect();
    let mut counts = Vec::new();
    for t in tasks {
        counts.push(t.await.unwrap().count);
    }
    counts.sort();
    assert_eq!(counts, (1..=20).collect::<Vec<_>>());
}

pub async fn refund_takes_one_event_back(store: RateLimits) {
    let window = Duration::minutes(10);
    store.refund("r", at(0)).await.unwrap();
    store.hit("r", window, at(0)).await.unwrap();
    store.hit("r", window, at(1)).await.unwrap();
    store.refund("r", at(2)).await.unwrap();
    let state = store.state("r", at(2)).await.unwrap().unwrap();
    assert_eq!((state.count, state.resets_at), (1, at(10)));
    store.refund("r", at(3)).await.unwrap();
    assert!(store.state("r", at(3)).await.unwrap().is_none());
    store.hit("r", window, at(4)).await.unwrap();
    store.refund("r", at(20)).await.unwrap();
    assert_eq!(store.hit("r", window, at(21)).await.unwrap().count, 1);
}

struct SlowVerifier {
    verifies: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl crate::PasswordWorker for SlowVerifier {
    async fn hash(&self, password: &str) -> crate::Result<String> {
        crate::InlinePasswords.hash(password).await
    }

    async fn verify(&self, password: &str, hash: &str) -> crate::Result<bool> {
        self.verifies
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        crate::InlinePasswords.verify(password, hash).await
    }
}

async fn limited_world(store: RateLimits) -> (AccessService, Arc<SlowVerifier>) {
    let passwords = Arc::new(SlowVerifier {
        verifies: Default::default(),
    });
    let svc = AccessService::new(
        Arc::new(crate::memory::MemoryAccessStore::new()),
        Arc::new(ManualClock::new(at(0))),
        Arc::new(crate::MemoryLimitEvents::new()),
    )
    .with_config(crate::AccessConfig {
        registration: RegistrationMode::Open,
        require_email_verification: false,
        ..crate::AccessConfig::default()
    })
    .with_passwords(passwords.clone())
    .with_rate_limits(store);
    svc.register(crate::Registration::new("alice", "correct horse battery"))
        .await
        .unwrap();
    (svc, passwords)
}

pub async fn parallel_sign_ins_verify_at_most_the_limit(store: RateLimits) {
    use std::sync::atomic::Ordering;
    let (svc, passwords) = limited_world(store).await;
    let svc = Arc::new(svc);
    let before = passwords.verifies.load(Ordering::SeqCst);
    let limit = crate::RateLimits::default().sign_in_per_account as usize;
    let tasks: Vec<_> = (0..40)
        .map(|_| {
            let svc = svc.clone();
            tokio::spawn(async move { svc.login("alice", "wrong password", None).await })
        })
        .collect();
    let mut refused = 0;
    for t in tasks {
        if matches!(t.await.unwrap(), Err(PynError::TooManyAttempts { .. })) {
            refused += 1;
        }
    }
    assert_eq!(passwords.verifies.load(Ordering::SeqCst) - before, limit);
    assert_eq!(refused, 40 - limit);
    let err = svc
        .login("alice", "correct horse battery", None)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::TooManyAttempts { .. }), "{err}");
}

#[derive(Default)]
struct RecordedPauses(Mutex<Vec<u64>>);

#[async_trait::async_trait]
impl crate::Pause for RecordedPauses {
    async fn pause(&self, time: std::time::Duration) {
        self.0.lock().unwrap().push(time.as_secs());
    }
}

pub async fn guessing_delays_a_name_but_locks_out_only_the_guessing_client(store: RateLimits) {
    let pauses = Arc::new(RecordedPauses::default());
    let svc = limited_world(store).await.0.with_pause(pauses.clone());
    let guess = |client: String| {
        let svc = &svc;
        async move {
            svc.login("alice", "wrong password", Some(&client))
                .await
                .unwrap_err()
        }
    };
    for _ in 0..5 {
        let err = guess("203.0.113.9".into()).await;
        assert!(matches!(err, PynError::Unauthenticated(_)), "{err}");
    }
    let err = guess("203.0.113.9".into()).await;
    assert!(matches!(err, PynError::TooManyAttempts { .. }), "{err}");
    assert!(pauses.0.lock().unwrap().is_empty(), "free attempts");
    // Stays under the cap on unfamiliar devices.
    for i in 0..14 {
        let err = guess(format!("198.51.100.{i}")).await;
        assert!(matches!(err, PynError::Unauthenticated(_)), "{err}");
    }
    assert_eq!(pauses.0.lock().unwrap()[..5], [1, 2, 4, 8, 8]);
    for _ in 0..2 {
        svc.login("alice", "correct horse battery", Some("192.0.2.1"))
            .await
            .unwrap();
    }
    let seen = pauses.0.lock().unwrap().clone();
    assert_eq!(seen[seen.len() - 2..], [8, 8], "a success keeps the delay");
}

pub async fn oversized_user_names_get_fixed_size_limit_keys(store: RateLimits) {
    let (svc, _) = limited_world(store).await;
    let long = "A".repeat(10_000);
    for _ in 0..5 {
        let err = svc
            .login(&long, "wrong password", Some(&"c".repeat(10_000)))
            .await
            .unwrap_err();
        assert!(matches!(err, PynError::Unauthenticated(_)), "{err}");
    }
    let err = svc
        .login(
            &long.to_lowercase(),
            "wrong password",
            Some(&"c".repeat(10_000)),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::TooManyAttempts { .. }), "{err}");
}

pub async fn wrong_current_passwords_are_limited_per_account(store: RateLimits) {
    let (svc, _) = limited_world(store).await;
    let alice = crate::Identity {
        user: crate::UserId::new("alice"),
        credential: crate::Credential::Session,
    };
    let limit = crate::RateLimits::default().sign_in_per_account;
    for _ in 0..limit {
        let err = svc
            .change_password(
                &alice,
                Some("wrong password"),
                "another long password",
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, PynError::Unauthenticated(_)), "{err}");
    }
    let err = svc
        .change_password(
            &alice,
            Some("correct horse battery"),
            "another long password",
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::TooManyAttempts { .. }), "{err}");
}

/// Organization `acme`: owner alice; members bob, carol (team art), dave (team eng), plus alice in art; erin outside.
struct CreationWorld {
    store: Access,
    access: Arc<AccessService>,
    repos: Repositories,
    audit: Arc<MemoryAuditStore>,
    made: Mutex<u32>,
}

impl CreationWorld {
    async fn new(store: Access) -> Self {
        let meta = Arc::new(MemoryMetadataStore::new());
        let clock = Arc::new(ManualClock::new(at(0)));
        let audit = Arc::new(MemoryAuditStore::new());
        let access = Arc::new(
            AccessService::new(
                store.clone(),
                clock.clone(),
                Arc::new(crate::MemoryLimitEvents::new()),
            )
            .with_registry(meta.clone())
            .with_audit(audit.clone()),
        );
        let repos = Repositories::new(
            meta,
            Arc::new(MemoryObjectStore::new()),
            audit.clone(),
            access.clone(),
            clock,
            Rules::empty(),
        );
        let (acme, alice) = (user("acme"), session("alice"));
        access.create_org(&alice, "acme").await.unwrap();
        for name in ["bob", "carol", "dave", "erin"] {
            store.create_user(&user(name), at(0)).await.unwrap();
        }
        for name in ["bob", "carol", "dave"] {
            store
                .add_org_member(&acme, &user(name), OrgRole::Member)
                .await
                .unwrap();
        }
        for slug in ["art", "eng"] {
            access
                .create_team(&alice, &acme, slug, None, None)
                .await
                .unwrap();
        }
        for (slug, member) in [("art", "carol"), ("art", "alice"), ("eng", "dave")] {
            access
                .add_team_member(&alice, &acme, slug, &user(member))
                .await
                .unwrap();
        }
        Self {
            store,
            access,
            repos,
            audit,
            made: Mutex::new(0),
        }
    }

    async fn rule(&self, effect: CreationEffect, subject: CreationSubject, scope: CreationScope) {
        let rule = CreationRule {
            subject,
            effect,
            scope,
        };
        self.access
            .set_creation_rule(&session("alice"), &user("acme"), rule)
            .await
            .unwrap();
    }

    async fn policy(&self) -> RepoPolicy {
        self.access
            .repo_policy(&session("alice"), &user("acme"))
            .await
            .unwrap()
    }

    /// Removes every rule and resets the base setting.
    async fn clear(&self) {
        for rule in self.policy().await.rules {
            self.access
                .remove_creation_rule(&session("alice"), &user("acme"), &rule.subject, rule.effect)
                .await
                .unwrap();
        }
        self.base(MemberCreation::None).await;
    }

    async fn base(&self, base: MemberCreation) {
        self.access
            .set_member_creation(&session("alice"), &user("acme"), base)
            .await
            .unwrap();
    }

    async fn create(&self, who: &str, visibility: Visibility) -> crate::Result<RepoRecord> {
        let n = {
            let mut made = self.made.lock().unwrap();
            *made += 1;
            *made
        };
        self.repos
            .create(
                &session(who),
                &user("acme"),
                &format!("repo{n}"),
                Some(visibility),
                None,
            )
            .await
    }

    /// Whether `who` may create a public and a private repository.
    async fn can(&self, who: &str) -> (bool, bool) {
        let mut out = [false; 2];
        for (i, vis) in [Visibility::Public, Visibility::Private]
            .into_iter()
            .enumerate()
        {
            out[i] = match self.create(who, vis).await {
                Ok(_) => true,
                Err(PynError::RepoCreateForbidden { org, scope }) => {
                    assert_eq!((org.as_str(), scope.as_str()), ("acme", vis.as_str()));
                    false
                }
                Err(e) => panic!("{who} creating {vis}: {e}"),
            };
        }
        (out[0], out[1])
    }
}

fn by_user(name: &str) -> CreationSubject {
    CreationSubject::User(user(name))
}

fn by_team(slug: &str) -> CreationSubject {
    CreationSubject::Team(slug.to_string())
}

fn by_role(role: OrgRole) -> CreationSubject {
    CreationSubject::Role(role)
}

pub async fn organization_repository_creation_resolves_owner_base_and_rules(store: Access) {
    use CreationEffect::{Allow, Deny};
    use CreationScope::{Both, Private, Public};
    let w = CreationWorld::new(store).await;

    assert_eq!(w.can("alice").await, (true, true), "owners always create");
    assert_eq!(
        w.can("bob").await,
        (false, false),
        "the default is owners only"
    );
    let err = w.create("erin", Visibility::Private).await.unwrap_err();
    assert!(matches!(err, PynError::NotOrgMember(_)), "{err}");
    assert_eq!(err.code(), "not_org_member");

    w.base(MemberCreation::Private).await;
    assert_eq!(w.can("bob").await, (false, true), "base private");
    w.base(MemberCreation::Both).await;
    assert_eq!(w.can("bob").await, (true, true), "base both");
    let err = w.create("erin", Visibility::Private).await.unwrap_err();
    assert!(
        matches!(err, PynError::NotOrgMember(_)),
        "a non-member is refused whatever the base: {err}"
    );
    w.clear().await;

    w.rule(Allow, by_role(OrgRole::Member), Public).await;
    assert_eq!(
        w.can("bob").await,
        (true, false),
        "allow by role, public only"
    );
    w.rule(Allow, by_role(OrgRole::Member), Both).await;
    assert_eq!(
        w.can("bob").await,
        (true, true),
        "a rule's scope is replaced"
    );
    w.clear().await;

    w.rule(Allow, by_user("carol"), Private).await;
    assert_eq!(w.can("carol").await, (false, true), "allow by user");
    assert_eq!(w.can("bob").await, (false, false));
    w.clear().await;

    w.rule(Allow, by_team("eng"), Both).await;
    assert_eq!(w.can("dave").await, (true, true), "allow by team");
    assert_eq!(
        w.can("carol").await,
        (false, false),
        "another team gets nothing"
    );
    w.rule(Allow, by_team("eng"), Public).await;
    assert_eq!(w.can("dave").await, (true, false), "scope public");
    w.rule(Allow, by_team("eng"), Private).await;
    assert_eq!(w.can("dave").await, (false, true), "scope private");
    w.clear().await;

    w.base(MemberCreation::Both).await;
    w.rule(Deny, by_team("art"), Public).await;
    assert_eq!(
        w.can("carol").await,
        (false, true),
        "deny by team, public only"
    );
    assert_eq!(w.can("dave").await, (true, true), "not in the team");
    w.rule(Deny, by_role(OrgRole::Member), Private).await;
    assert_eq!(w.can("bob").await, (true, false), "deny by role");
    assert_eq!(
        w.can("carol").await,
        (false, false),
        "several denies add up"
    );
    w.clear().await;

    w.rule(Allow, by_user("carol"), Both).await;
    w.rule(Deny, by_team("art"), Public).await;
    assert_eq!(
        w.can("carol").await,
        (false, true),
        "deny beats allow in its scope"
    );
    w.rule(Allow, by_team("eng"), Both).await;
    w.rule(Deny, by_user("dave"), Both).await;
    assert_eq!(
        w.can("dave").await,
        (false, false),
        "a user deny beats a team allow"
    );
    w.clear().await;

    // Owners cannot be locked out.
    w.rule(Deny, by_user("alice"), Both).await;
    w.rule(Deny, by_team("art"), Both).await;
    assert_eq!(
        w.can("alice").await,
        (true, true),
        "deny rules do not bind owners"
    );
    let err = w
        .access
        .set_creation_rule(
            &session("alice"),
            &user("acme"),
            CreationRule {
                subject: by_role(OrgRole::Owner),
                effect: Deny,
                scope: Both,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    w.clear().await;

    // A member who creates a repository becomes its admin; an owner stays implicit.
    w.base(MemberCreation::Both).await;
    let mine = w.create("bob", Visibility::Public).await.unwrap();
    assert_eq!(
        w.store.role_of(&mine.id, &user("bob")).await.unwrap(),
        Some(Role::Admin),
        "a direct admin row"
    );
    assert_eq!(
        w.access
            .effective_role(&mine.id, &user("bob"))
            .await
            .unwrap(),
        Some(Role::Admin)
    );
    let theirs = w.create("alice", Visibility::Private).await.unwrap();
    assert_eq!(
        w.store.role_of(&theirs.id, &user("alice")).await.unwrap(),
        None,
        "owners need no row"
    );
    let err = w.repos.delete(&session("bob"), &mine).await.unwrap_err();
    assert!(
        matches!(err, PynError::NotOrgOwner(_)),
        "deleting stays with owners: {err}"
    );
    let err = w
        .repos
        .update(&session("bob"), &mine, RepoUpdate::default())
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::NotOrgOwner(_)),
        "settings stay with owners: {err}"
    );
    let err = w
        .repos
        .create(&session("bob"), &user("acme"), "Bad!Name", None, None)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::InvalidRepoName(_)), "{err}");
}

pub async fn a_direct_role_is_replaced_only_while_it_is_the_one_expected(store: Access) {
    use crate::RoleReplace::{Changed, Done};
    let (repo, bob) = (RepoId::new("role-race"), user("bob"));
    store.ensure_user(&bob, at(0)).await.unwrap();
    let held = async || store.role_of(&repo, &bob).await.unwrap();
    for (expected, role, done, left) in [
        (Some(Role::Reader), Role::Admin, Changed, None),
        (None, Role::Reader, Done, Some(Role::Reader)),
        (None, Role::Admin, Changed, Some(Role::Reader)),
        (Some(Role::Writer), Role::Admin, Changed, Some(Role::Reader)),
        (Some(Role::Reader), Role::Writer, Done, Some(Role::Writer)),
    ] {
        let replaced = store
            .replace_role_with_events(
                &repo,
                &bob,
                None,
                expected.map(MaybeKnown::Known),
                role,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            (replaced, held().await),
            (done, left),
            "{expected:?} to {role}"
        );
    }
    for _ in 0..10 {
        store.set_role(&repo, &bob, Role::Reader).await.unwrap();
        let (promoted, removed) = tokio::join!(
            store.replace_role_with_events(
                &repo,
                &bob,
                None,
                Some(Role::Reader.into()),
                Role::Admin,
                None
            ),
            store.remove_role_with_events(&repo, &bob, Role::Reader.into(), None),
        );
        let (promoted, removed) = (promoted.unwrap() == Done, removed.unwrap());
        assert!(promoted != removed, "exactly one sees the reader role");
        assert_eq!(held().await, promoted.then_some(Role::Admin));
    }
}

pub async fn creation_rules_are_validated_audited_and_dropped_with_their_subject(store: Access) {
    use CreationEffect::{Allow, Deny};
    use CreationScope::{Both, Private, Public};
    let w = CreationWorld::new(store).await;
    let (acme, alice, bob) = (user("acme"), session("alice"), session("bob"));

    let err = w.access.repo_policy(&bob, &acme).await.unwrap_err();
    assert!(matches!(err, PynError::NotOrgOwner(_)), "{err}");
    let err = w
        .access
        .set_member_creation(&bob, &acme, MemberCreation::Both)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::NotOrgOwner(_)), "{err}");
    let err = w
        .access
        .set_member_creation(
            &token_identity("alice", &[Permission::Read]),
            &acme,
            MemberCreation::Both,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::FullSignInRequired), "{err}");
    let err = w
        .access
        .repo_policy(&alice, &user("nobody"))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::OrgNotFound(_)), "{err}");

    let rule = |subject, effect, scope| CreationRule {
        subject,
        effect,
        scope,
    };
    let err = w
        .access
        .set_creation_rule(&alice, &acme, rule(by_team("nope"), Allow, Both))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::TeamNotFound { .. }), "{err}");
    let err = w
        .access
        .set_creation_rule(&alice, &acme, rule(by_user("erin"), Allow, Both))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::UserNotOrgMember { .. }), "{err}");
    let err = w
        .access
        .set_creation_rule(&bob, &acme, rule(by_user("bob"), Allow, Both))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::NotOrgOwner(_)), "{err}");
    assert!(
        !w.store
            .set_creation_rule(&acme, &rule(by_team("nope"), Allow, Both))
            .await
            .unwrap(),
        "the store refuses a team that is gone"
    );
    assert!(
        !w.store
            .set_creation_rule(&acme, &rule(by_user("erin"), Allow, Both))
            .await
            .unwrap(),
        "and a person who is not a member"
    );
    let err = w
        .access
        .remove_creation_rule(&alice, &acme, &by_team("art"), Deny)
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::CreationRuleNotFound { .. }),
        "{err}"
    );
    assert_eq!(err.code(), "creation_rule_not_found");
    assert_eq!(w.policy().await, RepoPolicy::default());

    w.base(MemberCreation::Private).await;
    w.base(MemberCreation::Private).await;
    w.rule(Deny, by_team("art"), Public).await;
    w.rule(Allow, by_team("eng"), Both).await;
    w.rule(Allow, by_user("carol"), Private).await;
    w.rule(Deny, by_user("bob"), Both).await;
    w.rule(Allow, by_role(OrgRole::Member), Public).await;
    w.rule(Allow, by_user("carol"), Both).await;
    let listed: Vec<_> = w
        .policy()
        .await
        .rules
        .iter()
        .map(|r| {
            format!(
                "{} {} {} {}",
                r.effect,
                r.subject,
                r.scope,
                r.subject.kind()
            )
        })
        .collect();
    assert_eq!(
        listed,
        [
            "allow role member public role",
            "deny team art public team",
            "allow team eng both team",
            "deny user bob both user",
            "allow user carol both user",
        ],
        "ordered by kind and subject, one rule per subject and effect"
    );
    assert_eq!(w.policy().await.base, MemberCreation::Private);

    w.access.delete_team(&alice, &acme, "art").await.unwrap();
    w.access
        .remove_org_member(&session("carol"), &acme, &user("carol"))
        .await
        .unwrap();
    w.access
        .remove_org_member(&alice, &acme, &user("bob"))
        .await
        .unwrap();
    let remaining: Vec<_> = w
        .policy()
        .await
        .rules
        .iter()
        .map(|r| r.subject.to_string())
        .collect();
    assert_eq!(
        remaining,
        ["role member", "team eng"],
        "rules go with their team and with a member who leaves or is removed"
    );
    w.access
        .remove_creation_rule(&alice, &acme, &by_role(OrgRole::Member), Allow)
        .await
        .unwrap();

    let log = w
        .audit
        .list(
            &AuditScope::Org(acme.clone()),
            &AuditQuery {
                limit: 100,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let notes = |action| -> Vec<String> {
        log.iter()
            .rev()
            .filter(|e| e.action == action)
            .map(|e| e.detail.clone())
            .collect()
    };
    assert_eq!(
        notes(AuditAction::RepoCreationPolicyChanged),
        ["members may create: none -> private"],
        "an unchanged setting records nothing"
    );
    assert_eq!(
        notes(AuditAction::RepoCreationRuleSet),
        [
            "deny public for team art",
            "allow both for team eng",
            "allow private for user carol",
            "deny both for user bob",
            "allow public for role member",
            "allow both for user carol",
        ]
    );
    assert_eq!(
        notes(AuditAction::RepoCreationRuleRemoved),
        ["allow public for role member removed"]
    );
    assert!(
        notes(AuditAction::TeamDeleted)[0].contains("creation rules dropped: deny public"),
        "{:?}",
        notes(AuditAction::TeamDeleted)
    );
    let member_notes = notes(AuditAction::OrgMemberRemoved);
    assert!(
        member_notes[0].contains("creation rules dropped: allow both")
            && member_notes[1].contains("creation rules dropped: deny both"),
        "{member_notes:?}"
    );

    w.rule(Allow, by_team("eng"), Both).await;
    w.access.delete_org(&alice, &acme).await.unwrap();
    assert_eq!(
        w.store.repo_policy(&acme).await.unwrap(),
        RepoPolicy::default(),
        "deleting the organization drops its policy"
    );
    w.access.create_org(&alice, "acme").await.unwrap();
    assert_eq!(
        w.store.repo_policy(&acme).await.unwrap(),
        RepoPolicy::default(),
        "a new organization with the name starts with the default"
    );
}

pub async fn organization_settings_are_owner_only_audited_and_dropped_with_the_organization(
    store: Access,
) {
    use crate::org_settings::{OrgSettings, ReadOnlyDefault, ReadOnlySource};
    let w = CreationWorld::new(store).await;
    let (acme, alice, bob) = (user("acme"), session("alice"), session("bob"));
    let off = OrgSettings {
        exclusive_read_only: Some(false),
        ..OrgSettings::default()
    };

    assert_eq!(
        w.access.org_settings(&alice, &acme).await.unwrap(),
        OrgSettings::default(),
        "nothing is set at first"
    );
    for err in [
        w.access.org_settings(&bob, &acme).await.unwrap_err(),
        w.access
            .set_org_settings(&bob, &acme, off)
            .await
            .unwrap_err(),
    ] {
        assert!(matches!(err, PynError::NotOrgOwner(_)), "{err}");
    }
    let err = w
        .access
        .set_org_settings(&alice, &user("nobody"), off)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "org_not_found");
    assert_eq!(
        w.access.org_settings(&alice, &acme).await.unwrap(),
        OrgSettings::default(),
        "a refused change stores nothing"
    );

    w.access.set_org_settings(&alice, &acme, off).await.unwrap();
    w.access.set_org_settings(&alice, &acme, off).await.unwrap();
    assert_eq!(w.access.org_settings(&alice, &acme).await.unwrap(), off);
    assert_eq!(w.store.org_settings(&acme).await.unwrap(), off);

    let resolved = |file| w.access.read_only_default(&acme, file);
    assert_eq!(
        resolved(None).await.unwrap(),
        ReadOnlyDefault {
            enabled: false,
            source: ReadOnlySource::Organization
        }
    );
    assert_eq!(
        resolved(Some(true)).await.unwrap(),
        ReadOnlyDefault {
            enabled: true,
            source: ReadOnlySource::Repository
        },
        "the repository's policy file beats the organization"
    );

    w.access
        .set_org_settings(&alice, &acme, OrgSettings::default())
        .await
        .unwrap();
    assert_eq!(
        resolved(None).await.unwrap(),
        ReadOnlyDefault {
            enabled: true,
            source: ReadOnlySource::Default
        },
        "clearing the setting falls back to the built-in default"
    );

    w.access.set_org_settings(&alice, &acme, off).await.unwrap();
    let log = w
        .audit
        .list(
            &AuditScope::Org(acme.clone()),
            &AuditQuery {
                limit: 100,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let notes: Vec<_> = log
        .iter()
        .rev()
        .filter(|e| e.action == AuditAction::OrgSettingChanged)
        .map(|e| e.detail.as_str())
        .collect();
    assert_eq!(
        notes,
        [
            "exclusive_read_only: unset -> false",
            "exclusive_read_only: false -> unset",
            "exclusive_read_only: unset -> false",
        ],
        "an unchanged value records nothing"
    );

    w.access.delete_org(&alice, &acme).await.unwrap();
    assert_eq!(
        w.store.org_settings(&acme).await.unwrap(),
        OrgSettings::default(),
        "deleting the organization drops its settings"
    );
}

pub async fn base_roles_reach_every_organization_member_and_new_repositories_take_the_default(
    store: Access,
) {
    use crate::org_settings::OrgSettings;
    let w = CreationWorld::new(store).await;
    let (acme, alice) = (user("acme"), session("alice"));
    let game = w
        .repos
        .create(&alice, &acme, "game", None, None)
        .await
        .unwrap()
        .id;
    let admin = w.access.principal(&game, &user("alice")).await.unwrap();
    let role = |who: &'static str, repo: &RepoId| {
        let (access, repo) = (&w.access, repo.clone());
        async move { access.effective_role(&repo, &user(who)).await.unwrap() }
    };
    assert_eq!(w.access.base_role(&admin, &game).await.unwrap(), None);
    assert_eq!(role("bob", &game).await, None, "no base role, no access");

    w.access
        .set_base_role(&admin, &game, Some(Role::Reader))
        .await
        .unwrap();
    assert_eq!(role("bob", &game).await, Some(Role::Reader));
    assert_eq!(
        role("erin", &game).await,
        None,
        "only members of the organization"
    );
    assert_eq!(role("alice", &game).await, Some(Role::Admin));
    assert_eq!(
        w.access.repos_of(&user("bob")).await.unwrap(),
        std::slice::from_ref(&game)
    );
    assert!(w.access.repos_of(&user("erin")).await.unwrap().is_empty());

    w.access
        .set_team_access(&admin, &game, "art", Role::Writer)
        .await
        .unwrap();
    let member = |name: &str, role, source| RepoMember {
        user: user(name),
        role,
        source,
    };
    assert_eq!(
        w.access.members(&admin, &game).await.unwrap(),
        [
            member("alice", Role::Admin, RoleSource::OrgOwner),
            member("bob", Role::Reader, RoleSource::Base),
            member("carol", Role::Writer, RoleSource::Team),
            member("dave", Role::Reader, RoleSource::Base),
        ],
        "the highest role wins and names its source"
    );
    w.access
        .set_base_role(&admin, &game, Some(Role::Writer))
        .await
        .unwrap();
    assert_eq!(
        w.access.members(&admin, &game).await.unwrap()[2],
        member("carol", Role::Writer, RoleSource::Team),
        "a team grant beats the base role on a tie"
    );

    let bob = w.access.principal(&game, &user("bob")).await.unwrap();
    let err = w
        .access
        .set_base_role(&bob, &game, Some(Role::Admin))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::Forbidden(_)), "{err}");
    let solo = w
        .repos
        .create(&alice, &user("alice"), "solo", None, None)
        .await
        .unwrap()
        .id;
    let own = w.access.principal(&solo, &user("alice")).await.unwrap();
    let err = w
        .access
        .set_base_role(&own, &solo, Some(Role::Reader))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "not_org_repo");
    assert_eq!(w.store.base_role(&solo).await.unwrap(), None);

    let default = OrgSettings {
        base_role: Some(Role::Maintainer),
        ..OrgSettings::default()
    };
    w.access
        .set_org_settings(&alice, &acme, default)
        .await
        .unwrap();
    let record = w
        .repos
        .create(&alice, &acme, "tools", None, None)
        .await
        .unwrap();
    let tools = record.id.clone();
    assert_eq!(
        role("bob", &tools).await,
        Some(Role::Maintainer),
        "the default applies"
    );
    assert_eq!(
        role("bob", &game).await,
        Some(Role::Writer),
        "existing ones keep theirs"
    );
    let personal = w
        .repos
        .create(&alice, &user("alice"), "other", None, None)
        .await
        .unwrap()
        .id;
    assert_eq!(
        w.store.base_role(&personal).await.unwrap(),
        None,
        "users' repositories take none"
    );
    w.access
        .set_org_settings(&alice, &acme, OrgSettings::default())
        .await
        .unwrap();
    assert_eq!(
        role("bob", &tools).await,
        Some(Role::Maintainer),
        "clearing the default keeps it"
    );
    assert_eq!(w.store.org_base_roles(&acme).await.unwrap(), {
        let mut want = vec![
            (game.clone(), Role::Writer),
            (tools.clone(), Role::Maintainer),
        ];
        want.sort();
        want
    });

    w.access.set_base_role(&admin, &game, None).await.unwrap();
    w.access.set_base_role(&admin, &game, None).await.unwrap();
    assert_eq!(role("bob", &game).await, None);
    let notes = |repo: &RepoId| {
        let (audit, repo) = (&w.audit, repo.clone());
        async move {
            let log = audit
                .list(
                    &AuditScope::Repo(repo),
                    &AuditQuery {
                        limit: 100,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            log.iter()
                .rev()
                .filter(|e| e.action == AuditAction::BaseRoleChanged)
                .map(|e| e.detail.to_string())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        notes(&game).await,
        [
            "base role: none -> reader",
            "base role: reader -> writer",
            "base role: writer -> none"
        ],
        "an unchanged value records nothing"
    );
    assert_eq!(
        notes(&tools).await,
        ["base role: none -> maintainer (organization default)"]
    );

    w.repos.delete(&alice, &record).await.unwrap();
    assert_eq!(
        w.store.base_role(&tools).await.unwrap(),
        None,
        "deleting drops it"
    );
    assert!(w.store.org_base_roles(&acme).await.unwrap().is_empty());
}

pub async fn organization_members_stop_at_the_cap(store: Access) {
    org_with_members(&store, "acme", "alice", &[]).await;
    let (acme, bob, carol) = (user("acme"), user("bob"), user("carol"));
    for name in ["bob", "carol"] {
        store.create_user(&user(name), at(0)).await.unwrap();
    }
    assert!(
        store
            .add_org_member_capped(&acme, &bob, OrgRole::Member, Some(2), None)
            .await
            .unwrap()
    );
    assert!(
        !store
            .add_org_member_capped(&acme, &bob, OrgRole::Member, Some(2), None)
            .await
            .unwrap(),
        "a member already there is not counted again"
    );
    let err = store
        .add_org_member_capped(&acme, &carol, OrgRole::Member, Some(2), None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::MemberLimitReached { ref org, limit: 2, .. } if org == "acme"),
        "{err}"
    );
    assert_eq!(store.org_role(&acme, &carol).await.unwrap(), None);
    assert!(
        store
            .add_org_member_capped(&acme, &carol, OrgRole::Member, None, None)
            .await
            .unwrap()
    );
}

pub async fn racing_member_adds_cannot_exceed_the_cap(store: Access) {
    org_with_members(&store, "acme", "alice", &[]).await;
    let mut tasks = Vec::new();
    for i in 0..10 {
        let store = store.clone();
        tasks.push(tokio::spawn(async move {
            let who = user(&format!("u{i}"));
            store.create_user(&who, at(0)).await.unwrap();
            store
                .add_org_member_capped(&user("acme"), &who, OrgRole::Member, Some(4), None)
                .await
        }));
    }
    let mut won = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(true) => won += 1,
            Ok(false) => unreachable!(),
            Err(e) => assert!(matches!(e, PynError::MemberLimitReached { .. }), "{e}"),
        }
    }
    assert_eq!(won, 3);
    assert_eq!(store.org_members(&user("acme")).await.unwrap().len(), 4);
}

pub async fn organization_invitations_stop_at_the_member_cap(store: Access) {
    org_with_members(&store, "acme", "alice", &[]).await;
    let (acme, bob, carol) = (user("acme"), user("bob"), user("carol"));
    for name in ["bob", "carol"] {
        store.create_user(&user(name), at(0)).await.unwrap();
    }
    let invite = |who: &UserId, from, until| OrgInvitation {
        org: acme.clone(),
        user: who.clone(),
        role: OrgRole::Member,
        invited_by: user("alice"),
        created_at: at(from),
        expires_at: at(until),
    };
    let first = invite(&bob, 1, 10);
    assert_eq!(
        store.create_org_invitation(&first, Some(2)).await.unwrap(),
        InvitationCreate::Created
    );
    assert_eq!(
        store.create_org_invitation(&first, Some(2)).await.unwrap(),
        InvitationCreate::AlreadyInvited,
        "an invitation already pending is not counted against itself"
    );
    let err = store
        .create_org_invitation(&invite(&carol, 2, 20), Some(2))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            PynError::MemberLimitReached {
                limit: 2,
                pending: 1,
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(store.org_invitations(&acme).await.unwrap().len(), 1);
    assert_eq!(
        store
            .create_org_invitation(&invite(&carol, 10, 20), Some(2))
            .await
            .unwrap(),
        InvitationCreate::Created,
        "an expired invitation holds no seat"
    );
}

pub async fn racing_invitations_cannot_exceed_the_cap(store: Access) {
    org_with_members(&store, "acme", "alice", &[]).await;
    let mut tasks = Vec::new();
    for i in 0..10 {
        let store = store.clone();
        tasks.push(tokio::spawn(async move {
            let who = user(&format!("u{i}"));
            store.create_user(&who, at(0)).await.unwrap();
            let invitation = OrgInvitation {
                org: user("acme"),
                user: who,
                role: OrgRole::Member,
                invited_by: user("alice"),
                created_at: at(1),
                expires_at: at(100),
            };
            store.create_org_invitation(&invitation, Some(4)).await
        }));
    }
    let mut won = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(InvitationCreate::Created) => won += 1,
            Ok(other) => unreachable!("{other:?}"),
            Err(e) => assert!(matches!(e, PynError::MemberLimitReached { .. }), "{e}"),
        }
    }
    assert_eq!(won, 3);
    assert_eq!(store.org_invitations(&user("acme")).await.unwrap().len(), 3);
}

/// A server invitation that makes its user a member of `org`.
fn invitation_into(
    (org, org_id): (&str, &AccountId),
    id: &str,
    created: i64,
    expires: i64,
) -> ServerInvitation {
    ServerInvitation {
        org_id: Some(org_id.clone()),
        grant: Some(InvitationGrant::Organization {
            org: user(org),
            role: OrgRole::Member,
        }),
        ..server_invitation(id, created, expires)
    }
}

pub async fn open_server_invitations_hold_seats_of_their_organization(store: Access) {
    org_with_members(&store, "acme", "alice", &[]).await;
    org_with_members(&store, "other", "bob", &[]).await;
    store.create_user(&user("carol"), at(0)).await.unwrap();
    let acme = id_of(&store, "acme").await;
    let other = id_of(&store, "other").await;
    let create = async |id: &str, from: i64, until: i64| {
        store
            .create_server_invitation(invitation_into(("acme", &acme), id, from, until), Some(3))
            .await
    };
    let invite = async |org: &str, who: &str, from: i64| {
        let invitation = OrgInvitation {
            org: user(org),
            user: user(who),
            role: OrgRole::Member,
            invited_by: user("alice"),
            created_at: at(from),
            expires_at: at(100),
        };
        store.create_org_invitation(&invitation, Some(3)).await
    };
    let full = |err: PynError| {
        assert!(
            matches!(
                err,
                PynError::MemberLimitReached {
                    limit: 3,
                    pending: 2,
                    ..
                }
            ),
            "{err}"
        );
    };
    store
        .create_server_invitation(
            invitation_into(("other", &other), "000000000000", 1, 100),
            Some(2),
        )
        .await
        .unwrap();
    store
        .create_server_invitation(server_invitation("111111111111", 1, 100), Some(0))
        .await
        .unwrap();
    invite("other", "carol", 1).await.unwrap();
    create("aaaaaaaaaaaa", 1, 10).await.unwrap();
    invite("acme", "bob", 1).await.unwrap();
    full(create("bbbbbbbbbbbb", 9, 100).await.unwrap_err());
    full(invite("acme", "carol", 9).await.unwrap_err());
    assert_eq!(store.list_server_invitations().await.unwrap().len(), 3);

    create("bbbbbbbbbbbb", 10, 100).await.unwrap();
    full(create("cccccccccccc", 11, 100).await.unwrap_err());
    let b = InviteId("bbbbbbbbbbbb".into());
    assert!(store.revoke_server_invitation(&b, at(12)).await.unwrap());
    create("cccccccccccc", 13, 100).await.unwrap();
    full(invite("acme", "carol", 14).await.unwrap_err());
    let c = InviteId("cccccccccccc".into());
    assert!(
        store
            .use_server_invitation(&c, &user("dana"), at(15))
            .await
            .unwrap()
    );
    assert_eq!(
        invite("acme", "carol", 16).await.unwrap(),
        InvitationCreate::Created
    );
}

pub async fn racing_invitations_of_both_kinds_cannot_exceed_the_cap(store: Access) {
    org_with_members(&store, "acme", "alice", &[]).await;
    for i in 0..5 {
        let who = user(&format!("u{i}"));
        store.create_user(&who, at(0)).await.unwrap();
    }
    let acme = id_of(&store, "acme").await;
    let mut tasks = Vec::new();
    for i in 0..10 {
        let store = store.clone();
        let acme = acme.clone();
        tasks.push(tokio::spawn(async move {
            if i % 2 == 0 {
                let invitation = invitation_into(("acme", &acme), &format!("{i:012}"), 1, 100);
                return store.create_server_invitation(invitation, Some(4)).await;
            }
            let invitation = OrgInvitation {
                org: user("acme"),
                user: user(&format!("u{}", i / 2)),
                role: OrgRole::Member,
                invited_by: user("alice"),
                created_at: at(1),
                expires_at: at(100),
            };
            let created = store.create_org_invitation(&invitation, Some(4)).await?;
            assert_eq!(created, InvitationCreate::Created);
            Ok(())
        }));
    }
    let mut won = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(()) => won += 1,
            Err(e) => assert!(matches!(e, PynError::MemberLimitReached { .. }), "{e}"),
        }
    }
    assert_eq!(won, 3);
    let stored = store.org_invitations(&user("acme")).await.unwrap().len()
        + store.list_server_invitations().await.unwrap().len();
    assert_eq!(stored, 3);
}

async fn id_of(store: &Access, name: &str) -> AccountId {
    store.account(&user(name)).await.unwrap().unwrap().id
}

pub async fn a_server_invitation_belongs_to_one_organization_not_its_name(store: Access) {
    org_with_members(&store, "acme", "alice", &[]).await;
    store.create_user(&user("carol"), at(0)).await.unwrap();
    let (acme, carol) = (user("acme"), user("carol"));
    let old = id_of(&store, "acme").await;
    let invitation = invitation_into(("acme", &old), "aaaaaaaaaaaa", 1, 100);
    store
        .create_server_invitation(invitation, None)
        .await
        .unwrap();
    let kept = store
        .get_server_invitation(&InviteId("aaaaaaaaaaaa".into()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.org_id.as_ref(), Some(&old));

    assert!(store.delete_org(&acme).await.unwrap());
    let join = async |id: &AccountId| {
        store
            .join_org_of_id(&acme, id, &carol, OrgRole::Owner, None, None)
            .await
            .unwrap()
    };
    assert_eq!(join(&old).await, None, "the organization is gone");
    store
        .create_org(&acme, &user("alice"), at(2))
        .await
        .unwrap();
    assert_eq!(join(&old).await, None, "the name is another's now");
    assert_eq!(store.org_role(&acme, &carol).await.unwrap(), None);

    // The earlier organization's invitation holds no seat in this one, nor does one made late for it.
    let new = id_of(&store, "acme").await;
    let late = invitation_into(("acme", &old), "bbbbbbbbbbbb", 3, 100);
    store.create_server_invitation(late, None).await.unwrap();
    let fresh = invitation_into(("acme", &new), "cccccccccccc", 4, 100);
    store
        .create_server_invitation(fresh, Some(2))
        .await
        .unwrap();
    assert_eq!(join(&new).await, Some(true));
    assert_eq!(join(&new).await, Some(false));
}

pub async fn an_organization_log_starts_with_the_organization_not_its_name(store: Access) {
    let clock = Arc::new(ManualClock::new(at(0)));
    let audit = Arc::new(MemoryAuditStore::new());
    let access = AccessService::new(
        store.clone(),
        clock.clone(),
        Arc::new(crate::MemoryLimitEvents::new()),
    )
    .with_registry(Arc::new(MemoryMetadataStore::new()))
    .with_audit(audit.clone());
    for name in ["alice", "mallory"] {
        store.create_user(&user(name), at(0)).await.unwrap();
    }
    let (alice, mallory, acme) = (session("alice"), session("mallory"), user("acme"));
    let query = |limit, before| AuditQuery {
        limit,
        before,
        ..Default::default()
    };
    let seen = async |who: &Identity, q: AuditQuery| -> Vec<String> {
        let events = access.org_audit(who, &acme, &q).await.unwrap();
        events.iter().map(|e| e.detail.clone()).collect()
    };
    let verified = async |who: &Identity, budget| {
        let mut cursor = None;
        let mut checked = 0;
        loop {
            let report = access
                .verify_org_audit(who, &acme, cursor.as_deref(), budget)
                .await
                .unwrap();
            assert_eq!(report.problems, [], "{budget}");
            checked += report.audit_events.unwrap();
            cursor = report.next;
            if cursor.is_none() {
                return checked;
            }
        }
    };

    access.create_org(&alice, "acme").await.unwrap();
    access.delete_org(&alice, &acme).await.unwrap();
    // The same instant as the deletion: the order of the entries tells the two apart, not the clock.
    access.create_org(&mallory, "acme").await.unwrap();
    let own = ["acme created, owner mallory"];
    assert_eq!(seen(&mallory, query(100, None)).await, own);
    for budget in [1, 100] {
        assert_eq!(verified(&mallory, budget).await, 1);
    }
    let newest = access
        .org_audit(&mallory, &acme, &query(1, None))
        .await
        .unwrap();
    assert_eq!(
        seen(&mallory, query(100, Some(newest[0].id))).await.len(),
        0
    );

    // An organization with no `org_created` entry is bounded by when it was made.
    access.delete_org(&mallory, &acme).await.unwrap();
    clock.advance(Duration::seconds(5));
    let now = clock.now();
    store.create_org(&acme, &user("alice"), now).await.unwrap();
    assert_eq!(seen(&alice, query(100, None)).await.len(), 0);
    assert_eq!(verified(&alice, 100).await, 0);
    access
        .create_team(&alice, &acme, "art", None, None)
        .await
        .unwrap();
    assert_eq!(seen(&alice, query(100, None)).await.len(), 1);
    assert_eq!(verified(&alice, 1).await, 1);

    let kept = audit
        .list(&AuditScope::Org(acme.clone()), &query(100, None))
        .await
        .unwrap();
    assert_eq!(kept.len(), 5, "nothing is removed from the log");
}

fn org_token() -> NewToken {
    NewToken {
        repo_access: RepoAccess::Public,
        grants: Default::default(),
        ..new_token("ci", "acme", &[], Vec::new())
    }
}

pub async fn an_organization_token_ends_with_its_organization(store: Access) {
    let clock = Arc::new(ManualClock::new(at(0)));
    let audit = Arc::new(MemoryAuditStore::new());
    let access = AccessService::new(
        store.clone(),
        clock.clone(),
        Arc::new(crate::MemoryLimitEvents::new()),
    )
    .with_registry(Arc::new(MemoryMetadataStore::new()))
    .with_audit(audit.clone());
    for name in ["alice", "mallory"] {
        store.create_user(&user(name), at(0)).await.unwrap();
    }
    let (alice, mallory, acme) = (session("alice"), session("mallory"), user("acme"));
    let org_scope = AuditScope::Org(acme.clone());
    let query = AuditQuery {
        limit: 100,
        ..Default::default()
    };
    let revocations = async |scope: AuditScope| {
        let events = audit.list(&scope, &query).await.unwrap();
        let revoked = events
            .iter()
            .filter(|e| e.action == AuditAction::TokenRevoked);
        revoked.map(|e| e.detail.clone()).collect::<Vec<_>>()
    };

    access.create_org(&alice, "acme").await.unwrap();
    let (old, secret) = access.create_token(&alice, org_token()).await.unwrap();
    access.identify(&secret).await.unwrap();
    clock.advance(Duration::seconds(5));
    access.delete_org(&alice, &acme).await.unwrap();
    let kept = store.get_token(&old.id).await.unwrap().unwrap();
    assert!(kept.revoked_at.is_some(), "the deletion revokes it");

    clock.advance(Duration::seconds(5));
    access.create_org(&mallory, "acme").await.unwrap();
    access
        .add_org_member(&mallory, &acme, &user("alice"), OrgRole::Member)
        .await
        .unwrap();
    assert!(access.identify(&secret).await.is_err());

    // As v0.4.7 left one: older than the organization holding the name, and not revoked.
    let (id, secret, secret_hash) = crate::token::generate().unwrap();
    let stale = TokenRecord {
        id,
        secret_hash,
        revoked_at: None,
        owner_id: None,
        ..old.clone()
    };
    store.create_token(stale.clone()).await.unwrap();
    assert!(access.identify(&secret).await.is_err());

    access.revoke_token(&alice, &old.id).await.unwrap();
    access.revoke_token(&alice, &stale.id).await.unwrap();
    assert_eq!(revocations(org_scope.clone()).await, Vec::<String>::new());
    assert_eq!(revocations(AuditScope::Server).await.len(), 2);

    // An entry v0.4.7 wrote into the new organization's log is kept and verified, but not shown.
    let leaked = format!("token {} \"ci\" of alice", old.id);
    let entry = crate::NewAuditEvent {
        at: clock.now(),
        ..event("alice", AuditAction::TokenRevoked, None, 0)
    };
    let entry = crate::NewAuditEvent {
        detail: leaked,
        ..entry
    };
    audit.record(&org_scope, entry).await.unwrap();
    let (own, current) = access.create_token(&mallory, org_token()).await.unwrap();
    access.identify(&current).await.unwrap();
    access.revoke_token(&mallory, &own.id).await.unwrap();

    let all = access.org_audit(&mallory, &acme, &query).await.unwrap();
    let old_id = old.id.to_string();
    assert!(all.iter().all(|e| !e.detail.contains(&old_id)), "{all:?}");
    assert_eq!(all.len(), 4, "{all:?}");
    // A page stays full around a hidden entry.
    let two = AuditQuery {
        limit: 3,
        ..Default::default()
    };
    let page = access.org_audit(&mallory, &acme, &two).await.unwrap();
    assert_eq!(page, all[..3]);
    let report = access
        .verify_org_audit(&mallory, &acme, None, 100)
        .await
        .unwrap();
    assert_eq!((report.audit_events, report.problems), (Some(5), vec![]));
}

/// Server replicas do not share a clock, so nothing about an organization's own tokens or log may turn on a time.
pub async fn an_organization_keeps_its_tokens_and_log_when_the_clock_steps_back(store: Access) {
    let clock = Arc::new(ManualClock::new(at(10)));
    let audit = Arc::new(MemoryAuditStore::new());
    let access = AccessService::new(
        store.clone(),
        clock.clone(),
        Arc::new(crate::MemoryLimitEvents::new()),
    )
    .with_registry(Arc::new(MemoryMetadataStore::new()))
    .with_audit(audit);
    store.create_user(&user("alice"), at(0)).await.unwrap();
    let (alice, acme) = (session("alice"), user("acme"));
    let query = AuditQuery {
        limit: 100,
        ..Default::default()
    };

    access.create_org(&alice, "acme").await.unwrap();
    access.delete_org(&alice, &acme).await.unwrap();
    clock.advance(Duration::minutes(1));
    access.create_org(&alice, "acme").await.unwrap();

    clock.advance(Duration::minutes(-5));
    let (_, secret) = access.create_token(&alice, org_token()).await.unwrap();
    access.identify(&secret).await.unwrap();

    let shown = access.org_audit(&alice, &acme, &query).await.unwrap();
    assert_eq!(shown.len(), 2, "{shown:?}");
    let report = access
        .verify_org_audit(&alice, &acme, None, 100)
        .await
        .unwrap();
    assert_eq!((report.audit_events, report.problems), (Some(2), vec![]));
}

/// A token v0.4.7 left behind for a deleted organization stays dead whoever takes the name.
pub async fn an_organization_token_is_not_taken_over_by_a_renamed_account(store: Access) {
    let access = AccessService::new(
        store.clone(),
        Arc::new(ManualClock::new(at(10))),
        Arc::new(crate::MemoryLimitEvents::new()),
    )
    .with_registry(Arc::new(MemoryMetadataStore::new()));
    for name in ["alice", "bob"] {
        store.create_user(&user(name), at(0)).await.unwrap();
    }
    let (id, secret, secret_hash) = crate::token::generate().unwrap();
    let left = TokenRecord {
        id,
        secret_hash,
        owner: user("acme"),
        owner_id: None,
        expires_at: None,
        ..token("aaaaaaaaaaaa", "alice", 1)
    };
    store.create_token(left).await.unwrap();
    assert!(access.identify(&secret).await.is_err());
    store
        .rename_account(&user("bob"), &user("acme"), at(5), &[])
        .await
        .unwrap();
    assert!(access.identify(&secret).await.is_err());
}

/// Events an organization logged before its `org_created` entry was written are its own.
pub async fn an_organization_log_keeps_what_preceded_its_first_entry(store: Access) {
    let clock = Arc::new(ManualClock::new(at(0)));
    let audit = Arc::new(MemoryAuditStore::new());
    let access = AccessService::new(
        store.clone(),
        clock.clone(),
        Arc::new(crate::MemoryLimitEvents::new()),
    )
    .with_registry(Arc::new(MemoryMetadataStore::new()))
    .with_audit(audit.clone());
    for name in ["alice", "mallory"] {
        store.create_user(&user(name), at(0)).await.unwrap();
    }
    let (alice, mallory, acme) = (session("alice"), session("mallory"), user("acme"));
    access.create_org(&alice, "acme").await.unwrap();
    access.delete_org(&alice, &acme).await.unwrap();

    clock.advance(Duration::seconds(5));
    store
        .create_org(&acme, &user("mallory"), clock.now())
        .await
        .unwrap();
    access
        .create_team(&mallory, &acme, "art", None, None)
        .await
        .unwrap();
    let scope = AuditScope::Org(acme.clone());
    let created = event("mallory", AuditAction::OrgCreated, None, 0);
    let created = crate::NewAuditEvent {
        at: clock.now(),
        ..created
    };
    audit.record(&scope, created).await.unwrap();

    let query = AuditQuery {
        limit: 100,
        ..Default::default()
    };
    let shown = access.org_audit(&mallory, &acme, &query).await.unwrap();
    assert_eq!(shown.len(), 2, "{shown:?}");
    let report = access
        .verify_org_audit(&mallory, &acme, None, 100)
        .await
        .unwrap();
    assert_eq!((report.audit_events, report.problems), (Some(2), vec![]));
}

pub async fn organization_ownership_stops_at_the_owned_cap(store: Access) {
    org_with_members(&store, "one", "alice", &[]).await;
    org_with_members(&store, "two", "bob", &["alice"]).await;
    let (alice, bob) = (user("alice"), user("bob"));
    let (one, two, three) = (user("one"), user("two"), user("three"));
    let owned = |org: &UserId| {
        let store = store.clone();
        let (org, alice) = (org.clone(), alice.clone());
        async move { store.org_role(&org, &alice).await.unwrap() }
    };

    let err = store
        .add_org_member_capped(&one, &bob, OrgRole::Owner, None, Some(1))
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::OwnedOrgLimitReached { ref user, limit: 1 } if user == "bob"),
        "{err}"
    );
    assert_eq!(store.org_role(&one, &bob).await.unwrap(), None);
    assert_eq!(owned(&two).await, Some(OrgRole::Member));
    let err = store
        .set_org_role(&two, &alice, OrgRole::Owner, Some(1))
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::OwnedOrgLimitReached { limit: 1, .. }),
        "{err}"
    );
    assert_eq!(owned(&two).await, Some(OrgRole::Member));
    let err = store
        .create_org_with_events(
            &three,
            &AccountId::generate(AccountKind::Org).unwrap(),
            &alice,
            at(2),
            Some(1),
            &[],
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::OwnedOrgLimitReached { .. }),
        "{err}"
    );
    assert_eq!(store.org_role(&three, &alice).await.unwrap(), None);
    assert!(
        !store.account(&three).await.unwrap().is_some(),
        "a refused creation leaves no organization"
    );

    let invite = OrgInvitation {
        org: one.clone(),
        user: bob.clone(),
        role: OrgRole::Owner,
        invited_by: alice.clone(),
        created_at: at(3),
        expires_at: at(100),
    };
    store.create_org_invitation(&invite, None).await.unwrap();
    let err = store
        .accept_org_invitation(&one, &bob, at(4), None, Some(1))
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::OwnedOrgLimitReached { .. }),
        "{err}"
    );
    assert_eq!(
        store.org_invitations(&one).await.unwrap().len(),
        1,
        "the invitation stays"
    );

    assert_eq!(
        store
            .set_org_role(&two, &alice, OrgRole::Owner, Some(2))
            .await
            .unwrap(),
        OrgMemberChange::Done(OrgRole::Member.into()),
        "under the cap"
    );
    assert!(
        matches!(
            store
                .set_org_role(&two, &alice, OrgRole::Owner, Some(0))
                .await
                .unwrap(),
            OrgMemberChange::Done(MaybeKnown::Known(OrgRole::Owner))
        ),
        "already an owner is not counted again"
    );
    assert!(
        store
            .create_org_with_events(
                &three,
                &AccountId::generate(AccountKind::Org).unwrap(),
                &alice,
                at(5),
                None,
                &[]
            )
            .await
            .unwrap(),
        "no cap, no refusal"
    );
    assert_eq!(
        store
            .orgs_of(&alice)
            .await
            .unwrap()
            .iter()
            .filter(|(_, r)| *r == OrgRole::Owner)
            .count(),
        3
    );
    assert_eq!(owned(&one).await, Some(OrgRole::Owner));
}

pub async fn the_member_cap_is_reported_before_the_owned_organization_cap(store: Access) {
    org_with_members(&store, "acme", "alice", &[]).await;
    let (acme, bob) = (user("acme"), user("bob"));
    store.create_user(&bob, at(0)).await.unwrap();
    let err = store
        .add_org_member_capped(&acme, &bob, OrgRole::Owner, Some(1), Some(0))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::MemberLimitReached { .. }), "{err}");
    store
        .create_org_invitation(
            &OrgInvitation {
                org: acme.clone(),
                user: bob.clone(),
                role: OrgRole::Owner,
                invited_by: user("alice"),
                created_at: at(1),
                expires_at: at(100),
            },
            None,
        )
        .await
        .unwrap();
    let err = store
        .accept_org_invitation(&acme, &bob, at(2), Some(1), Some(0))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::MemberLimitReached { .. }), "{err}");
    assert_eq!(store.org_invitations(&acme).await.unwrap().len(), 1);
    let err = store
        .add_org_member_capped(&acme, &bob, OrgRole::Owner, None, Some(0))
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::OwnedOrgLimitReached { .. }),
        "{err}"
    );
}

pub async fn racing_ownership_grants_cannot_exceed_the_owned_cap(store: Access) {
    store.create_user(&user("alice"), at(0)).await.unwrap();
    let mut tasks = Vec::new();
    for i in 0..10 {
        let store = store.clone();
        tasks.push(tokio::spawn(async move {
            store
                .create_org_with_events(
                    &user(&format!("org{i}")),
                    &AccountId::generate(AccountKind::Org).unwrap(),
                    &user("alice"),
                    at(1),
                    Some(3),
                    &[],
                )
                .await
        }));
    }
    let mut won = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(true) => won += 1,
            Ok(false) => unreachable!(),
            Err(e) => assert!(matches!(e, PynError::OwnedOrgLimitReached { .. }), "{e}"),
        }
    }
    assert_eq!(won, 3);
    let owned = store.orgs_of(&user("alice")).await.unwrap();
    assert_eq!(owned.len(), 3);
}

fn group(id: &str, name: &str) -> crate::ResourceOwner {
    crate::ResourceOwner {
        id: id.into(),
        name: name.into(),
        storage_bytes: None,
        created_at: at(0),
    }
}

pub async fn resource_owners_hold_members_limits_and_leave_with_their_owner(store: Access) {
    use crate::{ResourceOwnerDelete, ResourceOwnerMove};
    let (alice, bob) = (user("alice"), user("bob"));
    org_with_members(&store, "acme", "alice", &["bob"]).await;
    let acme = user("acme");
    assert!(
        store
            .create_resource_owner(&group("r2", "beta"))
            .await
            .unwrap()
    );
    assert!(
        store
            .create_resource_owner(&group("r1", "alpha"))
            .await
            .unwrap()
    );
    assert!(
        !store
            .create_resource_owner(&group("r3", "alpha"))
            .await
            .unwrap(),
        "names are unique"
    );
    let listed: Vec<_> = store
        .list_resource_owners()
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.name)
        .collect();
    assert_eq!(listed, ["alpha", "beta"]);
    assert_eq!(store.resource_owner_of(&alice).await.unwrap(), None);

    assert_eq!(
        store.move_into_resource_owner(&alice, "r1").await.unwrap(),
        ResourceOwnerMove::Moved(None)
    );
    store.move_into_resource_owner(&acme, "r1").await.unwrap();
    assert_eq!(
        store.move_into_resource_owner(&bob, "nope").await.unwrap(),
        ResourceOwnerMove::NoResourceOwner
    );
    assert_eq!(
        store.resource_owner_members("r1").await.unwrap(),
        [acme.clone(), alice.clone()]
    );
    let moved = store.move_into_resource_owner(&alice, "r2").await.unwrap();
    assert!(matches!(&moved, ResourceOwnerMove::Moved(Some(p)) if p.name == "alpha"));
    assert_eq!(
        store.resource_owner_of(&alice).await.unwrap().unwrap().name,
        "beta"
    );
    assert_eq!(
        store.resource_owner_members("r1").await.unwrap(),
        std::slice::from_ref(&acme)
    );

    let limited = store
        .set_resource_owner_limit("r1", Some(500))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(limited.storage_bytes, Some(500));
    assert_eq!(
        store
            .resource_owner("alpha")
            .await
            .unwrap()
            .unwrap()
            .storage_bytes,
        Some(500)
    );
    assert_eq!(
        store.set_resource_owner_limit("zz", Some(1)).await.unwrap(),
        None
    );

    assert_eq!(
        store.delete_resource_owner("r1").await.unwrap(),
        ResourceOwnerDelete::NotEmpty
    );
    assert!(store.resource_owner("alpha").await.unwrap().is_some());
    assert!(store.delete_org(&acme).await.unwrap());
    assert!(
        store.resource_owner_members("r1").await.unwrap().is_empty(),
        "deleting an owner leaves its group"
    );
    assert_eq!(
        store.delete_resource_owner("r1").await.unwrap(),
        ResourceOwnerDelete::Deleted
    );
    assert_eq!(
        store.delete_resource_owner("r1").await.unwrap(),
        ResourceOwnerDelete::NotFound
    );
    assert_eq!(
        store
            .leave_resource_owner(&alice, "r2")
            .await
            .unwrap()
            .unwrap()
            .name,
        "beta"
    );
    assert_eq!(
        store.leave_resource_owner(&alice, "r2").await.unwrap(),
        None
    );
    assert_eq!(
        store.delete_resource_owner("r2").await.unwrap(),
        ResourceOwnerDelete::Deleted
    );
}

pub async fn owner_limits_are_patched_listed_and_dropped_with_an_organization(store: Access) {
    use crate::{Limits, LimitsChange};
    let (alice, acme) = (user("alice"), user("acme"));
    for name in ["alice", "zed"] {
        store.create_user(&user(name), at(0)).await.unwrap();
    }
    assert_eq!(store.owner_limits(&alice).await.unwrap(), Limits::default());
    assert!(store.list_owner_limits().await.unwrap().is_empty());

    let set = store
        .update_owner_limits(
            &alice,
            LimitsChange {
                repositories: Some(Some(3)),
                storage_bytes: Some(Some(1000)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        set,
        Limits {
            repositories: Some(3),
            members: None,
            owned_orgs: None,
            storage_bytes: Some(1000)
        }
    );
    let patched = store
        .update_owner_limits(
            &alice,
            LimitsChange {
                repositories: Some(None),
                members: Some(Some(0)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        patched,
        Limits {
            repositories: None,
            members: Some(0),
            owned_orgs: None,
            storage_bytes: Some(1000)
        },
        "an absent field is untouched and null clears"
    );
    assert_eq!(store.owner_limits(&alice).await.unwrap(), patched);

    org_with_members(&store, "acme", "bob", &[]).await;
    store
        .update_owner_limits(
            &acme,
            LimitsChange {
                members: Some(Some(5)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    store
        .update_owner_limits(
            &user("zed"),
            LimitsChange {
                storage_bytes: Some(Some(1)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    store
        .update_owner_limits(
            &user("zed"),
            LimitsChange {
                storage_bytes: Some(None),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let listed: Vec<_> = store
        .list_owner_limits()
        .await
        .unwrap()
        .into_iter()
        .map(|(o, _)| o.to_string())
        .collect();
    assert_eq!(
        listed,
        ["acme", "alice"],
        "owners with nothing set are not listed"
    );

    assert!(store.delete_org(&acme).await.unwrap());
    assert_eq!(store.owner_limits(&acme).await.unwrap(), Limits::default());
}

fn identity(id: &str, owner: &str, subject: &str, minute: i64) -> crate::ExternalIdentity {
    crate::ExternalIdentity {
        id: id.to_string(),
        user: user(owner),
        issuer: "https://idp.example".to_string(),
        subject: subject.to_string(),
        email: None,
        created_at: at(minute),
        last_sign_in_at: None,
    }
}

fn external(name: &str, email: Option<&str>, subject: &str) -> crate::NewExternalAccount {
    crate::NewExternalAccount {
        id: AccountId::generate(AccountKind::User).unwrap(),
        user: user(name),
        email: email.map(str::to_string),
        identity: identity(&format!("id-{name}"), name, subject, 0),
    }
}

pub async fn external_accounts_are_created_with_their_link_and_no_password(store: Access) {
    use crate::ExternalCreate::*;
    assert_eq!(
        store
            .create_external_account(external("alice", Some("a@example.org"), "sub-a"))
            .await
            .unwrap(),
        Created
    );
    let alice = store.account(&user("alice")).await.unwrap().unwrap();
    assert_eq!(alice.status(), AccountStatus::Active);
    assert_eq!(alice.email.as_deref(), Some("a@example.org"));
    assert!(alice.email_verified_at.is_some() && !alice.is_admin);
    assert!(store.password_hash(&user("alice")).await.unwrap().is_none());
    assert_eq!(
        store
            .find_external_identity("https://idp.example", "sub-a")
            .await
            .unwrap(),
        Some(identity("id-alice", "alice", "sub-a", 0))
    );
    assert!(
        store
            .find_external_identity("https://other.example", "sub-a")
            .await
            .unwrap()
            .is_none(),
        "a subject belongs to its issuer"
    );

    assert_eq!(
        store
            .create_external_account(external("alice", None, "sub-new"))
            .await
            .unwrap(),
        NameTaken
    );
    assert_eq!(
        store
            .create_external_account(external("bob", None, "sub-a"))
            .await
            .unwrap(),
        IdentityTaken
    );
    assert_eq!(
        store
            .create_external_account(external("carol", Some("a@example.org"), "sub-c"))
            .await
            .unwrap(),
        EmailTaken
    );
    for name in ["bob", "carol"] {
        assert!(
            store.account(&user(name)).await.unwrap().is_none(),
            "a refused account leaves nothing behind: {name}"
        );
    }
    assert!(
        store
            .find_external_identity("https://idp.example", "sub-c")
            .await
            .unwrap()
            .is_none()
    );

    assert_eq!(
        store
            .create_external_account(external("dave", None, "sub-d"))
            .await
            .unwrap(),
        Created
    );
    let dave = store.account(&user("dave")).await.unwrap().unwrap();
    assert!(dave.email.is_none() && dave.email_verified_at.is_none());
}

pub async fn identities_link_once_list_oldest_first_and_record_sign_ins(store: Access) {
    store.ensure_user(&user("alice"), at(0)).await.unwrap();
    store.ensure_user(&user("bob"), at(0)).await.unwrap();
    assert_eq!(
        store
            .link_external_identity(identity("i2", "alice", "s2", 2), None)
            .await
            .unwrap(),
        crate::IdentityLink::Linked
    );
    assert_eq!(
        store
            .link_external_identity(identity("i1", "alice", "s1", 1), None)
            .await
            .unwrap(),
        crate::IdentityLink::Linked
    );
    assert_eq!(
        store
            .link_external_identity(identity("i3", "bob", "s1", 3), None)
            .await
            .unwrap(),
        crate::IdentityLink::Taken,
        "a provider subject links to one account"
    );
    let ids: Vec<_> = store
        .list_external_identities(&user("alice"))
        .await
        .unwrap()
        .into_iter()
        .map(|i| i.id)
        .collect();
    assert_eq!(ids, ["i1", "i2"]);
    assert!(
        store
            .list_external_identities(&user("bob"))
            .await
            .unwrap()
            .is_empty()
    );

    store
        .touch_external_identity("i1", Some("new@example.org"), at(9))
        .await
        .unwrap();
    store
        .touch_external_identity("i1", None, at(10))
        .await
        .unwrap();
    let found = store
        .find_external_identity("https://idp.example", "s1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.last_sign_in_at, Some(at(10)));
    assert_eq!(found.email.as_deref(), Some("new@example.org"));
}

pub async fn the_last_way_to_sign_in_cannot_be_unlinked(store: Access) {
    use crate::IdentityUnlink::*;
    store
        .create_external_account(external("alice", None, "s-alice"))
        .await
        .unwrap();
    store.ensure_user(&user("bob"), at(0)).await.unwrap();
    store
        .link_external_identity(identity("i-bob", "bob", "s-bob", 1), None)
        .await
        .unwrap();

    assert_eq!(
        store
            .unlink_external_identity(&user("bob"), "id-alice")
            .await
            .unwrap(),
        NotFound,
        "another account's link"
    );
    assert_eq!(
        store
            .unlink_external_identity(&user("alice"), "nope")
            .await
            .unwrap(),
        NotFound
    );
    assert_eq!(
        store
            .unlink_external_identity(&user("alice"), "id-alice")
            .await
            .unwrap(),
        LastCredential,
        "no password and no other link"
    );

    store
        .link_external_identity(identity("second", "alice", "s-alice-2", 2), None)
        .await
        .unwrap();
    assert_eq!(
        store
            .unlink_external_identity(&user("alice"), "id-alice")
            .await
            .unwrap(),
        Removed
    );
    assert!(
        store
            .find_external_identity("https://idp.example", "s-alice")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .unlink_external_identity(&user("alice"), "second")
            .await
            .unwrap(),
        LastCredential
    );

    store
        .set_password_hash(&user("alice"), "hash")
        .await
        .unwrap();
    assert_eq!(
        store
            .unlink_external_identity(&user("alice"), "second")
            .await
            .unwrap(),
        Removed,
        "a password is another way in"
    );
}

pub async fn an_identity_links_only_while_the_starting_credential_works(store: Access) {
    use crate::IdentityLink::*;
    let (alice, bob) = (user("alice"), user("bob"));
    store.ensure_user(&alice, at(0)).await.unwrap();
    store.ensure_user(&bob, at(0)).await.unwrap();
    store
        .create_session(crate::SessionRecord {
            id_hash: "s1".into(),
            user: alice.clone(),
            csrf_token: "csrf".into(),
            created_at: at(0),
            expires_at: at(60),
            last_used_at: at(0),
        })
        .await
        .unwrap();
    let link = async |id: &str, owner: &str, minute: i64, key: &str| {
        store
            .link_external_identity(identity(id, owner, id, minute), Some(key))
            .await
            .unwrap()
    };
    assert_eq!(link("i1", "bob", 1, "session:s1").await, CredentialEnded);
    assert_eq!(link("i2", "alice", 61, "session:s1").await, CredentialEnded);
    assert_eq!(link("i3", "alice", 1, "token:nope").await, CredentialEnded);
    assert_eq!(link("i4", "alice", 1, "other").await, CredentialEnded);
    assert_eq!(link("i5", "alice", 1, "session:s1").await, Linked);
    assert!(store.delete_session("s1").await.unwrap());
    assert_eq!(link("i6", "alice", 2, "session:s1").await, CredentialEnded);
    let linked = store.list_external_identities(&alice).await.unwrap();
    assert_eq!(linked.len(), 1);
}

pub async fn racing_unlinks_leave_one_way_to_sign_in(store: Access) {
    store.ensure_user(&user("alice"), at(0)).await.unwrap();
    for n in 0..2 {
        store
            .link_external_identity(
                identity(&format!("i{n}"), "alice", &format!("s{n}"), n),
                None,
            )
            .await
            .unwrap();
    }
    let mut tasks = Vec::new();
    for n in 0..2 {
        let store = store.clone();
        tasks.push(tokio::spawn(async move {
            store
                .unlink_external_identity(&user("alice"), &format!("i{n}"))
                .await
                .unwrap()
        }));
    }
    let mut removed = 0;
    for task in tasks {
        if task.await.unwrap() == crate::IdentityUnlink::Removed {
            removed += 1;
        }
    }
    assert_eq!(removed, 1);
    assert_eq!(
        store
            .list_external_identities(&user("alice"))
            .await
            .unwrap()
            .len(),
        1
    );
}

fn flow(hash: &str, expires: i64) -> crate::OidcFlow {
    crate::OidcFlow {
        state_hash: hash.to_string(),
        binding_hash: format!("binding-{hash}"),
        nonce: format!("nonce-{hash}"),
        code_verifier: format!("verifier-{hash}"),
        link_user: None,
        link_credential: None,
        return_to: Some("/repos".to_string()),
        expires_at: at(expires),
    }
}

pub async fn sign_in_flows_are_taken_once_and_swept_when_expired(store: Access) {
    store.ensure_user(&user("alice"), at(0)).await.unwrap();
    let mut linking = flow("link", 20);
    linking.link_user = Some(user("alice"));
    linking.link_credential = Some("session:abc".to_string());
    linking.return_to = None;
    store.put_oidc_flow(flow("one", 10)).await.unwrap();
    store.put_oidc_flow(linking.clone()).await.unwrap();

    assert_eq!(
        store.take_oidc_flow("one").await.unwrap(),
        Some(flow("one", 10))
    );
    assert!(store.take_oidc_flow("one").await.unwrap().is_none(), "once");
    assert!(store.take_oidc_flow("nope").await.unwrap().is_none());

    store.put_oidc_flow(flow("two", 10)).await.unwrap();
    store.delete_expired_oidc_flows(at(10)).await.unwrap();
    assert!(
        store.take_oidc_flow("two").await.unwrap().is_none(),
        "expired"
    );
    assert_eq!(store.take_oidc_flow("link").await.unwrap(), Some(linking));
}

pub async fn sign_in_tokens_are_revoked_apart_from_created_ones(store: Access) {
    for name in ["alice", "bob"] {
        store.ensure_user(&user(name), at(0)).await.unwrap();
    }
    for (id, owner, sign_in) in [
        ("aaaaaaaaaaaa", "alice", true),
        ("bbbbbbbbbbbb", "alice", false),
        ("cccccccccccc", "bob", true),
    ] {
        let record = TokenRecord {
            sign_in,
            ..token(id, owner, 1)
        };
        store.create_token(record).await.unwrap();
    }
    store
        .revoke_sign_in_tokens(&user("alice"), at(10))
        .await
        .unwrap();
    let revoked = |id: &'static str| {
        let store = store.clone();
        async move {
            store
                .get_token(&TokenId(id.into()))
                .await
                .unwrap()
                .unwrap()
                .revoked_at
        }
    };
    assert_eq!(revoked("aaaaaaaaaaaa").await, Some(at(10)));
    assert_eq!(revoked("bbbbbbbbbbbb").await, None);
    assert_eq!(revoked("cccccccccccc").await, None);
}

const KEY: &str = include_str!("../tests/fixtures/keys/ed1.pub");

pub async fn account_routes_need_a_full_scope_credential(store: Access) {
    let meta = Arc::new(MemoryMetadataStore::new());
    let clock = Arc::new(ManualClock::new(at(0)));
    let access = AccessService::new(
        store.clone(),
        clock,
        Arc::new(crate::MemoryLimitEvents::new()),
    )
    .with_registry(meta.clone());
    let game = RepoId::new("alice/game");
    store.create_user(&user("alice"), at(0)).await.unwrap();
    meta.create_repo(repo_record("alice/game", "alice", "game"))
        .await
        .unwrap();
    access.add_creator(&game, &user("alice")).await.unwrap();
    let scoped = |permissions: &[Permission], repos: Vec<RepoId>| Identity {
        user: user("alice"),
        credential: Credential::Token(crate::fixtures::token_record(
            "tk",
            "alice",
            permissions,
            repos,
            at(0),
        )),
    };
    let narrow = [
        scoped(&[Permission::Read], Vec::new()),
        scoped(&Permission::ALL, Vec::new()),
        scoped(&Permission::ALL, vec![game.clone()]),
        scoped(
            &[Permission::Read, Permission::ManageUsers],
            vec![game.clone()],
        ),
    ];
    let alice = user("alice");
    for who in &narrow {
        let read = [Permission::Read];
        let refused = [
            access.add_ssh_key(who, None, KEY).await.err(),
            access.list_ssh_keys(who, &alice).await.err(),
            access.delete_ssh_key(who, &alice, "x").await.err(),
            access.list_tokens(who, &alice).await.err(),
            access.revoke_token(who, &TokenId("x".into())).await.err(),
            access
                .create_token(who, new_token("ci", "alice", &read, vec![game.clone()]))
                .await
                .err(),
            access
                .change_password(who, None, "a long enough password", None)
                .await
                .err(),
            access.external_identities(who).await.err(),
            access.unlink_external_identity(who, None, "x").await.err(),
        ];
        for err in refused {
            assert!(
                matches!(err, Some(PynError::FullSignInRequired)),
                "{who:?}: {err:?}"
            );
        }
        assert!(!access.is_server_admin(who).await.unwrap());
    }

    let full = Identity {
        user: user("alice"),
        credential: Credential::Token(TokenRecord {
            sign_in: true,
            grants: TokenRecord::full_grants(),
            ..crate::fixtures::token_record("tk", "alice", &[], Vec::new(), at(0))
        }),
    };
    assert!(full.is_full_scope() && session("alice").is_full_scope());
    access.add_ssh_key(&full, None, KEY).await.unwrap();
    assert_eq!(access.list_ssh_keys(&full, &alice).await.unwrap().len(), 1);
    let (made, _) = access
        .create_token(
            &session("alice"),
            new_token("ci", "alice", &[Permission::Read], vec![game]),
        )
        .await
        .unwrap();
    assert_eq!(made.repos.len(), 1);
    assert_eq!(access.list_tokens(&full, &alice).await.unwrap().len(), 1);
    access.revoke_token(&full, &made.id).await.unwrap();
}

pub async fn a_token_mints_nothing_that_outlives_it(store: Access) {
    let meta = Arc::new(MemoryMetadataStore::new());
    let access = AccessService::new(
        store.clone(),
        Arc::new(ManualClock::new(at(0))),
        Arc::new(crate::MemoryLimitEvents::new()),
    )
    .with_registry(meta.clone());
    let game = RepoId::new("alice/game");
    store.create_user(&user("alice"), at(0)).await.unwrap();
    meta.create_repo(repo_record("alice/game", "alice", "game"))
        .await
        .unwrap();
    access.add_creator(&game, &user("alice")).await.unwrap();
    let signed_in = TokenRecord {
        sign_in: true,
        grants: TokenRecord::full_grants(),
        ..token("tk", "alice", 0)
    };
    store.create_token(signed_in.clone()).await.unwrap();
    let full = Identity {
        user: user("alice"),
        credential: Credential::Token(signed_in),
    };
    let expiry = |asked| {
        let (access, full, game) = (&access, &full, game.clone());
        async move {
            let req = NewToken {
                expiry: asked,
                ..new_token("ci", "alice", &[Permission::Read], vec![game])
            };
            access.create_token(full, req).await.unwrap().0.expires_at
        }
    };
    assert_eq!(expiry(TokenExpiry::Never).await, Some(at(60)));
    assert_eq!(expiry(TokenExpiry::Default).await, Some(at(60)));
    assert_eq!(expiry(TokenExpiry::At(at(500))).await, Some(at(60)));
    assert_eq!(expiry(TokenExpiry::At(at(30))).await, Some(at(30)));
    let made = access
        .create_token(
            &session("alice"),
            new_token("ci", "alice", &[Permission::Read], vec![game]),
        )
        .await
        .unwrap()
        .0;
    assert_eq!(made.expires_at, None);
}

pub async fn managers_cannot_act_on_admins_or_repository_owners(store: Access) {
    let meta = Arc::new(MemoryMetadataStore::new());
    let access = AccessService::new(
        store.clone(),
        Arc::new(ManualClock::new(at(0))),
        Arc::new(crate::MemoryLimitEvents::new()),
    )
    .with_registry(meta.clone());
    let alice = session("alice");
    access.create_org(&alice, "acme").await.unwrap();
    let game = RepoId::new("acme/game");
    meta.create_repo(repo_record("acme/game", "acme", "game"))
        .await
        .unwrap();
    for name in ["bob", "carol", "root"] {
        store.create_user(&user(name), at(0)).await.unwrap();
    }
    store.set_admin(&user("root"), true).await.unwrap();
    for name in ["bob", "carol", "root"] {
        store
            .add_org_member(&user("acme"), &user(name), OrgRole::Member)
            .await
            .unwrap();
    }
    let owner = access.principal(&game, &user("alice")).await.unwrap();
    for (name, role) in [
        ("bob", Role::Admin),
        ("carol", Role::Writer),
        ("root", Role::Admin),
    ] {
        access
            .set_user_role(&owner, &game, &user(name), role)
            .await
            .unwrap();
    }
    let (bob, root) = (session("bob"), session("root"));
    assert!(access.list_tokens(&bob, &user("carol")).await.is_ok());
    for target in ["alice", "root"] {
        let err = access.list_tokens(&bob, &user(target)).await.unwrap_err();
        assert!(matches!(err, PynError::Forbidden(_)), "{target}: {err}");
        let err = access.list_ssh_keys(&bob, &user(target)).await.unwrap_err();
        assert!(
            matches!(err, PynError::ServerAdminRequired),
            "{target}: {err}"
        );
    }
    assert!(access.list_tokens(&root, &user("alice")).await.is_ok());
    assert!(access.is_server_admin(&root).await.unwrap());

    let only_users = |permissions: &[Permission]| Identity {
        user: user("root"),
        credential: Credential::Token(crate::fixtures::token_record(
            "tk",
            "root",
            permissions,
            Vec::new(),
            at(0),
        )),
    };
    assert!(
        !access
            .is_server_admin(&only_users(&[Permission::ManageUsers]))
            .await
            .unwrap()
    );
    assert!(
        !access
            .is_server_admin(&only_users(&Permission::ALL))
            .await
            .unwrap(),
        "a fine-grained token holding every grant is not full scope"
    );
    let sign_in = TokenRecord {
        sign_in: true,
        grants: TokenRecord::full_grants(),
        ..token("tk", "root", 0)
    };
    assert!(
        access
            .is_server_admin(&Identity {
                user: user("root"),
                credential: Credential::Token(sign_in)
            })
            .await
            .unwrap()
    );
}

pub async fn a_manager_cannot_change_a_member_who_ranks_above_them(store: Access) {
    let meta = Arc::new(MemoryMetadataStore::new());
    let access = AccessService::new(
        store.clone(),
        Arc::new(ManualClock::new(at(0))),
        Arc::new(crate::MemoryLimitEvents::new()),
    )
    .with_registry(meta.clone());
    let game = RepoId::new("alice/game");
    meta.create_repo(repo_record("alice/game", "alice", "game"))
        .await
        .unwrap();
    for name in ["alice", "bob", "carol", "dave", "root"] {
        store.create_user(&user(name), at(0)).await.unwrap();
    }
    store.set_admin(&user("root"), true).await.unwrap();
    access.add_creator(&game, &user("alice")).await.unwrap();
    let owner = access.principal(&game, &user("alice")).await.unwrap();
    let mut manage = RoleDefinitions::defaults().get(Role::Maintainer).clone();
    manage.insert(Permission::ManageUsers);
    access
        .set_role_permissions(&owner, &game, Role::Maintainer, manage)
        .await
        .unwrap();
    for (name, role) in [
        ("bob", Role::Maintainer),
        ("carol", Role::Admin),
        ("dave", Role::Writer),
        ("root", Role::Maintainer),
    ] {
        access
            .set_user_role(&owner, &game, &user(name), role)
            .await
            .unwrap();
    }
    let principal = |name: &'static str| {
        let (access, game) = (&access, game.clone());
        async move { access.principal(&game, &user(name)).await.unwrap() }
    };
    let (bob, carol, root) = (
        principal("bob").await,
        principal("carol").await,
        principal("root").await,
    );

    for (target, role) in [("carol", Role::Reader), ("alice", Role::Reader)] {
        let err = access
            .set_user_role(&bob, &game, &user(target), role)
            .await
            .unwrap_err();
        assert!(matches!(err, PynError::Forbidden(_)), "{target}: {err}");
    }
    access
        .set_user_role(&bob, &game, &user("dave"), Role::Reader)
        .await
        .unwrap();
    assert_eq!(
        access.role_in(&game, &user("carol")).await.unwrap(),
        Some(Role::Admin)
    );

    let err = access
        .set_user_role(&carol, &game, &user("alice"), Role::Writer)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::Forbidden(_)), "{err}");
    assert_eq!(
        access.role_in(&game, &user("alice")).await.unwrap(),
        Some(Role::Admin)
    );

    access
        .set_user_role(&root, &game, &user("carol"), Role::Writer)
        .await
        .unwrap();
    access
        .set_user_role(&owner, &game, &user("bob"), Role::Writer)
        .await
        .unwrap();
}

pub async fn editing_a_role_needs_everything_it_holds_and_gains(store: Access) {
    use Permission::{Checkin, Lock, ManageRoles, ManageUsers, Read, Restore};
    let meta = Arc::new(MemoryMetadataStore::new());
    let access = AccessService::new(
        store.clone(),
        Arc::new(ManualClock::new(at(0))),
        Arc::new(crate::MemoryLimitEvents::new()),
    )
    .with_registry(meta.clone());
    let (game, tools) = (RepoId::new("alice/game"), RepoId::new("acme/tools"));
    for name in ["alice", "bob", "root"] {
        store.create_user(&user(name), at(0)).await.unwrap();
    }
    store.set_admin(&user("root"), true).await.unwrap();
    access.create_org(&session("alice"), "acme").await.unwrap();
    for (id, owner, name) in [(&game, "alice", "game"), (&tools, "acme", "tools")] {
        meta.create_repo(repo_record(id.as_str(), owner, name))
            .await
            .unwrap();
    }
    access.add_creator(&game, &user("alice")).await.unwrap();
    let owner = access.principal(&game, &user("alice")).await.unwrap();
    let set = async |who: &Principal, repo: &RepoId, role: Role, held: &[Permission]| {
        access
            .set_role_permissions(who, repo, role, held.iter().copied().collect())
            .await
    };
    set(&owner, &game, Role::Maintainer, &[Read, Lock, ManageRoles])
        .await
        .unwrap();
    for (name, role) in [("bob", Role::Maintainer), ("root", Role::Maintainer)] {
        access
            .set_user_role(&owner, &game, &user(name), role)
            .await
            .unwrap();
    }
    let bob = access.principal(&game, &user("bob")).await.unwrap();

    for (role, held) in [
        (
            Role::Maintainer,
            &[Read, Lock, ManageRoles, ManageUsers][..],
        ),
        (Role::Reader, &[Read, Restore][..]),
    ] {
        let err = set(&bob, &game, role, held).await.unwrap_err();
        assert!(matches!(err, PynError::Forbidden(_)), "{role}: {err}");
    }
    // Writer holds checkin and admin holds more; neither is bob's to take away.
    for (role, held) in [
        (Role::Writer, &[Read, Lock][..]),
        (Role::Admin, &[ManageUsers, ManageRoles][..]),
    ] {
        let err = set(&bob, &game, role, held).await.unwrap_err();
        assert!(matches!(err, PynError::Forbidden(_)), "{role}: {err}");
    }
    set(&bob, &game, Role::Reader, &[Read, Lock]).await.unwrap();
    let definitions = store.role_definitions(&game).await.unwrap();
    assert!(definitions.get(Role::Writer).contains(&Checkin));
    assert!(!definitions.get(Role::Maintainer).contains(&ManageUsers));

    let root = access.principal(&game, &user("root")).await.unwrap();
    set(&root, &game, Role::Writer, &[Read, Restore])
        .await
        .unwrap();
    // The owners of the repository and of its organization can give back what admin lost, but not with a
    // narrowed token. A direct or team grant does not cost an organization owner the exemption.
    store
        .set_role(&tools, &user("alice"), Role::Admin)
        .await
        .unwrap();
    for repo in [&game, &tools] {
        let full = access.principal(repo, &user("alice")).await.unwrap();
        set(&full, repo, Role::Admin, &[ManageUsers, ManageRoles])
            .await
            .unwrap();
        let stripped = access.principal(repo, &user("alice")).await.unwrap();
        assert!(!stripped.has(Restore));
        let token = Principal {
            narrowed: true,
            ..stripped.clone()
        };
        let gains = &[Restore, ManageUsers, ManageRoles];
        let err = set(&token, repo, Role::Admin, gains).await.unwrap_err();
        assert!(matches!(err, PynError::Forbidden(Restore)), "{err}");
        set(&token, repo, Role::Writer, &[Read]).await.unwrap();
        set(&stripped, repo, Role::Admin, gains).await.unwrap();
    }
}

pub async fn a_role_is_replaced_only_while_it_grants_what_was_expected(store: Access) {
    let repo = RepoId::new("game");
    let default = RoleDefinitions::defaults().get(Role::Writer).clone();
    let stale: std::collections::BTreeSet<_> = [Permission::Read].into();
    let next: std::collections::BTreeSet<_> = [Permission::Read, Permission::Lock].into();
    let replace = async |expected: &std::collections::BTreeSet<Permission>,
                         to: &std::collections::BTreeSet<Permission>| {
        store
            .set_role_permissions(&repo, Role::Writer, expected, to.clone())
            .await
            .unwrap()
    };
    let held = async || {
        let definitions = store.role_definitions(&repo).await.unwrap();
        definitions.get(Role::Writer).clone()
    };
    assert!(!replace(&stale, &next).await);
    assert_eq!(held().await, default);
    assert!(replace(&default, &next).await);
    assert!(!replace(&default, &stale).await);
    assert_eq!(held().await, next);
    assert!(replace(&next, &stale).await);
    assert_eq!(held().await, stale);
}

pub async fn a_manager_sees_and_revokes_only_tokens_within_the_repositories_they_manage(
    store: Access,
) {
    let meta = Arc::new(MemoryMetadataStore::new());
    let access = AccessService::new(
        store.clone(),
        Arc::new(ManualClock::new(at(0))),
        Arc::new(crate::MemoryLimitEvents::new()),
    )
    .with_registry(meta.clone());
    let (game, vault) = (RepoId::new("acme/game"), RepoId::new("acme/vault"));
    access.create_org(&session("alice"), "acme").await.unwrap();
    for (id, name) in [(&game, "game"), (&vault, "vault")] {
        meta.create_repo(repo_record(id.as_str(), "acme", name))
            .await
            .unwrap();
    }
    for name in ["bob", "carol", "root"] {
        store.create_user(&user(name), at(0)).await.unwrap();
    }
    store.set_admin(&user("root"), true).await.unwrap();
    for name in ["bob", "carol", "root"] {
        store
            .add_org_member(&user("acme"), &user(name), OrgRole::Member)
            .await
            .unwrap();
    }
    let owner = access.principal(&game, &user("alice")).await.unwrap();
    let owner_vault = access.principal(&vault, &user("alice")).await.unwrap();
    access
        .set_user_role(&owner, &game, &user("bob"), Role::Admin)
        .await
        .unwrap();
    access
        .set_user_role(&owner, &game, &user("root"), Role::Admin)
        .await
        .unwrap();
    for repo in [(&owner, &game), (&owner_vault, &vault)] {
        access
            .set_user_role(repo.0, repo.1, &user("carol"), Role::Writer)
            .await
            .unwrap();
    }
    let (carol, bob, root) = (session("carol"), session("bob"), session("root"));
    let perms = [Permission::Read];
    let mut ids = Vec::new();
    for repos in [
        vec![game.clone()],
        vec![vault.clone()],
        vec![game.clone(), vault.clone()],
    ] {
        let (record, _) = access
            .create_token(&carol, new_token("t", "acme", &perms, repos))
            .await
            .unwrap();
        ids.push(record.id);
    }

    let seen: Vec<_> = access
        .list_tokens(&bob, &user("carol"))
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(seen, [ids[0].clone()]);
    assert_eq!(
        access
            .list_tokens(&carol, &user("carol"))
            .await
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        access
            .list_tokens(&root, &user("carol"))
            .await
            .unwrap()
            .len(),
        3
    );

    for id in &ids[1..] {
        let err = access.revoke_token(&bob, id).await.unwrap_err();
        assert!(matches!(err, PynError::TokenNotFound(_)), "{err}");
    }
    access.revoke_token(&bob, &ids[0]).await.unwrap();
    access.revoke_token(&root, &ids[2]).await.unwrap();
}

pub async fn tokens_keep_their_owner_repository_access_and_grants(store: Access) {
    use crate::{GrantLevel::*, TokenResource::*};
    store.ensure_user(&user("alice"), at(0)).await.unwrap();
    let all = TokenRecord {
        description: None,
        owner: user("acme"),
        repo_access: RepoAccess::All,
        repos: Vec::new(),
        grants: [
            (Metadata, Read),
            (Contents, Write),
            (Locks, Admin),
            (Audit, Read),
        ]
        .into(),
        expires_at: None,
        ..token("aaaaaaaaaaaa", "alice", 1)
    };
    let public = TokenRecord {
        repo_access: RepoAccess::Public,
        repos: Vec::new(),
        grants: Default::default(),
        ..token("bbbbbbbbbbbb", "alice", 2)
    };
    let owned = TokenRecord {
        repo_access: RepoAccess::Public,
        owner: user("acme"),
        grants: [
            (OrgMembers, Write),
            (OrgTeams, Read),
            (OrgAdministration, Write),
            (OrgAudit, Read),
            (AccountProfile, Write),
            (AccountSshKeys, Read),
            (AccountLocks, Read),
        ]
        .into(),
        ..token("dddddddddddd", "alice", 4)
    };
    let sign_in = crate::fixtures::sign_in_record("cccccccccccc", "alice", at(3));
    for record in [&all, &public, &owned, &sign_in] {
        store.create_token(record.clone()).await.unwrap();
        let got = store.get_token(&record.id).await.unwrap().unwrap();
        assert_eq!(&got, record);
    }
    let got = store.get_token(&all.id).await.unwrap().unwrap();
    assert_eq!(got.owner, user("acme"));
    assert_eq!(got.grants.get(&Locks), Some(&Admin));
    assert!(got.permissions().contains(&Permission::ForceUnlock));
    let got = store.get_token(&sign_in.id).await.unwrap().unwrap();
    assert!(got.sign_in && got.permissions() == Permission::ALL.into());
}

/// alice owns `alice/game` and `alice/lobby`, and the organization `acme` (with bob as a member) owns
/// `acme/tools`; alice and bob each hold a role in what they should.
async fn token_world(store: &Access) -> (AccessService, Arc<MemoryMetadataStore>) {
    let meta = Arc::new(MemoryMetadataStore::new());
    let access = AccessService::new(
        store.clone(),
        Arc::new(ManualClock::new(at(0))),
        Arc::new(crate::MemoryLimitEvents::new()),
    )
    .with_registry(meta.clone());
    for name in ["alice", "bob"] {
        store.create_user(&user(name), at(0)).await.unwrap();
    }
    access.create_org(&session("alice"), "acme").await.unwrap();
    store
        .add_org_member(&user("acme"), &user("bob"), OrgRole::Member)
        .await
        .unwrap();
    for (id, owner, name) in [
        ("alice/game", "alice", "game"),
        ("alice/lobby", "alice", "lobby"),
        ("acme/tools", "acme", "tools"),
    ] {
        meta.create_repo(repo_record(id, owner, name))
            .await
            .unwrap();
    }
    for id in ["alice/game", "alice/lobby"] {
        access
            .add_creator(&RepoId::new(id), &user("alice"))
            .await
            .unwrap();
    }
    (access, meta)
}

async fn mint(access: &AccessService, actor: &str, req: NewToken) -> Identity {
    let (_, secret) = access.create_token(&session(actor), req).await.unwrap();
    access.identify(&secret).await.unwrap()
}

fn request(owner: &str, access: RepoAccess, repos: &[&str]) -> NewToken {
    NewToken {
        repo_access: access,
        ..new_token(
            "ci",
            owner,
            &[Permission::Read, Permission::Checkin],
            repos.iter().map(|r| RepoId::new(*r)).collect(),
        )
    }
}

pub async fn a_token_acts_only_where_its_owner_and_repository_access_reach(store: Access) {
    let (access, _) = token_world(&store).await;
    let reach = |who: Identity| {
        let access = &access;
        async move {
            let mut out = Vec::new();
            for id in ["alice/game", "alice/lobby", "acme/tools"] {
                let held = access.principal_in(&RepoId::new(id), &who).await.is_ok();
                out.push((
                    id,
                    held,
                    access.covers(&RepoId::new(id), &who).await.unwrap(),
                ));
            }
            out
        }
    };
    let selected = mint(
        &access,
        "alice",
        request("alice", RepoAccess::Selected, &["alice/game"]),
    )
    .await;
    assert_eq!(
        reach(selected).await,
        [
            ("alice/game", true, true),
            ("alice/lobby", false, false),
            ("acme/tools", false, false)
        ],
        "selected: only the listed repository"
    );
    let all = mint(&access, "alice", request("alice", RepoAccess::All, &[])).await;
    assert_eq!(
        reach(all).await,
        [
            ("alice/game", true, true),
            ("alice/lobby", true, true),
            ("acme/tools", false, false)
        ],
        "all: every repository of the owner, none of another owner's"
    );
    let public = mint(
        &access,
        "alice",
        NewToken {
            grants: Default::default(),
            ..request("alice", RepoAccess::Public, &[])
        },
    )
    .await;
    assert_eq!(
        reach(public).await,
        [
            ("alice/game", false, false),
            ("alice/lobby", false, false),
            ("acme/tools", false, false)
        ],
        "public: no repository beyond public reads"
    );
    let org = mint(&access, "alice", request("acme", RepoAccess::All, &[])).await;
    assert_eq!(
        reach(org).await,
        [
            ("alice/game", false, false),
            ("alice/lobby", false, false),
            ("acme/tools", true, true)
        ],
        "an organization's token reaches the organization's repositories only"
    );
}

pub async fn a_token_owner_is_the_creator_or_an_organization_they_belong_to(store: Access) {
    let (access, _) = token_world(&store).await;
    let err = |r: crate::Result<(TokenRecord, String)>| r.unwrap_err();
    let bob = session("bob");
    let own = access
        .create_token(&session("alice"), request("alice", RepoAccess::All, &[]))
        .await;
    assert!(own.is_ok(), "the creator's own account");
    let tools = RepoId::new("acme/tools");
    let owner = access.principal(&tools, &user("alice")).await.unwrap();
    access
        .set_user_role(&owner, &tools, &user("bob"), Role::Writer)
        .await
        .unwrap();
    let org = access
        .create_token(&bob, request("acme", RepoAccess::All, &[]))
        .await;
    assert!(org.is_ok(), "an organization the creator belongs to");
    let other = access
        .create_token(&bob, request("alice", RepoAccess::All, &[]))
        .await;
    assert!(matches!(err(other), PynError::NotOrgMember(_)));
    let nobody = access
        .create_token(&session("alice"), request("nobody", RepoAccess::All, &[]))
        .await;
    assert!(matches!(err(nobody), PynError::NotOrgMember(_)));
    let foreign = access
        .create_token(
            &session("alice"),
            request("alice", RepoAccess::Selected, &["acme/tools"]),
        )
        .await;
    assert!(
        matches!(err(foreign), PynError::InvalidRequest(_)),
        "a selected repository must belong to the owner"
    );
}

pub async fn a_token_acts_with_the_intersection_of_its_grants_and_the_creators_role(store: Access) {
    use crate::{GrantLevel::*, TokenResource::*};
    let (access, _) = token_world(&store).await;
    let tools = RepoId::new("acme/tools");
    let owner = access.principal(&tools, &user("alice")).await.unwrap();
    access
        .set_user_role(&owner, &tools, &user("bob"), Role::Writer)
        .await
        .unwrap();
    let admin = NewToken {
        grants: [(Contents, Read), (Locks, Admin)].into(),
        ..request("acme", RepoAccess::Selected, &["acme/tools"])
    };
    let err = access
        .create_token(&session("bob"), admin)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            PynError::GrantNotHeld {
                permission: Permission::ForceUnlock,
                ..
            }
        ),
        "{err}"
    );
    let req = NewToken {
        grants: [(Contents, Write), (Locks, Write)].into(),
        ..request("acme", RepoAccess::Selected, &["acme/tools"])
    };
    let bob = mint(&access, "bob", req).await;
    let held = access.principal_in(&tools, &bob).await.unwrap().permissions;
    assert_eq!(
        held,
        [Permission::Read, Permission::Lock, Permission::Checkin].into(),
        "contents write includes restore, which the writer role lacks, so it is cut off"
    );
    access
        .set_user_role(&owner, &tools, &user("bob"), Role::Reader)
        .await
        .unwrap();
    let held = access.principal_in(&tools, &bob).await.unwrap().permissions;
    assert_eq!(
        held,
        [Permission::Read].into(),
        "demotion narrows the token"
    );

    let policy = NewToken {
        grants: [(Contents, Read), (Policy, Write)].into(),
        ..request("acme", RepoAccess::Selected, &["acme/tools"])
    };
    let err = access
        .create_token(&session("bob"), policy)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            PynError::GrantNotHeld {
                permission: Permission::EditPolicy,
                ..
            }
        ),
        "a token is never given more than its creator holds: {err}"
    );
}

pub async fn token_grants_are_validated_and_expiry_defaults_to_thirty_days(store: Access) {
    use crate::{GrantLevel::*, TokenResource::*};
    let (access, _) = token_world(&store).await;
    let alice = session("alice");
    let made = |expiry| {
        let (access, alice) = (&access, &alice);
        async move {
            let req = NewToken {
                expiry,
                ..request("alice", RepoAccess::All, &[])
            };
            access.create_token(alice, req).await.map(|(r, _)| r)
        }
    };
    assert_eq!(
        made(TokenExpiry::Default).await.unwrap().expires_at,
        Some(at(0) + Duration::days(30))
    );
    assert_eq!(made(TokenExpiry::Never).await.unwrap().expires_at, None);
    assert_eq!(
        made(TokenExpiry::At(at(90))).await.unwrap().expires_at,
        Some(at(90))
    );
    let past = made(TokenExpiry::At(at(0))).await.unwrap_err();
    assert!(matches!(past, PynError::InvalidRequest(_)));

    let record = made(TokenExpiry::Never).await.unwrap();
    assert_eq!(
        record.grants.get(&Metadata),
        Some(&Read),
        "metadata read is implied for a token with repository access"
    );
    for (grants, access_mode) in [
        ([(Contents, Admin)].into(), RepoAccess::All),
        ([(Audit, Write)].into(), RepoAccess::All),
        ([(Metadata, Write)].into(), RepoAccess::All),
        ([(Contents, Read)].into(), RepoAccess::Public),
        ([].into(), RepoAccess::All),
    ] {
        let req = NewToken {
            grants,
            ..request("alice", access_mode, &[])
        };
        let err = access.create_token(&alice, req).await.unwrap_err();
        assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    }
    let listed = NewToken {
        repos: vec![RepoId::new("alice/game")],
        ..request("alice", RepoAccess::All, &[])
    };
    let err = access.create_token(&alice, listed).await.unwrap_err();
    assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
}

pub async fn only_a_sign_in_token_is_full_scope_and_reaches_every_owner(store: Access) {
    let (access, _) = token_world(&store).await;
    let every = [Permission::Read].into_iter().chain(Permission::ALL);
    let every: Vec<_> = every.collect();
    let all_grants = NewToken {
        grants: TokenRecord::full_grants(),
        ..request("alice", RepoAccess::All, &[])
    };
    let fine = mint(&access, "alice", all_grants).await;
    assert!(
        !fine.is_full_scope(),
        "every grant is still a fine-grained token"
    );
    assert!(matches!(
        fine.require_full_scope(),
        Err(PynError::FullSignInRequired)
    ));
    let held = match &fine.credential {
        Credential::Token(t) => t.permissions(),
        _ => unreachable!(),
    };
    assert!(every.iter().all(|p| held.contains(p)));
    assert!(!access.is_server_admin(&fine).await.unwrap());

    let sign_in = Identity {
        user: user("alice"),
        credential: Credential::Token(crate::fixtures::sign_in_record("tk", "alice", at(0))),
    };
    assert!(sign_in.is_full_scope());
    sign_in.require_full_scope().unwrap();
    for id in ["alice/game", "acme/tools"] {
        assert!(access.covers(&RepoId::new(id), &sign_in).await.unwrap());
    }
    let err = access
        .create_token(&fine, request("alice", RepoAccess::All, &[]))
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::FullSignInRequired),
        "a fine-grained token mints none"
    );
}

/// acme owns `acme/tools` (X) and `acme/design` (Y); bob is a member of acme with a writer role in X only.
async fn member_in_one_repository(store: &Access) -> (AccessService, Identity, RepoId, RepoId) {
    let (access, meta) = token_world(store).await;
    meta.create_repo(repo_record("acme/design", "acme", "design"))
        .await
        .unwrap();
    let (x, y) = (RepoId::new("acme/tools"), RepoId::new("acme/design"));
    let owner = access.principal(&x, &user("alice")).await.unwrap();
    access
        .set_user_role(&owner, &x, &user("bob"), Role::Writer)
        .await
        .unwrap();
    (access, session("bob"), x, y)
}

pub async fn a_member_cannot_make_an_organization_token_reach_a_repository_they_lack(
    store: Access,
) {
    let (access, bob, _, _) = member_in_one_repository(&store).await;
    let selects_y = request("acme", RepoAccess::Selected, &["acme/design"]);
    let err = access.create_token(&bob, selects_y).await.unwrap_err();
    assert!(matches!(err, PynError::GrantNotHeld { .. }), "{err}");
    let both = request("acme", RepoAccess::Selected, &["acme/tools", "acme/design"]);
    let err = access.create_token(&bob, both).await.unwrap_err();
    assert!(matches!(err, PynError::GrantNotHeld { .. }), "{err}");
    let ok = request("acme", RepoAccess::Selected, &["acme/tools"]);
    assert!(access.create_token(&bob, ok).await.is_ok());
}

pub async fn an_all_repositories_organization_token_acts_only_where_and_as_far_as_its_creator_does(
    store: Access,
) {
    use crate::{GrantLevel::*, TokenResource::*};
    let (access, bob, x, y) = member_in_one_repository(&store).await;
    let req = NewToken {
        grants: [(Contents, Write), (Locks, Write)].into(),
        ..request("acme", RepoAccess::All, &[])
    };
    let token = mint(&access, "bob", req).await;
    let held = access.principal_in(&x, &token).await.unwrap().permissions;
    assert_eq!(
        held,
        [Permission::Read, Permission::Checkin, Permission::Lock].into(),
        "restore is beyond the writer role"
    );
    let in_y = access.principal_or_none(&y, &token).await.unwrap();
    assert!(in_y.permissions.is_empty(), "no role in Y, so nothing in Y");
    assert_eq!(
        access.principal_in(&y, &bob).await.unwrap().permissions,
        in_y.permissions,
        "the same as its creator"
    );
}

pub async fn demoting_a_member_narrows_their_organization_token(store: Access) {
    use crate::{GrantLevel::*, TokenResource::*};
    let (access, _, x, _) = member_in_one_repository(&store).await;
    let req = NewToken {
        grants: [(Contents, Write), (Locks, Write)].into(),
        ..request("acme", RepoAccess::All, &[])
    };
    let token = mint(&access, "bob", req).await;
    let held = || async { access.principal_in(&x, &token).await.unwrap().permissions };
    assert!(held().await.contains(&Permission::Checkin));
    let owner = access.principal(&x, &user("alice")).await.unwrap();
    access
        .set_user_role(&owner, &x, &user("bob"), Role::Reader)
        .await
        .unwrap();
    assert_eq!(held().await, [Permission::Read].into());
}

pub async fn a_grant_that_adds_nothing_the_creator_holds_is_refused(store: Access) {
    use crate::{GrantLevel::*, TokenResource::*};
    let (access, bob, _, _) = member_in_one_repository(&store).await;
    let owner = access
        .principal(&RepoId::new("acme/tools"), &user("alice"))
        .await
        .unwrap();
    access
        .set_user_role(
            &owner,
            &RepoId::new("acme/tools"),
            &user("bob"),
            Role::Reader,
        )
        .await
        .unwrap();
    for (grants, denied) in [
        ([(Contents, Read), (Locks, Write)], Permission::Lock),
        ([(Contents, Write), (Locks, Read)], Permission::Checkin),
        ([(Contents, Read), (Audit, Read)], Permission::ViewAudit),
    ] {
        let req = NewToken {
            grants: grants.into(),
            ..request("acme", RepoAccess::Selected, &["acme/tools"])
        };
        let err = access.create_token(&bob, req).await.unwrap_err();
        assert!(
            matches!(&err, PynError::GrantNotHeld { permission, .. } if *permission == denied),
            "{err}"
        );
    }
    let req = NewToken {
        grants: [(Contents, Write)].into(),
        ..request("acme", RepoAccess::All, &[])
    };
    assert!(matches!(
        access.create_token(&bob, req).await.unwrap_err(),
        PynError::GrantNotHeld {
            permission: Permission::Checkin,
            ..
        }
    ));
}

pub async fn an_all_token_is_refused_when_its_creator_holds_nothing_it_grants_anywhere(
    store: Access,
) {
    use crate::{GrantLevel::*, TokenResource::*};
    let (access, bob, _, _) = member_in_one_repository(&store).await;
    let mine = NewToken {
        grants: [(Contents, Read)].into(),
        ..request("bob", RepoAccess::All, &[])
    };
    assert!(
        access.create_token(&bob, mine).await.is_ok(),
        "bob owns no repository yet, and will hold everything in the first"
    );
    let force = NewToken {
        grants: [(Locks, Admin)].into(),
        ..request("acme", RepoAccess::All, &[])
    };
    assert!(matches!(
        access.create_token(&bob, force).await.unwrap_err(),
        PynError::GrantNotHeld {
            permission: Permission::ForceUnlock,
            ..
        }
    ));
    let locks = NewToken {
        grants: [(Locks, Write)].into(),
        ..request("acme", RepoAccess::All, &[])
    };
    assert!(
        access.create_token(&bob, locks).await.is_ok(),
        "the writer holds lock somewhere in the organization"
    );
    let audit = NewToken {
        grants: [(Audit, Read)].into(),
        ..request("acme", RepoAccess::All, &[])
    };
    assert!(matches!(
        access.create_token(&bob, audit).await.unwrap_err(),
        PynError::GrantNotHeld {
            permission: Permission::ViewAudit,
            ..
        }
    ));
    let alice = session("alice");
    let ok = NewToken {
        grants: [(Contents, Write)].into(),
        ..request("alice", RepoAccess::All, &[])
    };
    assert!(access.create_token(&alice, ok).await.is_ok());
}

pub async fn a_collaborators_personal_token_cannot_reach_a_repository_owned_by_someone_else(
    store: Access,
) {
    let (access, _) = token_world(&store).await;
    let game = RepoId::new("alice/game");
    let owner = access.principal(&game, &user("alice")).await.unwrap();
    access
        .set_user_role(&owner, &game, &user("bob"), Role::Writer)
        .await
        .unwrap();
    let bob = session("bob");
    assert!(
        access
            .principal_in(&game, &bob)
            .await
            .unwrap()
            .has(Permission::Checkin)
    );
    let selects = request("bob", RepoAccess::Selected, &["alice/game"]);
    let err = access.create_token(&bob, selects).await.unwrap_err();
    assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    let all = request("bob", RepoAccess::All, &[]);
    let all = mint(&access, "bob", all).await;
    assert!(
        !access.covers(&game, &all).await.unwrap(),
        "bob's own account only"
    );
    let token = token_identity_of("bob", "bob", &[Permission::Read, Permission::Checkin]);
    assert!(!access.covers(&game, &token).await.unwrap());
    assert!(
        access
            .principal_or_none(&game, &token)
            .await
            .unwrap()
            .permissions
            .is_empty()
    );
}

/// Generates one `#[tokio::test]` per access-store case for the store built by `$factory`.
#[macro_export]
macro_rules! access_contract_tests {
    ($factory:expr $(, #[$attr:meta])*) => {
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; tokens_round_trip_and_list_newest_first);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; tokens_keep_their_owner_repository_access_and_grants);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_token_acts_only_where_its_owner_and_repository_access_reach);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_token_owner_is_the_creator_or_an_organization_they_belong_to);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_token_acts_with_the_intersection_of_its_grants_and_the_creators_role);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; token_grants_are_validated_and_expiry_defaults_to_thirty_days);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; only_a_sign_in_token_is_full_scope_and_reaches_every_owner);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_member_cannot_make_an_organization_token_reach_a_repository_they_lack);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; an_all_repositories_organization_token_acts_only_where_and_as_far_as_its_creator_does);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; demoting_a_member_narrows_their_organization_token);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_grant_that_adds_nothing_the_creator_holds_is_refused);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; an_all_token_is_refused_when_its_creator_holds_nothing_it_grants_anywhere);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_collaborators_personal_token_cannot_reach_a_repository_owned_by_someone_else);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_factor_is_pending_until_confirmed_and_an_account_keeps_one_pending);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; removing_the_last_confirmed_factor_takes_the_accounts_other_second_factor_state);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_time_step_is_accepted_once_and_only_forward);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; recovery_codes_are_replaced_as_a_set_and_each_is_spent_once);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; the_delay_after_failed_attempts_grows_clears_on_success_and_is_per_account);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_fresh_check_belongs_to_one_credential_and_expired_ones_are_swept);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; clearing_two_factor_removes_everything_and_counts_the_confirmed_factors);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; resealing_rewrites_every_seed_or_none);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; passkeys_are_unique_by_credential_renamed_by_their_owner_and_listed_oldest_first);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_passkey_use_is_recorded_once_per_counter_value);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_passkey_counts_as_a_second_factor_when_the_last_one_is_removed);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; clearing_two_factor_counts_and_removes_passkeys_too);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_challenge_is_taken_once_expires_and_is_replaced_per_account_and_purpose);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; the_server_requirement_is_stored_with_the_settings);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; an_organization_requirement_is_its_own_and_reaches_only_its_members);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; notices_are_listed_oldest_first_dismissed_once_and_follow_the_account);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; revoking_everything_ends_sessions_and_sign_ins_and_tokens_only_when_asked);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_credential_is_stored_only_while_the_one_that_asked_still_works);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; disabling_or_purging_an_account_revokes_the_invitations_it_created);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_purge_clears_its_addresses_from_server_invitations);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_rename_keeps_the_factors_and_a_purge_removes_them);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; added_addresses_are_unique_pending_until_verified_and_the_primary_must_be_verified);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; removing_an_address_promotes_a_verified_one_and_can_keep_the_last);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; the_commit_email_is_a_verified_address_of_the_account_or_private);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; preferences_default_merge_and_follow_a_rename);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_rename_moves_what_names_the_account_and_refuses_a_taken_name);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; name_spans_resolve_an_author_to_the_accounts_current_name);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; an_owner_freezes_with_a_reason_and_time_and_unfreezes);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; revoking_is_recorded_and_harmless_twice);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; sign_in_tokens_are_revoked_apart_from_created_ones);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; account_routes_need_a_full_scope_credential);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_token_mints_nothing_that_outlives_it);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; managers_cannot_act_on_admins_or_repository_owners);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; touching_a_token_records_last_use);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; service_credentials_round_trip_list_oldest_first_and_keep_names_unique);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; revoking_and_touching_a_service_credential_are_recorded);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; service_credential_restrictions_and_the_last_source_round_trip);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; access_sessions_round_trip_list_newest_first_and_end_once);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; expired_access_sessions_are_returned_once_stamped_with_their_expiry);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; access_session_reach_counts_each_route_and_bounds_the_itemised_ones);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; roles_assign_and_overwrite);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; role_definitions_apply_overrides_to_defaults);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; accounts_hold_a_unique_name_and_a_password);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; invitations_are_single_use_expire_and_can_be_revoked);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_creator_cannot_hold_more_invitations_than_the_cap);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; server_invitations_are_single_use_expire_and_can_be_revoked);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; announcements_list_newest_first_in_pages_and_are_deleted_once);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; an_announcement_follows_its_authors_rename);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; expired_announcements_drop_out_of_a_live_listing_only);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; an_announcement_edit_changes_only_the_fields_it_names);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_password_change_mark_is_set_cleared_and_defaults_off);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; ssh_keys_are_unique_across_accounts_and_can_be_found_and_deleted);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; sessions_are_found_deleted_and_swept_when_expired);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; expiries_saturated_at_the_calendar_end_are_stored_and_still_live);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; repos_of_lists_a_users_roles_and_forgetting_a_repo_clears_its_access);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; self_registered_accounts_start_pending_and_keep_their_password);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; setup_runs_once_and_creates_the_administrator_with_its_settings);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; every_account_creation_path_stores_a_distinct_stable_id);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; an_organization_recreated_under_a_deleted_name_gets_a_new_id);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; setup_stores_the_administrators_id);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_setup_that_fails_leaves_the_server_uninitialised);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; the_access_mode_is_stored_with_setup_and_changes_after_it);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_change_of_registration_mode_returns_the_stored_one_it_replaced);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_verified_address_belongs_to_one_account);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; accounts_can_be_approved_disabled_enabled_and_listed);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; revoking_admin_always_leaves_another_active_administrator);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; racing_revokes_leave_one_administrator);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; the_active_administrator_count_skips_disabled_accounts_and_organizations);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; host_recovery_makes_an_administrator_and_ends_the_accounts_credentials);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; disabling_an_administrator_keeps_another_active_one);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; racing_disable_and_revoke_leave_one_active_administrator);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; verifications_are_single_use_and_replace_earlier_ones);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; password_resets_are_single_use_and_replace_earlier_ones);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_rename_keeps_an_open_password_reset_link);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; setting_a_password_drops_the_open_reset_link);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; completing_a_reset_uses_the_link_and_ends_sign_ins_together);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; unverified_accounts_with_no_live_verification_are_swept);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; deleting_an_accounts_sessions_leaves_others);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; deleting_other_sessions_keeps_the_named_one);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_pending_link_dies_with_the_credential_that_began_it);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; sessions_are_listed_touched_coarsely_and_swept_when_idle);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; organizations_share_the_account_namespace_and_start_with_their_creator_as_owner);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; deleting_an_organization_removes_its_members_and_frees_the_name);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; the_deleting_mark_is_set_once_cleared_and_taken_over_when_stale);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; repository_creation_cannot_slip_in_while_an_organization_is_deleted);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_retried_delete_finishes_an_interrupted_one_once_its_mark_is_stale);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; organization_members_are_added_changed_and_never_left_without_an_owner);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; organization_invitations_are_recorded_accepted_expired_and_removed_with_the_organization);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; removing_an_organization_member_drops_their_roles_in_the_given_repositories);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; teams_hold_members_and_repository_roles_until_removed);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; reviewer_candidates_are_the_active_accounts_whose_role_grants_checkin);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_team_slug_derived_from_its_name_is_unique_in_the_organization);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; effective_roles_resolve_across_direct_team_and_owner_grants);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; base_roles_reach_every_organization_member_and_new_repositories_take_the_default);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_manager_cannot_change_a_member_who_ranks_above_them);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; editing_a_role_needs_everything_it_holds_and_gains);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_role_is_replaced_only_while_it_grants_what_was_expected);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_manager_sees_and_revokes_only_tokens_within_the_repositories_they_manage);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; organization_repository_creation_resolves_owner_base_and_rules);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_direct_role_is_replaced_only_while_it_is_the_one_expected);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_role_never_outlives_the_membership_it_was_given_under);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_repository_created_during_a_removal_leaves_the_former_member_no_role);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_role_someone_else_just_gave_is_a_success_when_it_is_the_one_asked_for);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; creation_rules_are_validated_audited_and_dropped_with_their_subject);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; organization_settings_are_owner_only_audited_and_dropped_with_the_organization);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; organization_members_stop_at_the_cap);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; racing_member_adds_cannot_exceed_the_cap);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; organization_invitations_stop_at_the_member_cap);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; racing_invitations_cannot_exceed_the_cap);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; open_server_invitations_hold_seats_of_their_organization);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_server_invitation_belongs_to_one_organization_not_its_name);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; racing_invitations_of_both_kinds_cannot_exceed_the_cap);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; an_organization_log_starts_with_the_organization_not_its_name);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; an_organization_token_ends_with_its_organization);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; an_organization_log_keeps_what_preceded_its_first_entry);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; an_organization_keeps_its_tokens_and_log_when_the_clock_steps_back);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; an_organization_token_is_not_taken_over_by_a_renamed_account);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; organization_ownership_stops_at_the_owned_cap);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; racing_ownership_grants_cannot_exceed_the_owned_cap);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; the_member_cap_is_reported_before_the_owned_organization_cap);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; owner_limits_are_patched_listed_and_dropped_with_an_organization);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; resource_owners_hold_members_limits_and_leave_with_their_owner);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; external_accounts_are_created_with_their_link_and_no_password);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; identities_link_once_list_oldest_first_and_record_sign_ins);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; an_identity_links_only_while_the_starting_credential_works);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; the_last_way_to_sign_in_cannot_be_unlinked);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; racing_unlinks_leave_one_way_to_sign_in);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; sign_in_flows_are_taken_once_and_swept_when_expired);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; removals_queue_once_rotate_and_finish_only_as_queued);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; an_accounts_avatar_is_read_by_its_id);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; profiles_store_text_fields_and_an_avatar_apart);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; avatar_objects_list_every_avatar_with_its_account_once);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; profiles_belong_to_one_account_each);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; profile_visibility_defaults_public_and_is_stored_apart);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; save_profile_writes_text_and_visibility_together_or_not_at_all);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; organizations_are_listed_by_name_with_member_counts_and_a_filter);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; org_profiles_store_a_description_and_an_avatar_apart);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; org_profiles_store_a_display_name_and_a_url_and_replace_them_together);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; org_profiles_are_apart_from_user_profiles_and_go_with_the_org);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; owner_profiles_read_each_name_by_its_kind_in_order);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; the_people_search_lists_active_accounts_and_matches_only_what_is_visible);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; stars_are_one_per_user_and_repository_and_counted);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; batched_access_reads_agree_with_the_single_ones);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_users_stars_list_newest_first_and_only_theirs);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; stars_go_with_their_repository_and_follow_a_rename);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_watch_level_is_one_per_user_and_repository_and_replaced);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; a_users_watches_list_newest_first_and_only_theirs);
        $crate::access_contract_tests!(@one $factory; [$(#[$attr])*]; watches_go_with_their_repository_and_follow_a_rename);
    };
    (@one $factory:expr; [$(#[$attr:meta])*]; $name:ident) => {
        #[tokio::test(flavor = "multi_thread")]
        $(#[$attr])*
        async fn $name() {
            let store: $crate::contract::Access = ($factory).await;
            $crate::contract::$name(store).await;
        }
    };
}

fn event(
    actor: &str,
    action: AuditAction,
    path: Option<&str>,
    minute: i64,
) -> crate::NewAuditEvent {
    crate::NewAuditEvent {
        at: at(minute),
        actor: user(actor),
        action,
        path: path.map(|p| RepoPath::new(p).unwrap()),
        detail: format!("{action} by {actor}"),
        acting_admin: None,
        times: Default::default(),
    }
}

pub async fn audit_events_list_newest_first_with_filters(store: Audit) {
    let repo = AuditScope::Repo(RepoId::new("game"));
    for (i, (who, action, p)) in [
        ("alice", AuditAction::Checkout, Some("Content/a.umap")),
        ("alice", AuditAction::Checkin, Some("Content/a.umap")),
        ("bob", AuditAction::Checkout, Some("Content/b.umap")),
        ("maya", AuditAction::ForceUnlock, Some("Content/b.umap")),
    ]
    .into_iter()
    .enumerate()
    {
        store
            .record(&repo, event(who, action, p, i as i64))
            .await
            .unwrap();
    }
    store
        .record(
            &AuditScope::Repo(RepoId::new("other")),
            event("zed", AuditAction::Checkout, None, 9),
        )
        .await
        .unwrap();

    let all = store
        .list(
            &repo,
            &AuditQuery {
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        all.iter().map(|e| e.actor.as_str()).collect::<Vec<_>>(),
        ["maya", "bob", "alice", "alice"]
    );
    assert!(all.windows(2).all(|w| w[0].id > w[1].id), "ids descend");
    assert_eq!(all[0].detail, "force_unlock by maya");

    let by = |q: AuditQuery| {
        let store = store.clone();
        let repo = repo.clone();
        async move {
            store
                .list(&repo, &AuditQuery { limit: 10, ..q })
                .await
                .unwrap()
                .len()
        }
    };
    assert_eq!(
        by(AuditQuery {
            actor: Some(user("alice")),
            ..Default::default()
        })
        .await,
        2
    );
    assert_eq!(
        by(AuditQuery {
            action: Some(AuditAction::Checkout),
            ..Default::default()
        })
        .await,
        2
    );
    assert_eq!(
        by(AuditQuery {
            path: Some(path("Content/b.umap")),
            ..Default::default()
        })
        .await,
        2
    );
    assert_eq!(
        by(AuditQuery {
            actor: Some(user("alice")),
            action: Some(AuditAction::Checkout),
            ..Default::default()
        })
        .await,
        1
    );
}

pub async fn audit_events_keep_the_ids_of_the_work_that_wrote_them(store: Audit) {
    let repo = AuditScope::Repo(RepoId::new("game"));
    let ids = |request: Option<&str>, operation: &str| crate::correlation::Correlation {
        request_id: request.map(str::to_string),
        operation_id: operation.to_string(),
        outbound: true,
    };
    let entry = |n| event("alice", AuditAction::Checkout, Some("Content/a.umap"), n);
    store.record(&repo, entry(0)).await.unwrap();
    crate::correlation::scope(ids(Some("r1"), "op"), store.record(&repo, entry(1)))
        .await
        .unwrap();
    let mut timed = entry(2);
    timed.times.insert("expires_at".into(), timed.at);
    crate::correlation::scope(
        ids(Some("r2"), "op"),
        store.record_all(&repo, vec![timed, entry(3)]),
    )
    .await
    .unwrap();
    crate::correlation::scope(ids(None, "job"), store.record(&repo, entry(4)))
        .await
        .unwrap();

    let list = |request: Option<&str>, operation: Option<&str>| {
        let query = AuditQuery {
            request_id: request.map(str::to_string),
            operation_id: operation.map(str::to_string),
            limit: 10,
            ..Default::default()
        };
        let (store, repo) = (store.clone(), repo.clone());
        async move { store.list(&repo, &query).await.unwrap() }
    };
    let seen: Vec<_> = list(None, None)
        .await
        .into_iter()
        .map(|e| (e.request_id, e.operation_id))
        .collect();
    let want = |r: Option<&str>, o: Option<&str>| (r.map(str::to_string), o.map(str::to_string));
    assert_eq!(
        seen,
        [
            want(None, Some("job")),
            want(Some("r2"), Some("op")),
            want(Some("r2"), Some("op")),
            want(Some("r1"), Some("op")),
            want(None, None),
        ]
    );
    assert_eq!(list(None, Some("op")).await.len(), 3);
    assert_eq!(list(Some("r2"), None).await.len(), 2);
    assert_eq!(list(Some("r1"), Some("job")).await.len(), 0);
    let across = store
        .list_across(
            std::slice::from_ref(&repo),
            &AuditQuery {
                operation_id: Some("job".into()),
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(across.len(), 1);
}

pub async fn audit_events_page_backwards(store: Audit) {
    let repo = AuditScope::Repo(RepoId::new("game"));
    for i in 0..5 {
        store
            .record(
                &repo,
                event("alice", AuditAction::Checkout, Some("Content/a.umap"), i),
            )
            .await
            .unwrap();
    }
    let first = store
        .list(
            &repo,
            &AuditQuery {
                limit: 2,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let second = store
        .list(
            &repo,
            &AuditQuery {
                limit: 2,
                before: Some(first[1].id),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let rest = store
        .list(
            &repo,
            &AuditQuery {
                limit: 10,
                before: Some(second[1].id),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let ids: Vec<i64> = first
        .iter()
        .chain(&second)
        .chain(&rest)
        .map(|e| e.id)
        .collect();
    assert_eq!(ids.len(), 5);
    assert!(
        ids.windows(2).all(|w| w[0] > w[1]),
        "no event repeats or is skipped: {ids:?}"
    );
}

pub async fn audit_events_list_across_scopes_newest_first(store: Audit) {
    let (game, art, org) = (
        AuditScope::Repo(RepoId::new("game")),
        AuditScope::Repo(RepoId::new("art")),
        AuditScope::Org(user("game")),
    );
    for (i, (scope, action)) in [
        (&game, AuditAction::Checkin),
        (&art, AuditAction::Checkout),
        (&org, AuditAction::OrgCreated),
        (&game, AuditAction::TokenCreated),
        (&art, AuditAction::TagCreated),
        (&game, AuditAction::BranchCreated),
    ]
    .into_iter()
    .enumerate()
    {
        store
            .record(scope, event("alice", action, None, i as i64))
            .await
            .unwrap();
    }
    let scopes = [game.clone(), art.clone()];
    let list = |before: Option<i64>, limit: usize, actions: Vec<AuditAction>| {
        let (store, scopes) = (store.clone(), scopes.clone());
        async move {
            store
                .list_across(
                    &scopes,
                    &AuditQuery {
                        actions,
                        before,
                        limit,
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
        }
    };
    let all = list(None, 10, vec![]).await;
    assert_eq!(
        all.iter()
            .map(|(s, e)| (s, e.action.known().unwrap()))
            .collect::<Vec<_>>(),
        [
            (&game, AuditAction::BranchCreated),
            (&art, AuditAction::TagCreated),
            (&game, AuditAction::TokenCreated),
            (&art, AuditAction::Checkout),
            (&game, AuditAction::Checkin),
        ]
    );
    let picked = list(
        None,
        2,
        vec![
            AuditAction::Checkin,
            AuditAction::Checkout,
            AuditAction::TagCreated,
        ],
    )
    .await;
    assert_eq!(
        picked
            .iter()
            .map(|(_, e)| e.action.known().unwrap())
            .collect::<Vec<_>>(),
        [AuditAction::TagCreated, AuditAction::Checkout]
    );
    let older = list(Some(picked[1].1.id), 10, vec![AuditAction::Checkin]).await;
    assert_eq!(older.len(), 1);
    assert_eq!(older[0].0, game);
    assert!(
        store
            .list_across(
                &[],
                &AuditQuery {
                    limit: 10,
                    ..Default::default()
                }
            )
            .await
            .unwrap()
            .is_empty()
    );
}

pub async fn audit_scopes_keep_repository_organization_and_server_logs_apart(store: Audit) {
    let scopes = [
        AuditScope::Repo(RepoId::new("game")),
        AuditScope::Org(user("game")),
        AuditScope::Server,
        AuditScope::Account(AccountId::new("u-abc")),
    ];
    let actions = [
        AuditAction::RepoCreated,
        AuditAction::OrgCreated,
        AuditAction::AccountApproved,
        AuditAction::AccessSessionStarted,
    ];
    for (scope, action) in scopes.iter().zip(actions) {
        store
            .record(scope, event("alice", action, None, 0))
            .await
            .unwrap();
    }
    store
        .record(&scopes[1], event("alice", AuditAction::OrgDeleted, None, 1))
        .await
        .unwrap();

    for (scope, expected) in scopes.iter().zip([
        vec![AuditAction::RepoCreated],
        vec![AuditAction::OrgDeleted, AuditAction::OrgCreated],
        vec![AuditAction::AccountApproved],
        vec![AuditAction::AccessSessionStarted],
    ]) {
        let found: Vec<_> = store
            .list(
                scope,
                &AuditQuery {
                    limit: 10,
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.action.known().unwrap())
            .collect();
        assert_eq!(found, expected, "{scope:?}");
    }
    let none = store
        .list(
            &AuditScope::Org(user("other")),
            &AuditQuery {
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(none.is_empty());
    let key = scopes[3].key();
    assert_eq!(AuditScope::from_key(&key), scopes[3]);
}

pub async fn audit_events_are_hash_chained_per_scope(store: Audit) {
    let scopes = [
        AuditScope::Repo(RepoId::new("game")),
        AuditScope::Org(user("game")),
        AuditScope::Server,
        AuditScope::Account(AccountId::new("u-abc")),
    ];
    for minute in 0..3 {
        for scope in &scopes {
            let mut e = event(
                "alice",
                AuditAction::Checkout,
                Some("Content/a.umap"),
                minute,
            );
            e.at += chrono::Duration::nanoseconds(123_456_789 + minute);
            store.record(scope, e).await.unwrap();
        }
    }
    for scope in &scopes {
        let mut events = store
            .list(
                scope,
                &AuditQuery {
                    limit: 10,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        events.reverse();
        assert_eq!(events.len(), 3, "{scope:?}");
        assert_eq!(events[0].previous, None);
        assert_eq!(events[1].previous.as_ref(), Some(&events[0].hash));
        assert_eq!(events[2].previous.as_ref(), Some(&events[1].hash));
        assert!(
            crate::integrity::verify_audit(scope, &events).is_empty(),
            "{scope:?}"
        );
    }
}

pub async fn audit_events_appended_together_chain_in_order(store: Audit) {
    let scope = AuditScope::Repo(RepoId::new("game"));
    let at = |minute| event("alice", AuditAction::Checkout, None, minute);
    store.record(&scope, at(0)).await.unwrap();
    store.record_all(&scope, vec![at(1), at(2)]).await.unwrap();
    store.record_all(&scope, Vec::new()).await.unwrap();
    let mut events = store
        .list(
            &scope,
            &AuditQuery {
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    events.reverse();
    assert_eq!(events.len(), 3);
    assert!(events.windows(2).all(|w| w[0].at < w[1].at));
    assert!(crate::integrity::verify_audit(&scope, &events).is_empty());
}

pub async fn audit_events_keep_the_acting_administrator_inside_the_chain(store: Audit) {
    let scope = AuditScope::Repo(RepoId::new("game"));
    for (minute, admin) in [None, Some("root"), None].into_iter().enumerate() {
        let mut e = event("alice", AuditAction::Checkout, None, minute as i64);
        e.acting_admin = admin.map(user);
        store.record(&scope, e).await.unwrap();
    }
    let mut events = store
        .list(
            &scope,
            &AuditQuery {
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    events.reverse();
    let admins: Vec<_> = events.iter().map(|e| e.acting_admin.clone()).collect();
    assert_eq!(admins, vec![None, Some(user("root")), None]);
    let versions: Vec<_> = events.iter().map(|e| e.hash_version).collect();
    assert_eq!(versions, vec![Some(1), Some(2), Some(1)]);
    assert!(crate::integrity::verify_audit(&scope, &events).is_empty());
    let mut forged = events[1].clone();
    forged.acting_admin = None;
    assert!(forged.verify(&scope).is_err());
}

pub async fn audit_events_keep_named_times_inside_the_chain(store: Audit) {
    let scope = AuditScope::Repo(RepoId::new("game"));
    let expires = at(90);
    for minute in 0..3 {
        let mut e = event("alice", AuditAction::Checkout, None, minute);
        if minute == 1 {
            e.times.insert("expires_at".into(), expires);
            e.times.insert("purge_at".into(), at(120));
        }
        store.record(&scope, e).await.unwrap();
    }
    let mut events = store
        .list(
            &scope,
            &AuditQuery {
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    events.reverse();
    assert!(events[0].times.is_empty());
    assert_eq!(events[1].times.get("expires_at"), Some(&expires));
    assert_eq!(events[1].times.get("purge_at"), Some(&at(120)));
    assert!(events[2].times.is_empty());
    let versions: Vec<_> = events.iter().map(|e| e.hash_version).collect();
    assert_eq!(versions, vec![Some(1), Some(3), Some(1)]);
    assert!(crate::integrity::verify_audit(&scope, &events).is_empty());
    let mut forged = events[1].clone();
    forged.times.insert("expires_at".into(), at(91));
    assert!(forged.verify(&scope).is_err());
}

pub async fn racing_audit_records_keep_one_unbroken_chain(store: Audit) {
    let scopes = [
        AuditScope::Repo(RepoId::new("game")),
        AuditScope::Org(user("game")),
        AuditScope::Server,
    ];
    let mut tasks = Vec::new();
    for i in 0..8 {
        for scope in &scopes {
            let (store, scope) = (store.clone(), scope.clone());
            tasks.push(tokio::spawn(async move {
                store
                    .record(&scope, event("alice", AuditAction::Checkout, None, i))
                    .await
                    .unwrap();
            }));
        }
    }
    for t in tasks {
        t.await.unwrap();
    }
    for scope in &scopes {
        let query = AuditQuery {
            limit: 20,
            ..Default::default()
        };
        let mut events = store.list(scope, &query).await.unwrap();
        events.reverse();
        assert_eq!(events.len(), 8, "{scope:?}");
        assert!(
            crate::integrity::verify_audit(scope, &events).is_empty(),
            "{scope:?}"
        );
    }
}

/// Generates one `#[tokio::test]` per audit-store case for the store built by `$factory`.
#[macro_export]
macro_rules! audit_contract_tests {
    ($factory:expr $(, #[$attr:meta])*) => {
        $crate::audit_contract_tests!(@one $factory; [$(#[$attr])*]; audit_events_list_newest_first_with_filters);
        $crate::audit_contract_tests!(@one $factory; [$(#[$attr])*]; audit_events_keep_the_ids_of_the_work_that_wrote_them);
        $crate::audit_contract_tests!(@one $factory; [$(#[$attr])*]; audit_events_page_backwards);
        $crate::audit_contract_tests!(@one $factory; [$(#[$attr])*]; audit_events_list_across_scopes_newest_first);
        $crate::audit_contract_tests!(@one $factory; [$(#[$attr])*]; audit_scopes_keep_repository_organization_and_server_logs_apart);
        $crate::audit_contract_tests!(@one $factory; [$(#[$attr])*]; audit_events_are_hash_chained_per_scope);
        $crate::audit_contract_tests!(@one $factory; [$(#[$attr])*]; audit_events_appended_together_chain_in_order);
        $crate::audit_contract_tests!(@one $factory; [$(#[$attr])*]; audit_events_keep_the_acting_administrator_inside_the_chain);
        $crate::audit_contract_tests!(@one $factory; [$(#[$attr])*]; audit_events_keep_named_times_inside_the_chain);
        $crate::audit_contract_tests!(@one $factory; [$(#[$attr])*]; racing_audit_records_keep_one_unbroken_chain);
    };
    (@one $factory:expr; [$(#[$attr:meta])*]; $name:ident) => {
        #[tokio::test(flavor = "multi_thread")]
        $(#[$attr])*
        async fn $name() {
            let store: $crate::contract::Audit = ($factory).await;
            $crate::contract::$name(store).await;
        }
    };
}

/// Generates one `#[tokio::test]` per rate-limit-store case for the store built by `$factory`.
#[macro_export]
macro_rules! rate_limit_contract_tests {
    ($factory:expr $(, #[$attr:meta])*) => {
        $crate::rate_limit_contract_tests!(@one $factory; [$(#[$attr])*]; rate_windows_count_expire_and_reset);
        $crate::rate_limit_contract_tests!(@one $factory; [$(#[$attr])*]; racing_hits_are_all_counted);
        $crate::rate_limit_contract_tests!(@one $factory; [$(#[$attr])*]; refund_takes_one_event_back);
        $crate::rate_limit_contract_tests!(@one $factory; [$(#[$attr])*]; parallel_sign_ins_verify_at_most_the_limit);
        $crate::rate_limit_contract_tests!(@one $factory; [$(#[$attr])*]; guessing_delays_a_name_but_locks_out_only_the_guessing_client);
        $crate::rate_limit_contract_tests!(@one $factory; [$(#[$attr])*]; oversized_user_names_get_fixed_size_limit_keys);
        $crate::rate_limit_contract_tests!(@one $factory; [$(#[$attr])*]; wrong_current_passwords_are_limited_per_account);
    };
    (@one $factory:expr; [$(#[$attr:meta])*]; $name:ident) => {
        #[tokio::test(flavor = "multi_thread")]
        $(#[$attr])*
        async fn $name() {
            let store: $crate::contract::RateLimits = ($factory).await;
            $crate::contract::$name(store).await;
        }
    };
}
