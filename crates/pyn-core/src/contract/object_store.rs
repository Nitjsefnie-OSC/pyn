//! Behaviour every `ObjectBackend` and the `ObjectStore` over each of its spaces must satisfy.

use std::sync::Arc;

use pyn_object::{Kind, hash_object};
use tokio::io::AsyncReadExt;

use crate::{
    AccountId, Area, ChunkedStore, Keying, ObjectBackend, ObjectId, ObjectStore, PynError,
    REPO_ALGORITHM, RepoId, RepoScope, Space, StoredKey, StoredKind,
};

pub type Objects = Arc<dyn ObjectStore>;
pub type Backend = Arc<dyn ObjectBackend>;

fn scope(owner: &str, repo: &str) -> RepoScope {
    RepoScope::new(AccountId::new(owner), RepoId::new(repo))
}

/// The space the per-store cases run in.
pub fn case_store(backend: &Backend) -> Objects {
    backend.store(&Space::repo(&scope("ucase", "rcase"), Area::Content))
}

const HELLO_BLOB: &str = "8aec4e4876f854f688d0ebfc8f37598f38e5fd6903cccc850ca36591175aeb60";
const HELLO_RAW: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

fn bytes_of(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

fn stream(bytes: &[u8]) -> crate::ObjectReader {
    Box::pin(std::io::Cursor::new(bytes.to_vec()))
}

fn blob_id(bytes: &[u8]) -> ObjectId {
    hash_object(REPO_ALGORITHM, Kind::Blob, bytes).unwrap()
}

fn unknown() -> ObjectId {
    ObjectId::from_hex(REPO_ALGORITHM, &"ab".repeat(32)).unwrap()
}

async fn put_blob(store: &Objects, bytes: &[u8]) -> crate::Stored {
    let len = bytes.len() as u64;
    store
        .put_stream_tracked(stream(bytes), Keying::Blob { len }, None)
        .await
        .unwrap()
}

async fn read_range(
    store: &Objects,
    id: &ObjectId,
    range: Option<std::ops::Range<u64>>,
) -> (u64, std::ops::Range<u64>, Vec<u8>) {
    let found = store.read(id, range).await.unwrap().expect("stored");
    let mut got = Vec::new();
    let mut reader = found.reader;
    reader.read_to_end(&mut got).await.unwrap();
    (found.total, found.range, got)
}

pub async fn store_round_trips_a_blob_and_a_chunk_under_their_keys(store: Objects) {
    let id = store.put(b"hello".to_vec()).await.unwrap();
    assert_eq!(id.to_hex(), HELLO_BLOB);
    assert_eq!(store.get(&id).await.unwrap().unwrap(), b"hello");
    let raw = store.put_chunk(b"hello".to_vec()).await.unwrap();
    assert_eq!(raw.to_hex(), HELLO_RAW);
    assert_ne!(raw, id);
    assert_eq!(store.get_limited(&id, 5).await.unwrap().unwrap(), b"hello");
    assert!(matches!(
        store.get_limited(&id, 4).await,
        Err(PynError::ObjectTooLarge { limit: 4 })
    ));
}

pub async fn store_holds_the_empty_object(store: Objects) {
    let stored = put_blob(&store, b"").await;
    assert_eq!(store.size(&stored.id).await.unwrap(), Some(0));
    assert_eq!(store.get(&stored.id).await.unwrap().unwrap(), b"");
    let (total, range, got) = read_range(&store, &stored.id, Some(0..10)).await;
    assert_eq!((total, range, got.len()), (0, 0..0, 0));
}

pub async fn store_put_is_idempotent_and_reports_what_it_created(store: Objects) {
    let first = put_blob(&store, b"same bytes").await;
    let second = put_blob(&store, b"same bytes").await;
    assert_eq!(first.id, second.id);
    assert!(second.created.is_empty());
    assert!(first.created.is_empty() || first.created == vec![first.id]);
    assert_eq!(store.get(&first.id).await.unwrap().unwrap(), b"same bytes");
}

pub async fn store_reads_ranges_and_clamps_them(store: Objects) {
    let data = bytes_of(10_000, 7);
    let id = put_blob(&store, &data).await.id;

    let (total, range, got) = read_range(&store, &id, None).await;
    assert_eq!((total, range), (10_000, 0..10_000));
    assert_eq!(got, data);

    let (total, range, got) = read_range(&store, &id, Some(100..110)).await;
    assert_eq!((total, range), (10_000, 100..110));
    assert_eq!(got, &data[100..110]);

    let (_, range, got) = read_range(&store, &id, Some(9_990..99_999)).await;
    assert_eq!(range, 9_990..10_000);
    assert_eq!(got, &data[9_990..]);

    let (total, range, got) = read_range(&store, &id, Some(10_000..10_010)).await;
    assert_eq!((total, range, got.len()), (10_000, 10_000..10_000, 0));

    let (total, range, got) = read_range(&store, &id, Some(50_000..60_000)).await;
    assert_eq!((total, range, got.len()), (10_000, 10_000..10_000, 0));

    let (total, range, got) = read_range(&store, &id, Some(500..500)).await;
    assert_eq!((total, range, got.len()), (10_000, 500..500, 0));

    let (_, range, got) = read_range(&store, &id, Some(0..1)).await;
    assert_eq!((range, got), (0..1, vec![data[0]]));
}

pub async fn store_reports_absent_objects_as_absent(store: Objects) {
    let missing = unknown();
    assert!(!store.exists(&missing).await.unwrap());
    assert_eq!(store.size(&missing).await.unwrap(), None);
    assert!(store.read(&missing, None).await.unwrap().is_none());
    assert!(store.read(&missing, Some(0..4)).await.unwrap().is_none());
    assert!(store.get(&missing).await.unwrap().is_none());
    assert!(store.get_manifest(&missing).await.unwrap().is_none());
    assert!(!store.delete(&missing).await.unwrap());
}

pub async fn store_exists_and_size_follow_the_object(store: Objects) {
    let data = bytes_of(1234, 3);
    let id = put_blob(&store, &data).await.id;
    assert!(store.exists(&id).await.unwrap());
    assert_eq!(store.size(&id).await.unwrap(), Some(1234));
    assert!(store.delete(&id).await.unwrap());
    assert!(!store.exists(&id).await.unwrap());
    assert_eq!(store.size(&id).await.unwrap(), None);
}

pub async fn store_delete_removes_the_object_once(store: Objects) {
    let id = store.put(b"to delete".to_vec()).await.unwrap();
    assert!(store.delete(&id).await.unwrap());
    assert!(!store.delete(&id).await.unwrap());
    assert!(store.read(&id, None).await.unwrap().is_none());
    assert_eq!(store.put(b"to delete".to_vec()).await.unwrap(), id);
    assert!(store.exists(&id).await.unwrap());
}

pub async fn store_refuses_an_oversized_stream_and_leaves_nothing(store: Objects) {
    let data = bytes_of(1000, 11);
    let err = store
        .put_stream(stream(&data), Keying::Blob { len: 1000 }, Some(999))
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::ObjectTooLarge { limit: 999 }),
        "{err}"
    );
    assert!(!store.exists(&blob_id(&data)).await.unwrap());

    let err = store
        .put_stream(stream(&data), Keying::Raw, Some(10))
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::ObjectTooLarge { limit: 10 }),
        "{err}"
    );
    let ok = store
        .put_stream(stream(&data), Keying::Raw, Some(1000))
        .await
        .unwrap();
    assert!(store.exists(&ok).await.unwrap());
}

