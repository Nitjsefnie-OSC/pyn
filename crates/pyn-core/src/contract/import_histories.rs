//! Histories an import takes whole (decision #2274): the shapes a review found, and random ones from fixed seeds.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use super::enforcement::limited;
use super::first_push::history;
use super::push::{Built, Files, build, build_merge, objects, restoring, set};
use super::{
    Audit, Harness, MemoryObjectStore, RULES, Store, blob, harness, harness_on, path, who,
};
use crate::{
    FileMode, Mode, ObjectId, Permission, PushObjects, PynError, RepoId, Revision, RevisionId,
};

const MAP: &str = "Content/e.umap";
const POLICY: &str = ".pyn/pyn.toml";
/// The files of a random history.
const NAMES: [&str; 6] = [
    "Content/a",
    "Content/b",
    "Content/c",
    "src/a",
    "src/b",
    "Content/d/e",
];

async fn verified(h: &Harness) {
    let report = h.svc.verify(None, true).await.unwrap();
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    super::counts::counts_agree_with_snapshots(h).await;
}

pub async fn a_policy_deleted_in_the_import_is_no_policy(store: Store) {
    let h = harness(store.clone());
    let (a, b) = (blob(&h, "a").await, blob(&h, "b").await);
    let policy = blob(
        &h,
        "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Nothing/\"]\n",
    )
    .await;
    let mut files = Files::new();
    set(&mut files, MAP, a);
    set(&mut files, POLICY, policy);
    let first = build(&files, None, "with a policy", 1);
    files.remove(POLICY);
    set(&mut files, "Source/x.cpp", b);
    let second = build(&files, Some(first.id), "policy removed", 2);
    let writer = limited("bob", &[Permission::Read, Permission::Checkin]);
    h.svc
        .push_commits_recorded(&writer, "main", objects(&[&first, &second]))
        .await
        .unwrap();
    assert_eq!(h.svc.mode_for(&path(MAP)), Mode::Exclusive);
    assert!(!h.svc.active_policy().await.unwrap().from_file);

    let fresh = harness_on(store, h.objects.clone(), RepoId::new("game"), RULES);
    fresh.svc.load_policy().await.unwrap();
    assert_eq!(fresh.svc.mode_for(&path(MAP)), Mode::Exclusive);
    set(&mut files, MAP, b);
    let edit = build(&files, Some(second.id), "edit without a lock", 3);
    for svc in [&h.svc, &fresh.svc] {
        let err = svc
            .push_commits_recorded(&writer, "main", objects(&[&edit]))
            .await
            .unwrap_err();
        assert!(matches!(err, PynError::LockRequired(_)), "{err}");
    }
}

/// A policy making `Content/` and `Art/` shared.
const OPEN: &str = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Nothing/\"]\n";

struct Removed {
    first: Built,
    second: Built,
    first_files: Files,
    files: Files,
}

/// An import whose first commit has `OPEN` and the files `names`, and whose second removes the policy again.
async fn import_removed_policy(h: &Harness, names: &[&str]) -> Removed {
    let text = blob(h, "1\n2\n3\n4\n5\n").await;
    let mut files = Files::new();
    for name in names {
        set(&mut files, name, text);
    }
    set(&mut files, POLICY, blob(h, OPEN).await);
    let first = build(&files, None, "with a policy", 1);
    let first_files = files.clone();
    files.remove(POLICY);
    set(&mut files, "Source/x.cpp", text);
    let second = build(&files, Some(first.id), "policy removed", 2);
    h.svc
        .push_commits_recorded(&who("alice"), "main", objects(&[&first, &second]))
        .await
        .unwrap();
    Removed {
        first,
        second,
        first_files,
        files,
    }
}

fn needs_lock<T: std::fmt::Debug>(result: Result<T, PynError>) {
    let err = result.unwrap_err();
    assert!(matches!(err, PynError::LockRequired(_)), "{err}");
}

pub async fn a_removed_policy_decides_no_merge(store: Store) {
    let h = harness(store);
    import_removed_policy(&h, &[MAP]).await;
    let (map, base) = (path(MAP), Some(RevisionId(1)));
    let edits = [
        ("x", "X\n2\n3\n4\n5\n", "alice"),
        ("y", "1\n2\n3\n4\nY\n", "bob"),
    ];
    for (branch, text, name) in edits {
        let content = blob(&h, text).await;
        let editor = who(name);
        let edit = || {
            h.svc.checkin_on(
                branch,
                &editor,
                &map,
                content,
                FileMode::Regular,
                base,
                "edit".into(),
            )
        };
        h.svc.create_branch(&who(name), branch, None).await.unwrap();
        needs_lock(edit().await);
        h.svc
            .checkout_on(branch, &map, &super::user(name), base)
            .await
            .unwrap();
        assert_eq!(edit().await.unwrap().mode, Some(Mode::Exclusive));
    }
    let request = crate::MergeRequest {
        source: "y".into(),
        target: Some("x".into()),
        fast_forward: crate::FastForward::Allow,
        message: None,
        expect_target: None,
        resolutions: vec![],
    };
    let carol = limited("carol", &[Permission::Read, Permission::Checkin]);
    let err = h.svc.merge(&carol, request).await.unwrap_err();
    assert!(
        matches!(&err, PynError::MergeConflict(paths) if *paths == [map]),
        "{err}"
    );
}

pub async fn a_removed_policy_frees_no_path_a_push_merges_it_into(store: Store) {
    let h = harness(store);
    let removed = import_removed_policy(&h, &[MAP]).await;
    let carol = limited("carol", &[Permission::Read, Permission::Checkin]);
    let first = removed.first.id.to_hex();
    let mut files = removed.files;
    set(&mut files, "Source/t.cpp", blob(&h, "t").await);
    // Branches from the commit that still had the policy, which merge the one that removed it.
    h.svc
        .create_branch(&carol, "line", Some(&first))
        .await
        .unwrap();
    let merge = build_merge(
        &files,
        vec![removed.first.id, removed.second.id],
        "merge",
        6,
    );
    set(&mut files, MAP, blob(&h, "edited").await);
    let edit = build(&files, Some(merge.id), "edit", 7);
    needs_lock(
        h.svc
            .push_commits_recorded(&carol, "line", objects(&[&merge, &edit]))
            .await,
    );
    // The same two as side commits of a merge into the branch.
    let own = build(
        &{
            let mut own = removed.first_files.clone();
            set(&mut own, "Source/own.cpp", blob(&h, "t").await);
            own
        },
        Some(removed.first.id),
        "own",
        8,
    );
    set(&mut files, "Source/own.cpp", blob(&h, "t").await);
    let join = build_merge(&files, vec![own.id, edit.id], "join", 9);
    needs_lock(
        h.svc
            .push_commits_recorded(&carol, "line", objects(&[&merge, &edit, &own, &join]))
            .await,
    );
}

pub async fn the_import_policy_holds_on_every_branch_once_the_policy_is_removed(store: Store) {
    let h = harness(store.clone());
    let exclusive_art = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Art/\"]\n";
    let rules = crate::Rules::from_toml(exclusive_art).unwrap();
    let svc = super::service_in(&store, &h, "game").with_import_policy(rules);
    let h = Harness {
        svc: Arc::new(svc),
        ..h
    };
    import_removed_policy(&h, &["Art/x"]).await;
    let (art, base) = (path("Art/x"), Some(RevisionId(1)));
    h.svc.create_branch(&who("bob"), "b", None).await.unwrap();
    let content = blob(&h, "c").await;
    for branch in ["main", "b"] {
        needs_lock(
            h.svc
                .checkin_on(
                    branch,
                    &who("bob"),
                    &art,
                    content,
                    FileMode::Regular,
                    base,
                    "edit".into(),
                )
                .await,
        );
    }
}

