//! A path's log as `git log -- <path>` simplifies history, plus the commits holding an exclusive revision of it; the
//! expected lists were recorded by running git on the same graphs.

use super::checkin;
use super::push::{Built, Files, build, build_merge, set};
use super::push_merge::push;
use super::{Harness, Store, blob, harness, path, put_on, who};
use crate::{CommitFilter, ObjectId};
use std::collections::HashMap;

const NAMES: [&str; 7] = ["a", "b", "c", "d", "e", "p", "g"];

async fn files(h: &Harness, held: &[(&str, &str)]) -> Files {
    let mut out = Files::new();
    for (name, text) in held {
        let id = blob(h, &format!("{name}{text}")).await;
        set(&mut out, &format!("Source/{name}.cpp"), id);
    }
    out
}

/// Every file at 1 except the `changed` ones, which are at 2.
async fn at(h: &Harness, changed: &[&str], gone: &[&str]) -> Files {
    let held: Vec<(&str, &str)> = NAMES
        .iter()
        .filter(|n| !gone.contains(n) && (**n != "g" || changed.contains(&"g")))
        .map(|n| (*n, if changed.contains(n) { "2" } else { "1" }))
        .collect();
    files(h, &held).await
}

/// Two lines of work joined by a merge each time: a side that is taken, one the merge drops (`-s ours`), one that
/// makes the same change as the main line, and a deletion that a stale side merges over.
async fn merged_history(h: &Harness) {
    let mut n = 0;
    let mut next = || {
        n += 1;
        n
    };
    let base_files = at(h, &[], &["g"]).await;
    let base = build(&base_files, None, "base", next());
    push(h, "alice", &[&base]).await.unwrap();
    let side = |f: Files, parent: &Built, name: &str, n: i64| build(&f, Some(parent.id), name, n);

    let s1 = side(at(h, &["a"], &["g"]).await, &base, "S1", next());
    let m1 = side(at(h, &["b"], &["g"]).await, &base, "m1", next());
    let merge1 = build_merge(
        &at(h, &["a", "b"], &["g"]).await,
        vec![m1.id, s1.id],
        "M",
        next(),
    );
    push(h, "alice", &[&s1, &m1, &merge1]).await.unwrap();

    let s2 = side(at(h, &["a", "b", "c"], &["g"]).await, &merge1, "S2", next());
    let m2 = side(at(h, &["a", "b", "d"], &["g"]).await, &merge1, "m2", next());
    let ours = build_merge(
        &at(h, &["a", "b", "d"], &["g"]).await,
        vec![m2.id, s2.id],
        "O",
        next(),
    );
    push(h, "alice", &[&s2, &m2, &ours]).await.unwrap();

    let ed = at(h, &["a", "b", "d", "e"], &["g"]).await;
    let s3 = side(ed.clone(), &ours, "S3", next());
    let m3 = side(ed.clone(), &ours, "m3", next());
    let same = build_merge(&ed, vec![m3.id, s3.id], "N", next());
    push(h, "alice", &[&s3, &m3, &same]).await.unwrap();

    let t = side(
        at(h, &["a", "b", "d", "e", "g"], &[]).await,
        &same,
        "T",
        next(),
    );
    let m4 = side(
        at(h, &["a", "b", "d", "e"], &["p", "g"]).await,
        &same,
        "m4",
        next(),
    );
    let stale = build_merge(
        &at(h, &["a", "b", "d", "e", "g"], &["p"]).await,
        vec![m4.id, t.id],
        "Q",
        next(),
    );
    push(h, "alice", &[&t, &m4, &stale]).await.unwrap();
}

async fn log(h: &Harness, p: &str, limit: Option<usize>) -> Vec<String> {
    let f = CommitFilter {
        path: Some(path(p)),
        ..CommitFilter::default()
    };
    let (mut out, mut before) = (Vec::new(), None);
    loop {
        let page = h
            .svc
            .commits_filtered("main", None, &f, before.as_ref(), limit)
            .await
            .unwrap();
        out.extend(page.commits.iter().map(|c| c.message.trim().to_string()));
        match page.next {
            Some(next) if limit.is_some() => before = Some(next),
            _ => return out,
        }
    }
}

