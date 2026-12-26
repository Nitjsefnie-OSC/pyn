//! History listings read from commits and trees (pyn#2742): paging, agreement with the revision records, and the same
//! answers once the records of shared versions are gone.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use super::push::{Built, Files, build, build_merge, objects, restoring, set};
use super::{
    Harness, RULES, Store, blob, harness, harness_on, path, put_on, repo_record, user, who,
};
use crate::memory::MemoryObjectStore;
use crate::{
    FastForward, HISTORY_SCAN_BUDGET, HistoryBy, HistoryCursor, HistoryEntry, MergeRequest,
    ObjectId, PathFilter, PynError, RepoId, RepoPath, RepoUpdate, Revision, RevisionId,
};

/// Drops the revision records of shared versions, as a later release will.
pub type Forget = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

const EVERY: usize = 200;

async fn repo_log(h: &Harness, branch: &str, by: &HistoryBy, limit: usize) -> Vec<HistoryEntry> {
    let at = h.svc.read_at(Some(branch), None).await.unwrap();
    let (mut all, mut before) = (Vec::new(), None::<HistoryCursor>);
    loop {
        let page = h
            .svc
            .repo_history_by_at(&at, by, before.as_ref(), Some(limit))
            .await
            .unwrap();
        assert!(page.revisions.len() <= limit);
        all.extend(page.revisions);
        match page.next {
            None => return all,
            Some(next) => before = Some(HistoryCursor::decode(&next.encode()).unwrap()),
        }
    }
}

async fn path_log(h: &Harness, branch: &str, p: &str, limit: usize) -> Vec<HistoryEntry> {
    let at = h.svc.read_at(Some(branch), None).await.unwrap();
    let (mut all, mut before) = (Vec::new(), None::<HistoryCursor>);
    loop {
        let page = h
            .svc
            .path_log_at(&at, &path(p), before.as_ref(), Some(limit))
            .await
            .unwrap();
        assert!(page.revisions.len() <= limit);
        all.extend(page.revisions);
        match page.next {
            None => return all,
            Some(next) => before = Some(HistoryCursor::decode(&next.encode()).unwrap()),
        }
    }
}

/// What a record and the listed version of it share.
type Seen = (ObjectId, RepoPath, ObjectId, bool);

fn seen(v: &HistoryEntry) -> Seen {
    (v.commit(), v.path().clone(), v.content(), v.deleted())
}

fn recorded(r: &Revision) -> Seen {
    (r.commit, r.path.clone(), r.content, r.deleted)
}

async fn push(h: &Harness, branch: &str, parts: &[&Built]) {
    h.svc
        .push_commits(&who("alice"), branch, objects(parts))
        .await
        .unwrap();
}

/// Each page size gives what one full read gives, on every path.
async fn pages_agree(h: &Harness, paths: &[&str]) -> (Vec<HistoryEntry>, Vec<Vec<HistoryEntry>>) {
    let by = HistoryBy::default();
    let whole = repo_log(h, "main", &by, EVERY).await;
    for limit in [1, 2, 7] {
        assert_eq!(
            repo_log(h, "main", &by, limit).await,
            whole,
            "limit {limit}"
        );
    }
    let mut each = Vec::new();
    for p in paths {
        let whole = path_log(h, "main", p, EVERY).await;
        for limit in [1, 2] {
            assert_eq!(
                path_log(h, "main", p, limit).await,
                whole,
                "{p} limit {limit}"
            );
        }
        each.push(whole);
    }
    (whole, each)
}

pub async fn merged_history_pages_and_agrees_with_the_records(store: Store) {
    merged_history(store, Box::pin(async {})).await;
}