pub async fn a_merge_into_the_default_branch_revives_no_removed_policy(store: Store) {
    let h = harness(store);
    import_removed_policy(&h, &[MAP]).await;
    let merge = |fast_forward| crate::MergeRequest {
        source: "b".into(),
        target: None,
        fast_forward,
        message: None,
        expect_target: None,
        resolutions: vec![],
    };
    h.svc.create_branch(&who("bob"), "b", None).await.unwrap();
    for (name, how) in [
        ("Source/one", crate::FastForward::Only),
        ("Source/two", crate::FastForward::Never),
    ] {
        let content = blob(&h, name).await;
        h.svc
            .checkin_on(
                "b",
                &who("bob"),
                &path(name),
                content,
                FileMode::Regular,
                None,
                "edit".into(),
            )
            .await
            .unwrap();
        h.svc.merge(&who("bob"), merge(how)).await.unwrap();
        assert_eq!(h.svc.mode_for(&path(MAP)), Mode::Exclusive, "{name}");
    }
}

pub async fn side_roots_take_nothing_from_the_line(store: Store) {
    let h = harness(store);
    let v: Vec<ObjectId> = vec![
        blob(&h, "v0").await,
        blob(&h, "v1").await,
        blob(&h, "v2").await,
    ];
    let mut one = Files::new();
    set(&mut one, MAP, v[0]);
    let root = build(&one, None, "root one", 1);
    let mut two = Files::new();
    set(&mut two, MAP, v[1]);
    let other = build(&two, None, "root two", 2);
    set(&mut one, MAP, v[2]);
    let local = build(&one, Some(root.id), "edit on the line", 3);
    let merge = build_merge(&one, vec![local.id, other.id], "merge", 4);
    h.svc
        .push_commits_recorded(
            &who("alice"),
            "main",
            objects(&[&root, &other, &local, &merge]),
        )
        .await
        .unwrap();
    let history = h.svc.history(&path(MAP)).await.unwrap();
    let mut said = Vec::new();
    for r in &history {
        said.push((super::said(&h.svc, r).await, r));
    }
    let of = |message: &str| said.iter().find(|(m, _)| m == message).unwrap().1;
    assert_eq!(of("root two").base, None, "a root has no base");
    assert_eq!(of("edit on the line").base, Some(of("root one").id));
    verified(&h).await;
}

pub async fn a_restore_header_may_name_a_revision_of_the_import(store: Store) {
    let h = harness(store);
    let (a, b) = (blob(&h, "a").await, blob(&h, "b").await);
    let mut files = Files::new();
    set(&mut files, MAP, a);
    let root = build(&files, None, "root", 1);
    set(&mut files, MAP, b);
    let two = build(&files, Some(root.id), "two", 2);
    set(&mut files, MAP, a);
    let back = restoring(&files, two.id, MAP, 1, 3);
    let pushed = h
        .svc
        .push_commits_recorded(&who("alice"), "main", objects(&[&root, &two, &back]))
        .await
        .unwrap();
    let listed: Vec<_> = pushed.revisions.iter().map(|r| r.id).collect();
    assert_eq!((listed, pushed.made), (vec![RevisionId(3)], 3));
    let mut made = h.svc.history(&path(MAP)).await.unwrap();
    made.sort_by_key(|r| r.id);
    let restored: Vec<_> = made.iter().map(|r| r.restored_from).collect();
    assert_eq!(restored, vec![None, None, Some(RevisionId(1))]);
    verified(&h).await;

    // A revision the import has not made, or one with other content, is refused.
    for (revision, n) in [(2, 1), (7, 2)] {
        let h = again(&h, &format!("bad{n}"));
        blob(&h, "a").await;
        blob(&h, "b").await;
        let bad = restoring(&files, two.id, MAP, revision, 3 + n);
        let err = h
            .svc
            .push_commits_recorded(&who("alice"), "main", objects(&[&root, &two, &bad]))
            .await
            .unwrap_err();
        assert!(matches!(err, PynError::PushInvalid(_)), "{err}");
    }
}

pub async fn a_merge_of_a_commit_on_the_line_is_accepted(store: Store) {
    let h = harness(store);
    let (a, b) = (blob(&h, "a").await, blob(&h, "b").await);
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", a);
    let first = build(&files, None, "first", 1);
    set(&mut files, "Source/b.cpp", b);
    let second = build(&files, Some(first.id), "second", 2);
    let merge = build_merge(&files, vec![second.id, first.id], "merge the past", 3);
    h.svc
        .push_commits_recorded(&who("alice"), "main", objects(&[&first, &second, &merge]))
        .await
        .unwrap();
    assert_eq!(h.svc.head_of("main").await.unwrap(), Some(merge.id));
    verified(&h).await;

    // On top of a repository with history it is no different.
    let h = again(&h, "second");
    blob(&h, "a").await;
    blob(&h, "b").await;
    let base = build(
        &Files::from([("Source/z.cpp".into(), (FileMode::Regular, a))]),
        None,
        "base",
        9,
    );
    h.svc
        .push_commits_recorded(&who("alice"), "main", objects(&[&base]))
        .await
        .unwrap();
    let mut files = Files::new();
    set(&mut files, "Source/z.cpp", a);
    set(&mut files, "Source/a.cpp", a);
    let first = build(&files, Some(base.id), "first", 11);
    set(&mut files, "Source/b.cpp", b);
    let second = build(&files, Some(first.id), "second", 12);
    let merge = build_merge(&files, vec![second.id, first.id], "merge the past", 13);
    h.svc
        .push_commits_recorded(&who("alice"), "main", objects(&[&first, &second, &merge]))
        .await
        .unwrap();
    assert_eq!(h.svc.head_of("main").await.unwrap(), Some(merge.id));
    verified(&h).await;
}

/// Another repository on the same store and contents.
fn again(h: &Harness, name: &str) -> Harness {
    harness_on(h.store.clone(), h.objects.clone(), RepoId::new(name), RULES)
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, m: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % m as u64) as usize
    }
}

#[derive(Default)]
struct Parts {
    objects: PushObjects,
    seen: HashSet<ObjectId>,
}

impl Parts {
    fn add(&mut self, built: Built) -> ObjectId {
        self.objects.commits.push((built.id, built.raw));
        for (id, body) in built.trees {
            if self.seen.insert(id) {
                self.objects.trees.push((id, body));
            }
        }
        built.id
    }
}