pub async fn a_path_log_follows_git_through_merges_and_deletions(store: Store) {
    let h = harness(store);
    merged_history(&h).await;
    let want = [
        ("Source/a.cpp", "S1 base"),
        ("Source/b.cpp", "m1 base"),
        ("Source/c.cpp", "base"),
        ("Source/d.cpp", "m2 base"),
        ("Source/e.cpp", "m3 base"),
        ("Source/p.cpp", "m4 base"),
        ("Source/g.cpp", "T"),
        ("Source", "Q m4 T m3 m2 M m1 S1 base"),
        ("Source/none.cpp", ""),
    ];
    for (p, list) in want {
        let list: Vec<&str> = list.split_whitespace().collect();
        assert_eq!(log(&h, p, None).await, list, "{p}");
        assert_eq!(log(&h, p, Some(1)).await, list, "{p} a commit at a time");
        assert_eq!(log(&h, p, Some(2)).await, list, "{p} two at a time");
    }
}

/// A merge whose folder equals the second parent's: each file follows the first parent that holds the same entry.
pub async fn a_path_log_follows_a_merge_whose_folder_equals_the_second_parents(store: Store) {
    let h = harness(store);
    let both = async |a: &str, b: &str| {
        let mut out = Files::new();
        set(&mut out, "Source/a", blob(&h, a).await);
        set(&mut out, "Source/b", blob(&h, b).await);
        out
    };
    let base = build(&both("a1", "b1").await, None, "base", 1);
    let m = build(&both("a2", "b1").await, Some(base.id), "m", 2);
    let s = build(&both("a2", "b2").await, Some(base.id), "s", 3);
    let merge = build_merge(&both("a2", "b2").await, vec![m.id, s.id], "merge", 4);
    push(&h, "alice", &[&base, &m, &s, &merge]).await.unwrap();
    for (p, list) in [
        ("Source/a", "m base"),
        ("Source/b", "s base"),
        ("Source", "s base"),
    ] {
        let list: Vec<&str> = list.split_whitespace().collect();
        assert_eq!(log(&h, p, None).await, list, "{p}");
    }
}

/// A commit reached only through a side chain dated before the commits already listed still appears, in its place.
pub async fn a_path_log_lists_a_commit_reached_only_by_an_older_dated_side_chain(store: Store) {
    let h = harness(store);
    let with = async |f: &str, k: &str| {
        let mut out = Files::new();
        set(&mut out, "Source/f", blob(&h, f).await);
        set(&mut out, "Source/k", blob(&h, k).await);
        out
    };
    let root = build(&with("f0", "k0").await, None, "R", 0);
    let q = build(&with("fq", "k0").await, Some(root.id), "Q", 500);
    let mut all = vec![root, q];
    let mut parent = all[0].id;
    for i in 1..=60 {
        let b = build(
            &with(&format!("m{i}"), "k0").await,
            Some(parent),
            &format!("m{i}"),
            100 + i,
        );
        parent = b.id;
        all.push(b);
    }
    let merge = build_merge(&with("m60", "k0").await, vec![parent, all[1].id], "M", 600);
    let mut side = all[1].id;
    all.push(merge);
    for i in 1..=40 {
        let b = build(
            &with(&format!("b{i}"), "k0").await,
            Some(side),
            &format!("b{i}"),
            i,
        );
        side = b.id;
        all.push(b);
    }
    let top = build_merge(&with("ft", "k0").await, vec![all[62].id, side], "T", 700);
    all.push(top);
    push(&h, "alice", &all.iter().collect::<Vec<_>>())
        .await
        .unwrap();
    let whole = log(&h, "Source/f", Some(100)).await;
    assert_eq!(whole.len(), 103, "{whole:?}");
    assert!(whole.contains(&"Q".to_string()));
    assert_eq!(log(&h, "Source/f", Some(20)).await, whole);
}

