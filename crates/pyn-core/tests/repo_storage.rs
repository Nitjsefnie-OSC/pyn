//! The space a repository uses (decision #2531): each piece of content once, over every upload route, and what is not
//! kept does not count.

use std::sync::Arc;

use chrono::{TimeZone, Utc};
use pyn_chunk::{MAX_CHUNK, cut_point};
use pyn_core::memory::{
    MemoryAccessStore, MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore,
};
use pyn_core::{
    AccessConfig, AccessService, Base, ChunkedBackend, Credential, FastForward, FileMode, Identity,
    Keying, ManualClock, MergeRequest, MetadataStore, ObjectBackend, ObjectId, PynError,
    Registration, RegistrationMode, RepoPath, RepoRecord, RepoService, Repositories, Rules, UserId,
    Visibility,
};
use sha2::{Digest, Sha256};

const MIB: usize = 1 << 20;
const SIZE: usize = 8 * MIB;
/// The most one edit of one byte may add: the chunk it falls in and the one the cut moves into.
const EDIT: u64 = 8 * MIB as u64;

struct World {
    repos: Repositories,
    access: Arc<AccessService>,
}

fn world() -> World {
    let clock = Arc::new(ManualClock::new(
        Utc.with_ymd_and_hms(2026, 10, 8, 9, 0, 0).unwrap(),
    ));
    let audit = Arc::new(MemoryAuditStore::new());
    let meta = Arc::new(MemoryMetadataStore::new());
    let objects: Arc<dyn ObjectBackend> =
        Arc::new(ChunkedBackend::new(Arc::new(MemoryObjectStore::new())));
    let access = Arc::new(
        AccessService::new(
            Arc::new(MemoryAccessStore::new()),
            clock.clone(),
            Arc::new(pyn_core::MemoryLimitEvents::new()),
        )
        .with_config(AccessConfig {
            registration: RegistrationMode::Open,
            require_email_verification: false,
            ..AccessConfig::default()
        })
        .with_registry(meta.clone())
        .with_objects(objects.clone())
        .with_audit(audit.clone()),
    );
    let repos = Repositories::new(
        meta.clone() as Arc<dyn MetadataStore>,
        objects,
        audit,
        access.clone(),
        clock,
        Rules::from_toml("[meta]\ndefault = \"shared\"\n").unwrap(),
    );
    World { repos, access }
}

struct Open {
    record: RepoRecord,
    service: Arc<RepoService>,
}

async fn open(w: &World, name: &str) -> Open {
    let opened = w.repos.open("alice", name).await.unwrap();
    Open {
        record: opened.record,
        service: opened.service,
    }
}

fn session() -> Identity {
    Identity {
        user: UserId::new("alice"),
        credential: Credential::Session,
    }
}

async fn alice_with(w: &World) -> Open {
    w.access
        .register(Registration::new("alice", "correct horse battery"))
        .await
        .unwrap();
    w.repos
        .create(
            &session(),
            &UserId::new("alice"),
            "game",
            Some(Visibility::Public),
            None,
        )
        .await
        .unwrap();
    open(w, "game").await
}

/// Bytes that do not compress or repeat.
fn noise(len: usize) -> Vec<u8> {
    let mut x = 0x2545_f491_4f6c_dd1du64;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

fn versions() -> Vec<Vec<u8>> {
    let mut file = noise(SIZE);
    let mut out = vec![file.clone()];
    for edit in 0..10 {
        let at = (edit * 2 + 1) * SIZE / 21;
        file[at] ^= 0xff;
        out.push(file.clone());
    }
    out
}

fn pieces(mut bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        let cut = cut_point(bytes);
        out.push(bytes[..cut].to_vec());
        bytes = &bytes[cut..];
    }
    out
}

#[derive(Clone, Copy, Debug)]
enum Route {
    Whole,
    Chunks,
}

async fn chunk(open: &Open, bytes: Vec<u8>) -> pyn_core::Result<ObjectId> {
    let len = bytes.len() as u64;
    let body = Box::pin(std::io::Cursor::new(bytes));
    open.service
        .upload(body, Keying::Raw, Some(MAX_CHUNK as u64), len)
        .await
}

async fn send(open: &Open, route: Route, bytes: &[u8]) -> pyn_core::Result<ObjectId> {
    match route {
        Route::Whole => open.service.upload_blob(bytes.to_vec()).await,
        Route::Chunks => {
            let mut ids = Vec::new();
            for piece in pieces(bytes) {
                ids.push(chunk(open, piece).await?);
            }
            open.service.assemble(&ids, None).await
        }
    }
}

async fn commit(
    w: &World,
    open: &Open,
    branch: Option<&str>,
    path: &str,
    content: ObjectId,
) -> pyn_core::Result<()> {
    let who = w.access.principal_in(&open.record.id, &session()).await?;
    let path = RepoPath::new(path).unwrap();
    let branch = match branch {
        Some(b) => b.to_string(),
        None => open.service.default_branch().await?.name,
    };
    let number = open
        .service
        .revision_on(&branch, &path)
        .await?
        .filter(|r| r.numbered())
        .map(|r| r.id);
    let base = match (number, open.service.head_of(&branch).await?) {
        (None, Some(head)) => Base::Commit(head.to_hex()),
        (number, _) => Base::Revision(number),
    };
    open.service
        .checkin_based(
            &branch,
            &who,
            &path,
            content,
            FileMode::Regular,
            &base,
            "m".into(),
        )
        .await
        .map(|_| ())
}

