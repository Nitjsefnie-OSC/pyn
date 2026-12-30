//! Every delete path leaves none of the deleted content in the object store, and nothing else goes with it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use chrono::{Duration, TimeZone, Utc};
use pyn_core::clean_image::sample_image;
use pyn_core::memory::{
    MemoryAccessStore, MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore,
};
use pyn_core::profiles::Profiles;
use pyn_core::{
    AccessConfig, AccessService, AccessStore, Area, Credential, Identity, ImageKind, ManualClock,
    ObjectBackend, ObjectReader, ObjectStore, PynError, RepoRecord, RepoScope, Repositories,
    Result, Rules, Space, SpacePage, StoredKey, UserId, Visibility,
};
use sha2::{Digest, Sha256};

/// The memory store, able to refuse removals.
#[derive(Default)]
struct Refusing {
    inner: MemoryObjectStore,
    refuse: AtomicBool,
}

#[async_trait]
impl ObjectBackend for Refusing {
    fn store(&self, space: &Space) -> Arc<dyn ObjectStore> {
        self.inner.store(space)
    }

    async fn list_all(&self, after: Option<&str>, limit: usize) -> Result<SpacePage> {
        self.inner.list_all(after, limit).await
    }

    async fn copy_keys(&self, from: &Space, to: &Space, keys: &[StoredKey]) -> Result<()> {
        self.inner.copy_keys(from, to, keys).await
    }

    async fn delete_root(&self, space: &Space) -> Result<()> {
        if self.refuse.load(Ordering::SeqCst) {
            return Err(PynError::Storage("refused".into()));
        }
        self.inner.delete_root(space).await
    }

    async fn read_marker(&self) -> Result<Option<Vec<u8>>> {
        self.inner.read_marker().await
    }

    async fn write_marker(&self, body: &[u8]) -> Result<()> {
        self.inner.write_marker(body).await
    }

    async fn read_hash_record(&self) -> Result<Option<Vec<u8>>> {
        self.inner.read_hash_record().await
    }

    async fn write_hash_record(&self, body: &[u8]) -> Result<()> {
        self.inner.write_hash_record(body).await
    }

    async fn holds_objects(&self) -> Result<bool> {
        self.inner.holds_objects().await
    }
}

struct World {
    repos: Repositories,
    access: Arc<AccessService>,
    store: Arc<MemoryAccessStore>,
    backend: Arc<Refusing>,
    objects: Arc<dyn ObjectBackend>,
    clock: Arc<ManualClock>,
}

fn world() -> World {
    let clock = Arc::new(ManualClock::new(
        Utc.with_ymd_and_hms(2026, 12, 4, 9, 0, 0).unwrap(),
    ));
    let audit = Arc::new(MemoryAuditStore::new());
    let store = Arc::new(MemoryAccessStore::new());
    let meta = Arc::new(MemoryMetadataStore::new());
    let backend = Arc::new(Refusing::default());
    let objects: Arc<dyn ObjectBackend> = backend.clone();
    let access = Arc::new(
        AccessService::new(
            store.clone(),
            clock.clone(),
            Arc::new(pyn_core::MemoryLimitEvents::new()),
        )
        .with_config(AccessConfig::default())
        .with_registry(meta.clone())
        .with_audit(audit.clone())
        .with_objects(objects.clone()),
    );
    let repos = Repositories::new(
        meta,
        objects.clone(),
        audit,
        access.clone(),
        clock.clone(),
        Rules::empty(),
    );
    World {
        repos,
        access,
        store,
        backend,
        objects,
        clock,
    }
}

fn session(name: &str) -> Identity {
    Identity {
        user: UserId::new(name),
        credential: Credential::Session,
    }
}

fn png(fill: u8) -> Vec<u8> {
    sample_image(ImageKind::Png, fill)
}