/// One random history: more roots if `roots`, edits, merges of any two commits, and a tip that merges what is left.
async fn random_history(
    h: &Harness,
    seed: u64,
    roots: bool,
) -> (PushObjects, Vec<(ObjectId, Files)>) {
    let mut rng = Rng(seed * 7919 + 13);
    let mut blobs = Vec::new();
    for i in 0..6 {
        blobs.push(blob(h, &format!("v{i}")).await);
    }
    let edit = |files: &mut Files, rng: &mut Rng| {
        let name = NAMES[rng.below(NAMES.len())];
        if rng.below(4) == 0 && files.len() > 1 && files.contains_key(name) {
            files.remove(name);
        } else {
            let mode = match rng.below(8) {
                0 => FileMode::Executable,
                _ => FileMode::Regular,
            };
            files.insert(name.to_string(), (mode, blobs[rng.below(6)]));
        }
    };
    let mut parts = Parts::default();
    let mut nodes: Vec<(ObjectId, Files, HashSet<usize>)> = Vec::new();
    let mut files = Files::new();
    set(&mut files, NAMES[0], blobs[0]);
    set(&mut files, NAMES[3], blobs[0]);
    nodes.push((
        parts.add(build(&files, None, "root", 0)),
        files,
        HashSet::from([0]),
    ));
    for i in 1..4 + rng.below(14) {
        let n = nodes.len();
        let kind = rng.below(10);
        if kind == 0 && roots {
            let mut files = Files::new();
            edit(&mut files, &mut rng);
            if files.is_empty() {
                continue;
            }
            let id = parts.add(build(&files, None, &format!("root {i}"), i as i64));
            nodes.push((id, files, HashSet::from([n])));
        } else if kind < 6 || n < 2 {
            let p = rng.below(n);
            let mut files = nodes[p].1.clone();
            for _ in 0..1 + rng.below(2) {
                edit(&mut files, &mut rng);
            }
            if files == nodes[p].1 {
                continue;
            }
            let id = parts.add(build(&files, Some(nodes[p].0), &format!("c{i}"), i as i64));
            let mut ancestors = nodes[p].2.clone();
            ancestors.insert(n);
            nodes.push((id, files, ancestors));
        } else {
            let (p, q) = (rng.below(n), rng.below(n));
            if p == q {
                continue;
            }
            let mut files = Files::new();
            for name in NAMES {
                let (ours, theirs) = (nodes[p].1.get(name), nodes[q].1.get(name));
                let chosen = match rng.below(7) {
                    0 => Some((FileMode::Regular, blobs[rng.below(6)])),
                    1 => None,
                    2..=4 => theirs.copied(),
                    _ => ours.copied(),
                };
                if let Some(v) = chosen {
                    files.insert(name.to_string(), v);
                }
            }
            if files.is_empty() {
                continue;
            }
            let parents = vec![nodes[p].0, nodes[q].0];
            let id = parts.add(build_merge(&files, parents, &format!("m{i}"), i as i64));
            let mut ancestors = nodes[p].2.clone();
            ancestors.extend(&nodes[q].2);
            ancestors.insert(n);
            nodes.push((id, files, ancestors));
        }
    }
    while let Some(missed) = {
        let last = nodes.len() - 1;
        (0..last).rev().find(|i| !nodes[last].2.contains(i))
    } {
        let last = nodes.len() - 1;
        let files = nodes[last].1.clone();
        let parents = vec![nodes[last].0, nodes[missed].0];
        let id = parts.add(build_merge(
            &files,
            parents,
            &format!("join {}", nodes.len()),
            100 + nodes.len() as i64,
        ));
        let mut ancestors = nodes[last].2.clone();
        ancestors.extend(&nodes[missed].2);
        ancestors.insert(last + 1);
        nodes.push((id, files, ancestors));
    }
    (
        parts.objects,
        nodes
            .into_iter()
            .map(|(id, files, _)| (id, files))
            .collect(),
    )
}

pub async fn random_histories_import_cleanly(store: Store) {
    for seed in 1..=40u64 {
        let repo = RepoId::new(format!("random{seed}"));
        let h = harness_on(
            store.clone(),
            Arc::new(MemoryObjectStore::new()),
            repo.clone(),
            RULES,
        );
        let (pushed, nodes) = random_history(&h, seed, true).await;
        h.svc
            .push_commits_recorded(&who("alice"), "main", pushed)
            .await
            .unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        for (id, files) in &nodes {
            let snapshot = h.store.snapshot(&repo, id).await.unwrap();
            let got: Files = snapshot
                .iter()
                .filter(|r| !r.deleted)
                .map(|r| (r.path.to_string(), (r.file_mode, r.content)))
                .collect();
            assert_eq!(&got, files, "seed {seed}: snapshot of {id}");
        }
        let report = h.svc.verify(None, true).await.unwrap();
        assert!(
            report.problems.is_empty(),
            "seed {seed}: {:?}",
            report.problems
        );
        super::counts::counts_agree_with_snapshots(&h).await;
    }
}

async fn message_of(h: &Harness, r: &Revision) -> String {
    super::said(&h.svc, r).await
}

/// What a repository keeps of its history: each path's revisions, and what each commit points anew.
async fn kept(h: &Harness, commits: &[ObjectId]) -> Vec<String> {
    let (repo, mut out, mut paths) = (h.svc.repo(), Vec::new(), BTreeSet::new());
    for id in commits {
        for r in h.store.commit_pointers(repo, id).await.unwrap() {
            out.push(format!("{id} points {} at r{}", r.path, r.id));
            paths.insert(r.path);
        }
    }
    for p in paths {
        for r in h.store.history(repo, &p, None).await.unwrap() {
            out.push(format!(
                "{p} r{} on {:?}: {:?} {} {:?} deleted {} by {} {:?}, restores {:?}",
                r.id,
                r.base,
                r.file_mode,
                r.content,
                r.mode,
                r.deleted,
                r.commit,
                message_of(h, &r).await,
                r.restored_from
            ));
        }
    }
    out
}

/// Pushes the commits one at a time, those on the first-parent line to the default branch and every other to a branch of
/// its own, holding the lock of every exclusive path.
async fn push_one_by_one(h: &Harness, pushed: &PushObjects) {
    let parents = |raw: &[u8]| {
        pyn_object::Commit::parse(pyn_object::Algorithm::Sha256, raw)
            .unwrap()
            .parents
    };
    let by_id: HashMap<ObjectId, Vec<ObjectId>> = pushed
        .commits
        .iter()
        .map(|(id, raw)| (*id, parents(raw)))
        .collect();
    let mut line = HashSet::new();
    let mut at = pushed.commits.last().map(|c| c.0);
    while let Some(id) = at {
        line.insert(id);
        at = by_id[&id].first().copied();
    }
    let paths: BTreeSet<_> = NAMES.iter().copied().map(path).collect();
    for (i, commit) in pushed.commits.iter().enumerate() {
        let now = crate::Clock::now(&*h.clock);
        for p in &paths {
            if h.svc.mode_for(p) == Mode::Exclusive {
                let until = now + chrono::Duration::hours(8);
                let (repo, alice) = (h.svc.repo(), super::user("alice"));
                h.store
                    .acquire_lock(repo, p, &alice, now, until, 100)
                    .await
                    .unwrap();
            }
        }
        let mut branch = "main".to_string();
        if !line.contains(&commit.0) {
            branch = format!("side{i}");
            let from = by_id[&commit.0][0].to_hex();
            h.svc
                .create_branch(&who("alice"), &branch, Some(&from))
                .await
                .unwrap();
        }
        let one = PushObjects {
            commits: vec![commit.clone()],
            trees: pushed.trees.clone(),
        };
        h.svc
            .push_commits_recorded(&who("alice"), &branch, one)
            .await
            .unwrap_or_else(|e| panic!("commit {i} {}: {e}", commit.0));
    }
}

pub async fn an_import_records_what_pushing_each_commit_records(store: Store) {
    for seed in 1..=25u64 {
        let here = |name: &str| {
            harness_on(
                store.clone(),
                Arc::new(MemoryObjectStore::new()),
                RepoId::new(format!("{name}{seed}")),
                RULES,
            )
        };
        let (whole, single) = (here("whole"), here("single"));
        let (pushed, nodes) = random_history(&whole, seed, false).await;
        random_history(&single, seed, false).await;
        push_one_by_one(&single, &pushed).await;
        whole
            .svc
            .push_commits_recorded(&who("alice"), "main", pushed)
            .await
            .unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        let commits: Vec<ObjectId> = nodes.iter().map(|n| n.0).collect();
        let (got, want) = (kept(&whole, &commits).await, kept(&single, &commits).await);
        assert_eq!(got, want, "seed {seed}");
    }
}