pub async fn store_refuses_a_stream_that_is_not_the_declared_length(store: Objects) {
    for len in [4u64, 6] {
        let err = store
            .put_stream(stream(b"hello"), Keying::Blob { len }, None)
            .await
            .unwrap_err();
        assert!(matches!(err, PynError::LengthMismatch { .. }), "{err}");
    }
    assert!(!store.exists(&blob_id(b"hello")).await.unwrap());
}

pub async fn store_keeps_and_deletes_manifests_with_the_object_key(store: Objects) {
    let key = unknown();
    assert!(store.get_manifest(&key).await.unwrap().is_none());
    store.put_manifest(&key, b"first".to_vec()).await.unwrap();
    assert_eq!(store.get_manifest(&key).await.unwrap().unwrap(), b"first");
    assert!(store.exists(&key).await.unwrap());
    assert_eq!(store.size(&key).await.unwrap(), None);
    assert!(!store.delete(&key).await.unwrap());
    assert!(store.get_manifest(&key).await.unwrap().is_some());
    assert!(store.delete_manifest(&key).await.unwrap());
    assert!(!store.delete_manifest(&key).await.unwrap());
    assert!(store.get_manifest(&key).await.unwrap().is_none());
    assert!(!store.exists(&key).await.unwrap());
}

pub async fn a_second_manifest_for_the_same_key_keeps_the_first(store: Objects) {
    let key = unknown();
    store.put_manifest(&key, b"first".to_vec()).await.unwrap();
    store.put_manifest(&key, b"second".to_vec()).await.unwrap();
    assert_eq!(store.get_manifest(&key).await.unwrap().unwrap(), b"first");
}

