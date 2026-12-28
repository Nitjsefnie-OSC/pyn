//! What a push says its exclusive edits were made from, through `RepoService::push_commits` (decision #2868).

use super::branch_policy::policy_on;
use super::push::{Built, Files, build, build_merge, objects, set};
use super::{Harness, Store, blob, changes_on, harness, path, put_on, user, who};
use crate::{ChangeEntry, Deletion, ObjectId, PynError, RevisionId};

const MAP: &str = "Content/a.umap";
const POLICY: &str = ".pyn/pyn.toml";
const SHARED: &str = "[meta]\ndefault = \"shared\"\n";
const EXCLUSIVE: &str = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n";

async fn head(h: &Harness, branch: &str) -> ObjectId {
    h.svc.head_of(branch).await.unwrap().unwrap()
}

async fn push_claiming(
    h: &Harness,
    branch: &str,
    parts: &[&Built],
    claim: Option<ObjectId>,
) -> Result<(), PynError> {
    let mut pushed = objects(parts);
    pushed.edited_from.insert(path(MAP), claim);
    h.svc
        .push_commits_recorded(&who("carol"), branch, pushed)
        .await
        .map(drop)
}

fn stale(done: Result<(), PynError>) {
    assert!(
        matches!(&done, Err(PynError::StaleEdit(p)) if p == &path(MAP)),
        "{done:?}"
    );
}

async fn lock(h: &Harness, branch: &str) {
    let held = h.svc.revision_on(branch, &path(MAP)).await.unwrap();
    h.svc
        .checkout_on(branch, &path(MAP), &user("carol"), held.map(|r| r.id))
        .await
        .unwrap();
}

pub async fn a_claim_older_than_a_deletion_made_while_shared_is_stale(store: Store) {
    let h = harness(store);
    let a = blob(&h, "a").await;
    put_on(&h, "main", "alice", &path(MAP), "a", None).await;
    policy_on(&h, "main", SHARED, None).await;
    let deletion = Deletion {
        path: path(MAP),
        base: Some(RevisionId(1)),
    };
    let none = Vec::<ChangeEntry>::new();
    changes_on(&h, "main", &who("alice"), none, vec![deletion], "rm".into())
        .await
        .unwrap();
    let policy = h.svc.revision_on("main", &path(POLICY)).await.unwrap();
    let RevisionId(base) = policy.unwrap().id;
    policy_on(&h, "main", EXCLUSIVE, Some(base)).await;
    lock(&h, "main").await;

    let mut files = Files::new();
    set(&mut files, POLICY, blob(&h, EXCLUSIVE).await);
    set(&mut files, MAP, blob(&h, "again").await);
    let tip = head(&h, "main").await;
    let back = build(&files, Some(tip), "add again", 1);
    stale(push_claiming(&h, "main", &[&back], Some(a)).await);
    assert_eq!(head(&h, "main").await, tip);
    push_claiming(&h, "main", &[&back], None).await.unwrap();
}

pub async fn a_merge_resolution_claims_the_target_sides_version(store: Store) {
    let h = harness(store);
    let (s2, v3) = (blob(&h, "s2").await, blob(&h, "v3").await);
    put_on(&h, "main", "alice", &path(MAP), "v1", None).await;
    h.svc
        .create_branch(&who("alice"), "side", Some("main"))
        .await
        .unwrap();
    for (branch, text) in [("side", "s2"), ("main", "v3")] {
        lock(&h, branch).await;
        put_on(&h, branch, "carol", &path(MAP), text, Some(1)).await;
    }
    lock(&h, "side").await;

    let (ours, theirs) = (head(&h, "side").await, head(&h, "main").await);
    let mut files = Files::new();
    set(&mut files, MAP, v3);
    let merge = build_merge(&files, vec![ours, theirs], "merge", 1);
    set(&mut files, MAP, blob(&h, "v4").await);
    let edit = build(&files, Some(merge.id), "edit", 2);
    stale(push_claiming(&h, "side", &[&merge, &edit], Some(v3)).await);
    assert_eq!(head(&h, "side").await, ours);
    push_claiming(&h, "side", &[&merge, &edit], Some(s2))
        .await
        .unwrap();
}