/// Both sides change files of their own and the merge takes both: nothing is left for the merge to record.
pub async fn a_clean_merge_in_an_import_records_no_revision(store: Store) {
    let h = harness(store);
    let (a, b) = (blob(&h, "a").await, blob(&h, "b").await);
    let mut files = Files::new();
    for name in [MAP, "Content/side.umap", "Source/a", "Source/main"] {
        set(&mut files, name, a);
    }
    let root = build(&files, None, "root", 1);
    let mut side = files.clone();
    for name in ["Content/side.umap", "Source/a", "Source/s"] {
        set(&mut side, name, b);
    }
    let side = build(&side, Some(root.id), "side", 2);
    set(&mut files, MAP, b);
    set(&mut files, "Source/main", b);
    let local = build(&files, Some(root.id), "main", 3);
    for name in ["Content/side.umap", "Source/a", "Source/s"] {
        set(&mut files, name, b);
    }
    let merge = build_merge(&files, vec![local.id, side.id], "merge side", 4);
    let pushed = objects(&[&root, &side, &local, &merge]);
    h.svc
        .push_commits_recorded(&who("alice"), "main", pushed)
        .await
        .unwrap();
    for (name, wanted) in [
        (MAP, vec!["root", "main"]),
        ("Content/side.umap", vec!["root", "side"]),
        ("Source/a", vec!["root", "side"]),
        ("Source/main", vec!["root", "main"]),
        ("Source/s", vec!["side"]),
    ] {
        let mut history = h.svc.history(&path(name)).await.unwrap();
        history.sort_by_key(|r| r.id);
        let mut made = Vec::new();
        for r in &history {
            made.push(super::said(&h.svc, r).await);
        }
        assert_eq!(made, wanted, "{name}");
    }
    verified(&h).await;
}

/// `merges` merges along a line of ten times as many commits, after a commit that removed `gone` files.
async fn after_a_clean_up(h: &Harness, gone: usize, merges: usize) -> PushObjects {
    let mut blobs = Vec::new();
    for i in 0..10 {
        blobs.push(blob(h, &format!("c{i}")).await);
    }
    let (mut parts, mut files) = (Parts::default(), Files::new());
    set(&mut files, "Source/kept", blobs[0]);
    let mut all = files.clone();
    for i in 0..gone {
        set(&mut all, &format!("Content/f{i}"), blobs[0]);
    }
    let root = parts.add(build(&all, None, "root", 0));
    set(&mut files, "Source/kept", blobs[1]);
    let mut tip = parts.add(build(&files, Some(root), "clean up", 1));
    for n in 0..merges {
        for i in 0..8 {
            set(&mut files, "Source/kept", blobs[2 + i]);
            tip = parts.add(build(&files, Some(tip), "c", 2));
        }
        let mut side = files.clone();
        set(&mut side, &format!("Side/{n}"), blobs[0]);
        let side = parts.add(build(&side, Some(tip), "side", 3));
        set(&mut files, "Source/kept", blobs[0]);
        let line = parts.add(build(&files, Some(tip), "line", 4));
        set(&mut files, &format!("Side/{n}"), blobs[0]);
        tip = parts.add(build_merge(&files, vec![line, side], "merge", 5));
    }
    parts.objects
}

/// Neither the store calls nor the time grow with the merges times the files, or the commits, behind each merge.
pub async fn an_import_costs_what_its_commits_change(store: Store) {
    let counting = super::counting::CountingStore::new(store);
    let mut calls = Vec::new();
    for (name, gone, merges) in [("small", 10, 2), ("large", 1_500, 100)] {
        let h = harness_on(
            counting.clone(),
            Arc::new(MemoryObjectStore::new()),
            RepoId::new(name),
            RULES,
        );
        let pushed = after_a_clean_up(&h, gone, merges).await;
        counting.take();
        let started = std::time::Instant::now();
        h.svc
            .push_commits_recorded(&who("alice"), "main", pushed)
            .await
            .unwrap();
        calls.push(counting.take());
        let took = started.elapsed();
        assert!(took.as_secs() < 30, "{name}: {took:?}");
    }
    assert_eq!(calls[0], calls[1]);
}

pub async fn an_import_over_a_limit_is_refused_and_the_message_names_it(store: Store) {
    let h = harness(store);
    let (a, b) = (blob(&h, "a").await, blob(&h, "b").await);
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", a);
    let mut parts = vec![build(&files, None, "root", 0)];
    let mut side = files.clone();
    set(&mut side, "Source/b.cpp", b);
    let side = build(&side, Some(parts[0].id), "side", 1);
    set(&mut files, "Source/b.cpp", b);
    let mut tip = parts[0].id;
    let mut merges = Vec::new();
    for n in 0..=crate::types::MAX_IMPORT_MERGES {
        let m = build_merge(
            &files,
            vec![tip, side.id],
            &format!("merge {n}"),
            2 + n as i64,
        );
        tip = m.id;
        merges.push(m);
    }
    parts.push(side);
    parts.extend(merges);
    let refs: Vec<&Built> = parts.iter().collect();
    let err = h
        .svc
        .push_commits_recorded(&who("alice"), "main", objects(&refs))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::PushTooLarge(_)), "{err}");
    let text = err.to_string();
    let (limit, got) = (
        crate::types::MAX_IMPORT_MERGES,
        crate::types::MAX_IMPORT_MERGES + 1,
    );
    assert!(
        text.contains(&limit.to_string()) && text.contains(&got.to_string()),
        "{text}"
    );
    assert_eq!(h.svc.head_of("main").await.unwrap(), None);
}

/// The entries of `h`'s repository as (action, path, detail), oldest first.
async fn trail(svc: &crate::RepoService) -> Vec<(String, Option<String>, String)> {
    let query = crate::AuditQuery {
        limit: 1000,
        ..Default::default()
    };
    let mut events = svc.audit(&query).await.unwrap();
    events.reverse();
    events
        .into_iter()
        .map(|e| {
            (
                format!("{:?}", e.action),
                e.path.map(|p| p.to_string()),
                e.detail,
            )
        })
        .collect()
}

/// `h`'s clock with another repository, contents of its own and `audit` for its log.
fn keeping_its_log(h: &Harness, repo: RepoId, meta: Store, audit: Audit) -> Harness {
    let objects = Arc::new(MemoryObjectStore::new());
    let svc = crate::RepoService::new(
        repo,
        crate::Rules::from_toml(RULES).unwrap(),
        meta,
        objects.clone(),
        audit,
        crate::RepoServiceContext {
            owner: crate::UserId::new("owner"),
            owner_id: crate::AccountId::new("uowner"),
            clock: h.clock.clone(),
            limit_events: Arc::new(crate::MemoryLimitEvents::new()),
        },
        crate::ServiceConfig::default(),
    );
    Harness {
        svc: Arc::new(svc),
        objects,
        ..again(h, "unused")
    }
}

/// `refuse` makes the log refuse a `policy_changed` entry and `mend` undoes that: the last entry of an import, so a
/// failure there must take the commits, the released lock and the entries before it along.
pub async fn an_import_lands_with_its_audit_entries_or_not_at_all(
    meta: Store,
    audit: Audit,
    refuse: impl Future<Output = ()>,
    mend: impl Future<Output = ()>,
) {
    let h = keeping_its_log(&harness(meta.clone()), RepoId::new("logged"), meta, audit);
    let held = path("Content/held.umap");
    h.svc
        .checkout(&held, &super::user("bob"), None)
        .await
        .unwrap();
    let mut files = Files::new();
    set(&mut files, MAP, blob(&h, "a").await);
    set(&mut files, POLICY, blob(&h, OPEN).await);
    let root = build(&files, None, "root", 1);
    let before = trail(&h.svc).await;
    let alice = who("alice");
    let push = || {
        h.svc
            .push_commits_recorded(&alice, "main", objects(&[&root]))
    };
    refuse.await;
    push().await.unwrap_err();
    assert_eq!(h.svc.head_of("main").await.unwrap(), None);
    assert_eq!(h.svc.locks().await.unwrap().len(), 1);
    assert_eq!(h.svc.mode_for(&held), Mode::Exclusive);
    assert_eq!(trail(&h.svc).await, before);
    mend.await;
    let pushed = push().await.unwrap();
    let released: Vec<_> = pushed.released_locks.iter().map(|l| &l.path).collect();
    assert_eq!(released, [&held]);
    assert!(h.svc.locks().await.unwrap().is_empty());
    let entries = trail(&h.svc).await;
    let last: Vec<_> = entries[entries.len() - 2..]
        .iter()
        .map(|e| e.2.as_str())
        .collect();
    let r1 = super::policy_named(&h.svc, 1).await;
    let wanted = [
        "released bob's lock: now shared by policy",
        &format!("{r1} applied by the first push; 1 lock(s) released"),
    ];
    assert_eq!(last, wanted);
}