impl World {
    fn profiles(&self) -> Profiles<'_> {
        Profiles {
            access: &self.access,
            repos: &self.repos,
            objects: &self.objects,
        }
    }

    async fn user(&self, name: &str) -> Identity {
        self.store
            .create_user(&UserId::new(name), Utc::now())
            .await
            .unwrap();
        session(name)
    }

    /// A public repository holding a blob, an LFS object, an icon and the part of an unfinished upload.
    async fn repo(&self, owner: &Identity, name: &str) -> (RepoRecord, RepoScope) {
        let record = self
            .repos
            .create(owner, &owner.user, name, Some(Visibility::Public), None)
            .await
            .unwrap();
        let service = self
            .repos
            .open(&owner.user.to_string(), name)
            .await
            .unwrap()
            .service;
        service.upload_blob(b"a file".to_vec()).await.unwrap();
        let (oid, bytes) = lfs(b"a large file");
        let len = bytes.len() as u64;
        service
            .lfs_upload(&owner.user, &oid, reader(bytes), len, None)
            .await
            .unwrap();
        let (oid, bytes) = lfs(b"an unfinished upload");
        service
            .lfs_tus_create(&owner.user, &oid, bytes.len() as u64, 1 << 20)
            .await
            .unwrap();
        service
            .lfs_tus_append(
                &owner.user,
                &oid,
                0,
                reader(bytes[..6].to_vec()),
                6,
                1 << 20,
            )
            .await
            .unwrap();
        self.repos
            .set_icon(owner, &record, Some(png(1)))
            .await
            .unwrap();
        let scope = self.repos.scope_of(&record).await.unwrap();
        (record, scope)
    }

    async fn keys(&self, wanted: impl Fn(&Space) -> bool) -> usize {
        let page = self.backend.list_all(None, 1000).await.unwrap();
        page.keys.iter().filter(|(s, _)| wanted(s)).count()
    }

    async fn repo_keys(&self, scope: &RepoScope) -> usize {
        self.keys(|s| matches!(s, Space::Repo(sc, _) if sc == scope))
            .await
    }

    async fn avatar_keys(&self, owner: &UserId) -> Space {
        Space::Avatars(self.access.account_id(owner).await.unwrap())
    }

    async fn count(&self, space: &Space) -> usize {
        self.keys(|s| s == space).await
    }

    async fn sweep_after(&self, hours: i64) {
        self.clock.advance(Duration::hours(hours));
        self.repos.sweep_removals().await.unwrap();
    }

    async fn pending(&self) -> usize {
        self.store.pending_removals(100).await.unwrap().len()
    }

    fn refuse(&self, on: bool) {
        self.backend.refuse.store(on, Ordering::SeqCst);
    }

    /// Disables `name`, schedules its deletion and runs the deletion task past the recovery window.
    async fn purge(&self, name: &str) {
        self.access
            .admin_for_tests(&UserId::new("root"))
            .await
            .unwrap();
        let (root, user) = (session("root"), UserId::new(name));
        self.access
            .disable_account(&root, &user, None)
            .await
            .unwrap();
        self.access
            .admin_delete_account(&root, &user, "asked", false)
            .await
            .unwrap();
        self.clock.advance(Duration::days(400));
        let swept = self.access.run_deletion_sweep().await.unwrap();
        assert_eq!(swept.purged, [user]);
    }
}

fn reader(bytes: Vec<u8>) -> ObjectReader {
    Box::pin(std::io::Cursor::new(bytes))
}

fn lfs(bytes: &[u8]) -> (String, Vec<u8>) {
    (hex::encode(Sha256::digest(bytes)), bytes.to_vec())
}

#[tokio::test]
async fn deleting_a_repository_removes_all_its_content_and_leaves_forks_and_others() {
    let w = world();
    let (alice, bob) = (w.user("alice").await, w.user("bob").await);
    let (game, scope) = w.repo(&alice, "game").await;
    let (_, other) = w.repo(&alice, "other").await;
    let fork = w
        .repos
        .fork(&bob, "alice", "game", &bob.user, None, false)
        .await
        .unwrap();
    let fork = w.repos.scope_of(&fork).await.unwrap();
    let (kept, forked) = (w.repo_keys(&other).await, w.repo_keys(&fork).await);
    assert!(w.repo_keys(&scope).await >= 4 && kept >= 4);

    w.repos.delete(&alice, &game).await.unwrap();
    assert_eq!(w.repo_keys(&scope).await, 0);
    w.sweep_after(2).await;
    assert_eq!(w.repo_keys(&other).await, kept);
    assert_eq!(w.repo_keys(&fork).await, forked);
    assert_eq!(w.pending().await, 0);
}

#[tokio::test]
async fn a_refused_repository_removal_stays_pending_and_is_retried() {
    let w = world();
    let alice = w.user("alice").await;
    let (game, scope) = w.repo(&alice, "game").await;
    w.refuse(true);
    w.repos.delete(&alice, &game).await.unwrap();
    w.sweep_after(48).await;
    assert!(w.repo_keys(&scope).await > 0);
    assert_eq!(w.pending().await, 1);
    w.refuse(false);
    w.repos.sweep_removals().await.unwrap();
    assert_eq!(w.repo_keys(&scope).await, 0);
    assert_eq!(w.pending().await, 0);
}

#[tokio::test]
async fn content_stored_after_a_repository_deletion_goes_with_the_second_pass() {
    let w = world();
    let alice = w.user("alice").await;
    let (game, scope) = w.repo(&alice, "game").await;
    w.repos.delete(&alice, &game).await.unwrap();
    w.repos.sweep_removals().await.unwrap();
    assert_eq!(w.pending().await, 1, "not settled yet");
    let late = w.backend.store(&Space::repo(&scope, Area::Content));
    late.put(b"late".to_vec()).await.unwrap();
    w.sweep_after(2).await;
    assert_eq!(w.repo_keys(&scope).await, 0);
    assert_eq!(w.pending().await, 0);
}

