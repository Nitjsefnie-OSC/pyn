//! S3-specific behaviour against the in-process server: layout, spooling, multipart, credentials.

use crate::common;

use std::time::Duration;

use common::{Server, in_process_store, space};
use pyn_core::{Keying, ObjectBackend, ObjectId, ObjectStore, PynError, REPO_ALGORITHM};
use pyn_s3::S3ObjectStore;

fn noise(len: usize) -> Vec<u8> {
    let mut x = 0x2545F4914F6CDD1Du64;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

fn spool_files(server: &Server) -> usize {
    let dir = server.settings().spool_dir;
    std::fs::read_dir(dir).map(|d| d.count()).unwrap_or(0)
}

fn stream(bytes: Vec<u8>) -> pyn_core::ObjectReader {
    Box::pin(std::io::Cursor::new(bytes))
}

#[tokio::test]
async fn keys_land_under_prefix_owner_repository_and_kind() {
    use pyn_core::{AccountId, Area, RepoId, RepoScope, Space};
    let server = Server::start();
    let mut settings = server.settings();
    settings.prefix = "repo-a".into();
    let backend = S3ObjectStore::open(settings).await.unwrap();
    let store = backend.space(&space());
    let id = store.put(b"hello".to_vec()).await.unwrap();
    let hex = id.to_hex();
    let bucket = server.root.join(common::BUCKET).join("repo-a");
    let at = bucket.join("u1/r1/chunks").join(&hex);
    assert_eq!(std::fs::read(&at).unwrap(), b"hello");
    store.put_manifest(&id, b"m".to_vec()).await.unwrap();
    let manifest = bucket.join("u1/r1/manifests").join(&hex);
    assert_eq!(std::fs::read(&manifest).unwrap(), b"m");
    assert!(store.delete(&id).await.unwrap());
    assert!(!at.exists() && manifest.exists());
    assert!(store.delete_manifest(&id).await.unwrap());
    assert!(!manifest.exists());

    let scope = RepoScope::new(AccountId::new("u1"), RepoId::new("r1"));
    let lfs = backend.store(&Space::repo(&scope, Area::Lfs));
    let big = lfs.put(b"lfs".to_vec()).await.unwrap();
    assert!(bucket.join("u1/r1/lfs").join(big.to_hex()).is_file());
    let avatars = backend.store(&Space::Avatars(AccountId::new("u1")));
    let avatar = avatars.put_chunk(b"avatar".to_vec()).await.unwrap();
    assert!(bucket.join("u1/avatars").join(avatar.to_hex()).is_file());
}

#[tokio::test]
async fn the_layout_marker_sits_at_the_prefix_and_is_written_once() {
    let server = Server::start();
    let mut settings = server.settings();
    settings.prefix = "repo-a/".into();
    let backend = S3ObjectStore::open(settings).await.unwrap();
    let marker = server.root.join(common::BUCKET).join("repo-a/.pyn-layout");
    pyn_core::ensure_layout(&backend).await.unwrap();
    assert_eq!(std::fs::read(&marker).unwrap(), pyn_core::LAYOUT_BODY);
    let first = std::fs::metadata(&marker).unwrap().modified().unwrap();
    pyn_core::ensure_layout(&backend).await.unwrap();
    assert_eq!(
        std::fs::metadata(&marker).unwrap().modified().unwrap(),
        first
    );
    assert!(!backend.holds_objects().await.unwrap());

    let flat = server.root.join(common::BUCKET).join("old");
    std::fs::create_dir_all(flat.join("ab")).unwrap();
    std::fs::write(flat.join("ab/cdef"), b"flat").unwrap();
    let mut settings = server.settings();
    settings.prefix = "old".into();
    let old = S3ObjectStore::open(settings).await.unwrap();
    let err = pyn_core::ensure_layout(&old).await.unwrap_err();
    assert!(
        err.to_string().contains(pyn_core::FLAT_LAYOUT_REFUSAL),
        "{err}"
    );
    assert!(!flat.join(".pyn-layout").exists());
}

#[tokio::test]
async fn only_sha256_ids_are_stored() {
    let (store, _server) = in_process_store().await;
    let sha1 = ObjectId::from_hex(pyn_object::Algorithm::Sha1, &"ab".repeat(20)).unwrap();
    let err = store.exists(&sha1).await.unwrap_err();
    assert!(matches!(err, PynError::ObjectMissing(_)), "{err}");
    assert_eq!(REPO_ALGORITHM, pyn_object::Algorithm::Sha256);
}

#[tokio::test]
async fn a_spooled_put_leaves_no_spool_file_on_any_outcome() {
    let (store, server) = in_process_store().await;
    let data = noise(300_000);
    let len = data.len() as u64;

    let ok = store
        .put_stream_tracked(stream(data.clone()), Keying::Blob { len }, None)
        .await
        .unwrap();
    assert_eq!(ok.created, vec![ok.id]);
    assert_eq!(store.get(&ok.id).await.unwrap().unwrap(), data);
    assert_eq!(spool_files(&server), 0);

    let again = store
        .put_stream_tracked(stream(data.clone()), Keying::Blob { len }, None)
        .await
        .unwrap();
    assert!(again.created.is_empty());
    assert_eq!(spool_files(&server), 0, "an existing object is not re-sent");

    let too_big = store
        .put_stream(stream(data.clone()), Keying::Blob { len }, Some(200_000))
        .await;
    assert!(matches!(too_big, Err(PynError::ObjectTooLarge { .. })));
    assert_eq!(spool_files(&server), 0);

    let short = store
        .put_stream(stream(data.clone()), Keying::Blob { len: len + 1 }, None)
        .await;
    assert!(matches!(short, Err(PynError::LengthMismatch { .. })));
    assert_eq!(spool_files(&server), 0);

    let long = store
        .put_stream(stream(data), Keying::Blob { len: len - 1 }, None)
        .await;
    assert!(matches!(long, Err(PynError::LengthMismatch { .. })));
    assert_eq!(spool_files(&server), 0);
}

#[tokio::test]
async fn open_sweeps_only_stale_spool_files() {
    let server = Server::start();
    let settings = server.settings();
    std::fs::create_dir_all(&settings.spool_dir).unwrap();
    let stale = settings.spool_dir.join(".s3spool-stale");
    let other = settings.spool_dir.join("unrelated");
    std::fs::write(&stale, b"x").unwrap();
    std::fs::write(&other, b"x").unwrap();
    let store = S3ObjectStore::open(settings).await.unwrap();
    assert!(stale.exists(), "a fresh file is not stale");
    assert_eq!(store.sweep_stale_spool(Duration::ZERO).await.unwrap(), 1);
    assert!(!stale.exists());
    assert!(other.exists());
}

#[tokio::test]
async fn the_sweeper_removes_a_file_that_goes_stale_after_open() {
    let server = Server::start();
    let settings = server.settings();
    std::fs::create_dir_all(&settings.spool_dir).unwrap();
    let stale = settings.spool_dir.join(".s3spool-crashed");
    std::fs::write(&stale, b"x").unwrap();
    let store = S3ObjectStore::open(settings).await.unwrap();
    assert!(stale.exists(), "a fresh file survives the sweep at open");

    let sweeper = store.spawn_sweeper(Duration::from_millis(10));
    std::fs::File::options()
        .write(true)
        .open(&stale)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - 2 * pyn_s3::STALE_SPOOL_AGE)
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while stale.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the sweeper removes it");
    sweeper.abort();
}