/// `refuse` makes the log refuse the entries of lock changes and `mend` undoes that: each change must then leave its lock
/// as it was, and once mended each writes its entry with the change.
pub async fn a_lock_change_lands_with_its_audit_entry_or_not_at_all(
    meta: Store,
    audit: Audit,
    refuse: impl AsyncFn(),
    mend: impl AsyncFn(),
) {
    let h = keeping_its_log(&harness(meta.clone()), RepoId::new("locked"), meta, audit);
    let held = path("Content/held.umap");
    let (bob, maya) = (super::user("bob"), super::user("maya"));
    let before = trail(&h.svc).await;

    refuse().await;
    h.svc.checkout(&held, &bob, None).await.unwrap_err();
    assert!(h.svc.locks().await.unwrap().is_empty());
    assert_eq!(trail(&h.svc).await, before);
    mend().await;

    let lock = h.svc.checkout(&held, &bob, None).await.unwrap();
    let entries = trail(&h.svc).await;
    assert_eq!(entries.len(), before.len() + 1);
    refuse().await;
    h.clock.advance(chrono::Duration::minutes(5));
    h.svc.renew(&[], &bob).await.unwrap_err();
    h.svc.release(&held, &bob).await.unwrap_err();
    h.svc.force_unlock(&held, &maya, "away").await.unwrap_err();
    assert_eq!(h.svc.lock_of(&held).await.unwrap(), Some(lock));
    assert_eq!(trail(&h.svc).await, entries);
    mend().await;

    h.svc.renew(&[], &bob).await.unwrap();
    h.svc.release(&held, &bob).await.unwrap();
    h.svc.checkout(&held, &bob, None).await.unwrap();
    h.svc.force_unlock(&held, &maya, "away").await.unwrap();
    assert!(h.svc.locks().await.unwrap().is_empty());
    let actions: Vec<_> = trail(&h.svc).await[entries.len()..]
        .iter()
        .map(|e| e.0.clone())
        .collect();
    assert_eq!(
        actions,
        [
            "Known(Checkout)",
            "Known(Release)",
            "Known(Checkout)",
            "Known(ForceUnlock)"
        ]
    );
}

/// A store that keeps the audit log writes a push's entries with the push, the same ones another log gets.
pub async fn a_push_audits_in_its_own_transaction(meta: Store, audit: Audit) {
    let apart = harness(meta.clone());
    let g = history(&apart).await;
    apart
        .svc
        .push_commits_recorded(&who("alice"), "main", objects(&g.all()))
        .await
        .unwrap();

    let together = RepoId::new("together");
    let h = keeping_its_log(&apart, together.clone(), meta, audit);
    let g = history(&h).await;
    h.svc
        .push_commits_recorded(&who("alice"), "main", objects(&g.all()))
        .await
        .unwrap();
    let (want, got) = (trail(&apart.svc).await, trail(&h.svc).await);
    assert!(want.len() > 5, "{want:?}");
    assert_eq!(got, want);
    let mut events = h
        .svc
        .audit(&crate::AuditQuery {
            limit: 1000,
            ..Default::default()
        })
        .await
        .unwrap();
    events.reverse();
    assert!(crate::integrity::verify_audit(&crate::AuditScope::Repo(together), &events).is_empty());
}

/// A message is held once for its commit, so the longest on commits that change the most files is taken; long paths are
/// bound, counted for each change.
pub async fn an_import_is_bound_in_its_paths_and_not_its_messages(store: Store) {
    let h = harness(store);
    let (a, b) = (blob(&h, "a").await, blob(&h, "b").await);
    let message = "m".repeat(64 * 1024);
    let mut parts = Parts::default();
    let mut tip = None;
    for n in 0..crate::types::MAX_IMPORT_CHANGES / crate::MAX_COMMIT_CHANGES {
        let mut files = Files::new();
        for i in 0..crate::MAX_COMMIT_CHANGES {
            set(&mut files, &format!("Source/f{i:05}"), [a, b][n % 2]);
        }
        tip = Some(parts.add(build(&files, tip, &message, n as i64)));
    }
    let pushed = h
        .svc
        .push_commits_recorded(&who("alice"), "main", parts.objects)
        .await
        .unwrap();
    assert_eq!(pushed.made, crate::types::MAX_IMPORT_CHANGES);

    let h = again(&h, "paths");
    let a = blob(&h, "a").await;
    let folder = vec!["n".repeat(250); 15].join("/");
    let long = folder.len() + 8;
    let mut files = Files::new();
    for i in 0..=crate::types::MAX_IMPORT_PATH_BYTES / long {
        set(&mut files, &format!("{folder}/f{i:06}"), a);
    }
    let root = build(&files, None, "m", 2);
    let err = h
        .svc
        .push_commits_recorded(&who("alice"), "main", objects(&[&root]))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::PushTooLarge(_)), "{err}");
    let limit = crate::types::MAX_IMPORT_PATH_BYTES.to_string();
    assert!(err.to_string().contains(&limit), "{err}");
    assert_eq!(h.svc.head_of("main").await.unwrap(), None);
}

/// An import for a service whose owner has a storage cap, ready to push. The repository is `name` and its owner
/// `alice-<name>`, so callers sharing a database share no lock key.
pub async fn a_capped_import(
    store: Store,
    audit: Audit,
    name: &str,
) -> (Arc<crate::RepoService>, PushObjects) {
    let (svc, import, _) = an_import_and_a_push(store, audit, name).await;
    (svc, import)
}

/// As [`a_capped_import`], with a push to make after it.
pub async fn an_import_and_a_push(
    store: Store,
    audit: Audit,
    name: &str,
) -> (Arc<crate::RepoService>, PushObjects, PushObjects) {
    let owner = format!("alice-{name}");
    store
        .create_repo(super::repo_record(name, &owner, name))
        .await
        .unwrap();
    let h = harness(store.clone());
    let h = keeping_its_log(&h, RepoId::new(name), store, audit);
    let svc = Arc::into_inner(h.svc).expect("one holder");
    let cap = Arc::new(super::FixedCap(Some(1 << 40)));
    let svc = Arc::new(svc.with_storage_caps(super::user(&owner), cap));
    let mut files = Files::new();
    let mut parts = Parts::default();
    let mut tip = None;
    for i in 0..30 {
        set(
            &mut files,
            &format!("Source/f{i}"),
            svc.upload_blob(format!("c{i}").into_bytes()).await.unwrap(),
        );
        tip = Some(parts.add(build(&files, tip, "c", i)));
    }
    let more = svc.upload_blob(b"more".to_vec()).await.unwrap();
    set(&mut files, "Source/more", more);
    let mut push = Parts::default();
    push.add(build(&files, tip, "more", 30));
    (svc, parts.objects, push.objects)
}