pub async fn merged_history(store: Store, forget: Forget) {
    let h = harness(store);
    let mut content = Vec::new();
    for i in 0..40 {
        content.push(blob(&h, &format!("content {i}")).await);
    }
    let mut n = 0;
    let mut next = || {
        n += 1;
        (content[n % content.len()], i64::try_from(n).unwrap())
    };
    let mut files = Files::new();
    for p in [
        "Source/a.txt",
        "Source/b.txt",
        "Source/c.txt",
        "Docs/old.md",
    ] {
        set(&mut files, p, next().0);
    }
    let base = build(&files, None, "base", 0);
    push(&h, "main", &[&base]).await;
    h.svc
        .create_branch(&who("alice"), "long", None)
        .await
        .unwrap();
    let mut long_files = files.clone();
    let mut long_head = base.id;
    let mut head = base.id;
    for round in 0..4 {
        // A line that stays open while main takes merges, so that pages end with several commits waiting.
        let (blob, at) = next();
        set(&mut long_files, &format!("Long/{round}.txt"), blob);
        let l = build(&long_files, Some(long_head), "long", at);
        push(&h, "long", &[&l]).await;
        long_head = l.id;

        let mut ours = files.clone();
        let (blob, at) = next();
        set(&mut ours, "Source/a.txt", blob);
        let m = build(&ours, Some(head), "ours", at);
        let mut theirs = files.clone();
        let (blob, at) = next();
        set(&mut theirs, "Source/b.txt", blob);
        let s1 = build(&theirs, Some(head), "theirs", at);
        let (blob, at) = next();
        set(&mut theirs, "Source/c.txt", blob);
        // Changed on the side and dropped by the merge, as `merge -s ours` would.
        if round == 1 {
            set(&mut theirs, "Source/a.txt", next().0);
        }
        if round == 2 {
            theirs.remove("Docs/old.md");
        }
        let s2 = build(&theirs, Some(s1.id), "theirs too", at);
        files = ours;
        for p in ["Source/b.txt", "Source/c.txt"] {
            files.insert(p.to_string(), theirs[p]);
        }
        if round == 2 {
            files.remove("Docs/old.md");
        }
        if round == 3 {
            set(&mut files, "Docs/old.md", next().0);
        }
        let merge = build_merge(&files, vec![m.id, s2.id], "merge", next().1);
        push(&h, "main", &[&m, &s1, &s2, &merge]).await;
        head = merge.id;
    }
    for (p, id) in &long_files {
        if p.starts_with("Long/") {
            files.insert(p.clone(), *id);
        }
    }
    let joined = build_merge(&files, vec![head, long_head], "join", next().1);
    push(&h, "main", &[&joined]).await;

    let paths = [
        "Source/a.txt",
        "Source/b.txt",
        "Source/c.txt",
        "Docs/old.md",
        "Long/0.txt",
    ];
    let (whole, each) = pages_agree(&h, &paths).await;

    let tip = joined.id;
    let commits = h
        .svc
        .commits_on("main", None, Some(EVERY))
        .await
        .unwrap()
        .commits;
    let listed: HashSet<Seen> = whole.iter().map(seen).collect();
    assert_eq!(listed.len(), whole.len(), "no version is listed twice");
    for c in &commits {
        let records: BTreeSet<_> = c.revisions.iter().map(recorded).map(key).collect();
        let mine: BTreeSet<_> = whole
            .iter()
            .filter(|v| v.commit() == c.id)
            .map(seen)
            .map(key)
            .collect();
        if c.parents.len() < 2 {
            assert_eq!(mine, records, "{}", c.message);
        } else {
            assert!(records.is_subset(&mine), "{}", c.message);
        }
    }
    let versions = h.svc.commit_versions(&commits).await.unwrap();
    let flat: HashSet<Seen> = versions.iter().flatten().map(seen).collect();
    assert_eq!(flat, listed, "a commit lists what history lists of it");

    for (p, log) in paths.iter().zip(&each) {
        let records = h.svc.history(&path(p)).await.unwrap();
        let records: HashSet<Seen> = records.iter().map(recorded).collect();
        let merges: HashSet<ObjectId> = commits
            .iter()
            .filter(|c| c.parents.len() > 1)
            .map(|c| c.id)
            .collect();
        for v in log {
            assert!(
                records.contains(&seen(v)) || merges.contains(&v.commit()),
                "{p}: {v:?}"
            );
        }
        // Only the change the merge dropped is missing, as `git log -- path` leaves it out.
        let missing = records
            .iter()
            .filter(|r| !log.iter().any(|v| seen(v) == **r));
        assert_eq!(missing.count(), usize::from(*p == "Source/a.txt"), "{p}");
    }
    assert!(
        each[3].iter().any(HistoryEntry::deleted),
        "the removal is listed"
    );
    assert!(h.svc.get_commit(&tip).await.is_ok());

    forget.await;
    assert_eq!(pages_agree(&h, &paths).await, (whole, each));
}

