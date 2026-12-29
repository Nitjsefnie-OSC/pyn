//! Where a repository's bytes land in the object store (decision #1393): per owner and repository, so a rename moves
//! nothing, a fork copies, a transfer moves and a deletion removes the prefix.

use std::sync::Arc;

use chrono::{TimeZone, Utc};
use pyn_core::memory::{
    MemoryAccessStore, MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore,
};
use pyn_core::{
    AccessConfig, AccessService, Area, ChunkedBackend, Credential, Identity, ManualClock,
    ObjectBackend, ObjectId, RepoRecord, RepoScope, RepoUpdate, Repositories, Rules, Space, UserId,
    Visibility,
};
use sha2::{Digest, Sha256};

struct World {
    repos: Repositories,
    access: Arc<AccessService>,
    backend: Arc<dyn ObjectBackend>,
    meta: Arc<MemoryMetadataStore>,
    audit: Arc<MemoryAuditStore>,
    clock: Arc<ManualClock>,
}

fn world() -> World {
    let clock = Arc::new(ManualClock::new(
        Utc.with_ymd_and_hms(2026, 10, 8, 9, 0, 0).unwrap(),
    ));
    let audit = Arc::new(MemoryAuditStore::new());
    let backend: Arc<dyn ObjectBackend> =
        Arc::new(ChunkedBackend::new(Arc::new(MemoryObjectStore::new())));
    let access = Arc::new(
        AccessService::new(
            Arc::new(MemoryAccessStore::new()),
            clock.clone(),
            Arc::new(pyn_core::MemoryLimitEvents::new()),
        )
        .with_config(AccessConfig {
            registration: pyn_core::RegistrationMode::Open,
            require_email_verification: false,
            ..AccessConfig::default()
        })
        .with_objects(backend.clone())
        .with_audit(audit.clone()),
    );
    let meta = Arc::new(MemoryMetadataStore::new());
    let repos = Repositories::new(
        meta.clone(),
        backend.clone(),
        audit.clone(),
        access.clone(),
        clock.clone(),
        Rules::from_toml("[meta]\ndefault = \"shared\"\n").unwrap(),
    );
    World {
        repos,
        access,
        backend,
        meta,
        audit,
        clock,
    }
}

fn session(name: &str) -> Identity {
    Identity {
        user: UserId::new(name),
        credential: Credential::Session,
    }
}