/// A repository whose last server still enforced its removed policy file: `note` lists it as the upgrade does.
pub async fn a_removed_policy_is_settled_once_at_upgrade(
    meta: Store,
    access_store: super::Access,
    audit: Audit,
    note: impl AsyncFn(),
) {
    let clock = Arc::new(crate::ManualClock::new(chrono::DateTime::UNIX_EPOCH));
    let contents = Arc::new(MemoryObjectStore::new());
    let alice = crate::Identity {
        user: super::user("alice"),
        credential: crate::Credential::Session,
    };
    access_store
        .ensure_user(&alice.user, chrono::DateTime::UNIX_EPOCH)
        .await
        .unwrap();
    let with_log = |audit: Audit| {
        let events = Arc::new(crate::MemoryLimitEvents::new());
        let access = crate::AccessService::new(access_store.clone(), clock.clone(), events);
        crate::Repositories::new(
            meta.clone(),
            contents.clone(),
            audit,
            Arc::new(access.with_registry(meta.clone())),
            clock.clone(),
            crate::Rules::from_toml(RULES).unwrap(),
        )
    };
    let copy = || with_log(audit.clone());
    let repos = copy();
    let (art, map) = (path("Art/x"), path(MAP));
    let h = harness_on(meta.clone(), contents.clone(), RepoId::new("unused"), RULES);
    let content = blob(&h, "content").await;
    for (name, removed) in [("removed", true), ("kept", false)] {
        let record = repos
            .create(&alice, &alice.user, name, None, None)
            .await
            .unwrap();
        let svc = repos.open("alice", name).await.unwrap().service;
        svc.upload_blob(b"content".to_vec()).await.unwrap();
        let policy = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Art/\"]\n";
        let policy = svc.upload_blob(policy.into()).await.unwrap();
        let mut files = Files::new();
        for name in ["Art/x", MAP, "Source/a"] {
            set(&mut files, name, content);
        }
        set(&mut files, POLICY, policy);
        let mut tip = build(&files, None, "with a policy", 1);
        let mut pushed = objects(&[&tip]);
        if removed {
            files.remove(POLICY);
            tip = build(&files, Some(tip.id), "policy removed", 2);
            let more = objects(&[&tip]);
            pushed.commits.extend(more.commits);
            pushed.trees.extend(more.trees);
        }
        svc.push_commits(&who("alice"), "main", pushed)
            .await
            .unwrap();
        // Taken while the removed file still made the folder exclusive.
        let now = chrono::DateTime::UNIX_EPOCH;
        let until = now + chrono::Duration::hours(8);
        meta.acquire_lock(&record.id, &art, &super::user("bob"), now, until, 10)
            .await
            .unwrap();
    }
    note().await;

    let before = trail(&repos.open("alice", "removed").await.unwrap().service).await;
    let upgraded = copy();
    assert_eq!(upgraded.settle_removed_policies().await.unwrap(), 1);
    let svc = upgraded.open("alice", "removed").await.unwrap().service;
    assert_eq!(svc.mode_for(&art), Mode::Shared);
    assert_eq!(svc.mode_for(&map), Mode::Exclusive);
    assert!(
        svc.locks().await.unwrap().is_empty(),
        "bob's lock is released"
    );
    let converted = svc.head(&map).await.unwrap().unwrap();
    assert_eq!(
        super::said(&svc, &converted).await,
        format!(
            "Convert to exclusive: policy {}",
            super::policy_named(&svc, 2).await
        )
    );
    let after = trail(&svc).await;
    let made: Vec<_> = after[before.len()..]
        .iter()
        .map(|(action, path, _)| (action.as_str(), path.as_deref().unwrap_or_default()))
        .collect();
    let wanted = [
        ("ForceUnlock", "Art/x"),
        ("ModeConverted", "Art/x"),
        ("ModeConverted", MAP),
        ("PolicyChanged", POLICY),
    ];
    assert_eq!(
        made,
        wanted
            .map(|(a, p)| (format!("Known({a})"), p))
            .each_ref()
            .map(|(a, p)| (a.as_str(), *p))
    );
    let kept = upgraded.open("alice", "kept").await.unwrap().service;
    assert_eq!(kept.locks().await.unwrap().len(), 1);

    for again in [&upgraded, &copy()] {
        assert_eq!(again.settle_removed_policies().await.unwrap(), 0);
    }
    assert_eq!(trail(&svc).await, after);
    assert_eq!(svc.head(&map).await.unwrap().unwrap().id, converted.id);

    // Cut short before the repository was taken off the list, it converts and releases nothing twice.
    note().await;
    copy().settle_removed_policies().await.unwrap();
    assert_eq!(svc.head(&map).await.unwrap().unwrap().id, converted.id);

    // A policy file committed before the step ran, or entries a cut-short run made, leave one set of entries.
    let policy = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Art/\"]\n";
    let mut pending = Vec::new();
    for name in ["late", "cut", "side"] {
        let record = repos
            .create(&alice, &alice.user, name, None, None)
            .await
            .unwrap();
        let svc = repos.open("alice", name).await.unwrap().service;
        svc.upload_blob(b"content".to_vec()).await.unwrap();
        let policy = svc.upload_blob(policy.into()).await.unwrap();
        let mut files = Files::new();
        for file in ["Art/x", MAP] {
            set(&mut files, file, content);
        }
        set(&mut files, POLICY, policy);
        let first = build(&files, None, "with a policy", 1);
        files.remove(POLICY);
        let removed = build(&files, Some(first.id), "policy removed", 2);
        let mut pushed = objects(&[&first]);
        let more = objects(&[&removed]);
        pushed.commits.extend(more.commits);
        pushed.trees.extend(more.trees);
        svc.push_commits(&who("alice"), "main", pushed)
            .await
            .unwrap();
        if name == "late" {
            // A version only a branch holds, made while the removed file kept the map shared.
            let other = svc.upload_blob(b"other".to_vec()).await.unwrap();
            let mut held = files.clone();
            set(&mut held, POLICY, policy);
            set(&mut held, MAP, other);
            let branch = build(&held, Some(first.id), "on a branch", 3);
            svc.push_commits(&who("alice"), "feature", objects(&[&branch]))
                .await
                .unwrap();
        }
        if name == "side" {
            // A later removal on a branch is not the default branch's.
            set(&mut files, "Source/b", content);
            let side = build(&files, Some(first.id), "removed on a branch", 3);
            let (now, until) = (
                chrono::DateTime::UNIX_EPOCH,
                chrono::DateTime::UNIX_EPOCH + chrono::Duration::hours(8),
            );
            meta.acquire_lock(
                &record.id,
                &path(POLICY),
                &super::user("alice"),
                now,
                until,
                10,
            )
            .await
            .unwrap();
            svc.push_commits(&who("alice"), "feature", objects(&[&side]))
                .await
                .unwrap();
            files.remove("Source/b");
        }
        let now = chrono::DateTime::UNIX_EPOCH;
        let until = now + chrono::Duration::hours(8);
        meta.acquire_lock(&record.id, &art, &super::user("bob"), now, until, 10)
            .await
            .unwrap();
        pending.push((record.id.clone(), removed.id, files.clone()));
    }
    note().await;
    let (late_id, late_tip, mut files) = pending.remove(0);
    let (cut_id, ..) = pending.remove(0);
    let (side_id, ..) = pending.remove(0);
    let svc = repos.open("alice", "late").await.unwrap().service;
    // A server from before the upgrade still enforces r1 when r3 is pushed.
    svc.enforce_policy(RevisionId(1)).await.unwrap();
    let only = svc
        .upload_blob(
            b"[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Art/\", \"Content/\"]\n"
                .to_vec(),
        )
        .await
        .unwrap();
    set(&mut files, POLICY, only);
    let back = build(&files, Some(late_tip), "policy again", 3);
    svc.push_commits(&who("alice"), "main", objects(&[&back]))
        .await
        .unwrap();
    // The map's head is exclusive since the removal, and r3 already called the branch's version stranded.
    let edited = svc.upload_blob(b"edited".to_vec()).await.unwrap();
    set(&mut files, MAP, edited);
    let tip = svc.head_of("main").await.unwrap().unwrap();
    let edit = build(&files, Some(tip), "edit the map", 4);
    let now = chrono::DateTime::UNIX_EPOCH;
    meta.acquire_lock(
        &late_id,
        &map,
        &super::user("alice"),
        now,
        now + chrono::Duration::hours(8),
        10,
    )
    .await
    .unwrap();
    svc.push_commits(&who("alice"), "main", objects(&[&edit]))
        .await
        .unwrap();
    let edited = svc.head(&map).await.unwrap().unwrap();
    let upgrade = |action| crate::AuditQuery {
        actor: Some(crate::UserId::new(crate::POLICY_UPGRADE_ACTOR)),
        action: Some(action),
        limit: 100,
        ..Default::default()
    };
    let cut = repos.open("alice", "cut").await.unwrap().service;
    let cut_r2 = super::policy_named(&cut, 2).await;
    // The entries of a step cut short after its first two, before it released bob's lock.
    let scope = crate::AuditScope::Repo(cut_id.clone());
    for (action, detail) in [
        (
            crate::AuditAction::ForceUnlock,
            format!("released bob's lock: now shared by policy {cut_r2}"),
        ),
        (
            crate::AuditAction::ModeConverted,
            format!("exclusive -> shared by policy {cut_r2}"),
        ),
    ] {
        let event = crate::NewAuditEvent {
            at: chrono::DateTime::UNIX_EPOCH,
            actor: crate::UserId::new(crate::POLICY_UPGRADE_ACTOR),
            acting_admin: None,
            action,
            path: Some(art.clone()),
            detail,
            times: Default::default(),
        };
        audit.record(&scope, event).await.unwrap();
    }
    assert_eq!(copy().settle_removed_policies().await.unwrap(), 3);
    let any = |action| crate::AuditQuery {
        action: Some(action),
        limit: 100,
        ..Default::default()
    };
    for (name, id) in [("late", &late_id), ("cut", &cut_id), ("side", &side_id)] {
        let svc = repos.open("alice", name).await.unwrap().service;
        let changed = svc
            .audit(&upgrade(crate::AuditAction::PolicyChanged))
            .await
            .unwrap();
        assert_eq!(changed.len(), 1, "{name}");
        let r2 = super::policy_named(&svc, 2).await;
        let applied = format!("{r2} applied");
        assert!(changed[0].detail.starts_with(&applied), "{name}");
        let all = svc
            .audit(&any(crate::AuditAction::ModeConverted))
            .await
            .unwrap();
        let mut each = HashSet::new();
        for e in &all {
            let (_, rest) = e.detail.split_once(" by policy ").unwrap();
            let policy = rest.split(|c: char| !c.is_ascii_hexdigit()).next().unwrap();
            assert!(each.insert((&e.path, policy)), "{name}: {all:?}");
        }
        let released = svc
            .audit(&upgrade(crate::AuditAction::ForceUnlock))
            .await
            .unwrap();
        let locks = meta
            .list_locks(id, chrono::DateTime::UNIX_EPOCH)
            .await
            .unwrap();
        let held = locks.iter().any(|l| l.path == art);
        assert_eq!(held, name == "late", "{name}: {locks:?}");
        assert_eq!(released.len(), usize::from(!held), "{name}: {released:?}");
        let count = format!("{r2} applied; {} lock(s) released", released.len());
        assert!(changed[0].detail.starts_with(&count), "{name}: {changed:?}");
        let converted = svc
            .audit(&upgrade(crate::AuditAction::ModeConverted))
            .await
            .unwrap();
        let distinct: HashSet<_> = converted.iter().map(|e| (&e.path, &e.detail)).collect();
        assert_eq!(distinct.len(), converted.len(), "{name}: {converted:?}");
        let on_map = converted.iter().filter(|e| e.path.as_ref() == Some(&map));
        assert_eq!(on_map.count(), 1, "{name}: {converted:?}");
        if name == "late" {
            let ended = converted
                .iter()
                .filter(|e| {
                    let ended = format!("exclusive -> shared by policy {r2}");
                    e.detail.starts_with(&ended)
                })
                .count();
            assert_eq!(ended, 1, "{name}: {converted:?}");
            assert_eq!(
                changed[0].detail,
                format!(
                    "{r2} applied; 0 lock(s) released, 1 path(s) to shared, 0 to exclusive, 0 stranded version(s)"
                )
            );
            assert_eq!(svc.head(&map).await.unwrap().unwrap().id, edited.id);
            let stranded = svc
                .audit(&any(crate::AuditAction::VersionStranded))
                .await
                .unwrap();
            assert_eq!(stranded.len(), 1, "{stranded:?}");
            // Oldest first, each path's last conversion entry names the mode in force.
            let mut all = all.clone();
            all.reverse();
            let mut last = HashMap::new();
            for e in &all {
                last.insert(e.path.clone().unwrap(), e.detail.clone());
            }
            for (path, detail) in &last {
                let to = match svc.mode_for(path) {
                    Mode::Exclusive => "-> exclusive by",
                    Mode::Shared => "-> shared by",
                };
                assert!(detail.contains(to), "{path}: {all:?}");
            }
            let r3 = super::policy_named(&svc, 3).await;
            let back = format!("shared -> exclusive by policy {r3}");
            assert_eq!(last[&art], back, "{all:?}");
        }
    }
    assert_eq!(copy().settle_removed_policies().await.unwrap(), 0);

    // Runs that die at an entry, before or after releasing a lock or converting, leave one set and a complete summary.
    let record = repos
        .create(&alice, &alice.user, "died", None, None)
        .await
        .unwrap();
    let svc = repos.open("alice", "died").await.unwrap().service;
    svc.upload_blob(b"content".to_vec()).await.unwrap();
    let policy = svc.upload_blob(policy.into()).await.unwrap();
    let mut files = Files::new();
    for file in ["Art/x", MAP] {
        set(&mut files, file, content);
    }
    set(&mut files, POLICY, policy);
    let first = build(&files, None, "with a policy", 1);
    files.remove(POLICY);
    let removed = build(&files, Some(first.id), "policy removed", 2);
    let mut pushed = objects(&[&first]);
    let more = objects(&[&removed]);
    pushed.commits.extend(more.commits);
    pushed.trees.extend(more.trees);
    svc.push_commits(&who("alice"), "main", pushed)
        .await
        .unwrap();
    let now = chrono::DateTime::UNIX_EPOCH;
    meta.acquire_lock(
        &record.id,
        &art,
        &super::user("bob"),
        now,
        now + chrono::Duration::hours(8),
        10,
    )
    .await
    .unwrap();
    note().await;
    let refused = Arc::new(std::sync::Mutex::new(None));
    let refusing = with_log(Arc::new(Refusing {
        log: audit.clone(),
        refused: refused.clone(),
    }));
    let held = async || {
        let locks = meta.list_locks(&record.id, now).await.unwrap();
        locks.iter().any(|l| l.path == art)
    };
    for (action, kept) in [
        (crate::AuditAction::ForceUnlock, true),
        (crate::AuditAction::ModeConverted, false),
        (crate::AuditAction::PolicyChanged, false),
    ] {
        // A store that keeps the log writes the release's entry with it, which a wrapper cannot refuse.
        if kept && std::ptr::addr_eq(Arc::as_ptr(&meta), Arc::as_ptr(&audit)) {
            continue;
        }
        *refused.lock().unwrap() = Some(action);
        assert_eq!(refusing.settle_removed_policies().await.unwrap(), 0);
        assert_eq!(held().await, kept, "{action:?}");
    }
    assert_eq!(copy().settle_removed_policies().await.unwrap(), 1);
    let svc = &svc;
    let entries = |action| async move {
        svc.audit(&upgrade(action))
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.detail)
            .collect::<Vec<_>>()
    };
    let r2 = super::policy_named(svc, 2).await;
    assert_eq!(
        entries(crate::AuditAction::ForceUnlock).await,
        [format!("released bob's lock: now shared by policy {r2}")]
    );
    assert_eq!(entries(crate::AuditAction::ModeConverted).await.len(), 2);
    let changed = entries(crate::AuditAction::PolicyChanged).await;
    assert_eq!(
        changed,
        [format!(
            "{r2} applied; 1 lock(s) released, 1 path(s) to shared, 1 to exclusive, 0 stranded version(s)"
        )]
    );
}