fn key((_, p, content, deleted): Seen) -> (String, String, bool) {
    (p.to_string(), content.to_hex(), deleted)
}

pub async fn a_path_that_changes_mode_lists_every_version(store: Store) {
    path_that_changes_mode(store, Box::pin(async {})).await;
}

pub async fn path_that_changes_mode(store: Store, forget: Forget) {
    let h = harness(store);
    let p = "Game/x.bin";
    let shared = "[meta]\ndefault = \"shared\"\n";
    let exclusive = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Game/\"]\n";
    let policy = path(".pyn/pyn.toml");
    let file = path(p);
    let mut commits = Vec::new();
    for (i, rules) in [shared, exclusive, shared, exclusive].iter().enumerate() {
        let held = h.svc.head(&policy).await.unwrap().map(|r| r.id);
        if held.is_some() {
            h.svc.checkout(&policy, &user("alice"), held).await.unwrap();
        }
        put_on(&h, "main", "alice", &policy, rules, held.map(|r| r.0)).await;
        let base = h.svc.head(&file).await.unwrap().map(|r| r.id);
        if *rules == exclusive {
            h.svc.checkout(&file, &user("alice"), base).await.unwrap();
        }
        let text = format!("v{i}");
        let written = put_on(&h, "main", "alice", &file, &text, base.map(|r| r.0)).await;
        commits.push(written);
    }

    let (whole, each) = pages_agree(&h, &[p]).await;
    // Making the path exclusive writes a numbered revision of its own, so each such change is listed too.
    let numbers: Vec<_> = each[0].iter().map(|v| v.number().map(|n| n.0)).collect();
    assert_eq!(numbers, [Some(6), Some(5), None, Some(3), Some(2), None]);
    let made: Vec<_> = [3, 2, 1, 0].iter().map(|i| commits[*i].commit).collect();
    let listed: Vec<_> = each[0].iter().map(HistoryEntry::commit).collect();
    assert_eq!([listed[0], listed[2], listed[3], listed[5]], made[..]);
    forget.await;
    assert_eq!(pages_agree(&h, &[p]).await, (whole, each));
}

pub async fn a_commit_of_more_files_than_a_page_is_listed_across_pages(store: Store) {
    let h = harness(store);
    let (one, two) = (blob(&h, "one").await, blob(&h, "two").await);
    let mut files = Files::new();
    for i in 0..600 {
        set(&mut files, &format!("Source/d{}/f{i:03}.txt", i % 3), one);
    }
    set(&mut files, "Source/a.txt", one);
    set(&mut files, "Content/m.umap", one);
    set(&mut files, "Source/d1-x.txt", one);
    let first = build(&files, None, "add", 1);
    push(&h, "main", &[&first]).await;
    set(&mut files, "Source/a.txt", two);
    // A shared path: the header changes nothing on the server and is listed, or the commit id could not be rebuilt.
    let back = restoring(&files, first.id, "Source/a.txt", 1, 2);
    push(&h, "main", &[&back]).await;

    let by = HistoryBy::default();
    let whole = repo_log(&h, "main", &by, EVERY).await;
    let names: Vec<String> = whole.iter().map(|v| v.path().to_string()).collect();
    let mut sorted: Vec<String> = files.keys().cloned().collect();
    sorted.sort_unstable_by(|a, b| b.cmp(a));
    assert_eq!(names[0], "Source/a.txt");
    assert_eq!(names[1..], sorted);
    for limit in [1, 100, 199] {
        assert_eq!(repo_log(&h, "main", &by, limit).await, whole, "{limit}");
    }
    assert!(
        matches!(&whole[0], HistoryEntry::Shared(v) if v.restored_from == Some(crate::RevisionId(1)))
    );
    assert!(
        whole.iter().any(|v| v.number().is_some()),
        "the exclusive file"
    );

    let under = HistoryBy::path(PathFilter::new("Source/d1/").unwrap());
    assert_eq!(repo_log(&h, "main", &under, 7).await.len(), 200);
}