fn noise(len: usize) -> Vec<u8> {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

impl World {
    async fn scope(&self, record: &RepoRecord) -> RepoScope {
        self.repos.scope_of(record).await.unwrap()
    }

    async fn store(&self, record: &RepoRecord, area: Area) -> Arc<dyn pyn_core::ObjectStore> {
        let scope = self.scope(record).await;
        self.backend.store(&Space::repo(&scope, area))
    }

    async fn public_repo(&self, owner: &str, name: &str) -> RepoRecord {
        let who = session(owner);
        self.repos
            .create(
                &who,
                &UserId::new(owner),
                name,
                Some(Visibility::Public),
                None,
            )
            .await
            .unwrap()
    }
}

/// Uploads a small blob, a chunked blob and an LFS object into `alice/game`, returning their ids.
async fn fill(w: &World, record: &RepoRecord) -> (ObjectId, ObjectId, ObjectId) {
    let open = w
        .repos
        .open(&record.owner.to_string(), &record.name)
        .await
        .unwrap();
    let small = open
        .service
        .upload_blob(b"small file".to_vec())
        .await
        .unwrap();
    let big = open.service.upload_blob(noise(3 << 20)).await.unwrap();
    let lfs_bytes = noise(2 << 20);
    let oid = hex::encode(Sha256::digest(&lfs_bytes));
    let (lfs, _) = open
        .service
        .lfs_upload(
            &UserId::new("alice"),
            &oid,
            Box::pin(std::io::Cursor::new(lfs_bytes.clone())),
            lfs_bytes.len() as u64,
            None,
        )
        .await
        .unwrap();
    (small, big, lfs.object)
}

#[tokio::test]
async fn uploads_land_in_the_repositorys_own_content_and_lfs_spaces() {
    let w = world();
    let game = w.public_repo("alice", "game").await;
    let other = w.public_repo("alice", "tools").await;
    let (small, big, lfs) = fill(&w, &game).await;

    let content = w.store(&game, Area::Content).await;
    assert!(content.exists(&small).await.unwrap());
    assert!(!content.chunks_of(&big).await.unwrap().is_empty());
    assert!(content.exists(&big).await.unwrap());
    assert!(
        !content.exists(&lfs).await.unwrap(),
        "LFS bytes are not content"
    );
    let lfs_store = w.store(&game, Area::Lfs).await;
    assert!(lfs_store.exists(&lfs).await.unwrap());
    assert!(!lfs_store.exists(&small).await.unwrap());

    let tools = w.store(&other, Area::Content).await;
    assert!(
        !tools.exists(&small).await.unwrap(),
        "another repository of the same owner"
    );
    let owner = w.access.account_id(&UserId::new("alice")).await.unwrap();
    let avatars = w.backend.store(&Space::Avatars(owner));
    assert!(!avatars.exists(&small).await.unwrap());
}

#[tokio::test]
async fn a_rename_moves_nothing() {
    let w = world();
    let alice = session("alice");
    let game = w.public_repo("alice", "game").await;
    let (small, _, _) = fill(&w, &game).await;
    let before = w.scope(&game).await;
    let renamed = w
        .repos
        .update(
            &alice,
            &game,
            RepoUpdate {
                name: Some("engine".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(w.scope(&renamed).await, before);
    assert!(
        w.store(&renamed, Area::Content)
            .await
            .exists(&small)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn a_fork_copies_the_objects_it_references_and_deleting_either_leaves_the_other() {
    let w = world();
    let (alice, bob) = (session("alice"), session("bob"));
    let game = w.public_repo("alice", "game").await;
    let (small, big, lfs) = fill(&w, &game).await;
    let open = w.repos.open("alice", "game").await.unwrap();
    let path = pyn_core::RepoPath::new("Source/main.txt").unwrap();
    open.service
        .checkin(
            &pyn_core::Principal::unrestricted(UserId::new("alice")),
            &path,
            small,
            None,
            "first".into(),
        )
        .await
        .unwrap();
    w.access
        .account_for_tests(&UserId::new("bob"))
        .await
        .unwrap();

    let fork = w
        .repos
        .fork(&bob, "alice", "game", &UserId::new("bob"), None, false)
        .await
        .unwrap();
    let (src_scope, fork_scope) = (w.scope(&game).await, w.scope(&fork).await);
    assert_ne!(src_scope.owner, fork_scope.owner);

    let copied = w.store(&fork, Area::Content).await;
    assert!(
        copied.exists(&small).await.unwrap(),
        "the file the history names"
    );
    assert!(
        copied.exists(&big).await.unwrap(),
        "a recorded upload, chunked"
    );
    assert_eq!(
        copied.chunks_of(&big).await.unwrap(),
        w.store(&game, Area::Content)
            .await
            .chunks_of(&big)
            .await
            .unwrap()
    );
    assert!(w.store(&fork, Area::Lfs).await.exists(&lfs).await.unwrap());
    let opened = w.repos.open("bob", "game").await.unwrap();
    let (_, bytes) = opened.service.read(&path, None).await.unwrap();
    assert_eq!(bytes, b"small file");

    w.repos.delete(&alice, &game).await.unwrap();
    assert!(
        w.backend
            .list_all(None, 1000)
            .await
            .unwrap()
            .keys
            .iter()
            .all(|(space, _)| match space {
                Space::Repo(scope, _) => scope.repo == fork.id,
                Space::Avatars(_) => true,
            }),
        "the deleted repository's prefix is gone and the fork keeps its own"
    );
    let (_, bytes) = opened.service.read(&path, None).await.unwrap();
    assert_eq!(bytes, b"small file");
    assert!(w.store(&fork, Area::Lfs).await.exists(&lfs).await.unwrap());

    w.repos.delete(&bob, &fork).await.unwrap();
    assert!(
        w.backend
            .list_all(None, 1000)
            .await
            .unwrap()
            .keys
            .is_empty()
    );
}

#[tokio::test]
async fn a_default_branch_fork_copies_only_what_its_records_name() {
    let w = world();
    let bob = session("bob");
    let game = w.public_repo("alice", "game").await;
    let open = w.repos.open("alice", "game").await.unwrap();
    let kept = open.service.upload_blob(b"on main".to_vec()).await.unwrap();
    let path = pyn_core::RepoPath::new("a.txt").unwrap();
    open.service
        .checkin(
            &pyn_core::Principal::unrestricted(UserId::new("alice")),
            &path,
            kept,
            None,
            "first".into(),
        )
        .await
        .unwrap();
    let stray = open
        .service
        .upload_blob(b"never committed".to_vec())
        .await
        .unwrap();
    w.access
        .account_for_tests(&UserId::new("bob"))
        .await
        .unwrap();
    let fork = w
        .repos
        .fork(&bob, "alice", "game", &UserId::new("bob"), None, true)
        .await
        .unwrap();
    let copied = w.store(&fork, Area::Content).await;
    assert!(copied.exists(&kept).await.unwrap());
    assert!(
        !copied.exists(&stray).await.unwrap(),
        "unreferenced uploads are not copied"
    );
    assert!(
        w.store(&game, Area::Content)
            .await
            .exists(&stray)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn a_transfer_copies_the_prefix_to_the_new_owner_then_removes_the_old_keys() {
    let w = world();
    let game = w.public_repo("alice", "game").await;
    let (small, big, lfs) = fill(&w, &game).await;
    w.access
        .account_for_tests(&UserId::new("bob"))
        .await
        .unwrap();
    let from = w.scope(&game).await;
    let to = RepoScope::new(
        w.access.account_id(&UserId::new("bob")).await.unwrap(),
        game.id.clone(),
    );
    w.backend.move_repo(&from, &to).await.unwrap();

    let moved = w.backend.store(&Space::repo(&to, Area::Content));
    assert!(moved.exists(&small).await.unwrap() && moved.exists(&big).await.unwrap());
    assert!(
        w.backend
            .store(&Space::repo(&to, Area::Lfs))
            .exists(&lfs)
            .await
            .unwrap()
    );
    let old = w.backend.store(&Space::repo(&from, Area::Content));
    assert!(!old.exists(&small).await.unwrap() && !old.exists(&big).await.unwrap());
    let rest = w.backend.list_all(None, 1000).await.unwrap();
    assert!(
        rest.keys
            .iter()
            .all(|(s, _)| matches!(s, Space::Repo(sc, _) if *sc == to))
    );
}

#[tokio::test]
async fn an_icon_lives_in_the_repositorys_space_and_goes_with_it() {
    let w = world();
    let alice = session("alice");
    let game = w.public_repo("alice", "game").await;
    let png = {
        // A one-pixel PNG: signature, IHDR, IDAT, IEND.
        let mut b = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        for (kind, data) in [
            (&b"IHDR"[..], &[0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0][..]),
            (&b"IDAT"[..], &[0x78, 0x9c, 0x63, 0, 1, 0, 0, 5, 0, 1][..]),
            (&b"IEND"[..], &[][..]),
        ] {
            b.extend((data.len() as u32).to_be_bytes());
            let mut body = kind.to_vec();
            body.extend(data);
            b.extend(&body);
            b.extend(crc32(&body).to_be_bytes());
        }
        b
    };
    let updated = w
        .repos
        .set_icon(&alice, &game, Some(png.clone()))
        .await
        .unwrap();
    let icon = updated.about.icon.clone().unwrap();
    assert!(
        w.store(&game, Area::Content)
            .await
            .exists(&icon.content)
            .await
            .unwrap()
    );
    let (_, back) = w.repos.icon(&updated).await.unwrap();
    assert_eq!(back, png);
    w.repos.delete(&alice, &updated).await.unwrap();
    assert!(w.backend.list_all(None, 100).await.unwrap().keys.is_empty());
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// A backend that waits before every copy and prefix removal, so a test can cancel or interfere mid-operation.
struct Slow(Arc<dyn ObjectBackend>);

#[async_trait::async_trait]
impl ObjectBackend for Slow {
    fn store(&self, space: &Space) -> Arc<dyn pyn_core::ObjectStore> {
        self.0.store(space)
    }
    async fn list_all(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> pyn_core::Result<pyn_core::SpacePage> {
        self.0.list_all(after, limit).await
    }
    async fn copy_keys(
        &self,
        from: &Space,
        to: &Space,
        keys: &[pyn_core::StoredKey],
    ) -> pyn_core::Result<()> {
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        self.0.copy_keys(from, to, keys).await
    }
    async fn delete_root(&self, space: &Space) -> pyn_core::Result<()> {
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        self.0.delete_root(space).await
    }
    async fn read_marker(&self) -> pyn_core::Result<Option<Vec<u8>>> {
        self.0.read_marker().await
    }
    async fn write_marker(&self, body: &[u8]) -> pyn_core::Result<()> {
        self.0.write_marker(body).await
    }
    async fn read_hash_record(&self) -> pyn_core::Result<Option<Vec<u8>>> {
        self.0.read_hash_record().await
    }

    async fn write_hash_record(&self, body: &[u8]) -> pyn_core::Result<()> {
        self.0.write_hash_record(body).await
    }

    async fn holds_objects(&self) -> pyn_core::Result<bool> {
        self.0.holds_objects().await
    }
}

fn slow_world() -> World {
    let w = world();
    let backend: Arc<dyn ObjectBackend> = Arc::new(Slow(w.backend.clone()));
    let repos = Repositories::new(
        w.meta.clone(),
        backend.clone(),
        w.audit.clone(),
        w.access.clone(),
        w.clock.clone(),
        Rules::from_toml("[meta]\ndefault = \"shared\"\n").unwrap(),
    );
    World {
        repos,
        backend,
        ..w
    }
}

async fn settle() {
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
}

#[tokio::test]
async fn a_fork_whose_request_is_dropped_still_finishes_its_copy() {
    let w = slow_world();
    let bob = session("bob");
    let game = w.public_repo("alice", "game").await;
    let (small, big, lfs) = fill(&w, &game).await;
    w.access
        .account_for_tests(&UserId::new("bob"))
        .await
        .unwrap();
    let bob_id = UserId::new("bob");
    let forking = w.repos.fork(&bob, "alice", "game", &bob_id, None, false);
    let cut = tokio::time::timeout(std::time::Duration::from_millis(20), forking).await;
    assert!(cut.is_err(), "the request was cut mid-copy");
    settle().await;
    let fork = w.repos.open("bob", "game").await.unwrap().record;
    for (area, id) in [
        (Area::Content, small),
        (Area::Content, big),
        (Area::Lfs, lfs),
    ] {
        assert!(
            w.store(&fork, area).await.exists(&id).await.unwrap(),
            "{area:?}"
        );
    }
}

#[tokio::test]
async fn a_fork_whose_copy_fails_after_the_request_is_dropped_is_removed_again() {
    let w = slow_world();
    let bob = session("bob");
    let game = w.public_repo("alice", "game").await;
    let (small, _, _) = fill(&w, &game).await;
    w.access
        .account_for_tests(&UserId::new("bob"))
        .await
        .unwrap();
    let bob_id = UserId::new("bob");
    let forking = w.repos.fork(&bob, "alice", "game", &bob_id, None, false);
    let cut = tokio::time::timeout(std::time::Duration::from_millis(20), forking).await;
    assert!(cut.is_err());
    w.store(&game, Area::Content)
        .await
        .delete(&small)
        .await
        .unwrap();
    settle().await;
    assert!(
        w.repos.open("bob", "game").await.is_err(),
        "no fork with missing objects"
    );
    let left = w.backend.list_all(None, 100).await.unwrap().keys;
    assert!(
        left.iter()
            .all(|(s, _)| matches!(s, Space::Repo(sc, _) if sc.repo == game.id))
    );
}

#[tokio::test]
async fn a_fork_of_a_source_that_lost_an_object_fails_and_leaves_nothing() {
    let w = world();
    let bob = session("bob");
    let game = w.public_repo("alice", "game").await;
    let (small, _, _) = fill(&w, &game).await;
    w.store(&game, Area::Content)
        .await
        .delete(&small)
        .await
        .unwrap();
    w.access
        .account_for_tests(&UserId::new("bob"))
        .await
        .unwrap();
    let err = w
        .repos
        .fork(&bob, "alice", "game", &UserId::new("bob"), None, false)
        .await
        .unwrap_err();
    assert!(matches!(err, pyn_core::PynError::ObjectMissing(_)), "{err}");
    assert!(w.repos.open("bob", "game").await.is_err());
    let fork_scope_empty = w
        .backend
        .list_all(None, 1000)
        .await
        .unwrap()
        .keys
        .iter()
        .all(|(s, _)| matches!(s, Space::Repo(sc, _) if sc.repo == game.id));
    assert!(fork_scope_empty);
}

#[tokio::test]
async fn deleting_a_repository_completes_when_the_request_is_dropped() {
    let w = slow_world();
    let alice = session("alice");
    let game = w.public_repo("alice", "game").await;
    fill(&w, &game).await;
    let deleting = w.repos.delete(&alice, &game);
    let cut = tokio::time::timeout(std::time::Duration::from_millis(20), deleting).await;
    assert!(cut.is_err());
    settle().await;
    assert!(w.backend.list_all(None, 100).await.unwrap().keys.is_empty());
    assert!(w.repos.open("alice", "game").await.is_err());
}

#[tokio::test]
async fn the_sweep_drops_every_repositorys_lapsed_uploads_and_removes_the_parts() {
    let w = world();
    let alice = UserId::new("alice");
    let bytes = b"0123456789abcdef".to_vec();
    let oid = hex::encode(Sha256::digest(&bytes));
    let mut parts = Vec::new();
    for name in ["one", "two"] {
        let rec = w.public_repo("alice", name).await;
        let open = w.repos.open("alice", name).await.unwrap();
        open.service
            .lfs_tus_create(&alice, &oid, 16, 1 << 20)
            .await
            .unwrap();
        let reader = Box::pin(std::io::Cursor::new(bytes[..6].to_vec()));
        open.service
            .lfs_tus_append(&alice, &oid, 0, reader, 6, 1 << 20)
            .await
            .unwrap();
        parts.push(rec);
    }
    let part_keys = |w: &World| {
        let backend = w.backend.clone();
        async move {
            backend
                .list_all(None, 100)
                .await
                .unwrap()
                .keys
                .iter()
                .filter(|(s, _)| matches!(s, Space::Repo(_, Area::Upload(_))))
                .count()
        }
    };
    assert_eq!(part_keys(&w).await, 2);
    w.clock.advance(chrono::Duration::hours(25));
    assert_eq!(w.repos.sweep_tus_sessions().await.unwrap().done, 2);
    assert_eq!(part_keys(&w).await, 0);
}

/// A backend whose first folder removal fails.
struct FailsOnce(Arc<dyn ObjectBackend>, std::sync::atomic::AtomicBool);

#[async_trait::async_trait]
impl ObjectBackend for FailsOnce {
    fn store(&self, space: &Space) -> Arc<dyn pyn_core::ObjectStore> {
        self.0.store(space)
    }
    async fn list_all(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> pyn_core::Result<pyn_core::SpacePage> {
        self.0.list_all(after, limit).await
    }
    async fn copy_keys(
        &self,
        from: &Space,
        to: &Space,
        keys: &[pyn_core::StoredKey],
    ) -> pyn_core::Result<()> {
        self.0.copy_keys(from, to, keys).await
    }
    async fn delete_root(&self, space: &Space) -> pyn_core::Result<()> {
        if self.1.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err(pyn_core::PynError::Storage("unreachable".into()));
        }
        self.0.delete_root(space).await
    }
    async fn read_marker(&self) -> pyn_core::Result<Option<Vec<u8>>> {
        self.0.read_marker().await
    }
    async fn write_marker(&self, body: &[u8]) -> pyn_core::Result<()> {
        self.0.write_marker(body).await
    }
    async fn read_hash_record(&self) -> pyn_core::Result<Option<Vec<u8>>> {
        self.0.read_hash_record().await
    }
    async fn write_hash_record(&self, body: &[u8]) -> pyn_core::Result<()> {
        self.0.write_hash_record(body).await
    }
    async fn holds_objects(&self) -> pyn_core::Result<bool> {
        self.0.holds_objects().await
    }
}

#[tokio::test]
async fn the_sweep_removes_the_folder_of_a_finished_upload_a_stopped_server_left() {
    let w = world();
    let backend = Arc::new(FailsOnce(w.backend.clone(), true.into()));
    let repos = Repositories::new(
        w.meta.clone(),
        backend.clone(),
        w.audit.clone(),
        w.access.clone(),
        w.clock.clone(),
        Rules::from_toml("[meta]\ndefault = \"shared\"\n").unwrap(),
    );
    let alice = UserId::new("alice");
    let bytes = b"0123456789abcdef".to_vec();
    let oid = hex::encode(Sha256::digest(&bytes));
    let rec = w.public_repo("alice", "game").await;
    let open = repos.open("alice", "game").await.unwrap();
    open.service
        .lfs_tus_create(&alice, &oid, 16, 1 << 20)
        .await
        .unwrap();
    for (from, to) in [(0usize, 6usize), (6, 16)] {
        let reader = Box::pin(std::io::Cursor::new(bytes[from..to].to_vec()));
        open.service
            .lfs_tus_append(
                &alice,
                &oid,
                from as u64,
                reader,
                (to - from) as u64,
                1 << 20,
            )
            .await
            .unwrap();
    }
    let part_keys = || async {
        w.backend
            .list_all(None, 100)
            .await
            .unwrap()
            .keys
            .iter()
            .filter(|(s, _)| matches!(s, Space::Repo(_, Area::Upload(_))))
            .count()
    };
    assert_eq!(part_keys().await, 2, "the folder could not be removed");

    repos.sweep_tus_sessions().await.unwrap();
    assert_eq!(part_keys().await, 2, "a join may still be reading it");
    let pending = w.meta.tus_owned_uploads().await.unwrap();
    assert_eq!(pending.len(), 1);
    use pyn_core::MetadataStore as _;
    w.meta
        .tus_removal_hold(&pending[0].0, &pending[0].1, chrono::Duration::zero())
        .await
        .unwrap();
    backend.1.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(repos.sweep_tus_sessions().await.unwrap().failed, 1);
    assert_eq!(part_keys().await, 2);
    w.meta
        .tus_removal_hold(&pending[0].0, &pending[0].1, chrono::Duration::zero())
        .await
        .unwrap();
    assert_eq!(repos.sweep_tus_sessions().await.unwrap().failed, 0);
    assert_eq!(part_keys().await, 0);
    assert!(w.meta.tus_owned_uploads().await.unwrap().is_empty());
    let _ = rec;
}

async fn avatar(w: &World, name: &str) -> (Space, ObjectId) {
    let owner = w.access.account_id(&UserId::new(name)).await.unwrap();
    let space = Space::Avatars(owner);
    let id = w
        .backend
        .store(&space)
        .put(name.as_bytes().to_vec())
        .await
        .unwrap();
    (space, id)
}

#[tokio::test]
async fn purging_an_account_and_deleting_an_organization_remove_their_avatars() {
    let w = world();
    let token = w
        .access
        .admin_for_tests(&UserId::new("root"))
        .await
        .unwrap();
    let root = w.access.identify(&token).await.unwrap();
    w.access
        .account_for_tests(&UserId::new("alice"))
        .await
        .unwrap();
    w.access
        .create_org(&session("alice"), "acme")
        .await
        .unwrap();
    let (org, org_avatar) = avatar(&w, "acme").await;
    let (_, kept) = avatar(&w, "root").await;
    w.access
        .account_for_tests(&UserId::new("bob"))
        .await
        .unwrap();
    let (user, user_avatar) = avatar(&w, "bob").await;

    w.access
        .delete_org(&session("alice"), &UserId::new("acme"))
        .await
        .unwrap();
    assert!(!w.backend.store(&org).exists(&org_avatar).await.unwrap());
    assert!(w.backend.store(&user).exists(&user_avatar).await.unwrap());

    w.access
        .disable_account(&root, &UserId::new("bob"), Some("gone"))
        .await
        .unwrap();
    w.access
        .admin_delete_account(&root, &UserId::new("bob"), "gone", true)
        .await
        .unwrap();
    assert!(!w.backend.store(&user).exists(&user_avatar).await.unwrap());
    let left = w.backend.list_all(None, 100).await.unwrap().keys;
    assert_eq!(left.iter().map(|(_, k)| k.id).collect::<Vec<_>>(), [kept]);
}

#[tokio::test]
async fn deleting_a_repository_leaves_none_of_its_objects() {
    let w = world();
    let game = w.public_repo("alice", "game").await;
    fill(&w, &game).await;
    assert!(!w.backend.list_all(None, 100).await.unwrap().keys.is_empty());
    w.repos.delete(&session("alice"), &game).await.unwrap();
    assert!(w.backend.list_all(None, 100).await.unwrap().keys.is_empty());
}
