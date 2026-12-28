//! Merges of exclusive files judged by content against the base (decision #2784): the four histories of pyn#2783 and
//! random ones whose outcomes git 2.43 recorded in `tests/fixtures/exclusive_merges.txt`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use super::push::{Built, Files, build, build_merge, objects, set};
use super::{Harness, Store, blob, harness_on, path, user, who};
use crate::memory::MemoryObjectStore;
use crate::merge::{FastForward, MergeRequest, Resolution};
use crate::{FileMode, ObjectId, PynError, RepoId, Revision, RevisionId};

const F: &str = "Content/f.umap";
const K: &str = "Source/k.txt";
const RECORDED: &str = include_str!("../../tests/fixtures/exclusive_merges.txt");

fn world(store: &Store, name: &str) -> Harness {
    harness_on(
        store.clone(),
        Arc::new(MemoryObjectStore::new()),
        RepoId::new(name),
        super::RULES,
    )
}

async fn verified(h: &Harness, ctx: &str) {
    let report = h.svc.verify(None, true).await.unwrap();
    assert!(report.problems.is_empty(), "{ctx}: {:?}", report.problems);
}

/// The content of `f` at the head of `branch`, `-` for none.
async fn held(h: &Harness, branch: &str) -> String {
    let tip = h.svc.head_of(branch).await.unwrap().unwrap();
    let file = h.store.file_at(h.svc.repo(), &tip, &path(F)).await.unwrap();
    let Some(file) = file else {
        return "-".into();
    };
    for text in ["a", "b", "c"] {
        if blob(h, text).await == file.content {
            return text.into();
        }
    }
    "?".into()
}

async fn shown(h: &Harness, branch: &str) -> Option<Revision> {
    h.svc.revision_on(branch, &path(F)).await.unwrap()
}

/// The line revision of `f` at the head of `branch`.
async fn line(h: &Harness, branch: &str) -> Option<Revision> {
    let tip = h.svc.head_of(branch).await.unwrap().unwrap();
    let paths = [path(F)];
    let repo = h.svc.repo();
    let found = h.store.line_overrides(repo, &tip, &paths).await.unwrap();
    match found.into_iter().next() {
        Some(line) => Some(line),
        None => shown(h, branch).await,
    }
}

async fn lock(h: &Harness, branch: &str, by: &str) {
    let number = shown(h, branch).await.map(|r| r.id);
    let by = user(by);
    let f = path(F);
    let taken = h.svc.checkout_on(branch, &f, &by, number);
    taken.await.unwrap();
}

async fn unlock(h: &Harness, by: &str) {
    let _ = h.svc.release(&path(F), &user(by)).await;
}

/// Writes `text` to `p` on `branch`.
async fn write(h: &Harness, branch: &str, p: &str, text: &str, message: &str) {
    if p == F {
        lock(h, branch, "bob").await;
    }
    let at = path(p);
    let number = h.svc.revision_on(branch, &at).await.unwrap();
    let base = super::base_of(h, branch, &at, number.map(|r| r.id)).await;
    let content = blob(h, text).await;
    let bob = who("bob");
    let done = h.svc.checkin_based(
        branch,
        &bob,
        &at,
        content,
        FileMode::Regular,
        &base,
        message.to_string(),
    );
    done.await.unwrap();
    if p == F {
        unlock(h, "bob").await;
    }
}

async fn branch(h: &Harness, name: &str, at: Option<ObjectId>) {
    let at = at.map(|c| c.to_hex());
    let alice = who("alice");
    let made = h.svc.create_branch(&alice, name, at.as_deref());
    made.await.unwrap();
}

/// The server's merge of `source` into `target`; `Err` for a refusal or a conflict.
async fn merge(
    h: &Harness,
    source: &str,
    target: &str,
    message: &str,
    resolution: Option<&str>,
) -> crate::Result<()> {
    let mut resolutions = Vec::new();
    if let Some(text) = resolution {
        resolutions.push(Resolution {
            path: path(F),
            content: blob(h, text).await,
            file_mode: FileMode::Regular,
        });
    }
    let request = MergeRequest {
        source: source.to_string(),
        target: Some(target.to_string()),
        fast_forward: FastForward::Never,
        message: Some(message.to_string()),
        expect_target: None,
        resolutions,
    };
    let report = h.svc.merge(&who("alice"), request).await?;
    match report.conflicts.is_empty() {
        true => Ok(()),
        false => Err(PynError::MergeConflict(vec![path(F)])),
    }
}