fn merge_feature() -> MergeRequest {
    MergeRequest {
        source: "feature".into(),
        target: Some("main".into()),
        fast_forward: FastForward::Allow,
        message: None,
        expect_target: None,
        resolutions: Vec::new(),
    }
}

pub async fn authors_are_those_of_the_branch_and_its_past(store: Store) {
    let h = harness(store);
    let authors = async |branch: &str| h.svc.history_authors_on(branch).await.unwrap();
    assert!(authors("main").await.is_empty());
    put_on(&h, "main", "alice", &path("Source/a.txt"), "a", None).await;
    h.svc
        .create_branch(&who("alice"), "feature", None)
        .await
        .unwrap();
    assert_eq!(authors("feature").await, ["alice"], "from before the fork");
    put_on(&h, "feature", "bob", &path("Source/b.txt"), "b", None).await;
    assert_eq!(authors("feature").await, ["alice", "bob"]);
    put_on(&h, "main", "carol", &path("Source/c.txt"), "c", None).await;
    assert_eq!(authors("main").await, ["alice", "carol"]);
    put_on(&h, "main", "dan", &path("Source/d.txt"), "d", None).await;
    h.svc.merge(&who("erin"), merge_feature()).await.unwrap();
    let merged = ["alice", "bob", "carol", "dan", "erin"];
    assert_eq!(authors("main").await, merged);
    assert_eq!(authors("feature").await, ["alice", "bob"]);

    // Only a branch head's answer is kept, one per branch.
    let repo = RepoId::new("game");
    let head = async |branch: &str| h.svc.head_of(branch).await.unwrap().unwrap();
    let kept = async |id: ObjectId| h.store.author_records(&repo, &[id]).await.unwrap().len();
    let old = head("main").await;
    assert_eq!(kept(old).await, 1);
    put_on(&h, "main", "alice", &path("Source/e.txt"), "e", None).await;
    let behind = h.svc.read_at(None, Some(&old.to_hex())).await.unwrap();
    assert_eq!(h.svc.history_authors_at(&behind).await.unwrap(), merged);
    authors("main").await;
    assert_eq!((kept(old).await, kept(head("main").await).await), (0, 1));
    h.svc.history_authors_at(&behind).await.unwrap();
    assert_eq!(kept(old).await, 0);

    let at = h.svc.read_at(Some("main"), None).await.unwrap();
    let file = path("Source/a.txt");
    for waiting in [vec![9999], vec![0]] {
        let cursor = HistoryCursor {
            waiting,
            ..HistoryCursor::default()
        };
        let err = h
            .svc
            .path_log_at(&at, &file, Some(&cursor), None)
            .await
            .unwrap_err();
        assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    }
}

pub async fn revisions_on_another_branch_do_not_hide_older_ones(store: Store) {
    let h = harness(store);
    let file = path("Content/m.umap");
    let write = async |branch: &str, text: &str, base: Option<u64>| {
        h.svc
            .checkout(&file, &user("alice"), base.map(RevisionId))
            .await
            .unwrap();
        put_on(&h, branch, "alice", &file, text, base).await
    };
    write("main", "one", None).await;
    h.svc
        .create_branch(&who("alice"), "side", None)
        .await
        .unwrap();
    for (base, text) in [(1, "two"), (2, "three"), (3, "four")] {
        h.svc
            .checkout_on("side", &file, &who("alice"), Some(RevisionId(base)))
            .await
            .unwrap();
        put_on(&h, "side", "alice", &file, text, Some(base)).await;
    }
    let listed = path_log(&h, "main", "Content/m.umap", 1).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].number(), Some(RevisionId(1)));
}