pub async fn a_path_log_keeps_the_conversion_to_exclusive(store: Store) {
    let h = harness(store);
    let (a, b, policy) = (
        path("Source/a.cpp"),
        path("Source/b.cpp"),
        path(".pyn/pyn.toml"),
    );
    let added = put_on(&h, "main", "alice", &a, "a", None).await.commit;
    put_on(&h, "main", "alice", &b, "b", None).await;
    let text = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Source/a.cpp\"]\n";
    let body = blob(&h, text).await;
    checkin(&h, &who("alice"), &policy, body, None, "exclusive".into())
        .await
        .unwrap();
    let converted = h.svc.history(&a).await.unwrap().pop().unwrap().commit;
    assert_ne!(converted, added);
    let f = |p: &str| CommitFilter {
        path: Some(path(p)),
        ..CommitFilter::default()
    };
    let ids = |p: &'static str| {
        let h = &h;
        async move {
            h.svc
                .commits_filtered("main", None, &f(p), None, None)
                .await
                .unwrap()
                .commits
                .iter()
                .map(|c| c.id)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(ids("Source/a.cpp").await, vec![converted, added]);
    assert_eq!(ids("Source/b.cpp").await.len(), 1);
}

/// Commits as (name, parents, files), each made after the one before it. Main is m1 to m4, the feature f1 to f4 with
/// merges of main in it (`fm1`, `fm2`, a side-taking `ours` and `theirs`), and `top` joins them.
const RANGE_GRAPH: [(&str, &str, &str); 15] = [
    ("base", "", "a=1 b=1 c=1 d=1 x/p=1 x/q=1"),
    ("m1", "base", "a=1 b=2 c=1 d=1 x/p=1 x/q=1"),
    ("f1", "base", "a=2 b=1 c=1 d=1 x/p=1 x/q=1"),
    ("f2", "f1", "a=2 b=1 c=2 d=1 x/p=2 x/q=1"),
    ("fm1", "f2 m1", "a=3 b=2 c=2 d=1 x/p=2 x/q=1"),
    ("m2", "m1", "a=4 b=2 c=1 d=1 x/p=1 x/q=2"),
    ("f3", "fm1", "a=3 b=2 c=2 x/p=2 x/q=1"),
    ("fm2", "f3 m2", "a=3 b=2 c=2 x/p=2 x/q=1"),
    ("m3", "m2", "a=4 b=2 c=3 d=1 x/p=1 x/q=2"),
    ("f4", "fm2", "a=3 b=3 c=2 x/p=2 x/q=1"),
    ("ours", "f4 m3", "a=3 b=3 c=2 x/p=2 x/q=1"),
    ("theirs", "m3 f4", "a=3 b=3 c=2 x/p=2 x/q=1"),
    ("m4", "m3", "a=4 b=2 c=3 d=2 x/p=1 x/q=2"),
    ("top", "ours m4", "a=4 b=3 c=3 d=2 x/p=2 x/q=2"),
    ("end", "top theirs", "a=4 b=3 c=3 d=2 x/p=2 x/q=2"),
];

const RANGE_PATHS: [&str; 8] = ["a", "b", "c", "d", "x", "x/p", "x/q", "none"];

/// `git log --format=%s <to>..<from> -- <path>` on the graph above, per path of `RANGE_PATHS`.
const RANGE_LOGS: [(&str, &str, [&str; 8]); 10] = [
    (
        "m2",
        "fm2",
        ["fm1 f1", "fm1", "f2", "f3", "f2", "f2", "", ""],
    ),
    (
        "m3",
        "f4",
        ["fm1 f1", "f4 fm1", "f2", "f3", "f2", "f2", "", ""],
    ),
    ("m1", "f4", ["fm1 f1", "f4", "f2", "f3", "f2", "f2", "", ""]),
    (
        "m1",
        "top",
        ["m2", "f4", "m3", "m4", "top m2 f2", "f2", "m2", ""],
    ),
    ("base", "m3", ["m2", "m1", "m3", "", "m2", "", "m2", ""]),
    ("f4", "m3", ["", "", "m3", "", "", "", "", ""]),
    (
        "m3",
        "theirs",
        ["fm1 f1", "f4 fm1", "f2", "f3", "f2", "f2", "", ""],
    ),
    ("m4", "top", ["", "f4 fm1", "", "", "top f2", "f2", "", ""]),
    (
        "fm1",
        "top",
        ["m2", "f4", "m3", "m4", "top m2", "", "m2", ""],
    ),
    (
        "m1",
        "end",
        ["m2", "f4", "m3", "m4", "top m2 f2", "f2", "m2", ""],
    ),
];

async fn range_history(h: &Harness) -> HashMap<&'static str, ObjectId> {
    let (mut ids, mut built) = (HashMap::new(), Vec::new());
    for (n, (name, parents, held)) in RANGE_GRAPH.iter().enumerate() {
        let mut files = Files::new();
        for kv in held.split_whitespace() {
            let (file, v) = kv.split_once('=').unwrap();
            let id = blob(h, &format!("{file}{v}")).await;
            set(&mut files, file, id);
        }
        let parents: Vec<ObjectId> = parents.split_whitespace().map(|p| ids[p]).collect();
        let at = i64::try_from(n).unwrap() + 1;
        let b = build_merge(&files, parents, name, at);
        ids.insert(*name, b.id);
        built.push(b);
    }
    push(h, "alice", &built.iter().collect::<Vec<_>>())
        .await
        .unwrap();
    ids
}

