//! Pushed trees that name the same folder in many places: a small push whose files and folders are many, or never end.

use std::sync::Arc;
use std::time::{Duration, Instant};

use pyn_object::{Algorithm, Kind, TreeEntry, encode_tree, hash_object};

use super::counting::CountingStore;
use super::push::{Built, built_from, commit_raw, objects};
use super::{Harness, MemoryObjectStore, RULES, Store, blob, harness, harness_on, path, user, who};
use crate::types::{MAX_IMPORT_CHANGES, MAX_IMPORT_FOLDERS, MAX_PUSH_FOLDERS};
use crate::{
    FetchQuery, FileMode, MAX_COMMIT_CHANGES, MAX_PUSH_CHANGES, ObjectId, PynError, RepoId,
};

#[derive(Default)]
struct Trees(Vec<(ObjectId, Vec<u8>)>);

impl Trees {
    fn add(&mut self, entries: impl IntoIterator<Item = (String, FileMode, ObjectId)>) -> ObjectId {
        let entries: Vec<TreeEntry> = entries
            .into_iter()
            .map(|(name, mode, id)| TreeEntry {
                mode,
                name: name.into_bytes(),
                id,
            })
            .collect();
        let body = encode_tree(Algorithm::Sha256, &entries).unwrap();
        let id = hash_object(Algorithm::Sha256, Kind::Tree, &body).unwrap();
        self.0.push((id, body));
        id
    }

    /// A folder with `names` all naming `inner`.
    fn folder(&mut self, names: impl IntoIterator<Item = String>, inner: ObjectId) -> ObjectId {
        self.add(names.into_iter().map(|name| (name, FileMode::Tree, inner)))
    }

    /// `levels` folders around `inner`, each holding the next one `wide` times.
    fn nested(&mut self, wide: usize, levels: usize, mut inner: ObjectId) -> ObjectId {
        for _ in 0..levels {
            inner = self.folder((0..wide).map(|i| format!("d{i}")), inner);
        }
        inner
    }

    /// A root with `tree` as `Content` and the file `f`.
    fn rooted(&mut self, tree: ObjectId, file: ObjectId) -> ObjectId {
        self.add([
            ("Content".into(), FileMode::Tree, tree),
            ("f".into(), FileMode::Regular, file),
        ])
    }

    fn commit(&mut self, tree: ObjectId, parent: Option<ObjectId>, n: i64) -> Built {
        let raw = commit_raw(tree, parent.into_iter().collect(), b"trees\n", n, n);
        built_from(raw, std::mem::take(&mut self.0))
    }
}

async fn push(h: &Harness, parts: &[&Built]) -> Result<crate::Pushed, PynError> {
    h.svc
        .push_commits_recorded(&who("alice"), "main", objects(parts))
        .await
}

/// Pushes a small first commit, so the next push is an ordinary one.
async fn started(h: &Harness, trees: &mut Trees) -> ObjectId {
    let file = blob(h, "start").await;
    let root = trees.add([("f".into(), FileMode::Regular, file)]);
    let first = trees.commit(root, None, 1);
    push(h, &[&first]).await.unwrap();
    first.id
}

pub async fn a_push_with_folders_without_end_is_refused(store: Store) {
    let h = harness(store);
    let (file, other) = (blob(&h, "a").await, blob(&h, "b").await);
    let mut trees = Trees::default();
    let started_at = Instant::now();
    for limit in [MAX_IMPORT_FOLDERS, MAX_PUSH_FOLDERS] {
        let parent = match limit {
            MAX_IMPORT_FOLDERS => None,
            _ => Some(started(&h, &mut trees).await),
        };
        // 160 to the sixth folders that lead to no file.
        let empty = trees.add([]);
        let nested = trees.nested(160, 6, empty);
        let root = trees.rooted(nested, file);
        let endless = trees.commit(root, parent, 2);
        let err = push(&h, &[&endless]).await.unwrap_err();
        assert!(matches!(err, PynError::PushTooLarge(_)), "{err}");
        assert!(err.to_string().contains(&limit.to_string()), "{err}");
        assert_eq!(h.svc.head_of("main").await.unwrap(), parent);
    }
    // The same two folders, full of folders that lead nowhere, swapped by each commit.
    let empty = trees.add([]);
    let wide: Vec<ObjectId> = ["a", "b"]
        .iter()
        .map(|v| trees.folder((0..50_000).map(|i| format!("{v}{i}")), empty))
        .collect();
    let mut parts: Vec<Built> = Vec::new();
    for (n, tree) in wide.iter().cycle().take(30).enumerate() {
        let root = trees.rooted(*tree, [file, other][n % 2]);
        let parent = parts.last().map(|p| p.id);
        let parent = parent.or(h.svc.head_of("main").await.unwrap());
        parts.push(trees.commit(root, parent, 3 + n as i64));
    }
    let parts: Vec<&Built> = parts.iter().collect();
    let err = push(&h, &parts).await.unwrap_err();
    assert!(matches!(err, PynError::PushTooLarge(_)), "{err}");
    let took = started_at.elapsed();
    assert!(took < Duration::from_secs(60), "{took:?}");
}