pub async fn deleting_the_object_or_the_manifest_leaves_the_other_key(store: Objects) {
    let data = b"both keys".to_vec();
    let id = blob_id(&data);
    store
        .put_stream(
            stream(&data),
            Keying::Blob {
                len: data.len() as u64,
            },
            None,
        )
        .await
        .unwrap();
    store.put_manifest(&id, b"m".to_vec()).await.unwrap();
    assert!(store.delete_manifest(&id).await.unwrap());
    assert!(store.exists(&id).await.unwrap());
    store.put_manifest(&id, b"m".to_vec()).await.unwrap();
    assert!(store.delete(&id).await.unwrap());
    assert_eq!(store.get_manifest(&id).await.unwrap().unwrap(), b"m");
}

pub async fn store_handles_objects_across_the_sizes_it_is_given(store: Objects) {
    for (len, seed) in [
        (1usize, 1u64),
        (65_535, 2),
        (65_536, 3),
        (65_537, 4),
        (1 << 20, 5),
        ((1 << 20) + 1, 6),
    ] {
        let data = bytes_of(len, seed);
        let id = put_blob(&store, &data).await.id;
        assert_eq!(store.size(&id).await.unwrap(), Some(len as u64));
        assert_eq!(store.get(&id).await.unwrap().unwrap(), data, "{len}");
    }
    for (len, seed) in [(4 << 20, 8u64), (9 << 20, 9)] {
        let data = bytes_of(len, seed);
        let id = store.put_chunk(data.clone()).await.unwrap();
        let (total, _, got) = read_range(&store, &id, None).await;
        assert_eq!(total, len as u64);
        assert!(got == data, "{len}");
        let mid = len as u64 / 2;
        let (_, _, part) = read_range(&store, &id, Some(mid..mid + 1000)).await;
        assert_eq!(part, &data[mid as usize..mid as usize + 1000]);
    }
}

pub async fn store_serves_concurrent_puts_of_the_same_content(store: Objects) {
    let data = Arc::new(bytes_of(100_000, 13));
    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let (store, data) = (store.clone(), data.clone());
            tokio::spawn(async move { store.put(data.to_vec()).await.unwrap() })
        })
        .collect();
    let mut ids = Vec::new();
    for t in tasks {
        ids.push(t.await.unwrap());
    }
    assert!(ids.windows(2).all(|w| w[0] == w[1]));
    assert_eq!(store.get(&ids[0]).await.unwrap().unwrap(), *data);
}

pub async fn store_serves_chunked_objects_through_chunked_store(store: Objects) {
    let chunked = ChunkedStore::new(store.clone());
    let data = bytes_of(6 << 20, 21);
    let id = chunked.put(data.clone()).await.unwrap();
    assert!(chunked.exists(&id).await.unwrap());
    assert_eq!(chunked.size(&id).await.unwrap(), Some(data.len() as u64));
    assert_eq!(chunked.get(&id).await.unwrap().unwrap(), data);
    let found = chunked
        .read(&id, Some(3_000_000..3_000_100))
        .await
        .unwrap()
        .unwrap();
    let mut got = Vec::new();
    let mut reader = found.reader;
    reader.read_to_end(&mut got).await.unwrap();
    assert_eq!(got, &data[3_000_000..3_000_100]);
    let chunks = chunked.chunks_of(&id).await.unwrap();
    assert!(chunks.len() > 1);
    assert!(store.exists(&chunks[0]).await.unwrap());
    assert!(chunked.delete(&id).await.unwrap());
    assert!(!chunked.exists(&id).await.unwrap());
    assert!(chunked.get(&id).await.unwrap().is_none());
}

pub async fn store_lists_every_key_once_across_pages(store: Objects) {
    let mut expected = std::collections::HashSet::new();
    for n in 0..23 {
        let id = put_blob(&store, &bytes_of(100 + n, n as u64 + 40)).await.id;
        expected.insert(StoredKey {
            id,
            kind: StoredKind::Object,
        });
    }
    let chunk = store.put_chunk(b"a chunk".to_vec()).await.unwrap();
    expected.insert(StoredKey {
        id: chunk,
        kind: StoredKind::Object,
    });
    let whole = blob_id(b"a manifest owner");
    store.put_manifest(&whole, b"m".to_vec()).await.unwrap();
    expected.insert(StoredKey {
        id: whole,
        kind: StoredKind::Manifest,
    });

    for limit in [1, 7, 1000] {
        let mut seen = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let page = store.list_keys(after.as_deref(), limit).await.unwrap();
            assert!(page.keys.len() <= limit && page.keys.len() <= 1000);
            seen.extend(page.keys);
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        let unique: std::collections::HashSet<_> = seen.iter().copied().collect();
        assert_eq!(unique.len(), seen.len(), "a key was listed twice");
        assert!(
            expected.is_subset(&unique),
            "limit {limit}: a key is missing"
        );
    }

    assert!(store.delete_manifest(&whole).await.unwrap());
    let page = store.list_keys(None, 1000).await.unwrap();
    assert!(!page.keys.iter().any(|k| k.id == whole));
}