async fn range_log(
    h: &Harness,
    (to, from): (&ObjectId, &ObjectId),
    p: &str,
    limit: Option<usize>,
) -> Vec<String> {
    let f = CommitFilter {
        path: Some(path(p)),
        exclude: Some(*to),
        ..CommitFilter::default()
    };
    let (mut out, mut before) = (Vec::new(), None);
    loop {
        let page = h
            .svc
            .commits_filtered("main", Some(from), &f, before.as_ref(), limit)
            .await
            .unwrap();
        out.extend(page.commits.iter().map(|c| c.message.trim().to_string()));
        match page.next {
            Some(next) if limit.is_some() => before = Some(next),
            _ => return out,
        }
    }
}

/// A parent in `to`'s history never makes a commit "same as its parent", except `to` itself, so the merges and
/// feature commits that subtracting main's history afterwards would lose stay.
pub async fn a_path_log_with_an_exclude_range_follows_git(store: Store) {
    let h = harness(store);
    let ids = range_history(&h).await;
    for (to, from, lists) in RANGE_LOGS {
        for (p, list) in RANGE_PATHS.iter().zip(lists) {
            let want: Vec<&str> = list.split_whitespace().collect();
            let range = (&ids[to], &ids[from]);
            for limit in [None, Some(1), Some(2)] {
                assert_eq!(
                    range_log(&h, range, p, limit).await,
                    want,
                    "{to}..{from} -- {p} ({limit:?})"
                );
            }
        }
    }
}

/// (merge, its date, [(`to`, commits shown)]): the merge is shown or not by its date alone, as git's walk marks `to`'s
/// side by then.
type Skewed = (&'static str, i64, [(&'static str, &'static str); 3]);
const SKEWED: [Skewed; 3] = [
    ("fmA", 100, [("m4", ""), ("m3", ""), ("m2", "fmA f1")]),
    ("fmB", 45, [("m4", ""), ("m3", ""), ("m2", "fmB f1")]),
    (
        "fmC",
        35,
        [("m4", "fmC f1"), ("m3", "fmC f1"), ("m2", "fmC f1")],
    ),
];

pub async fn a_path_log_with_an_exclude_range_follows_git_when_commits_are_dated_out_of_order(
    store: Store,
) {
    let h = harness(store);
    let with = async |a: &str, k: &str| {
        let mut out = Files::new();
        set(&mut out, "a", blob(&h, a).await);
        set(&mut out, "k", blob(&h, k).await);
        out
    };
    let mut built: Vec<Built> = Vec::new();
    let mut ids: HashMap<&str, ObjectId> = HashMap::new();
    let line = [
        ("base", "1", 10),
        ("m1", "2", 20),
        ("m2", "2", 30),
        ("m3", "2", 40),
    ];
    for (name, a, at) in line.into_iter().chain([("m4", "2", 50), ("f1", "3", 15)]) {
        let parent = match name {
            "base" => None,
            "f1" => Some(ids["base"]),
            _ => built.last().map(|b| b.id),
        };
        let b = build(&with(a, name).await, parent, name, at);
        ids.insert(name, b.id);
        built.push(b);
    }
    let joins = [
        ("fmA", 100, ["f1", "m1"]),
        ("fmB", 45, ["f1", "m1"]),
        ("join1", 201, ["fmB", "fmA"]),
        ("fmC", 35, ["f1", "m1"]),
        ("join2", 202, ["fmC", "join1"]),
        ("join3", 203, ["join2", "m4"]),
    ];
    for (name, at, parents) in joins {
        let parents = parents.iter().map(|p| ids[p]).collect();
        let b = build_merge(&with("2", name).await, parents, name, at);
        ids.insert(name, b.id);
        built.push(b);
    }
    push(&h, "alice", &built.iter().collect::<Vec<_>>())
        .await
        .unwrap();
    for (name, _, rows) in SKEWED {
        for (to, want) in rows {
            let want: Vec<&str> = want.split_whitespace().collect();
            for limit in [None, Some(1)] {
                assert_eq!(
                    range_log(&h, (&ids[to], &ids[name]), "a", limit).await,
                    want,
                    "{to}..{name} ({limit:?})"
                );
            }
        }
    }
}
