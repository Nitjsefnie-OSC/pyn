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