/// Whether `of` is `from` or follows it, by recorded bases or by commit ancestry.
async fn follows(h: &Harness, of: &Revision, from: &Revision) -> bool {
    let mut at = Some(of.clone());
    while let Some(r) = at {
        if r.id == from.id {
            return true;
        }
        let repo = h.svc.repo();
        if h.store
            .is_ancestor(repo, &from.commit, &r.commit)
            .await
            .unwrap()
            && r.id > from.id
        {
            return true;
        }
        at = match r.base {
            Some(base) => h.store.get_revision(repo, &path(F), base).await.unwrap(),
            None => None,
        };
    }
    false
}

/// No revision `branch` showed before is taken for current once the branch has shown another version since.
async fn old_bases(h: &Harness, branch: &str, seen: &[(RevisionId, String)], ctx: &str) {
    let now = held(h, branch).await;
    let number = shown(h, branch).await.map(|r| r.id);
    for (at, (old, was)) in seen.iter().enumerate() {
        if Some(*old) == number || (was == "-" && now == "-") {
            continue;
        }
        if current(h, branch, *old).await.is_ok() {
            let since: Vec<&String> = seen[at..].iter().map(|s| &s.1).collect();
            assert!(since.iter().all(|s| **s == now), "{ctx}: r{old} {since:?}");
        }
    }
}

/// Every recorded history, merged by the server: never another result than git's, no conflict git did not have, no
/// unlocked take of a version the target's line does not lead to, and no old base passing an undone change.
pub async fn recorded_merges_of_an_exclusive_file_end_as_git_ends_them(store: Store) {
    for (n, story) in RECORDED.lines().enumerate() {
        let h = world(&store, &format!("recorded-{n}"));
        write(&h, "main", K, "k", "root").await;
        let mut ops = story.split(' ');
        if ops.next() == Some("a") {
            write(&h, "main", F, "a", "root f").await;
        }
        for name in ["b", "c"] {
            branch(&h, name, None).await;
        }
        let mut seen: HashMap<&str, Vec<(RevisionId, String)>> = HashMap::new();
        for (i, op) in ops.enumerate() {
            let ctx = format!("history {n}, step {i} ({op}) of: {story}");
            let parts: Vec<&str> = op.split(':').collect();
            let message = format!("{i} {op}");
            match *parts.as_slice() {
                ["w", on, text] => write(&h, on, F, text, &message).await,
                ["x", on, from] => {
                    let done = merge(&h, from, on, &message, None).await;
                    assert!(
                        matches!(
                            done,
                            Err(PynError::MergeConflict(_) | PynError::LockRequired(_))
                        ),
                        "{ctx}: {done:?}"
                    );
                }
                ["d", on] => remove(&h, on, &message).await,
                // A merge, or one with a resolution.
                ["m", on, from, want] | ["v", on, from, want] => {
                    let resolution = (parts[0] == "v").then_some(want);
                    let before = (held(&h, on).await, line(&h, on).await);
                    let theirs = line(&h, from).await;
                    match merge(&h, from, on, &message, resolution).await {
                        Ok(()) => {
                            let taken = before.0 != held(&h, on).await;
                            if let (true, Some(o), Some(t)) = (taken, &before.1, &theirs) {
                                assert!(follows(&h, t, o).await, "{ctx}: unlocked take");
                            }
                        }
                        Err(PynError::LockRequired(_)) => {
                            lock(&h, on, "alice").await;
                            let locked = merge(&h, from, on, &message, resolution).await;
                            locked.expect(&ctx);
                            unlock(&h, "alice").await;
                        }
                        Err(e) => panic!("{ctx}: {e}"),
                    }
                    assert_eq!(held(&h, on).await, want, "{ctx}");
                }
                _ => panic!("{ctx}"),
            }
            let on = parts[1];
            if let Some(now) = shown(&h, on).await {
                let now = (now.id, held(&h, on).await);
                seen.entry(on).or_default().push(now);
            }
            old_bases(&h, on, seen.get(on).map_or(&[][..], Vec::as_slice), &ctx).await;
        }
        verified(&h, story).await;
    }
}