async fn keys_of(store: &Objects) -> Vec<StoredKey> {
    let mut out = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = store.list_keys(after.as_deref(), 100).await.unwrap();
        out.extend(page.keys);
        match page.next {
            Some(next) => after = Some(next),
            None => return out,
        }
    }
}

pub async fn backend_keeps_spaces_apart(backend: Backend) {
    let (a, b) = (scope("u1", "r1"), scope("u1", "r2"));
    let in_a = backend.store(&Space::repo(&a, Area::Content));
    let in_b = backend.store(&Space::repo(&b, Area::Content));
    let in_a_lfs = backend.store(&Space::repo(&a, Area::Lfs));
    let avatars = backend.store(&Space::Avatars(AccountId::new("u1")));
    let id = in_a.put(b"same bytes".to_vec()).await.unwrap();
    assert!(in_a.exists(&id).await.unwrap());
    assert!(!in_b.exists(&id).await.unwrap(), "another repository");
    assert!(
        !in_a_lfs.exists(&id).await.unwrap(),
        "the repository's LFS area"
    );
    assert!(!avatars.exists(&id).await.unwrap(), "the owner's avatars");
    assert_eq!(in_b.put(b"same bytes".to_vec()).await.unwrap(), id);
    assert!(in_b.delete(&id).await.unwrap());
    assert!(
        in_a.exists(&id).await.unwrap(),
        "the other copy is untouched"
    );
    in_a_lfs.put(b"lfs bytes".to_vec()).await.unwrap();
    let avatar = avatars.put_chunk(b"avatar".to_vec()).await.unwrap();
    assert!(avatars.exists(&avatar).await.unwrap());
    assert_eq!(keys_of(&in_a).await.len(), 1);
    assert_eq!(keys_of(&in_a_lfs).await.len(), 1);
}

pub async fn backend_keeps_an_upload_folder_apart_and_removes_it_alone(backend: Backend) {
    let repo = scope("u1", "r1");
    let (one, two) = (
        crate::UploadId::random().unwrap(),
        crate::UploadId::random().unwrap(),
    );
    let (a, b) = (
        Space::repo(&repo, Area::Upload(one)),
        Space::repo(&repo, Area::Upload(two)),
    );
    let content = backend.store(&Space::repo(&repo, Area::Content));
    let lfs = backend.store(&Space::repo(&repo, Area::Lfs));
    let (in_a, in_b) = (backend.store(&a), backend.store(&b));
    let kept = content.put_chunk(b"content".to_vec()).await.unwrap();
    let held = lfs.put_chunk(b"lfs".to_vec()).await.unwrap();
    let part = in_a.put_chunk(b"part".to_vec()).await.unwrap();
    assert_eq!(in_b.put_chunk(b"part".to_vec()).await.unwrap(), part);
    in_b.put_chunk(b"more".to_vec()).await.unwrap();
    assert_eq!(keys_of(&in_a).await.len(), 1);
    assert_eq!(keys_of(&in_b).await.len(), 2);
    assert_eq!(keys_of(&content).await.len(), 1, "parts are not content");
    assert_eq!(keys_of(&lfs).await.len(), 1, "parts are not LFS objects");
    let listed = backend.list_all(None, 1000).await.unwrap().keys;
    assert_eq!(listed.len(), 5);
    assert!(listed.contains(&(a.clone(), StoredKey::object(part))));

    backend.delete_root(&a).await.unwrap();
    assert!(!in_a.exists(&part).await.unwrap());
    assert!(in_b.exists(&part).await.unwrap(), "the other upload's copy");
    assert!(content.exists(&kept).await.unwrap());
    assert!(lfs.exists(&held).await.unwrap());
    backend.delete_root(&a).await.unwrap();

    backend.delete_repo(&repo).await.unwrap();
    assert!(
        !in_b.exists(&part).await.unwrap(),
        "the repository takes its uploads"
    );
    assert!(backend.list_all(None, 1000).await.unwrap().keys.is_empty());
}