/// A log that refuses entries of one action while it is set.
struct Refusing {
    log: Audit,
    refused: Arc<std::sync::Mutex<Option<crate::AuditAction>>>,
}

impl Refusing {
    fn check(&self, events: &[crate::NewAuditEvent]) -> crate::Result<()> {
        let refused = *self.refused.lock().unwrap();
        match events.iter().any(|e| Some(e.action) == refused) {
            true => Err(PynError::Storage("refused".into())),
            false => Ok(()),
        }
    }
}

#[async_trait::async_trait]
impl crate::AuditStore for Refusing {
    fn inner(&self) -> Option<&dyn crate::AuditStore> {
        Some(self.log.as_ref())
    }

    async fn record(
        &self,
        scope: &crate::AuditScope,
        event: crate::NewAuditEvent,
    ) -> crate::Result<()> {
        self.check(std::slice::from_ref(&event))?;
        self.log.record(scope, event).await
    }

    async fn record_all(
        &self,
        scope: &crate::AuditScope,
        events: Vec<crate::NewAuditEvent>,
    ) -> crate::Result<()> {
        self.check(&events)?;
        self.log.record_all(scope, events).await
    }

    async fn list(
        &self,
        scope: &crate::AuditScope,
        query: &crate::AuditQuery,
    ) -> crate::Result<Vec<crate::AuditEvent>> {
        self.log.list(scope, query).await
    }