#[tokio::test]
async fn content_over_the_multipart_threshold_goes_up_in_parts_at_the_final_key() {
    let server = Server::start();
    let mut settings = server.settings();
    settings.multipart_threshold = 1 << 20;
    settings.part_size = 5 << 20;
    let store = S3ObjectStore::open(settings).await.unwrap().space(&space());
    let data = noise(12 << 20);
    let stored = store
        .put_stream_tracked(stream(data.clone()), Keying::Raw, None)
        .await
        .unwrap();
    assert_eq!(stored.created, vec![stored.id]);
    assert_eq!(store.size(&stored.id).await.unwrap(), Some(12 << 20));
    let found = store
        .read(&stored.id, Some(5_242_870..5_242_890))
        .await
        .unwrap()
        .unwrap();
    let mut got = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut { found.reader }, &mut got)
        .await
        .unwrap();
    assert_eq!(got, &data[5_242_870..5_242_890]);
    assert_eq!(spool_files(&server), 0);
}

#[tokio::test]
async fn wrong_credentials_are_refused_with_the_operation_status_and_code() {
    let server = Server::start();
    let mut settings = server.settings();
    settings.secret_access_key = "not-the-secret".into();
    let store = S3ObjectStore::open(settings).await.unwrap().space(&space());
    let err = store.put(b"x".to_vec()).await.unwrap_err();
    let text = err.to_string();
    assert!(matches!(err, PynError::Storage(_)), "{text}");
    assert!(text.contains("HeadObject"), "{text}");
    assert!(text.contains("403"), "{text}");
    assert!(!text.contains("not-the-secret"), "{text}");
}

#[tokio::test]
async fn the_probe_leaves_no_marker_and_names_the_failing_operation() {
    let server = Server::start();
    let mut settings = server.settings();
    settings.prefix = "repo-a".into();
    let store = S3ObjectStore::open(settings.clone()).await.unwrap();
    store.probe().await.unwrap();
    let markers = server.root.join(common::BUCKET).join("repo-a/.pyn-probe");
    let left = std::fs::read_dir(&markers).map(|d| d.count()).unwrap_or(0);
    assert_eq!(left, 0, "the marker is deleted");

    settings.secret_access_key = "not-the-secret".into();
    let text = S3ObjectStore::open(settings)
        .await
        .unwrap()
        .probe()
        .await
        .unwrap_err()
        .to_string();
    assert!(text.contains("PutObject") && text.contains("403"), "{text}");
    assert!(!text.contains("not-the-secret"), "{text}");
}

#[tokio::test]
async fn listing_stays_under_the_prefix_and_skips_strays() {
    let server = Server::start();
    let mut settings = server.settings();
    settings.prefix = "repo-a".into();
    let backend = S3ObjectStore::open(settings.clone()).await.unwrap();
    let store = backend.space(&space());
    settings.prefix = "repo-b".into();
    let other = S3ObjectStore::open(settings).await.unwrap().space(&space());
    let mine = store.put(b"mine".to_vec()).await.unwrap();
    other.put(b"theirs".to_vec()).await.unwrap();
    store.put_manifest(&mine, b"m".to_vec()).await.unwrap();
    let stray = server
        .root
        .join(common::BUCKET)
        .join("repo-a")
        .join("notes.txt");
    std::fs::write(stray, b"x").unwrap();
    backend.probe().await.unwrap();

    let page = store.list_keys(None, 1000).await.unwrap();
    let names: Vec<_> = page.keys.iter().map(|k| k.name()).collect();
    assert_eq!(page.next, None);
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(names.contains(&mine.to_hex()) && names.contains(&format!("{}.cm", mine.to_hex())));
    let small = store.list_keys(None, 1).await.unwrap();
    assert_eq!(small.keys.len(), 1);
    assert!(small.next.is_some());
    let everything = backend.list_all(None, 1000).await.unwrap();
    assert_eq!(
        everything.keys.len(),
        2,
        "the marker, strays and the other prefix are skipped"
    );
}