pub async fn backend_lists_every_space_key_once_across_pages(backend: Backend) {
    let mut expected = std::collections::HashSet::new();
    let spaces = [
        Space::repo(&scope("u1", "r1"), Area::Content),
        Space::repo(&scope("u1", "r1"), Area::Lfs),
        Space::repo(&scope("u2", "r1"), Area::Content),
        Space::Avatars(AccountId::new("u1")),
    ];
    for (n, space) in spaces.iter().enumerate() {
        let store = backend.store(space);
        for k in 0..5 {
            let id = store
                .put_chunk(bytes_of(50 + k, (n * 10 + k) as u64 + 1))
                .await
                .unwrap();
            expected.insert((space.clone(), StoredKey::object(id)));
        }
        if !matches!(space, Space::Avatars(_)) {
            let whole = blob_id(format!("whole {n}").as_bytes());
            store.put_manifest(&whole, b"m".to_vec()).await.unwrap();
            expected.insert((space.clone(), StoredKey::manifest(whole)));
        }
    }
    for limit in [1, 4, 1000] {
        let mut seen = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let page = backend.list_all(after.as_deref(), limit).await.unwrap();
            assert!(page.keys.len() <= limit);
            seen.extend(page.keys);
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        let unique: std::collections::HashSet<_> = seen.iter().cloned().collect();
        assert_eq!(unique.len(), seen.len(), "limit {limit}: a key came twice");
        assert_eq!(unique, expected, "limit {limit}");
    }
}

pub async fn backend_copies_keys_between_spaces(backend: Backend) {
    let (from, to) = (
        Space::repo(&scope("u1", "src"), Area::Content),
        Space::repo(&scope("u2", "dst"), Area::Content),
    );
    let src = backend.store(&from);
    let dst = backend.store(&to);
    let data = bytes_of(70_000, 5);
    let blob = src.put(data.clone()).await.unwrap();
    let chunk = src.put_chunk(b"a chunk".to_vec()).await.unwrap();
    let whole = blob_id(b"owner of the manifest");
    src.put_manifest(&whole, b"manifest bytes".to_vec())
        .await
        .unwrap();
    let keys = [
        StoredKey::object(blob),
        StoredKey::object(chunk),
        StoredKey::manifest(whole),
    ];
    backend.copy_keys(&from, &to, &keys).await.unwrap();
    assert_eq!(dst.get(&blob).await.unwrap().unwrap(), data);
    assert!(dst.exists(&chunk).await.unwrap());
    assert_eq!(
        dst.get_manifest(&whole).await.unwrap().unwrap(),
        b"manifest bytes"
    );
    let (_, range, part) = read_range(&dst, &blob, Some(100..200)).await;
    assert_eq!((range, part), (100..200, data[100..200].to_vec()));
    assert!(
        src.exists(&blob).await.unwrap(),
        "the source keeps its copy"
    );
    backend.copy_keys(&from, &to, &keys).await.unwrap();
    assert_eq!(keys_of(&dst).await.len(), 3);
    let absent = StoredKey::object(unknown());
    assert!(backend.copy_keys(&from, &to, &[absent]).await.is_err());
}

pub async fn backend_deletes_a_repository_by_prefix(backend: Backend) {
    let (gone, kept) = (scope("u1", "gone"), scope("u1", "kept"));
    let avatars = backend.store(&Space::Avatars(AccountId::new("u1")));
    let avatar = avatars.put_chunk(b"avatar".to_vec()).await.unwrap();
    let mut ids = Vec::new();
    for s in [&gone, &kept] {
        for area in [Area::Content, Area::Lfs] {
            let store = backend.store(&Space::repo(s, area));
            ids.push(
                store
                    .put(format!("{s:?} {area:?}").into_bytes())
                    .await
                    .unwrap(),
            );
            store
                .put_manifest(&blob_id(b"m"), b"m".to_vec())
                .await
                .unwrap();
        }
    }
    backend.delete_repo(&gone).await.unwrap();
    for area in [Area::Content, Area::Lfs] {
        let store = backend.store(&Space::repo(&gone, area));
        assert!(keys_of(&store).await.is_empty(), "{area:?}");
        let store = backend.store(&Space::repo(&kept, area));
        assert_eq!(keys_of(&store).await.len(), 2, "{area:?}");
    }
    assert!(avatars.exists(&avatar).await.unwrap());
    backend.delete_repo(&gone).await.unwrap();
    backend.delete_repo(&scope("u9", "never")).await.unwrap();
    let rest = backend.list_all(None, 1000).await.unwrap();
    assert_eq!(rest.keys.len(), 5);
}