#[tokio::test]
async fn a_cancelled_upload_removes_its_own_folder_and_a_mismatched_one_adds_nothing() {
    let w = world();
    let alice = w.user("alice").await;
    w.repos
        .create(&alice, &alice.user, "game", None, None)
        .await
        .unwrap();
    let service = w.repos.open("alice", "game").await.unwrap().service;
    let (oid, bytes) = lfs(b"0123456789abcdef");
    service
        .lfs_tus_create(&alice.user, &oid, 16, 1 << 20)
        .await
        .unwrap();
    service
        .lfs_tus_append(
            &alice.user,
            &oid,
            0,
            reader(bytes[..6].to_vec()),
            6,
            1 << 20,
        )
        .await
        .unwrap();
    service.lfs_tus_cancel(&alice.user, &oid).await.unwrap();
    let wrong = service
        .lfs_upload(
            &alice.user,
            &oid,
            reader(b"fedcba9876543210".to_vec()),
            16,
            None,
        )
        .await;
    assert!(wrong.is_err());
    assert_eq!(w.keys(|_| true).await, 0);
}

#[tokio::test]
async fn a_purged_account_loses_its_avatars_and_no_one_elses_copy_of_the_same_image() {
    let w = world();
    let (alice, bob) = (w.user("alice").await, w.user("bob").await);
    let (a, b) = (
        w.avatar_keys(&alice.user).await,
        w.avatar_keys(&bob.user).await,
    );
    for who in [&alice, &bob] {
        w.profiles().set_avatar(who, png(2)).await.unwrap();
    }
    w.refuse(true);
    w.purge("alice").await;
    w.repos.sweep_removals().await.unwrap();
    assert_eq!(w.count(&a).await, 1);
    w.refuse(false);
    w.repos.sweep_removals().await.unwrap();
    assert_eq!(w.count(&a).await, 0);

    w.backend.store(&a).put_chunk(png(3)).await.unwrap();
    w.sweep_after(25).await;
    assert_eq!(w.count(&a).await, 0, "a late upload goes too");
    assert_eq!(w.count(&b).await, 1);
    assert!(w.profiles().avatar("bob", None).await.is_ok());
    assert_eq!(w.pending().await, 0);
}

#[tokio::test]
async fn a_deleted_organization_loses_its_avatars_even_after_a_refusal() {
    let w = world();
    let alice = w.user("alice").await;
    w.access.create_org(&alice, "acme").await.unwrap();
    let org = w.avatar_keys(&UserId::new("acme")).await;
    let mine = w.avatar_keys(&alice.user).await;
    w.profiles()
        .set_org_avatar(&alice, "acme", png(4))
        .await
        .unwrap();
    w.profiles().set_avatar(&alice, png(4)).await.unwrap();
    w.refuse(true);
    w.access
        .delete_org(&alice, &UserId::new("acme"))
        .await
        .unwrap();
    assert_eq!(w.count(&org).await, 1);
    w.refuse(false);
    w.sweep_after(25).await;
    assert_eq!(w.count(&org).await, 0);
    assert_eq!(w.count(&mine).await, 1);
}

#[tokio::test]
async fn replaced_and_removed_avatars_stay_for_garbage_collection() {
    let w = world();
    let (alice, bob) = (w.user("alice").await, w.user("bob").await);
    w.access.create_org(&alice, "acme").await.unwrap();
    let (a, b, org) = (
        w.avatar_keys(&alice.user).await,
        w.avatar_keys(&bob.user).await,
        w.avatar_keys(&UserId::new("acme")).await,
    );
    let p = w.profiles();
    p.set_avatar(&alice, png(1)).await.unwrap();
    p.set_avatar(&bob, png(1)).await.unwrap();
    p.set_org_avatar(&alice, "acme", png(1)).await.unwrap();
    p.set_avatar(&alice, png(2)).await.unwrap();
    p.remove_org_avatar(&alice, "acme").await.unwrap();

    w.sweep_after(23).await;
    assert_eq!((w.count(&a).await, w.count(&org).await), (2, 1));
    w.sweep_after(2).await;
    assert_eq!((w.count(&a).await, w.count(&org).await), (2, 1));
    assert_eq!(w.count(&b).await, 1);
    for name in ["alice", "bob"] {
        assert!(p.avatar(name, None).await.is_ok(), "{name}");
    }
    p.remove_avatar(&alice).await.unwrap();
    w.sweep_after(25).await;
    assert_eq!(w.count(&a).await, 2);
    assert_eq!(w.pending().await, 0);
}