async fn used(w: &World, open: &Open) -> (u64, u64) {
    let used = w.repos.repo_usage(&open.record).await.unwrap();
    (used.stored_bytes, used.lfs_bytes)
}

#[tokio::test]
async fn ten_small_edits_count_the_file_once_and_the_changed_pieces_over_every_upload_route() {
    for route in [Route::Whole, Route::Chunks] {
        let w = world();
        let repo = alice_with(&w).await;
        for version in versions() {
            let id = send(&repo, route, &version).await.unwrap();
            commit(&w, &repo, None, "big.bin", id).await.unwrap();
        }
        let (stored, _) = used(&w, &repo).await;
        assert!(
            stored > SIZE as u64 && stored < SIZE as u64 + 10 * EDIT / 2,
            "{route:?}: {stored}"
        );
    }
}

fn oid(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[tokio::test]
async fn ten_small_edits_count_once_as_lfs_objects_basic_and_resumable() {
    for resumable in [false, true] {
        let w = world();
        let repo = alice_with(&w).await;
        let user = UserId::new("alice");
        for version in versions() {
            let (id, len) = (oid(&version), version.len() as u64);
            let body = Box::pin(std::io::Cursor::new(version));
            if resumable {
                repo.service
                    .lfs_tus_create(&user, &id, len, u64::MAX)
                    .await
                    .unwrap();
                repo.service
                    .lfs_tus_append(&user, &id, 0, body, len, u64::MAX)
                    .await
                    .unwrap();
            } else {
                repo.service
                    .lfs_upload(&user, &id, body, len, None)
                    .await
                    .unwrap();
            }
        }
        let (stored, lfs) = used(&w, &repo).await;
        assert_eq!(stored, 0);
        assert!(
            lfs > SIZE as u64 && lfs < SIZE as u64 + 10 * EDIT / 2,
            "resumable {resumable}: {lfs}"
        );
    }
}

async fn folders_add_up(w: &World, open: &Open) {
    let breakdown = w
        .repos
        .repo_breakdown(&session(), &open.record)
        .await
        .unwrap();
    let sum: u64 = breakdown.folders.iter().map(|f| f.stored_bytes).sum();
    assert_eq!(sum, used(w, open).await.0, "{breakdown:?}");
}

#[tokio::test]
async fn the_breakdown_adds_up_after_renames_merges_and_both_kinds_of_fork() {
    let w = world();
    let repo = alice_with(&w).await;
    let first = send(&repo, Route::Whole, &noise(3 * MIB)).await.unwrap();
    commit(&w, &repo, None, "art/big.bin", first).await.unwrap();
    let small = send(&repo, Route::Whole, b"small").await.unwrap();
    commit(&w, &repo, None, "readme", small).await.unwrap();

    let who = w
        .access
        .principal_in(&repo.record.id, &session())
        .await
        .unwrap();
    repo.service
        .create_branch(&who, "side", None)
        .await
        .unwrap();
    let mut edited = noise(3 * MIB);
    edited[0] ^= 1;
    let edited = send(&repo, Route::Whole, &edited).await.unwrap();
    // The rename: the same content under another folder adds nothing to it.
    commit(&w, &repo, Some("side"), "moved/big.bin", first)
        .await
        .unwrap();
    commit(&w, &repo, Some("side"), "art/big.bin", edited)
        .await
        .unwrap();
    commit(&w, &repo, None, "docs/a", small).await.unwrap();
    repo.service
        .merge(
            &who,
            MergeRequest {
                source: "side".into(),
                target: None,
                fast_forward: FastForward::Allow,
                message: None,
                expect_target: None,
                resolutions: Vec::new(),
            },
        )
        .await
        .unwrap();
    folders_add_up(&w, &repo).await;

    for (name, default_branch_only) in [("all", false), ("one", true)] {
        w.repos
            .fork(
                &session(),
                "alice",
                "game",
                &UserId::new("alice"),
                Some(name),
                default_branch_only,
            )
            .await
            .unwrap();
        let fork = open(&w, name).await;
        folders_add_up(&w, &fork).await;
        assert_eq!(used(&w, &fork).await, used(&w, &repo).await, "{name}");
    }
}

#[tokio::test]
async fn an_uncommitted_upload_and_a_single_piece_cannot_be_read_by_id() {
    let w = world();
    let repo = alice_with(&w).await;
    let bytes = noise(3 * MIB);
    let piece = chunk(&repo, pieces(&bytes)[0].clone()).await.unwrap();
    let whole = send(&repo, Route::Chunks, &bytes).await.unwrap();
    for id in [piece, whole] {
        let err = repo.service.read_blob(&id, None).await.err().unwrap();
        assert!(matches!(err, PynError::ObjectNotFound(_)), "{err}");
    }
    commit(&w, &repo, None, "big.bin", whole).await.unwrap();
    repo.service.read_blob(&whole, None).await.unwrap();
    let err = repo.service.read_blob(&piece, None).await.err().unwrap();
    assert!(matches!(err, PynError::ObjectNotFound(_)), "{err}");
}