pub async fn backend_moves_a_repository_to_another_owner(backend: Backend) {
    let (old, new) = (scope("u1", "r1"), scope("u2", "r1"));
    let data = bytes_of(5_000, 9);
    let mut expected = Vec::new();
    for area in [Area::Content, Area::Lfs] {
        let store = backend.store(&Space::repo(&old, area));
        let id = store.put(data.clone()).await.unwrap();
        let whole = blob_id(b"manifest owner");
        store.put_manifest(&whole, b"m".to_vec()).await.unwrap();
        expected.push((area, id, whole));
    }
    backend.move_repo(&old, &new).await.unwrap();
    for (area, id, whole) in expected {
        let moved = backend.store(&Space::repo(&new, area));
        assert_eq!(moved.get(&id).await.unwrap().unwrap(), data, "{area:?}");
        assert_eq!(moved.get_manifest(&whole).await.unwrap().unwrap(), b"m");
        let left = backend.store(&Space::repo(&old, area));
        assert!(keys_of(&left).await.is_empty(), "{area:?}");
    }
    backend.move_repo(&new, &new).await.unwrap();
    let still = backend.store(&Space::repo(&new, Area::Content));
    assert_eq!(keys_of(&still).await.len(), 2);
}

pub async fn backend_writes_its_layout_marker_once_and_refuses_a_flat_store(backend: Backend) {
    use crate::{Layout, ensure_layout, layout_of, require_layout};
    assert!(backend.read_marker().await.unwrap().is_none());
    assert!(!backend.holds_objects().await.unwrap());
    assert_eq!(layout_of(backend.as_ref()).await.unwrap(), Layout::Empty);
    require_layout(backend.as_ref()).await.unwrap();
    assert!(
        backend.read_marker().await.unwrap().is_none(),
        "a read-only check writes nothing"
    );
    assert!(backend.read_hash_record().await.unwrap().is_none());
    ensure_layout(backend.as_ref()).await.unwrap();
    let body = backend.read_marker().await.unwrap().unwrap();
    assert_eq!(body, crate::LAYOUT_BODY);
    assert_eq!(
        backend.read_hash_record().await.unwrap().unwrap(),
        crate::HASH_BODY
    );
    assert!(
        !backend.holds_objects().await.unwrap(),
        "the marker and the hash record are no objects"
    );
    ensure_layout(backend.as_ref()).await.unwrap();
    assert_eq!(backend.read_marker().await.unwrap().unwrap(), body);
    assert_eq!(layout_of(backend.as_ref()).await.unwrap(), Layout::Marked);
    let store = case_store(&backend);
    let id = store.put(b"x".to_vec()).await.unwrap();
    assert!(backend.holds_objects().await.unwrap());
    ensure_layout(backend.as_ref()).await.unwrap();
    store.delete(&id).await.unwrap();
    assert!(!backend.holds_objects().await.unwrap());
}

/// A store marked by an earlier release has no hash record until it is next opened for writing.
pub async fn backend_records_the_hash_of_a_marked_store(backend: Backend) {
    use crate::{ensure_layout, require_layout};
    backend.write_marker(crate::LAYOUT_BODY).await.unwrap();
    let id = case_store(&backend).put(b"old".to_vec()).await.unwrap();
    require_layout(backend.as_ref()).await.unwrap();
    assert!(backend.read_hash_record().await.unwrap().is_none());
    ensure_layout(backend.as_ref()).await.unwrap();
    assert_eq!(
        backend.read_hash_record().await.unwrap().unwrap(),
        crate::HASH_BODY
    );
    assert_eq!(
        backend.read_marker().await.unwrap().unwrap(),
        crate::LAYOUT_BODY
    );
    assert!(case_store(&backend).exists(&id).await.unwrap());
    assert_eq!(backend.list_all(None, 10).await.unwrap().keys.len(), 1);
}

pub async fn backend_refuses_an_unknown_hash_record(backend: Backend) {
    use crate::{ensure_layout, require_layout};
    let other = b"pyn-object-hash other\n";
    backend.write_hash_record(other).await.unwrap();
    for err in [
        ensure_layout(backend.as_ref()).await.unwrap_err(),
        require_layout(backend.as_ref()).await.unwrap_err(),
    ] {
        assert!(err.to_string().contains("does not know"), "{err}");
    }
    assert!(backend.read_marker().await.unwrap().is_none());
    assert_eq!(backend.read_hash_record().await.unwrap().unwrap(), other);
}