pub async fn a_folder_path_longer_than_a_path_may_be_is_refused(store: Store) {
    let h = harness(store);
    let file = blob(&h, "a").await;
    let mut trees = Trees::default();
    for import in [true, false] {
        let parent = match import {
            true => None,
            false => Some(started(&h, &mut trees).await),
        };
        let mut deep = trees.add([]);
        for _ in 0..crate::MAX_PATH_BYTES / 200 + 1 {
            deep = trees.folder(["n".repeat(199)], deep);
        }
        let root = trees.rooted(deep, file);
        let err = push(&h, &[&trees.commit(root, parent, 2)])
            .await
            .unwrap_err();
        assert!(matches!(err, PynError::InvalidPath(_)), "{err}");
    }
}

/// Every reader of the stored trees takes a folder named in many places once.
pub async fn a_repeated_folder_is_read_once(store: Store) {
    let counting = CountingStore::new(store);
    let h = harness(counting.clone());
    let file = blob(&h, "a").await;
    let mut trees = Trees::default();
    // 40 spellings of one name, each naming the same folder, three levels deep: 64000 folders in 6 trees.
    let spelled = || {
        (0..40u32).map(|n| {
            let letter = |(i, c): (usize, char)| match n >> i & 1 {
                1 => c.to_ascii_uppercase(),
                _ => c,
            };
            "folder".chars().enumerate().map(letter).collect::<String>()
        })
    };
    let mut inner = trees.add([]);
    for _ in 0..3 {
        inner = trees.folder(spelled(), inner);
    }
    let root = trees.rooted(inner, file);
    let first = trees.commit(root, None, 1);
    push(&h, &[&first]).await.unwrap();

    counting.take();
    let page = h.svc.fetch(&FetchQuery::default()).await.unwrap();
    assert_eq!(page.commits[0].trees.len(), first.trees.len());
    let blobs = h.svc.blobs_between(&first.id, None).await.unwrap();
    assert_eq!(blobs, [file]);
    let locked = path("Content/folder/folder/folder/x.umap");
    let lock = h.svc.checkout(&locked, &user("alice"), None).await;
    assert!(lock.is_ok(), "{lock:?}");
    let calls = counting.take();
    assert!(calls < 100, "{calls} calls");
}

/// The most files the limits let a push change, each alone in its folder, 18 folders deep.
pub async fn the_largest_honest_pushes_fit(store: Store) {
    let mut trees = Trees::default();
    let snapshot = |trees: &mut Trees, count: usize, file: ObjectId| {
        let alone = trees.add([("f".into(), FileMode::Regular, file)]);
        let deep = trees.nested(1, 15, alone);
        let some = trees.folder((0..500).map(|i| format!("m{i}")), deep);
        let top = trees.folder((0..count / 500).map(|i| format!("p{i}")), some);
        trees.folder(["src".to_string()], top)
    };
    let h = harness(store.clone());
    let tree = snapshot(&mut trees, MAX_IMPORT_CHANGES, blob(&h, "a").await);
    let first = trees.commit(tree, None, 1);
    let pushed = push(&h, &[&first]).await.unwrap();
    assert_eq!(pushed.revisions.len(), MAX_IMPORT_CHANGES);

    let objects = Arc::new(MemoryObjectStore::new());
    let h = harness_on(store, objects, RepoId::new("second"), RULES);
    let mut tip = started(&h, &mut trees).await;
    let files = [blob(&h, "a").await, blob(&h, "b").await];
    let mut parts = Vec::new();
    for (n, file) in files.iter().cycle().take(5).enumerate() {
        let tree = snapshot(&mut trees, MAX_COMMIT_CHANGES - 500, *file);
        parts.push(trees.commit(tree, Some(tip), 2 + n as i64));
        tip = parts[n].id;
    }
    let parts: Vec<&Built> = parts.iter().collect();
    let pushed = push(&h, &parts).await.unwrap();
    assert!(pushed.revisions.len() > MAX_PUSH_CHANGES - 5 * 500);
}