/// A commit of a history: its parents by index, its branch and what `f` holds.
struct Step {
    parents: &'static [usize],
    on: &'static str,
    f: Option<&'static str>,
}

const fn step(parents: &'static [usize], on: &'static str, f: &'static str) -> Step {
    let f = if f.is_empty() { None } else { Some(f) };
    Step { parents, on, f }
}

/// The four histories of pyn#2783, each ending on `main`, with what `f` must hold there.
fn histories() -> [(Vec<Step>, &'static str); 4] {
    let apart = || {
        vec![
            step(&[], "main", ""),
            step(&[0], "main", "a"),
            step(&[0], "side", "a"),
            step(&[1, 2], "main", "a"),
            step(&[2], "side", "b"),
        ]
    };
    let mut first = apart();
    first.push(step(&[3, 4], "main", "b"));
    let mut second = apart();
    second.push(step(&[4, 3], "side", "b"));
    second.push(step(&[3, 5], "main", "b"));
    let reverted = vec![
        step(&[], "main", "a"),
        step(&[0], "side", "b"),
        step(&[0, 1], "main", "b"),
        step(&[1], "side", "a"),
        step(&[0, 3], "other", "a"),
        step(&[2, 4], "main", "a"),
    ];
    let put_back = vec![
        step(&[], "main", "a"),
        step(&[0], "side", "b"),
        step(&[1], "side", "a"),
        step(&[0, 2], "main", "a"),
    ];
    [
        (first, "b"),
        (second, "b"),
        (reverted, "a"),
        (put_back, "a"),
    ]
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Route {
    Server,
    /// Each commit pushed by itself.
    Split,
    /// A side's commits pushed with the merge that brings them.
    Together,
    Import,
}

const ROUTES: [Route; 4] = [Route::Server, Route::Split, Route::Together, Route::Import];

/// Client-built commits of a history, with `K` holding each commit's number so that no two are alike.
async fn built(h: &Harness, steps: &[Step]) -> Vec<Built> {
    let mut made: Vec<Built> = Vec::new();
    for (n, step) in steps.iter().enumerate() {
        let mut files = Files::new();
        set(&mut files, K, blob(h, "k").await);
        if let Some(text) = step.f {
            set(&mut files, F, blob(h, text).await);
        }
        let parents: Vec<ObjectId> = step.parents.iter().map(|p| made[*p].id).collect();
        let n = n as i64;
        made.push(match parents.len() {
            2 => build_merge(&files, parents, "merge", n),
            _ => build(&files, parents.first().copied(), "step", n),
        });
    }
    made
}

/// Pushes `parts` to `on`, under alice's lock where one of them changes `f`.
async fn push(h: &Harness, on: &str, parts: &[&Built], locked: bool) -> crate::Result<()> {
    if locked {
        let main = shown(h, "main").await.map(|r| r.id);
        let (alice, f) = (user("alice"), path(F));
        let taken = h.svc.checkout_on("main", &f, &alice, main);
        taken.await.unwrap();
    }
    let alice = who("alice");
    let done = h.svc.push_commits_recorded(&alice, on, objects(parts));
    let done = done.await.map(drop);
    unlock(h, "alice").await;
    done
}

fn changes_f(steps: &[Step], n: usize) -> bool {
    let step = &steps[n];
    step.parents.len() < 2 && step.f != step.parents.first().and_then(|p| steps[*p].f)
}

/// Sends the history by `route`. With `held`, bob locks `f` on `main` before its last commit, a merge that changes
/// nothing there.
async fn send(h: &Harness, route: Route, steps: &[Step], held: bool, ctx: &str) {
    let commits = built(h, steps).await;
    match route {
        Route::Import => {
            let all: Vec<&Built> = commits.iter().collect();
            let alice = who("alice");
            let done = h.svc.push_commits_recorded(&alice, "main", objects(&all));
            done.await.expect(ctx);
        }
        Route::Split => {
            for (n, step) in steps.iter().enumerate() {
                if held && n + 1 == steps.len() {
                    lock(h, "main", "bob").await;
                }
                let locked = changes_f(steps, n) && n > 0;
                push(h, step.on, &[&commits[n]], locked).await.expect(ctx);
            }
        }
        Route::Together => {
            let mut sent = HashSet::new();
            for (n, step) in steps.iter().enumerate() {
                // A side commit goes with the merge that brings it.
                if step.on != "main" {
                    continue;
                }
                if held && n + 1 == steps.len() {
                    // The side goes first, as the pusher's lock and bob's are one.
                    for (at, side) in steps[..n].iter().enumerate() {
                        if !sent.contains(&at) {
                            sent.insert(at);
                            let locked = changes_f(steps, at);
                            push(h, side.on, &[&commits[at]], locked).await.expect(ctx);
                        }
                    }
                    lock(h, "main", "bob").await;
                }
                let mut wait = vec![n];
                let mut parts = Vec::new();
                while let Some(at) = wait.pop() {
                    if sent.insert(at) {
                        parts.push(at);
                        wait.extend(steps[at].parents);
                    }
                }
                parts.sort_unstable();
                let locked = n > 0 && parts.iter().any(|at| changes_f(steps, *at));
                let parts: Vec<&Built> = parts.iter().map(|at| &commits[*at]).collect();
                push(h, "main", &parts, locked).await.expect(ctx);
            }
        }
        Route::Server => {
            for (n, step) in steps.iter().enumerate() {
                let message = format!("step {n}");
                match *step.parents {
                    [] => {
                        write(h, "main", K, "k", "root").await;
                        if let Some(text) = step.f {
                            write(h, "main", F, text, &message).await;
                        }
                        for name in ["side", "other"] {
                            branch(h, name, None).await;
                        }
                    }
                    [_] => {
                        if changes_f(steps, n) {
                            write(h, step.on, F, step.f.unwrap(), &message).await;
                        }
                    }
                    [_, second] => {
                        if held && n + 1 == steps.len() {
                            lock(h, "main", "bob").await;
                        }
                        let from = steps[second].on;
                        merge(h, from, step.on, &message, None).await.expect(ctx);
                    }
                    _ => unreachable!(),
                }
            }
        }
    }
    let locks = h.svc.locks().await.unwrap();
    let want = usize::from(held && route != Route::Import);
    assert_eq!(locks.len(), want, "{ctx}");
    unlock(h, "bob").await;
}

pub async fn the_four_histories_of_equal_content_merge_as_git_does_by_every_route(store: Store) {
    for (case, (steps, want)) in histories().into_iter().enumerate() {
        for route in ROUTES {
            let ctx = format!("history {}, {route:?}", case + 1);
            let h = world(&store, &format!("four-{case}-{route:?}"));
            send(&h, route, &steps, case == 3, &ctx).await;
            assert_eq!(held(&h, "main").await, want, "{ctx}");
            if case == 3 {
                assert_eq!(shown(&h, "main").await.unwrap().id, RevisionId(1), "{ctx}");
            }
            verified(&h, &ctx).await;

            // Another edit on a side and another merge.
            branch(&h, "after", None).await;
            write(&h, "after", F, "c", "after").await;
            merge(&h, "after", "main", "merge after", None)
                .await
                .expect(&ctx);
            assert_eq!(held(&h, "main").await, "c", "{ctx}");
            verified(&h, &ctx).await;
        }
    }
}

/// Merging an equal file, or one a side put back, needs no lock and leaves another's lock and the revision.
pub async fn a_merge_that_changes_nothing_keeps_the_revision_and_anothers_lock(store: Store) {
    let h = world(&store, "keeps-lock");
    write(&h, "main", F, "a", "root").await;
    branch(&h, "side", None).await;
    write(&h, "side", F, "b", "b").await;
    write(&h, "side", F, "a", "back").await;
    write(&h, "main", K, "k", "apart").await;
    lock(&h, "main", "bob").await;
    let before = shown(&h, "main").await.unwrap();
    merge(&h, "side", "main", "merge", None).await.unwrap();
    assert_eq!(shown(&h, "main").await.unwrap().id, before.id);
    let locks = h.svc.locks().await.unwrap();
    assert_eq!(locks.len(), 1);
    assert_eq!(locks[0].holder.account(), &user("bob"));
    verified(&h, "keeps lock").await;
}

/// An older base passes only where every revision up to the pointer holds its version.
pub async fn an_older_base_of_the_same_version_writes_after_a_fast_forward(store: Store) {
    let h = world(&store, "raised-base");
    write(&h, "main", K, "k", "root").await;
    branch(&h, "side", None).await;
    write(&h, "main", F, "a", "main adds").await;
    write(&h, "side", F, "a", "side adds").await;
    write(&h, "side", K, "l", "side more").await;
    merge(&h, "main", "side", "take main", None).await.unwrap();
    let old = shown(&h, "main").await.unwrap();
    lock(&h, "main", "bob").await;
    let request = MergeRequest {
        source: "side".to_string(),
        target: Some("main".to_string()),
        fast_forward: FastForward::Only,
        message: None,
        expect_target: None,
        resolutions: Vec::new(),
    };
    h.svc.merge(&who("alice"), request).await.unwrap();
    let new = shown(&h, "main").await.unwrap();
    assert!(new.id > old.id, "{new:?}");
    let locks = h.svc.locks().await.unwrap();
    assert_eq!(locks[0].holder.account(), &user("bob"));
    let content = blob(&h, "c").await;
    let base = crate::Base::Revision(Some(old.id));
    let (bob, f) = (who("bob"), path(F));
    let done = h.svc.checkin_based(
        "main",
        &bob,
        &f,
        content,
        FileMode::Regular,
        &base,
        "bob's edit".into(),
    );
    assert_eq!(done.await.unwrap().revision.base, Some(new.id));
    verified(&h, "raised base").await;
}

/// Removes `f` on `branch` under bob's lock.
async fn remove(h: &Harness, branch: &str, message: &str) {
    lock(h, branch, "bob").await;
    let gone = crate::Deletion {
        path: path(F),
        base: shown(h, branch).await.map(|r| r.id),
    };
    let bob = who("bob");
    let done = h
        .svc
        .checkin_changes_on(branch, &bob, Vec::new(), vec![gone], message.to_string());
    done.await.unwrap();
    unlock(h, "bob").await;
}

fn request(source: &str, target: &str, fast_forward: FastForward) -> MergeRequest {
    MergeRequest {
        source: source.to_string(),
        target: Some(target.to_string()),
        fast_forward,
        message: Some(format!("{source} into {target}")),
        expect_target: None,
        resolutions: Vec::new(),
    }
}

/// Whether `branch` still takes a lock for a copy of `f` at revision `old`.
async fn current(h: &Harness, branch: &str, old: RevisionId) -> crate::Result<()> {
    let (bob, f) = (user("bob"), path(F));
    let taken = h.svc.checkout_on(branch, &f, &bob, Some(old)).await;
    unlock(h, "bob").await;
    taken.map(drop)
}

pub async fn a_resolution_replacing_an_exclusive_file_needs_the_lock(store: Store) {
    let h = world(&store, "resolution-lock");
    write(&h, "main", F, "a", "root").await;
    branch(&h, "b", None).await;
    write(&h, "b", F, "b", "b").await;
    write(&h, "main", F, "c", "c").await;
    write(&h, "main", F, "a", "back").await;
    let content = blob(&h, "a").await;
    let resolved = || MergeRequest {
        resolutions: vec![Resolution {
            path: path(F),
            content,
            file_mode: FileMode::Regular,
        }],
        ..request("main", "b", FastForward::Never)
    };
    let err = h.svc.merge(&who("alice"), resolved()).await.unwrap_err();
    assert!(matches!(err, PynError::LockRequired(_)), "{err}");
    lock(&h, "b", "alice").await;
    h.svc.merge(&who("alice"), resolved()).await.unwrap();
    assert_eq!(held(&h, "b").await, "a");
    verified(&h, "resolution").await;
}

pub async fn a_base_the_branch_has_undone_since_stays_stale(store: Store) {
    let h = world(&store, "undone-base");
    write(&h, "main", F, "a", "root").await;
    branch(&h, "b", None).await;
    write(&h, "main", F, "b", "main b").await;
    let old = shown(&h, "main").await.unwrap().id;
    write(&h, "b", F, "b", "b too").await;
    write(&h, "main", F, "a", "undone").await;
    lock(&h, "main", "alice").await;
    merge(&h, "b", "main", "merge b", None).await.unwrap();
    unlock(&h, "alice").await;
    assert_eq!(held(&h, "main").await, "b");
    assert!(shown(&h, "main").await.unwrap().id > old);
    let err = current(&h, "main", old).await.unwrap_err();
    assert!(matches!(err, PynError::StaleBase { .. }), "{err}");

    lock(&h, "main", "bob").await;
    let content = blob(&h, "c").await;
    let base = crate::Base::Revision(Some(old));
    let (bob, f) = (who("bob"), path(F));
    let done = h.svc.checkin_based(
        "main",
        &bob,
        &f,
        content,
        FileMode::Regular,
        &base,
        "stale".into(),
    );
    let err = done.await.unwrap_err();
    assert!(matches!(err, PynError::StaleBase { .. }), "{err}");

    // Shown undone only on the far side of a fast-forward, then written again.
    let h = world(&store, "undone-base-forward");
    write(&h, "main", F, "b", "root").await;
    branch(&h, "side", None).await;
    write(&h, "side", F, "a", "side a").await;
    write(&h, "main", F, "c", "main c").await;
    write(&h, "main", F, "b", "main b").await;
    let old = shown(&h, "main").await.unwrap().id;
    merge(&h, "main", "side", "keep a", None).await.unwrap();
    lock(&h, "main", "alice").await;
    let forward = request("side", "main", FastForward::Only);
    h.svc.merge(&who("alice"), forward).await.unwrap();
    unlock(&h, "alice").await;
    assert_eq!(held(&h, "main").await, "a");
    write(&h, "main", F, "b", "b again").await;
    let err = current(&h, "main", old).await.unwrap_err();
    assert!(matches!(err, PynError::StaleBase { .. }), "{err}");
}

/// `main` removed `f` and a side added it back, which `c` and `b` hold under two numbers with one content.
fn added_back() -> Vec<Step> {
    vec![
        step(&[], "main", "a"),
        step(&[0], "other", ""),
        step(&[0, 1], "main", ""),
        step(&[0], "side", "b"),
        step(&[1], "other", "b"),
        step(&[3, 4], "side", "b"),
    ]
}

pub async fn a_file_added_back_and_merged_as_equal_needs_no_lock(store: Store) {
    for route in ["server", "forward", "push"] {
        let h = world(&store, &format!("added-back-{route}"));
        if route == "push" {
            let mut steps = added_back();
            steps.push(step(&[2, 5], "main", "b"));
            let commits = built(&h, &steps).await;
            for (n, step) in steps.iter().enumerate() {
                // The first commit of a side starts its branch at its parent.
                if n == 1 || n == 3 {
                    let at = commits[step.parents[0]].id;
                    branch(&h, step.on, Some(at)).await;
                }
                let locked = n > 0 && changes_f(&steps, n);
                let done = push(&h, step.on, &[&commits[n]], locked).await;
                done.expect(route);
            }
        } else {
            write(&h, "main", F, "a", "root").await;
            for name in ["side", "other"] {
                branch(&h, name, None).await;
            }
            remove(&h, "other", "remove").await;
            merge(&h, "other", "main", "remove", None).await.unwrap();
            write(&h, "side", F, "b", "b").await;
            write(&h, "other", F, "b", "back").await;
            merge(&h, "other", "side", "equal", None).await.unwrap();
            write(&h, "main", K, "k", "apart").await;
            if route == "forward" {
                branch(&h, "next", None).await;
                merge(&h, "side", "next", "next", None).await.expect(route);
                let forward = request("next", "main", FastForward::Only);
                h.svc.merge(&who("alice"), forward).await.expect(route);
            } else {
                merge(&h, "side", "main", "last", None).await.expect(route);
            }
        }
        assert_eq!(held(&h, "main").await, "b", "{route}");
        verified(&h, route).await;
    }
}

/// Each commit's line rows, by its number.
type Rows = BTreeMap<usize, Vec<(String, u64)>>;

/// The line rows a push records are the same pushed apart, together and imported.
pub async fn line_revisions_are_recorded_alike_by_every_route(store: Store) {
    for (case, (steps, _)) in histories().into_iter().enumerate() {
        let mut seen: HashMap<&str, Rows> = HashMap::new();
        for (name, route) in [("split", Route::Split), ("import", Route::Import)] {
            let h = world(&store, &format!("rows-{case}-{name}"));
            send(&h, route, &steps, false, name).await;
            let mut rows = BTreeMap::new();
            for (n, commit) in built(&h, &steps).await.iter().enumerate() {
                let found = h.store.commit_lines(h.svc.repo(), &commit.id);
                let found = found.await.unwrap();
                let found = found.into_iter().map(|(p, r)| (p.to_string(), r.0));
                rows.insert(n, found.collect::<Vec<_>>());
            }
            seen.insert(name, rows);
        }
        assert_eq!(seen["split"], seen["import"], "history {}", case + 1);
    }
}

/// A fork holds the line rows and merges on as its source would.
pub async fn a_fork_keeps_line_revisions(store: Store) {
    let (steps, _) = histories().into_iter().next().unwrap();
    let h = world(&store, "lines-source");
    store
        .create_repo(super::repo_record("lines-source", "alice", "game"))
        .await
        .unwrap();
    send(&h, Route::Split, &steps[..4], false, "source").await;
    let commits = built(&h, &steps[..4]).await;
    let tip = commits[3].id;
    let rows = h.store.commit_lines(h.svc.repo(), &tip).await.unwrap();
    assert!(!rows.is_empty());
    let mut record = super::repo_record("lines-fork", "bob", "game");
    record.fork_of = Some(h.svc.repo().clone());
    let fork = store
        .fork_repo_with_events(record, &crate::ForkCopy::All, Default::default(), &[])
        .await
        .unwrap();
    let copied = store.commit_lines(&fork.id, &tip).await.unwrap();
    assert_eq!(copied, rows);
}

/// Not in `contract_tests!`: `upgrade` leaves the store as migrating a v0.4.7 database does, with no line rows.
pub async fn an_upgraded_history_merges_with_no_line_rows(store: Store, upgrade: impl AsyncFn()) {
    let h = world(&store, "upgraded");
    write(&h, "main", K, "k", "root").await;
    branch(&h, "side", None).await;
    write(&h, "main", F, "a", "main adds").await;
    write(&h, "side", F, "a", "side adds").await;
    upgrade().await;
    merge(&h, "side", "main", "equal", None).await.unwrap();
    write(&h, "side", F, "b", "edit").await;
    merge(&h, "side", "main", "edited", None).await.unwrap();
    assert_eq!(held(&h, "main").await, "b");
    verified(&h, "upgraded").await;
}

/// Not in `contract_tests!`: `damage` points every line row at a revision that is not there.
pub async fn verify_reports_a_damaged_line_row(store: Store, damage: impl AsyncFn()) {
    let (steps, _) = histories().into_iter().next().unwrap();
    let h = world(&store, "damaged");
    send(&h, Route::Split, &steps[..4], false, "damaged").await;
    verified(&h, "before").await;
    damage().await;
    let report = h.svc.verify(None, false).await.unwrap();
    assert!(!report.problems.is_empty());
}