pub async fn backend_refuses_objects_without_a_marker(backend: Backend) {
    use crate::{Layout, ensure_layout, layout_of, require_layout};
    case_store(&backend).put(b"flat".to_vec()).await.unwrap();
    assert_eq!(layout_of(backend.as_ref()).await.unwrap(), Layout::Flat);
    for err in [
        ensure_layout(backend.as_ref()).await.unwrap_err(),
        require_layout(backend.as_ref()).await.unwrap_err(),
    ] {
        assert!(
            err.to_string().contains(crate::FLAT_LAYOUT_REFUSAL),
            "{err}"
        );
    }
    assert!(
        backend.read_marker().await.unwrap().is_none(),
        "a refused store gets no marker"
    );
}

/// Copies started together all come up with the one marker. Only a backend shared between processes proves a real race.
pub async fn backend_converges_when_copies_start_together(backend: Backend) {
    use crate::ensure_layout;
    let gate = Arc::new(tokio::sync::Barrier::new(4));
    let starts: Vec<_> = (0..4)
        .map(|_| {
            let (backend, gate) = (backend.clone(), gate.clone());
            tokio::spawn(async move {
                gate.wait().await;
                ensure_layout(backend.as_ref()).await
            })
        })
        .collect();
    for start in starts {
        start.await.unwrap().unwrap();
    }
    assert_eq!(
        backend.read_marker().await.unwrap().unwrap(),
        crate::LAYOUT_BODY
    );
    assert_eq!(
        backend.read_hash_record().await.unwrap().unwrap(),
        crate::HASH_BODY
    );
}

pub async fn backend_prefixes_do_not_collide_and_odd_ids_stay_in_their_space(backend: Backend) {
    let ids = [
        "r1", "r10", "a", "ab", "avatars", "%", "%41", "A", ".", "..", "a b", "ünï", "x/y",
    ];
    let mut scopes = Vec::new();
    for (n, id) in ids.iter().enumerate() {
        scopes.push((n, scope("o", id)));
        scopes.push((n + 100, scope(id, "r")));
    }
    let mut stored = Vec::new();
    for (n, sc) in &scopes {
        let store = backend.store(&Space::repo(sc, Area::Content));
        let id = store.put(format!("object {n}").into_bytes()).await.unwrap();
        stored.push((sc.clone(), id));
    }
    let avatars = backend.store(&Space::Avatars(AccountId::new("o")));
    let avatar = avatars.put_chunk(b"avatar".to_vec()).await.unwrap();
    let listed = backend.list_all(None, 1000).await.unwrap().keys;
    assert_eq!(listed.len(), stored.len() + 1);
    for (i, (sc, id)) in stored.iter().enumerate() {
        backend.delete_repo(sc).await.unwrap();
        for (j, (other, other_id)) in stored.iter().enumerate() {
            let there = backend
                .store(&Space::repo(other, Area::Content))
                .exists(other_id)
                .await
                .unwrap();
            assert_eq!(there, j > i, "{sc:?} deleted, checking {other:?}");
        }
        assert!(avatars.exists(&avatar).await.unwrap(), "{sc:?} {id}");
    }
}

pub async fn backend_deletes_an_owners_avatars_by_prefix(backend: Backend) {
    let gone = Space::Avatars(AccountId::new("o1"));
    let others = [
        Space::Avatars(AccountId::new("o2")),
        Space::repo(&scope("o1", "r1"), Area::Content),
    ];
    let id = backend
        .store(&gone)
        .put_chunk(b"avatar".to_vec())
        .await
        .unwrap();
    for space in &others {
        backend
            .store(space)
            .put_chunk(b"avatar".to_vec())
            .await
            .unwrap();
    }
    backend.delete_root(&gone).await.unwrap();
    assert!(!backend.store(&gone).exists(&id).await.unwrap());
    for space in &others {
        assert!(backend.store(space).exists(&id).await.unwrap(), "{space:?}");
    }
    backend.delete_root(&gone).await.unwrap();
}