/// For stores with a path index, which reach the removal without walking to it.
pub async fn a_file_deleted_long_ago_is_listed_on_the_first_page(store: Store) {
    let h = harness(store);
    let mut files = Files::new();
    set(&mut files, "Source/gone.txt", blob(&h, "gone").await);
    set(&mut files, "Source/kept.txt", blob(&h, "0").await);
    let first = build(&files, None, "add", 0);
    files.remove("Source/gone.txt");
    let mut built = vec![build(&files, Some(first.id), "remove", 1)];
    let edits = [blob(&h, "1").await, blob(&h, "2").await];
    for n in 0..HISTORY_SCAN_BUDGET + 100 {
        set(&mut files, "Source/kept.txt", edits[n % 2]);
        let parent = built.last().map(|b| b.id);
        let n = i64::try_from(n).unwrap() + 2;
        built.push(build(&files, parent, "edit", n));
    }
    let parts: Vec<&Built> = std::iter::once(&first).chain(&built).collect();
    push(&h, "main", &parts).await;

    let at = h.svc.read_at(Some("main"), None).await.unwrap();
    let gone = path("Source/gone.txt");
    let page = h.svc.path_log_at(&at, &gone, None, None).await.unwrap();
    let listed: Vec<_> = page
        .revisions
        .iter()
        .map(|v| (v.commit(), v.deleted()))
        .collect();
    assert_eq!(listed, [(built[0].id, true), (first.id, false)]);
    assert_eq!(page.next, None);
}

pub async fn an_authors_record_goes_with_its_branch(store: Store) {
    let repo = RepoId::new("kept");
    let h = harness_on(
        store.clone(),
        Arc::new(MemoryObjectStore::new()),
        repo.clone(),
        RULES,
    );
    store
        .create_repo_capped_with_events(repo_record("kept", "alice", "kept"), "blank", None, &[])
        .await
        .unwrap();
    let mut files = Files::new();
    set(&mut files, "Source/a.txt", blob(&h, "a").await);
    let first = build(&files, None, "first", 1);
    h.svc
        .push_commits(&who("alice"), "trunk", objects(&[&first]))
        .await
        .unwrap();
    for name in ["gone", "old"] {
        h.svc
            .create_branch(&who("alice"), name, Some("trunk"))
            .await
            .unwrap();
    }
    let ids: Vec<ObjectId> = (1..=3u8).map(|n| ObjectId::sha256([n; 32])).collect();
    let authors = ["alice".to_string()];
    for (branch, id) in ["gone", "old", "blank"].into_iter().zip(&ids) {
        store
            .put_author_record(&repo, branch, id, &authors)
            .await
            .unwrap();
    }
    assert_eq!(store.author_records(&repo, &ids).await.unwrap().len(), 3);

    store
        .delete_branch(&repo, "gone", None, None)
        .await
        .unwrap();
    store
        .rename_branch(&repo, "old", "new", None)
        .await
        .unwrap();
    let update = RepoUpdate {
        default_branch: Some("trunk".into()),
        default_heads: vec![first.id],
        ..RepoUpdate::default()
    };
    store.update_repo(&repo, update).await.unwrap();

    assert_eq!(
        store.author_records(&repo, &ids).await.unwrap(),
        Default::default()
    );
}

pub async fn a_deleted_repository_takes_no_authors_record(store: Store) {
    let repo = RepoId::new("gone");
    store
        .create_repo(repo_record("gone", "alice", "gone"))
        .await
        .unwrap();
    assert!(super::delete_repo(&store, &repo).await);
    let id = ObjectId::sha256([1; 32]);
    store
        .put_author_record(&repo, "main", &id, &["alice".to_string()])
        .await
        .unwrap();
    assert!(store.author_records(&repo, &[id]).await.unwrap().is_empty());
}