    async fn list_across(
        &self,
        scopes: &[crate::AuditScope],
        query: &crate::AuditQuery,
    ) -> crate::Result<Vec<(crate::AuditScope, crate::AuditEvent)>> {
        self.log.list_across(scopes, query).await
    }

    async fn actor_appears(&self, actor: &crate::UserId) -> crate::Result<bool> {
        self.log.actor_appears(actor).await
    }
}

/// pyn#2495: the start and the sweep apply what a repository's policy file owes and nothing twice. `note` runs the backfill
/// of the applied marks as an upgrade does; `unmark` takes one repository's mark away.
pub async fn the_sweep_applies_a_pending_policy_change_once(
    meta: Store,
    access_store: super::Access,
    audit: Audit,
    note: impl AsyncFn(),
    unmark: impl AsyncFn(&RepoId),
) {
    let clock = Arc::new(crate::ManualClock::new(chrono::DateTime::UNIX_EPOCH));
    let contents = Arc::new(MemoryObjectStore::new());
    let alice = crate::Identity {
        user: super::user("alice"),
        credential: crate::Credential::Session,
    };
    access_store
        .ensure_user(&alice.user, chrono::DateTime::UNIX_EPOCH)
        .await
        .unwrap();
    let copy_on = |meta: Store| {
        let events = Arc::new(crate::MemoryLimitEvents::new());
        let access = crate::AccessService::new(access_store.clone(), clock.clone(), events);
        crate::Repositories::new(
            meta.clone(),
            contents.clone(),
            audit.clone(),
            Arc::new(access.with_registry(meta)),
            clock.clone(),
            crate::Rules::from_toml(RULES).unwrap(),
        )
    };
    let copy = || copy_on(meta.clone());
    let repos = copy();
    let h = harness_on(meta.clone(), contents.clone(), RepoId::new("unused"), RULES);
    let content = blob(&h, "content").await;
    let policy = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Art/\"]\n";
    let mut ids = Vec::new();
    for (name, removed) in [("owed", false), ("gone", true), ("other", false)] {
        let record = repos
            .create(&alice, &alice.user, name, None, None)
            .await
            .unwrap();
        ids.push(record.id);
        let svc = repos.open("alice", name).await.unwrap().service;
        svc.upload_blob(b"content".to_vec()).await.unwrap();
        let policy = svc.upload_blob(policy.into()).await.unwrap();
        let mut files = Files::new();
        for file in ["Art/x", "Source/a"] {
            set(&mut files, file, content);
        }
        set(&mut files, POLICY, policy);
        let mut tip = build(&files, None, "with a policy", 1);
        let mut pushed = objects(&[&tip]);
        if removed {
            files.remove(POLICY);
            tip = build(&files, Some(tip.id), "policy removed", 2);
            let more = objects(&[&tip]);
            pushed.commits.extend(more.commits);
            pushed.trees.extend(more.trees);
        }
        svc.push_commits(&who("alice"), "main", pushed)
            .await
            .unwrap();
    }
    let (owed, gone, other) = (ids[0].clone(), ids[1].clone(), ids[2].clone());
    let head = path(POLICY);
    let owed_svc = repos.open("alice", "owed").await.unwrap().service;
    let policy_rev = owed_svc.head(&head).await.unwrap().unwrap().commit;
    let r1 = super::policy_named(&owed_svc, 1).await;
    assert_eq!(meta.applied_policy(&owed).await.unwrap(), Some(policy_rev));

    // Upgraded from a store without marks: a repository holding a policy file has it applied, a removed one owes the
    // removal's own step instead.
    note().await;
    assert_eq!(meta.applied_policy(&owed).await.unwrap(), Some(policy_rev));
    assert_eq!(meta.applied_policy(&gone).await.unwrap(), None);
    assert_eq!(copy().settle_pending_policies().await.unwrap(), 0);
    assert!(meta.pending_policies(10, &[]).await.unwrap().is_empty());

    unmark(&owed).await;
    assert_eq!(
        meta.pending_policies(10, &[]).await.unwrap(),
        std::slice::from_ref(&owed)
    );
    let art = path("Art/x");
    let history = || async { meta.history(&owed, &art, None).await.unwrap().len() };
    let first = history().await;
    for start in [copy(), copy()] {
        let swept = start.settle_pending_policies().await.unwrap();
        assert!(swept <= 1);
    }
    assert_eq!(meta.applied_policy(&owed).await.unwrap(), Some(policy_rev));
    assert!(meta.pending_policies(10, &[]).await.unwrap().is_empty());
    let after = trail(&owed_svc).await;
    let count = |what: &str| after.iter().filter(|(_, _, d)| d.contains(what)).count();
    assert_eq!(count(&format!("{r1} applied;")), 1, "{after:?}");
    let became = format!("shared -> exclusive by policy {r1}");
    assert_eq!(count(&became), 1, "{after:?}");
    assert_eq!(history().await, first + 1, "one conversion revision");
    let query = crate::AuditQuery {
        action: Some(crate::AuditAction::PolicyChanged),
        limit: 10,
        ..Default::default()
    };
    let applied = owed_svc.audit(&query).await.unwrap().remove(0);
    assert_eq!(applied.actor, super::user("alice"), "{applied:?}");
    assert_eq!(copy().settle_pending_policies().await.unwrap(), 0);

    // A repository whose record or policy cannot be read leaves the others to the same pass.
    let hooked = super::HookedMeta::over(meta.clone());
    let faulty: Store = hooked.clone();
    for fault in [super::Fault::Record, super::Fault::Policy] {
        unmark(&owed).await;
        unmark(&other).await;
        let except = std::slice::from_ref(&owed);
        assert_eq!(
            meta.pending_policies(10, except).await.unwrap(),
            std::slice::from_ref(&other)
        );
        hooked.fail(Some((owed.clone(), fault.clone())));
        let swept = copy_on(faulty.clone()).settle_pending_policies().await;
        assert!(matches!(swept, Ok(1)), "{fault:?}: {swept:?}");
        assert_eq!(meta.pending_policies(10, &[]).await.unwrap(), except);
        hooked.fail(None);
        let swept = copy_on(faulty.clone()).settle_pending_policies().await;
        assert!(matches!(swept, Ok(1)), "{fault:?} over: {swept:?}");
    }
}