/// One `#[tokio::test]` per object-store case. `$factory` is an async expression yielding a fresh
/// `Arc<dyn ObjectBackend>` and a value kept alive for the test; the per-store cases run on one space of it.
#[macro_export]
macro_rules! object_store_contract_tests {
    ($factory:expr $(, #[$attr:meta])*) => {
        $crate::object_store_contract_tests!(@one $factory; [$(#[$attr])*]; store_round_trips_a_blob_and_a_chunk_under_their_keys);
        $crate::object_store_contract_tests!(@one $factory; [$(#[$attr])*]; store_holds_the_empty_object);
        $crate::object_store_contract_tests!(@one $factory; [$(#[$attr])*]; store_put_is_idempotent_and_reports_what_it_created);
        $crate::object_store_contract_tests!(@one $factory; [$(#[$attr])*]; store_reads_ranges_and_clamps_them);
        $crate::object_store_contract_tests!(@one $factory; [$(#[$attr])*]; store_reports_absent_objects_as_absent);
        $crate::object_store_contract_tests!(@one $factory; [$(#[$attr])*]; store_exists_and_size_follow_the_object);
        $crate::object_store_contract_tests!(@one $factory; [$(#[$attr])*]; store_delete_removes_the_object_once);
        $crate::object_store_contract_tests!(@one $factory; [$(#[$attr])*]; store_refuses_an_oversized_stream_and_leaves_nothing);
        $crate::object_store_contract_tests!(@one $factory; [$(#[$attr])*]; store_refuses_a_stream_that_is_not_the_declared_length);
        $crate::object_store_contract_tests!(@one $factory; [$(#[$attr])*]; store_keeps_and_deletes_manifests_with_the_object_key);
        $crate::object_store_contract_tests!(@one $factory; [$(#[$attr])*]; a_second_manifest_for_the_same_key_keeps_the_first);
        $crate::object_store_contract_tests!(@one $factory; [$(#[$attr])*]; deleting_the_object_or_the_manifest_leaves_the_other_key);
        $crate::object_store_contract_tests!(@one $factory; [$(#[$attr])*]; store_handles_objects_across_the_sizes_it_is_given);
        $crate::object_store_contract_tests!(@one $factory; [$(#[$attr])*]; store_serves_concurrent_puts_of_the_same_content);
        $crate::object_store_contract_tests!(@one $factory; [$(#[$attr])*]; store_serves_chunked_objects_through_chunked_store);
        $crate::object_store_contract_tests!(@one $factory; [$(#[$attr])*]; store_lists_every_key_once_across_pages);
        $crate::object_store_contract_tests!(@backend $factory; [$(#[$attr])*]; backend_keeps_spaces_apart);
        $crate::object_store_contract_tests!(@backend $factory; [$(#[$attr])*]; backend_keeps_an_upload_folder_apart_and_removes_it_alone);
        $crate::object_store_contract_tests!(@backend $factory; [$(#[$attr])*]; backend_lists_every_space_key_once_across_pages);
        $crate::object_store_contract_tests!(@backend $factory; [$(#[$attr])*]; backend_copies_keys_between_spaces);
        $crate::object_store_contract_tests!(@backend $factory; [$(#[$attr])*]; backend_deletes_a_repository_by_prefix);
        $crate::object_store_contract_tests!(@backend $factory; [$(#[$attr])*]; backend_deletes_an_owners_avatars_by_prefix);
        $crate::object_store_contract_tests!(@backend $factory; [$(#[$attr])*]; backend_moves_a_repository_to_another_owner);
        $crate::object_store_contract_tests!(@backend $factory; [$(#[$attr])*]; backend_writes_its_layout_marker_once_and_refuses_a_flat_store);
        $crate::object_store_contract_tests!(@backend $factory; [$(#[$attr])*]; backend_refuses_objects_without_a_marker);
        $crate::object_store_contract_tests!(@backend $factory; [$(#[$attr])*]; backend_records_the_hash_of_a_marked_store);
        $crate::object_store_contract_tests!(@backend $factory; [$(#[$attr])*]; backend_refuses_an_unknown_hash_record);
        $crate::object_store_contract_tests!(@backend $factory; [$(#[$attr])*]; backend_converges_when_copies_start_together);
        $crate::object_store_contract_tests!(@backend $factory; [$(#[$attr])*]; backend_prefixes_do_not_collide_and_odd_ids_stay_in_their_space);
    };
    (@one $factory:expr; [$(#[$attr:meta])*]; $name:ident) => {
        #[tokio::test(flavor = "multi_thread")]
        $(#[$attr])*
        async fn $name() {
            let (backend, _keep): ($crate::contract::Backend, _) = ($factory).await;
            $crate::contract::$name($crate::contract::case_store(&backend)).await;
        }
    };
    (@backend $factory:expr; [$(#[$attr:meta])*]; $name:ident) => {
        #[tokio::test(flavor = "multi_thread")]
        $(#[$attr])*
        async fn $name() {
            let (backend, _keep): ($crate::contract::Backend, _) = ($factory).await;
            $crate::contract::$name(backend).await;
        }
    };
}
