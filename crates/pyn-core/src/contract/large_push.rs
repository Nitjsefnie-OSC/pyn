//! A push of many commits to a repository that already has history, for measuring and bounding its cost.

use std::time::{Duration, Instant};

use super::push::{Files, build, set};
use super::{Store, blob, harness, who};
use crate::{ObjectId, PushObjects, RepoId};

/// What `large_push` pushed, and how long it took.
pub struct LargePush {
    pub took: Duration,
    pub repo: RepoId,
    pub tip: ObjectId,
    /// Files in the tip's snapshot, and the exclusive ones among them.
    pub files: (u64, u64),
}

/// Pushes `commits` commits onto a branch that has one. Each adds `files` shared files and an exclusive one, edits the
/// seed file and removes the file the commit before it added first.
pub async fn large_push(store: Store, commits: usize, files: usize) -> LargePush {
    let h = harness(store);
    let seed = blob(&h, "seed").await;
    let mut tree = Files::new();
    set(&mut tree, "Source/seed", seed);
    let first = build(&tree, None, "seed", 0);
    let mut base = PushObjects::default();
    base.commits.push((first.id, first.raw));
    base.trees.extend(first.trees);
    h.svc
        .push_commits_recorded(&who("alice"), "main", base)
        .await
        .unwrap();

    let blobs = [blob(&h, "a").await, blob(&h, "b").await];
    let (mut push, mut tip) = (PushObjects::default(), first.id);
    let mut seen = std::collections::HashSet::new();
    let mut made = 0;
    for n in 0..commits {
        set(&mut tree, "Source/seed", blobs[n % 2]);
        if n > 0 {
            tree.remove(&format!("Source/c{:04}/f{:05}", n - 1, 0));
        }
        for i in 0..files {
            set(&mut tree, &format!("Source/c{n:04}/f{i:05}"), blobs[i % 2]);
        }
        set(&mut tree, &format!("Content/c{n:04}.umap"), blobs[n % 2]);
        made += files + 2 + usize::from(n > 0);
        let built = build(&tree, Some(tip), "c", n as i64 + 1);
        tip = built.id;
        push.commits.push((built.id, built.raw));
        push.trees
            .extend(built.trees.into_iter().filter(|(id, _)| seen.insert(*id)));
    }
    let started = Instant::now();
    let pushed = h
        .svc
        .push_commits_recorded(&who("alice"), "main", push)
        .await
        .unwrap();
    let took = started.elapsed();
    assert_eq!(pushed.commits, commits);
    assert_eq!(pushed.made, made);
    assert_eq!(h.svc.head_of("main").await.unwrap(), Some(tip));
    LargePush {
        took,
        repo: h.svc.repo().clone(),
        tip,
        files: (
            (1 + commits * (files + 1) - commits.saturating_sub(1)) as u64,
            commits as u64,
        ),
    }
}

/// Pushes a commit that creates `folders` folders of one file, then another that edits every one.
pub async fn wide_push(store: Store, folders: usize) {
    let h = harness(store);
    let blobs = [blob(&h, "a").await, blob(&h, "b").await];
    let mut tree = Files::new();
    let mut tip = None;
    for (n, content) in blobs.into_iter().enumerate() {
        for i in 0..folders {
            set(&mut tree, &format!("Source/d{i:05}/f"), content);
        }
        let built = build(&tree, tip, "w", n as i64);
        tip = Some(built.id);
        let mut push = PushObjects::default();
        push.commits.push((built.id, built.raw));
        push.trees.extend(built.trees);
        h.svc
            .push_commits_recorded(&who("alice"), "main", push)
            .await
            .unwrap();
    }
}

/// Pushes three commits to `main`, then the last two to a new branch, which the repository already holds.
pub async fn push_known_commits(store: Store) -> RepoId {
    let h = harness(store);
    let content = blob(&h, "a").await;
    let (mut tree, mut tip) = (Files::new(), None);
    let mut push = PushObjects::default();
    for n in 0..3 {
        set(&mut tree, &format!("Source/f{n}"), content);
        let built = build(&tree, tip, "k", n);
        tip = Some(built.id);
        push.commits.push((built.id, built.raw));
        push.trees.extend(built.trees);
    }
    let alice = who("alice");
    h.svc
        .push_commits_recorded(&alice, "main", push.clone())
        .await
        .unwrap();
    push.commits.remove(0);
    h.svc
        .push_commits_recorded(&alice, "side", push)
        .await
        .unwrap();
    h.svc.repo().clone()
}
