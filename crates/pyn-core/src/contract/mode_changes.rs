//! A path that changes mode again and again keeps one complete history (pyn#2564, decisions #2414 and #2415). A seeded
//! random walk drives policy changes, edits, deletions, renames, locks and a branch that never picks the policy up and is
//! merged again and again, by the server and as a merge made locally and pushed. It
//! checks each step against a simple model kept here. The checks read what a person sees (content, authors, commits,
//! the number of exclusive versions, locks), never the revision rows of shared files.

use super::{changes_on, checkin_on};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use super::push::{Files, T0, build, build_merge, objects, set};
use super::{Harness, Store, blob, harness_on, path, user, who};
use crate::memory::MemoryObjectStore;
use crate::merge::{ConflictKind, FastForward, MergeOutcome, MergeRequest, Resolution};
use crate::rules::POLICY_PATH;
use crate::service::{ChangeEntry, Deletion};
use crate::{
    AuditAction, AuditQuery, CommitFilter, FileMode, Mode, ObjectId, PushObjects, PynError, RepoId,
    RepoPath, RevisionId,
};

const HEAD: &str = "[meta]\ndefault = \"shared\"\nmax_locks_per_user = 20\n";
const POLICY: &str = ".pyn/pyn.toml";
const POOL: [&str; 7] = [
    "Solo/s.bin",
    "Group/f0.bin",
    "Group/f1.bin",
    "Group/f2.bin",
    "Group/f3.bin",
    "Group/f4.bin",
    "Group/f5.bin",
];
/// An even seed pushes commits with dates out of order; an odd one keeps them in order and checks the order of the log.
const FIXED_SEEDS: [u64; 2] = [0x61a, 0x1cb];
/// Times the single file and the whole folder each change mode in a fixed walk.
const FLIPS: usize = 50;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

/// Which paths are exclusive: the `Group/` folder, and single paths.
#[derive(Clone, Default, PartialEq, Eq)]
struct Policy {
    folder: bool,
    only: BTreeSet<String>,
}

impl Policy {
    fn mode(&self, p: &str) -> Mode {
        if self.only.contains(p) || (self.folder && p.starts_with("Group/")) {
            Mode::Exclusive
        } else {
            Mode::Shared
        }
    }

    fn text(&self) -> String {
        let mut paths: Vec<String> = self.only.iter().map(|p| format!("\"{p}\"")).collect();
        if self.folder {
            paths.push("\"Group/\"".into());
        }
        if paths.is_empty() {
            return HEAD.to_string();
        }
        format!("{HEAD}[exclusive]\npaths = [{}]\n", paths.join(", "))
    }
}

#[derive(Clone)]
struct File {
    text: String,
    id: ObjectId,
}

/// A branch that never picks up the policy it started without, and what it changed since main last had it.
struct Side {
    policy: Policy,
    files: BTreeMap<String, File>,
    /// Its files where it and main last met.
    base: BTreeMap<String, File>,
    commits: Vec<(String, Written)>,
}

/// A commit that changed a path, with its place among all commits.
#[derive(Clone, Copy)]
struct Written {
    at: usize,
    commit: ObjectId,
}

/// What merging the branch does to one path.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Fate {
    Stays,
    Taken,
    Conflict,
}

/// What a walk has been through, so that a fixed one cannot pass without it.
#[derive(Default, Debug)]
struct Seen {
    solo_flips: usize,
    folder_flips: usize,
    side_adds: usize,
    side_edits: usize,
    side_deletes: usize,
    dropped: usize,
    /// Server merges and pushed ones: those made, and exclusive conflicts each resolved.
    merges: [usize; 2],
    resolved: [usize; 2],
    /// Files landed on an exclusive path that the branch then changed, by the last merge's way.
    landed: [usize; 2],
    /// Files the branch left alone that main removed while they were shared, on a path that is exclusive again.
    left: [usize; 2],
    refused_without_lock: usize,
    /// Pushes of several policies over which a lock stayed, and those that released one, its file edited while shared in between.
    together: [usize; 2],
    /// Branches merged between the policies of one push that released a lock: the stale one, and one written under a lock.
    merged_between: [usize; 2],
}

impl Seen {
    fn assert_whole(&self) {
        let each = [
            self.side_adds,
            self.side_edits,
            self.side_deletes,
            self.dropped,
            self.merges[0],
            self.merges[1],
            self.resolved[0],
            self.resolved[1],
            self.landed[0],
            self.landed[1],
            self.left[0],
            self.left[1],
            self.refused_without_lock,
            self.together[0],
            self.together[1],
            self.merged_between[0],
            self.merged_between[1],
        ];
        assert!(
            self.solo_flips >= FLIPS && self.folder_flips >= FLIPS && each.iter().all(|n| *n > 0),
            "the walk left something out: {self:?}"
        );
    }
}

struct Walk {
    h: Harness,
    seed: u64,
    rng: Rng,
    steps: Vec<String>,
    counter: usize,
    policy: Policy,
    previous: Policy,
    policy_commits: usize,
    live: BTreeMap<String, File>,
    locks: BTreeMap<String, String>,
    exclusive: BTreeMap<String, usize>,
    log: BTreeMap<String, Vec<Written>>,
    /// The commit and content each path's number has named since it was first seen.
    numbers: HashMap<(String, RevisionId), (ObjectId, ObjectId, bool)>,
    authors: HashMap<ObjectId, String>,
    states: Vec<(ObjectId, BTreeMap<String, File>, Policy)>,
    known: HashSet<ObjectId>,
    parents: HashMap<ObjectId, Vec<ObjectId>>,
    side: Option<Side>,
    /// Merge commits a path's log may list beside the commits they bring in; git lists only the latter.
    merges: HashSet<ObjectId>,
    /// Paths whose last change on main was a removal while they were shared.
    removed_shared: BTreeSet<String>,
    /// Commits were pushed with dates out of order, which the log, as git's, lists the branch's commits among by date.
    misdated: bool,
    seen: Seen,
}

fn same(a: Option<&File>, b: Option<&File>) -> bool {
    a.map(|f| f.id) == b.map(|f| f.id)
}

impl Walk {
    fn ctx(&self) -> String {
        format!(
            "seed {:#x} after {} steps:\n  {}",
            self.seed,
            self.steps.len(),
            self.steps.join("\n  ")
        )
    }

    fn user(&mut self) -> String {
        self.rng.pick(&["alice", "bob", "carol"]).to_string()
    }

    async fn file(&mut self, p: &str, author: &str) -> File {
        self.counter += 1;
        let text = format!("{p} v{} by {author}", self.counter);
        let id = blob(&self.h, &text).await;
        File { text, id }
    }

    async fn base(&self, branch: &str, p: &str) -> Option<RevisionId> {
        self.h
            .svc
            .revision_on(branch, &path(p))
            .await
            .unwrap()
            .map(|r| r.id)
    }

    async fn take(&mut self, p: &str, who_: &str) {
        let base = self.base("main", p).await;
        let got = self
            .h
            .svc
            .checkout_on("main", &path(p), &user(who_), base)
            .await;
        assert!(got.is_ok(), "lock {p}: {got:?}\n{}", self.ctx());
        self.locks.insert(p.to_string(), who_.to_string());
    }

    fn written(&mut self, commit: ObjectId) -> Written {
        self.counter += 1;
        // The log sorts by time, so no two commits of a path share one.
        self.h.clock.advance(chrono::Duration::seconds(1));
        Written {
            at: self.counter,
            commit,
        }
    }

    fn wrote(&mut self, p: &str, commit: ObjectId, author: &str) {
        let written = self.written(commit);
        self.log.entry(p.to_string()).or_default().push(written);
        self.removed_shared.remove(p);
        self.authors.insert(commit, author.to_string());
        if self.policy.mode(p) == Mode::Exclusive {
            *self.exclusive.entry(p.to_string()).or_default() += 1;
        }
    }

    async fn edit(&mut self, p: &str) {
        let exclusive = self.policy.mode(p) == Mode::Exclusive;
        let existing = self.live.contains_key(p);
        let author = match self.locks.get(p) {
            Some(holder) => holder.clone(),
            None => self.user(),
        };
        self.steps.push(format!(
            "{author} writes {p} ({} {})",
            if exclusive { "exclusive" } else { "shared" },
            if existing { "edit" } else { "new" }
        ));
        let base = self.base("main", p).await;
        // A deleted path is added back under the lock too.
        if exclusive && (existing || self.log.contains_key(p)) && !self.locks.contains_key(p) {
            self.take(p, &author).await;
        }
        let file = self.file(p, &author).await;
        let done = checkin_on(
            &self.h,
            "main",
            &who(&author),
            &path(p),
            file.id,
            FileMode::Regular,
            base,
            file.text.clone(),
        )
        .await;
        let rev = done.unwrap_or_else(|e| panic!("write {p}: {e}\n{}", self.ctx()));
        self.wrote(p, rev.commit, &author);
        self.live.insert(p.to_string(), file);
        self.locks.remove(p);
        self.sync().await;
    }

    async fn remove(&mut self, p: &str, to: Option<&str>) {
        let exclusive = self.policy.mode(p) == Mode::Exclusive;
        let author = match self.locks.get(p) {
            Some(holder) => holder.clone(),
            None => self.user(),
        };
        self.steps.push(match to {
            Some(to) => format!("{author} renames {p} to {to}"),
            None => format!("{author} deletes {p}"),
        });
        if exclusive && !self.locks.contains_key(p) {
            self.take(p, &author).await;
        }
        if let Some(to) =
            to.filter(|to| self.policy.mode(to) == Mode::Exclusive && self.log.contains_key(*to))
            && !self.locks.contains_key(to)
        {
            self.take(to, &author).await;
        }
        let base = self.base("main", p).await;
        let moved = self.live.remove(p).unwrap();
        let entries: Vec<ChangeEntry> = to
            .map(|to| ChangeEntry {
                path: path(to),
                content: moved.id,
                file_mode: FileMode::Regular,
                base: None,
            })
            .into_iter()
            .collect();
        let message = format!("{} {p}", if to.is_some() { "rename" } else { "delete" });
        let done = changes_on(
            &self.h,
            "main",
            &who(&author),
            entries,
            vec![Deletion {
                path: path(p),
                base,
            }],
            message,
        )
        .await;
        let revs = done.unwrap_or_else(|e| panic!("remove {p}: {e}\n{}", self.ctx()));
        let commit = revs[0].commit;
        self.wrote(p, commit, &author);
        if !exclusive {
            self.removed_shared.insert(p.to_string());
        }
        self.locks.remove(p);
        if let Some(to) = to {
            self.wrote(to, commit, &author);
            self.live.insert(to.to_string(), moved);
            self.locks.remove(to);
        }
        self.sync().await;
    }

    async fn change_policy(&mut self, next: Policy, what: &str) {
        self.steps.push(format!("alice changes the policy: {what}"));
        let rp = path(POLICY);
        let base = self.base("main", POLICY).await;
        let content = blob(&self.h, &next.text()).await;
        lock_policy(&self.h, "main", "alice", base).await;
        self.policy_commits += 1;
        let done = checkin_on(
            &self.h,
            "main",
            &who("alice"),
            &rp,
            content,
            FileMode::Regular,
            base,
            format!("policy {}", self.policy_commits),
        )
        .await;
        done.unwrap_or_else(|e| panic!("policy: {e}\n{}", self.ctx()));
        self.turn_to(next);
        self.sync().await;
    }

    /// What going to `next` in one moment does to the modes, the locks and the numbered versions.
    fn turn_to(&mut self, next: Policy) {
        let flips = |p: &str| self.policy.mode(p) != next.mode(p);
        self.seen.solo_flips += usize::from(flips(POOL[0]));
        self.seen.folder_flips += usize::from(POOL[1..].iter().all(|p| flips(p)));
        for p in POOL {
            let (was, now) = (self.policy.mode(p), next.mode(p));
            if was == now {
                continue;
            }
            if now == Mode::Shared {
                self.locks.remove(p);
            } else if self.live.contains_key(p) {
                *self.exclusive.entry(p.to_string()).or_default() += 1;
            }
        }
        self.previous = std::mem::replace(&mut self.policy, next);
    }

    /// Writes or removes `p` under a lock on a branch of its own, then locks it on main; returns the branch's commit and files.
    async fn write_apart(&mut self, p: &str) -> (ObjectId, BTreeMap<String, File>) {
        let (by, holder) = (self.user(), self.user());
        let delete = self.rng.below(3) == 0;
        self.steps.push(format!(
            "{by} {} {p} under a lock on a branch, then {holder} locks it on main",
            if delete { "deletes" } else { "edits" }
        ));
        let alice = who("alice");
        let made = self.h.svc.create_branch(&alice, "apart", Some("main"));
        made.await.unwrap();
        let (at, base) = (path(p), self.base("main", p).await);
        let taker = user(&by);
        let lock = self.h.svc.checkout_on("apart", &at, &taker, base);
        lock.await.unwrap();
        let mut files = self.live.clone();
        let (mut entries, mut gone) = (Vec::new(), Vec::new());
        if delete {
            files.remove(p);
            gone.push(Deletion { path: at, base });
        } else {
            let file = self.file(p, &by).await;
            entries.push(ChangeEntry {
                path: at,
                content: file.id,
                file_mode: FileMode::Regular,
                base,
            });
            files.insert(p.to_string(), file);
        }
        let by_ = who(&by);
        let done = changes_on(&self.h, "apart", &by_, entries, gone, "apart".into());
        let commit = done.await.unwrap()[0].commit;
        self.wrote(p, commit, &by);
        self.known.insert(commit);
        self.states
            .push((commit, files.clone(), self.policy.clone()));
        self.take(p, &holder).await;
        (commit, files)
    }

    /// Main's files once `side` is merged while `policy` is in force, which has all the files it wrote shared.
    fn merged_under(&mut self, side: &Side, policy: &Policy) -> BTreeMap<String, File> {
        let was = std::mem::replace(&mut self.policy, policy.clone());
        let mut files = self.live.clone();
        for (p, _) in &side.commits {
            let take = match self.fate(side, p) {
                Fate::Stays => false,
                Fate::Taken => true,
                Fate::Conflict => self.rng.below(2) == 0,
            };
            match side.files.get(p) {
                Some(f) if take => files.insert(p.clone(), f.clone()),
                None if take => files.remove(p),
                _ => None,
            };
        }
        self.policy = was;
        files
    }

    /// Commits several policies locally, dated in any order, at times with a file edited or a branch merged while one of
    /// them has it shared, and pushes them at once while somebody holds a lock.
    async fn push_policies(&mut self) -> Vec<String> {
        let written: BTreeSet<String> = self
            .side
            .iter()
            .flat_map(|s| &s.commits)
            .cloned()
            .map(|(p, _)| p)
            .collect();
        let free: Vec<String> = self
            .live
            .keys()
            .filter(|p| self.policy.mode(p) == Mode::Exclusive && !self.locks.contains_key(*p))
            .cloned()
            .collect();
        let theirs: Vec<String> = free
            .iter()
            .filter(|p| written.contains(*p))
            .cloned()
            .collect();
        if self.locks.is_empty() || !theirs.is_empty() {
            let free = if theirs.is_empty() { free } else { theirs };
            if !free.is_empty() {
                let (p, by) = (self.rng.pick(&free).clone(), self.user());
                self.steps.push(format!("{by} locks {p} and keeps it"));
                self.take(&p, &by).await;
            }
        }
        let start = self.policy.clone();
        let mut policies = Vec::new();
        for _ in 0..1 + self.rng.below(3) {
            let next = match self.rng.below(2) {
                0 if self.policy != Policy::default() => Policy::default(),
                _ => self.next_policy().0,
            };
            self.policy = next.clone();
            policies.push(next);
        }
        if self.policy != start && self.rng.below(3) > 0 {
            policies.push(start.clone());
        }
        self.policy = start;
        let edit = policies[..policies.len() - 1].iter().enumerate();
        let edit: Vec<(usize, String)> = edit
            .flat_map(|(n, policy)| {
                let open = |p: &&String| policy.mode(p) == Mode::Shared;
                self.live.keys().filter(open).map(move |p| (n, p.clone()))
            })
            .collect();
        let held = |(_, p): &&(usize, String)| self.locks.contains_key(p);
        let over_a_lock: Vec<(usize, String)> = edit.iter().filter(held).cloned().collect();
        let edit = match self.rng.below(3) {
            0 if !over_a_lock.is_empty() => over_a_lock,
            _ => edit,
        };
        let edit = match edit.is_empty() || self.rng.below(2) == 0 {
            true => None,
            false => Some(self.rng.pick(&edit).clone()),
        };
        let last = policies.last().unwrap().clone();
        let open: Vec<(usize, String)> = policies[..policies.len() - 1]
            .iter()
            .enumerate()
            .flat_map(|(n, policy)| {
                let free = |p: &&String| {
                    policy.mode(p) == Mode::Shared
                        && self.policy.mode(p) == Mode::Exclusive
                        && !self.locks.contains_key(*p)
                        && edit.as_ref().is_none_or(|(_, e)| e != *p)
                };
                self.live.keys().filter(free).map(move |p| (n, p.clone()))
            })
            .collect();
        let apart = match open.is_empty() || self.rng.below(2) == 0 {
            true => None,
            false => {
                let (n, p) = self.rng.pick(&open).clone();
                let (commit, files) = self.write_apart(&p).await;
                Some((n, p, commit, files))
            }
        };
        // A later merge under an exclusive policy would meet the stale version as a conflict, so it comes last.
        let after = apart.as_ref().map_or(0, |(n, ..)| *n);
        let shared = |n: &usize| {
            let mut paths = written.iter();
            paths.all(|p| policies[*n].mode(p) == Mode::Shared)
        };
        let fits: Vec<usize> = (after..policies.len() - 1).filter(shared).collect();
        let side_at = match written.is_empty() || fits.is_empty() || self.rng.below(3) == 0 {
            true => None,
            false => Some(*self.rng.pick(&fits)),
        };
        self.steps.push(format!(
            "carol pushes {} policies at once, an edit after {edit:?}, the lock's branch merged after {:?}, the stale one \
             after {side_at:?}",
            policies.len(),
            apart.as_ref().map(|(n, p, ..)| (n, p))
        ));
        let now = crate::Clock::now(&*self.h.clock).timestamp() - T0;
        let mut tip = self.h.svc.head_of("main").await.unwrap();
        let mut built = Vec::new();
        let mut edited = None;
        // Each merge with the commit before it, and whether it is of the stale branch.
        let mut merged = Vec::new();
        for (n, policy) in policies.iter().enumerate() {
            let text = blob(&self.h, &policy.text()).await;
            let files = |live: &BTreeMap<String, File>| {
                let mut files = Files::new();
                set(&mut files, POLICY, text);
                for (p, f) in live {
                    set(&mut files, p, f.id);
                }
                files
            };
            // Every other seed keeps the dates in order, and the order of the log checked.
            let skew = self.rng.below(800_000) as i64 - 400_000;
            self.misdated |= self.seed.is_multiple_of(2);
            let date = if self.misdated { now + skew } else { now };
            let commit = build(&files(&self.live), tip, "policy pushed", date);
            tip = Some(commit.id);
            self.states
                .push((commit.id, self.live.clone(), policy.clone()));
            built.push(commit);
            if let Some((_, p)) = edit.as_ref().filter(|(at, _)| *at == n) {
                let file = self.file(p, "carol").await;
                self.live.insert(p.clone(), file);
                let commit = build(&files(&self.live), tip, "edit", now);
                tip = Some(commit.id);
                self.states
                    .push((commit.id, self.live.clone(), policy.clone()));
                edited = Some((p.clone(), commit.id));
                built.push(commit);
            }
            let mut brought = Vec::new();
            if let Some((_, p, commit, theirs)) = apart.as_ref().filter(|(at, ..)| *at == n) {
                let mut after = self.live.clone();
                match theirs.get(p) {
                    Some(f) => after.insert(p.clone(), f.clone()),
                    None => after.remove(p),
                };
                self.live = after;
                brought.push((false, *commit, self.live.clone()));
            }
            if side_at == Some(n)
                && let Some(mut side) = self.side.take()
            {
                let after = self.merged_under(&side, policy);
                brought.push((true, side.commits.last().unwrap().1.commit, after.clone()));
                self.live = after;
                for (p, written) in std::mem::take(&mut side.commits) {
                    let log = self.log.entry(p).or_default();
                    log.push(written);
                    log.sort_by_key(|w| w.at);
                }
                side.base = side.files.clone();
                self.side = Some(side);
            }
            for (stale, theirs, after) in brought {
                let ours = tip.unwrap();
                let commit = build_merge(&files(&after), vec![ours, theirs], "merge", now);
                tip = Some(commit.id);
                self.states.push((commit.id, after, policy.clone()));
                self.merges.insert(commit.id);
                merged.push((stale, policy.clone(), ours, commit.id));
                built.push(commit);
            }
        }
        self.known.extend(built.iter().map(|b| b.id));
        let parts = objects(&built.iter().collect::<Vec<_>>());
        let carol = who("carol");
        let base = self.base("main", POLICY).await;
        lock_policy(&self.h, "main", "carol", base).await;
        let pushed = self.h.svc.push_commits_recorded(&carol, "main", parts);
        pushed
            .await
            .unwrap_or_else(|e| panic!("push policies: {e}\n{}", self.ctx()));
        let mut moved: BTreeSet<String> = BTreeSet::new();
        for (stale, policy, before, merge) in &merged {
            for p in POOL {
                let at = path(p);
                // A shared version has no number; the commit that last changed the file tells it apart.
                let at = async |commit: &ObjectId| {
                    let (store, repo) = (&self.h.store, self.h.svc.repo());
                    let rev = store.revision_at(repo, commit, &at).await.unwrap();
                    let file = store.file_at(repo, commit, &at).await.unwrap();
                    (rev.map(|r| r.id), file.map(|f| f.commit))
                };
                if policy.mode(p) == Mode::Shared && at(before).await != at(merge).await {
                    moved.insert(p.to_string());
                    let held = self.locks.contains_key(p) && last.mode(p) == Mode::Exclusive;
                    self.seen.merged_between[usize::from(!stale)] += usize::from(held);
                }
            }
        }
        if let Some((p, commit)) = &edited {
            let written = self.written(*commit);
            self.log.entry(p.clone()).or_default().push(written);
            self.removed_shared.remove(p);
            self.authors.insert(*commit, "carol".into());
            moved.insert(p.clone());
        }
        for p in &moved {
            let both = self.policy.mode(p) == Mode::Exclusive && last.mode(p) == Mode::Exclusive;
            if both {
                let there = usize::from(self.live.contains_key(p));
                *self.exclusive.entry(p.clone()).or_default() += there;
                let released = self.locks.remove(p).is_some();
                self.seen.together[1] += usize::from(released);
            }
        }
        if apart.is_some() {
            let gone = self.h.svc.delete_branch(&carol, "apart", true);
            gone.await.unwrap();
        }
        self.turn_to(last);
        self.seen.together[0] += usize::from(!self.locks.is_empty());
        self.sync().await;
        let held = self.locks.keys().cloned();
        held.chain(moved).collect()
    }

    /// The single file and the folder both the other way round.
    fn turned(&self) -> Policy {
        let mut next = Policy {
            folder: !self.policy.folder,
            ..Policy::default()
        };
        if !self.policy.only.contains(POOL[0]) {
            next.only.insert(POOL[0].to_string());
        }
        next
    }

    fn next_policy(&mut self) -> (Policy, &'static str) {
        let group: Vec<String> = POOL[1..].iter().map(|s| s.to_string()).collect();
        loop {
            let mut next = self.policy.clone();
            let what = match self.rng.below(6) {
                0 => {
                    if !next.only.remove(POOL[0]) {
                        next.only.insert(POOL[0].to_string());
                    }
                    "the single file flips"
                }
                1 => {
                    next.folder = !next.folder;
                    "the folder flips"
                }
                2 => {
                    next.folder = false;
                    next.only = group
                        .iter()
                        .filter(|_| self.rng.below(2) == 0)
                        .cloned()
                        .collect();
                    "part of the folder is exclusive"
                }
                3 => {
                    next = Policy::default();
                    "everything shared"
                }
                4 => {
                    next.folder = true;
                    next.only.insert(POOL[0].to_string());
                    "everything exclusive"
                }
                _ => {
                    next = self.previous.clone();
                    "the last change is undone"
                }
            };
            if next != self.policy {
                return (next, what);
            }
        }
    }

    /// Records the first-parent commits main gained since the last look, each with the state after the step.
    async fn sync(&mut self) {
        let mut head = self.h.svc.head_of("main").await.unwrap();
        let mut fresh = Vec::new();
        while let Some(id) = head {
            if !self.known.insert(id) {
                break;
            }
            fresh.push(id);
            head = self
                .h
                .svc
                .get_commit(&id)
                .await
                .unwrap()
                .parents
                .first()
                .copied();
        }
        for id in fresh.into_iter().rev() {
            self.states
                .push((id, self.live.clone(), self.policy.clone()));
        }
    }

    async fn probe(&mut self) {
        let exclusive: Vec<String> = self
            .live
            .keys()
            .filter(|p| self.policy.mode(p) == Mode::Exclusive)
            .cloned()
            .collect();
        if exclusive.is_empty() {
            return;
        }
        let p = self.rng.pick(&exclusive).clone();
        let intruder = ["dave", "erin"][self.rng.below(2)];
        let base = self.base("main", &p).await;
        let id = blob(&self.h, "refused").await;
        let err = checkin_on(
            &self.h,
            "main",
            &who(intruder),
            &path(&p),
            id,
            FileMode::Regular,
            base,
            "no lock".into(),
        )
        .await
        .expect_err(&format!(
            "{intruder} wrote exclusive {p} without a lock\n{}",
            self.ctx()
        ));
        assert!(
            matches!(
                err,
                PynError::LockRequired(_) | PynError::LockHeld { .. } | PynError::NotLocked(_)
            ),
            "{err}\n{}",
            self.ctx()
        );
    }

    /// One step other than a flip of everything; returns the paths to look at.
    async fn step(&mut self) -> Vec<String> {
        match self.rng.below(19) {
            0 | 1 => {
                let (next, what) = self.next_policy();
                let turned = |p: &&str| self.policy.mode(p) != next.mode(p);
                let touched = POOL.into_iter().filter(turned).map(|p| p.to_string());
                let touched = touched.take(2).collect();
                self.change_policy(next, what).await;
                touched
            }
            2..=4 => {
                let p = self.rng.pick(&POOL).to_string();
                self.edit(&p).await;
                if self.rng.below(3) == 0 {
                    self.edit(&p).await;
                }
                vec![p]
            }
            5 => {
                let live: Vec<String> = self.live.keys().cloned().collect();
                if live.is_empty() {
                    return Vec::new();
                }
                let p = self.rng.pick(&live).clone();
                self.remove(&p, None).await;
                vec![p]
            }
            6 => {
                let live: Vec<String> = self.live.keys().cloned().collect();
                let free: Vec<String> = POOL
                    .iter()
                    .filter(|p| !self.live.contains_key(**p))
                    .map(|p| p.to_string())
                    .collect();
                if live.is_empty() || free.is_empty() {
                    return Vec::new();
                }
                let (from, to) = (self.rng.pick(&live).clone(), self.rng.pick(&free).clone());
                self.remove(&from, Some(&to)).await;
                vec![from, to]
            }
            7 => {
                let held: Vec<String> = self
                    .live
                    .keys()
                    .filter(|p| {
                        self.policy.mode(p) == Mode::Exclusive && !self.locks.contains_key(*p)
                    })
                    .cloned()
                    .collect();
                if !held.is_empty() {
                    let p = self.rng.pick(&held).clone();
                    let by = self.user();
                    self.steps.push(format!("{by} locks {p} and keeps it"));
                    self.take(&p, &by).await;
                }
                Vec::new()
            }
            8 => self.land_and_change_again().await,
            9 | 10 => self.push_policies().await,
            _ => self.side_step().await,
        }
    }

    async fn start_side(&mut self) {
        self.steps.push("a branch is created".into());
        self.h
            .svc
            .create_branch(&who("alice"), "side", Some("main"))
            .await
            .unwrap();
        self.side = Some(Side {
            policy: self.policy.clone(),
            files: self.live.clone(),
            base: self.live.clone(),
            commits: Vec::new(),
        });
    }

    /// Adds, edits or deletes one file on the branch, where its own policy has the path shared and nobody holds it.
    async fn change_side(&mut self) {
        let Some(side) = &self.side else { return };
        let free: Vec<&str> = POOL
            .into_iter()
            .filter(|p| side.policy.mode(p) == Mode::Shared && !self.locks.contains_key(*p))
            .collect();
        if free.is_empty() {
            return;
        }
        let p = self.rng.pick(&free).to_string();
        let delete = self.rng.below(3) == 0;
        self.write_side(p, delete).await;
    }

    async fn write_side(&mut self, p: String, delete: bool) {
        let Some(mut side) = self.side.take() else {
            return;
        };
        let author = self.user();
        let base = self.base("side", &p).await;
        let held = side.files.contains_key(&p);
        let commit = if held && delete {
            self.steps
                .push(format!("{author} deletes {p} on the branch"));
            let gone = vec![Deletion {
                path: path(&p),
                base,
            }];
            let done = changes_on(
                &self.h,
                "side",
                &who(&author),
                Vec::new(),
                gone,
                format!("delete {p}"),
            )
            .await;
            side.files.remove(&p);
            self.seen.side_deletes += 1;
            done.map(|revs| revs[0].commit)
        } else {
            let what = if held { "edits" } else { "adds" };
            self.steps
                .push(format!("{author} {what} {p} on the branch"));
            match held {
                true => self.seen.side_edits += 1,
                false => self.seen.side_adds += 1,
            }
            let file = self.file(&p, &author).await;
            let done = checkin_on(
                &self.h,
                "side",
                &who(&author),
                &path(&p),
                file.id,
                FileMode::Regular,
                base,
                file.text.clone(),
            )
            .await;
            side.files.insert(p.clone(), file);
            done.map(|rev| rev.commit)
        };
        let commit = commit.unwrap_or_else(|e| panic!("on the branch, {p}: {e}\n{}", self.ctx()));
        let written = self.written(commit);
        side.commits.push((p, written));
        self.authors.insert(commit, author);
        self.known.insert(commit);
        self.states
            .push((commit, side.files.clone(), side.policy.clone()));
        self.side = Some(side);
    }

    async fn drop_side(&mut self) {
        if self.side.take().is_none() {
            return;
        }
        self.steps.push("the branch is dropped".into());
        self.seen.dropped += 1;
        self.h
            .svc
            .delete_branch(&who("alice"), "side", true)
            .await
            .unwrap();
    }

    /// A branch behind the policy adds a file, which main takes although the path is exclusive there; then the branch
    /// changes it again, with no change of mode in between.
    async fn land_and_change_again(&mut self) -> Vec<String> {
        let p = self.rng.pick(&POOL).to_string();
        self.drop_side().await;
        if self.policy != Policy::default() {
            self.change_policy(Policy::default(), "everything shared")
                .await;
        }
        if self.live.contains_key(&p) {
            self.remove(&p, None).await;
        }
        self.start_side().await;
        let next = self.turned();
        self.change_policy(next, "everything flips").await;
        let pushed = self.rng.below(2) == 0;
        self.write_side(p.clone(), false).await;
        self.merge_side(pushed).await;
        let delete = self.rng.below(2) == 0;
        self.write_side(p.clone(), delete).await;
        let pushed = self.rng.below(2) == 0;
        self.merge_side(pushed).await;
        self.seen.landed[usize::from(pushed)] += 1;
        vec![p]
    }

    fn fate(&self, side: &Side, p: &str) -> Fate {
        let (ours, theirs, base) = (self.live.get(p), side.files.get(p), side.base.get(p));
        let touched = side.commits.iter().any(|(q, _)| q == p);
        if !touched || same(ours, theirs) {
            return Fate::Stays;
        }
        match self.policy.mode(p) {
            Mode::Shared if same(theirs, base) => Fate::Stays,
            Mode::Shared if same(ours, base) => Fate::Taken,
            Mode::Exclusive if base.is_none() && theirs.is_none() => Fate::Stays,
            Mode::Exclusive if base.is_none() && ours.is_none() => Fate::Taken,
            _ => Fate::Conflict,
        }
    }

    async fn give_locks_back(&mut self) {
        for (p, holder) in std::mem::take(&mut self.locks) {
            self.h.svc.release(&path(&p), &user(&holder)).await.unwrap();
        }
    }

    async fn lock_to_merge(&self, paths: &[String]) {
        for p in paths {
            let base = self.base("main", p).await;
            let got = self
                .h
                .svc
                .checkout_on("main", &path(p), &user("alice"), base)
                .await;
            assert!(got.is_ok(), "lock {p}: {got:?}\n{}", self.ctx());
        }
    }

    fn refused(&self, err: &PynError, conflicts: &[String]) {
        let paths: Vec<RepoPath> = conflicts.iter().map(|p| path(p)).collect();
        assert!(
            matches!(err, PynError::MergeConflict(p) if *p == paths),
            "{err}, not a conflict on {conflicts:?}\n{}",
            self.ctx()
        );
    }

    /// Merges the branch into main, as the server's own merge or as one made locally and pushed. Without a resolution the
    /// conflicts refuse it, and a branch's version of an exclusive file never replaces main's without the lock.
    async fn merge_side(&mut self, pushed: bool) -> Vec<String> {
        let Some(side) = self.side.take() else {
            return Vec::new();
        };
        if side.commits.is_empty() {
            self.side = Some(side);
            return Vec::new();
        }
        self.give_locks_back().await;
        let fates: BTreeMap<&str, Fate> = POOL.iter().map(|p| (*p, self.fate(&side, p))).collect();
        self.steps.push(format!(
            "the branch is merged {}: {fates:?}",
            if pushed {
                "locally and pushed"
            } else {
                "by the server"
            }
        ));
        let of = |fate: Fate| -> Vec<String> {
            let some = fates.iter().filter(|(_, f)| **f == fate);
            some.map(|(p, _)| p.to_string()).collect()
        };
        let conflicts = of(Fate::Conflict);
        let exclusive: Vec<String> = conflicts
            .iter()
            .filter(|p| self.policy.mode(p) == Mode::Exclusive)
            .cloned()
            .collect();
        let mut after = self.live.clone();
        for p in of(Fate::Taken) {
            match side.files.get(&p) {
                Some(f) => after.insert(p, f.clone()),
                None => after.remove(&p),
            };
        }
        let left = self.removed_shared.iter().filter(|p| {
            let alone = !side.commits.iter().any(|(q, _)| q == *p);
            alone
                && !self.live.contains_key(*p)
                && side.base.contains_key(*p)
                && self.policy.mode(p) == Mode::Exclusive
        });
        self.seen.left[usize::from(pushed)] += left.count();
        let before = self.h.svc.head_of("main").await.unwrap();
        // The side's content for some conflicts, main's for the others; a server merge resolves to content only.
        let mut resolved = after.clone();
        for p in &conflicts {
            let theirs = side.files.get(p);
            let take = !self.live.contains_key(p) || self.rng.below(2) == 0;
            match theirs {
                Some(f) if take => resolved.insert(p.clone(), f.clone()),
                None if take && pushed => resolved.remove(p),
                _ => None,
            };
        }
        let overwrites = exclusive
            .iter()
            .any(|p| self.live.contains_key(p) && !same(self.live.get(p), resolved.get(p)));
        self.seen.refused_without_lock += usize::from(overwrites);
        // A file taken back onto main, which deleted it, is locked too.
        let back = POOL.iter().map(|p| p.to_string()).filter(|p| {
            resolved.contains_key(p)
                && !self.live.contains_key(p)
                && self.log.contains_key(p)
                && self.policy.mode(p) == Mode::Exclusive
                && !exclusive.contains(p)
        });
        let back: Vec<String> = back.collect();
        self.lock_to_merge(&back).await;
        let merged = if pushed {
            self.push_merge(&side, (&after, &resolved), &exclusive, overwrites)
                .await
        } else {
            self.server_merge(&resolved, (&conflicts, &exclusive), overwrites)
                .await
        };
        self.seen.merges[usize::from(pushed)] += 1;
        self.seen.resolved[usize::from(pushed)] += exclusive.len();
        assert_ne!(Some(merged), before, "{}", self.ctx());
        if self.known.contains(&merged) {
            assert!(!pushed, "{}", self.ctx());
        } else {
            self.merges.insert(merged);
        }
        for lock in self.h.svc.locks().await.unwrap() {
            let alice = user("alice");
            self.h.svc.release(&lock.path, &alice).await.unwrap();
        }
        self.live = resolved;
        for (p, written) in &side.commits {
            let log = self.log.entry(p.clone()).or_default();
            log.push(*written);
            log.sort_by_key(|w| w.at);
        }
        // The branch writes without numbers, so a file taken onto an exclusive path gets one.
        for p in of(Fate::Taken) {
            if self.policy.mode(&p) == Mode::Exclusive && self.live.contains_key(&p) {
                *self.exclusive.entry(p).or_default() += 1;
            }
        }
        // A resolution is one more exclusive version, or the revision that already holds the content.
        for p in &exclusive {
            let now = self.exclusive_versions(p).await;
            let was = self.exclusive.entry(p.clone()).or_default();
            assert!(now == *was || now == *was + 1, "{p}: {was} then {now}");
            *was = now;
        }
        self.sync().await;
        self.side = Some(Side {
            base: side.files.clone(),
            commits: Vec::new(),
            ..side
        });
        fates
            .into_iter()
            .filter(|(_, f)| *f != Fate::Stays)
            .map(|(p, _)| p.to_string())
            .collect()
    }

    async fn server_merge(
        &self,
        resolved: &BTreeMap<String, File>,
        (conflicts, exclusive): (&[String], &[String]),
        overwrites: bool,
    ) -> ObjectId {
        let mut request = MergeRequest {
            source: "side".into(),
            target: Some("main".into()),
            fast_forward: FastForward::Allow,
            message: None,
            expect_target: None,
            resolutions: Vec::new(),
        };
        let svc = &self.h.svc;
        let before = svc.head_of("main").await.unwrap();
        let preview = svc.merge_preview(&request).await.unwrap();
        let found: Vec<String> = preview
            .conflicts
            .iter()
            .map(|c| c.path.to_string())
            .collect();
        assert_eq!(found, conflicts, "conflicts\n{}", self.ctx());
        for c in &preview.conflicts {
            let conversion = c.kind == ConflictKind::ExclusiveConversion;
            assert_eq!(
                conversion,
                exclusive.contains(&c.path.to_string()),
                "{c:?}\n{}",
                self.ctx()
            );
        }
        if !conflicts.is_empty() {
            let err = svc.merge(&who("alice"), request.clone()).await.unwrap_err();
            self.refused(&err, conflicts);
            request.resolutions = conflicts
                .iter()
                .map(|p| Resolution {
                    path: path(p),
                    content: resolved[p].id,
                    file_mode: FileMode::Regular,
                })
                .collect();
        }
        if overwrites {
            let err = svc.merge(&who("alice"), request.clone()).await.unwrap_err();
            assert!(
                matches!(err, PynError::LockRequired(_) | PynError::NotLocked(_)),
                "{err}\n{}",
                self.ctx()
            );
        }
        assert_eq!(svc.head_of("main").await.unwrap(), before);
        self.lock_to_merge(exclusive).await;
        let report = svc
            .merge(&who("alice"), request)
            .await
            .unwrap_or_else(|e| panic!("merge: {e}\n{}", self.ctx()));
        assert!(
            matches!(
                report.outcome,
                MergeOutcome::FastForward | MergeOutcome::Merge
            ),
            "{:?}\n{}",
            report.outcome,
            self.ctx()
        );
        report.commit.unwrap()
    }

    async fn push_merge(
        &self,
        side: &Side,
        (unresolved, resolved): (&BTreeMap<String, File>, &BTreeMap<String, File>),
        exclusive: &[String],
        overwrites: bool,
    ) -> ObjectId {
        let svc = &self.h.svc;
        let main = svc.head_of("main").await.unwrap().unwrap();
        let theirs = side.commits.last().unwrap().1.commit;
        let policy = svc.revision_on("main", &path(POLICY)).await.unwrap();
        let policy = policy.unwrap().content;
        // Dated by the same clock as the server's commits, which the log sorts by.
        let now = crate::Clock::now(&*self.h.clock).timestamp() - T0;
        let built = |live: &BTreeMap<String, File>| {
            let mut files = Files::new();
            set(&mut files, POLICY, policy);
            for (p, f) in live {
                set(&mut files, p, f.id);
            }
            build_merge(&files, vec![main, theirs], "merge side", now)
        };
        let push = async |live: &BTreeMap<String, File>| {
            let merge = built(live);
            svc.push_commits_recorded(&who("alice"), "main", objects(&[&merge]))
                .await
                .map(|_| merge.id)
        };
        if !exclusive.is_empty() {
            self.refused(&push(unresolved).await.unwrap_err(), exclusive);
        }
        if overwrites {
            let err = push(resolved).await.unwrap_err();
            assert!(
                matches!(
                    err,
                    PynError::LockRequired(_) | PynError::NotLocked(_) | PynError::MergeConflict(_)
                ),
                "{err}\n{}",
                self.ctx()
            );
        }
        assert_eq!(svc.head_of("main").await.unwrap(), Some(main));
        self.lock_to_merge(exclusive).await;
        push(resolved)
            .await
            .unwrap_or_else(|e| panic!("push the merge: {e}\n{}", self.ctx()))
    }

    async fn side_step(&mut self) -> Vec<String> {
        if self.side.is_none() {
            self.start_side().await;
            return Vec::new();
        }
        match self.rng.below(10) {
            0..=4 => {
                self.change_side().await;
                Vec::new()
            }
            5 => {
                self.drop_side().await;
                Vec::new()
            }
            n => self.merge_side(n % 2 == 0).await,
        }
    }

    async fn exclusive_versions(&self, p: &str) -> usize {
        let revs = self.h.svc.history(&path(p)).await.unwrap();
        let exclusive = |r: &&crate::Revision| r.mode == Some(Mode::Exclusive);
        revs.iter().filter(exclusive).count()
    }

    async fn path_log(&self, p: &str) -> Vec<ObjectId> {
        let filter = CommitFilter {
            path: Some(path(p)),
            ..Default::default()
        };
        let (mut commits, mut before) = (Vec::new(), None);
        loop {
            let page = self
                .h
                .svc
                .commits_filtered("main", None, &filter, before.as_ref(), Some(200))
                .await
                .unwrap();
            commits.extend(page.commits);
            match page.next {
                Some(next) => before = Some(next),
                None => break,
            }
        }
        let mut ids = Vec::new();
        for c in commits.iter().rev() {
            let policy = c.message.starts_with("policy ");
            if !policy
                && !c.message.starts_with("Convert to exclusive")
                && !self.merges.contains(&c.id)
            {
                ids.push(c.id);
            }
        }
        ids
    }

    /// Reads the parents of every commit made, and of those below them, once.
    async fn load_parents(&mut self) {
        let mut todo: Vec<ObjectId> = self.states.iter().map(|(c, ..)| *c).collect();
        while !todo.is_empty() {
            todo.retain(|c| !self.parents.contains_key(c));
            todo.sort_by_key(ObjectId::to_hex);
            todo.dedup();
            let mut next = Vec::new();
            for some in todo.chunks(16) {
                let made = some.iter().map(|c| self.h.svc.get_commit(c));
                for (c, made) in some.iter().zip(futures_util::future::join_all(made).await) {
                    let parents = made.unwrap().parents;
                    next.extend(parents.iter().copied());
                    self.parents.insert(*c, parents);
                }
            }
            todo = next;
        }
    }

    fn below(&self, from: &ObjectId, c: &ObjectId) -> bool {
        let (mut stack, mut seen) = (vec![*from], HashSet::new());
        while let Some(id) = stack.pop() {
            if id == *c {
                return true;
            }
            if seen.insert(id) {
                stack.extend(self.parents.get(&id).into_iter().flatten().copied());
            }
        }
        false
    }

    fn entry_at(&self, commit: &ObjectId, p: &str) -> Option<Option<ObjectId>> {
        let (_, files, _) = self.states.iter().find(|(c, ..)| c == commit)?;
        Some(files.get(p).map(|f| f.id))
    }

    /// Whether a merge below which `c` lies took, at `p`, the entry of a parent that does not have `c`.
    fn left_out_by_a_merge(&self, c: &ObjectId, p: &str) -> bool {
        self.merges.iter().any(|m| {
            self.below(m, c)
                && self.parents.get(m).into_iter().flatten().any(|q| {
                    !self.below(q, c)
                        && self
                            .entry_at(q, p)
                            .is_some_and(|at| Some(at) == self.entry_at(m, p))
                })
        })
    }

    async fn check_path(&mut self, p: &str) {
        let text = self.ctx();
        let ctx = || &text;
        let at = path(p);
        let (mut seen, revs) =
            futures_util::future::join(self.path_log(p), self.h.svc.history(&at)).await;
        let unique: HashSet<_> = seen.iter().collect();
        assert_eq!(unique.len(), seen.len(), "{p}: a commit twice\n{}", ctx());
        let mut want: Vec<ObjectId> = self
            .log
            .get(p)
            .map(|log| log.iter().map(|w| w.commit).collect())
            .unwrap_or_default();
        // A merge that takes one side's entry leaves that side's commits out, as git does; an exclusive revision stays.
        let missing: Vec<_> = want.iter().filter(|c| !seen.contains(c)).collect();
        if !missing.is_empty() {
            self.load_parents().await;
        }
        for c in missing {
            let numbered = revs.as_ref().is_ok_and(|revs| {
                revs.iter()
                    .any(|r| r.commit == *c && r.mode == Some(Mode::Exclusive))
            });
            assert!(
                !numbered && self.left_out_by_a_merge(c, p),
                "{p}: {} is missing\n{}",
                &c.to_hex()[..6],
                ctx()
            );
        }
        want.retain(|c| seen.contains(c));
        if self.misdated {
            seen.sort_by_key(ObjectId::to_hex);
            want.sort_by_key(ObjectId::to_hex);
        }
        let short = |v: &[ObjectId]| {
            v.iter()
                .map(|c| c.to_hex()[..6].to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(short(&seen), short(&want), "{p}: the log\n{}", ctx());
        let revs = revs.unwrap();
        let mut numbers = HashMap::new();
        for r in revs.iter().filter(|r| r.mode == Some(Mode::Exclusive)) {
            let named = (r.commit, r.content, r.deleted);
            let twice = numbers.insert((p.to_string(), r.id), named);
            assert!(twice.is_none(), "{p}: r{} twice\n{}", r.id, ctx());
        }
        let highest = self.numbers.keys().filter(|(q, _)| q == p);
        let highest = highest.map(|(_, id)| *id).max();
        for (key, was) in self.numbers.iter().filter(|((q, _), _)| q == p) {
            let now = numbers.get(key);
            assert_eq!(now, Some(was), "{p}: r{} names another\n{}", key.1, ctx());
        }
        for (key, named) in numbers
            .iter()
            .filter(|(k, _)| !self.numbers.contains_key(k))
        {
            assert!(Some(key.1) > highest, "{p}: r{} is late\n{}", key.1, ctx());
            let commit = self.h.svc.get_commit(&named.0).await.unwrap();
            let there = commit
                .revisions
                .iter()
                .any(|r| (r.path.as_str(), r.id, r.content) == (key.0.as_str(), key.1, named.1));
            assert!(there, "{p}: r{} is not in its commit\n{}", key.1, ctx());
        }
        let want = self.exclusive.get(p).copied().unwrap_or(0);
        assert_eq!(
            numbers.len(),
            want,
            "{p}: exclusive versions {numbers:?}\n{}",
            ctx()
        );
        self.numbers.extend(numbers);
    }

    async fn check_head(&self) {
        let ctx = || self.ctx();
        let svc = &self.h.svc;
        let (snap, locks, side) =
            futures_util::future::join3(svc.snapshot_on("main"), svc.locks(), async {
                match &self.side {
                    Some(_) => Some(svc.snapshot_on("side").await.unwrap()),
                    None => None,
                }
            })
            .await;
        let snap = snap.unwrap();
        let mut seen = BTreeMap::new();
        for e in snap
            .entries
            .iter()
            .filter(|e| e.revision.as_ref().is_none_or(|r| !r.deleted))
        {
            seen.insert(e.path.to_string(), (e.mode, e.content));
        }
        seen.remove(POLICY);
        let want: BTreeMap<_, _> = self
            .live
            .iter()
            .map(|(p, f)| (p.clone(), (self.policy.mode(p), f.id)))
            .collect();
        assert_eq!(seen, want, "head of main\n{}", ctx());
        let locks: BTreeMap<String, String> = locks
            .unwrap()
            .into_iter()
            .map(|l| (l.path.to_string(), l.holder.account().to_string()))
            .collect();
        assert_eq!(locks, self.locks, "locks\n{}", ctx());
        if let Some((side, snap)) = self.side.as_ref().zip(side) {
            let mut seen = BTreeMap::new();
            for e in snap
                .entries
                .iter()
                .filter(|e| e.revision.as_ref().is_none_or(|r| !r.deleted))
            {
                seen.insert(e.path.to_string(), (e.mode, e.content));
            }
            seen.remove(POLICY);
            let want: BTreeMap<_, _> = side
                .files
                .iter()
                .map(|(p, f)| (p.clone(), (side.policy.mode(p), f.id)))
                .collect();
            assert_eq!(
                seen,
                want,
                "a branch keeps its files and the policy it started with\n{}",
                ctx()
            );
        }
    }

    /// Every commit ever made still reads as it did: its files, their content, their modes and its author.
    async fn check_history(&mut self) {
        let text = self.ctx();
        let ctx = || &text;
        let mut read = HashSet::new();
        let mut snaps = Vec::new();
        for some in self.states.chunks(8) {
            let some = some.iter().map(|(c, ..)| self.h.svc.snapshot(Some(c)));
            snaps.extend(futures_util::future::join_all(some).await);
        }
        for ((commit, files, policy), snap) in self.states.iter().zip(snaps) {
            let snap = snap.unwrap();
            let mut seen = BTreeMap::new();
            for e in snap
                .entries
                .iter()
                .filter(|e| e.revision.as_ref().is_none_or(|r| !r.deleted))
            {
                seen.insert(e.path.to_string(), (e.mode, e.content));
            }
            seen.remove(POLICY);
            let want: BTreeMap<_, _> = files
                .iter()
                .map(|(p, f)| (p.clone(), (policy.mode(p), f.id)))
                .collect();
            assert_eq!(seen, want, "the files at commit {commit}\n{}", ctx());
            let at = self.h.svc.resolve_read(&commit.to_hex()).await.unwrap();
            for (p, f) in files {
                if !read.insert((p.clone(), f.id)) {
                    continue;
                }
                let (_, mut stream) = self
                    .h
                    .svc
                    .read_stream_at(&at, &path(p), None, None)
                    .await
                    .unwrap();
                let mut bytes = Vec::new();
                tokio::io::AsyncReadExt::read_to_end(&mut stream.reader, &mut bytes)
                    .await
                    .unwrap();
                assert_eq!(
                    bytes,
                    f.text.as_bytes(),
                    "{p} at commit {commit}\n{}",
                    ctx()
                );
            }
        }
        let authors: Vec<_> = self.authors.iter().collect();
        for some in authors.chunks(8) {
            let made = some.iter().map(|(c, _)| self.h.svc.get_commit(c));
            let made = futures_util::future::join_all(made).await;
            for ((commit, author), c) in some.iter().zip(made) {
                let by = c.unwrap().author.name;
                assert_eq!(&*by, author.as_str(), "author of {commit}\n{}", ctx());
            }
        }
        for p in POOL {
            self.check_path(p).await;
        }
        let report = self.h.svc.verify(None, true).await.unwrap();
        assert!(
            report.problems.is_empty(),
            "{:?}\n{}",
            report.problems,
            ctx()
        );
    }
}

async fn walk(store: &Store, seed: u64, steps: Option<usize>) -> Seen {
    let h = harness_on(
        store.clone(),
        Arc::new(MemoryObjectStore::new()),
        RepoId::new(format!("walk-{seed:x}")),
        "[meta]\ndefault = \"shared\"\n",
    );
    let mut w = Walk {
        h,
        seed,
        rng: Rng(seed),
        steps: Vec::new(),
        counter: 0,
        policy: Policy::default(),
        previous: Policy::default(),
        policy_commits: 0,
        live: BTreeMap::new(),
        locks: BTreeMap::new(),
        exclusive: BTreeMap::new(),
        log: BTreeMap::new(),
        numbers: HashMap::new(),
        authors: HashMap::new(),
        states: Vec::new(),
        known: HashSet::new(),
        parents: HashMap::new(),
        side: None,
        merges: HashSet::new(),
        removed_shared: BTreeSet::new(),
        misdated: false,
        seen: Seen::default(),
    };
    w.change_policy(Policy::default(), "everything shared")
        .await;
    for p in &POOL[..4] {
        w.edit(p).await;
    }
    let first = Policy {
        folder: true,
        only: BTreeSet::new(),
    };
    w.change_policy(first, "the folder is exclusive").await;
    w.sync().await;
    let mut step = 0;
    while match steps {
        Some(n) => step < n,
        None => w.seen.solo_flips < FLIPS || w.seen.folder_flips < FLIPS,
    } {
        w.h.clock.advance(chrono::Duration::seconds(1));
        if steps.is_none() || w.rng.below(2) == 0 {
            let next = w.turned();
            w.change_policy(next, "everything flips").await;
        }
        for _ in 0..w.rng.below(5) {
            let touched = w.step().await;
            w.sync().await;
            for p in &touched {
                w.check_path(p).await;
            }
        }
        if step % 3 == 0 {
            w.probe().await;
        }
        let p = POOL[step % POOL.len()];
        w.check_path(p).await;
        w.check_head().await;
        step += 1;
    }
    w.check_history().await;
    w.seen
}

fn seeds() -> Vec<u64> {
    if let Ok(one) = std::env::var("PYN_MODE_WALK_SEED") {
        let one = one.trim_start_matches("0x");
        return vec![u64::from_str_radix(one, 16).expect("a hexadecimal seed")];
    }
    let more: u64 = std::env::var("PYN_MODE_WALK_SEEDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    FIXED_SEEDS
        .into_iter()
        .chain((1..=more).filter(|s| !FIXED_SEEDS.contains(s)))
        .collect()
}

pub async fn a_random_walk_over_changes_of_mode_keeps_every_version_and_lock(store: Store) {
    let steps: Option<usize> = std::env::var("PYN_MODE_WALK_STEPS")
        .ok()
        .and_then(|v| v.parse().ok());
    for seed in seeds() {
        let seen = walk(&store, seed, steps).await;
        if steps.is_none() && FIXED_SEEDS.contains(&seed) {
            seen.assert_whole();
        }
    }
}

/// A branch that never touched a path meets no conflict over it, whatever main did to its mode and its file.
pub async fn a_branch_that_left_a_path_alone_meets_no_conflict_when_main_removed_it_as_exclusive(
    store: Store,
) {
    let h = harness_on(
        store,
        Arc::new(MemoryObjectStore::new()),
        RepoId::new("untouched"),
        HEAD,
    );
    let (a, b) = (path("Group/a.bin"), path("Group/b.bin"));
    let put = |p: &RepoPath, text: &'static str, base: Option<RevisionId>, branch: &'static str| {
        let (h, p) = (&h, p.clone());
        async move {
            let c = blob(h, text).await;
            checkin_on(
                h,
                branch,
                &who("alice"),
                &p,
                c,
                FileMode::Regular,
                base,
                text.into(),
            )
            .await
            .unwrap()
        }
    };
    let policy = |text: String, base: Option<RevisionId>| {
        let h = &h;
        async move {
            let c = blob(h, &text).await;
            lock_policy(h, "main", "alice", base).await;
            checkin_on(
                h,
                "main",
                &who("alice"),
                &path(POLICY),
                c,
                FileMode::Regular,
                base,
                "policy".into(),
            )
            .await
            .unwrap()
        }
    };
    let exclusive = format!("{HEAD}[exclusive]\npaths = [\"Group/a.bin\"]\n");
    let p1 = policy(exclusive.clone(), None).await;
    let a1 = put(&a, "a", None, "main").await;
    let b1 = put(&b, "b", None, "main").await;
    h.svc
        .create_branch(&who("alice"), "side", Some("main"))
        .await
        .unwrap();
    let side = put(&b, "b on side", Some(b1.id), "side").await;
    let p2 = policy(HEAD.into(), Some(p1.id)).await;
    let head = h.svc.head(&a).await.unwrap().unwrap();
    assert!(head.id >= a1.id);
    changes_on(
        &h,
        "main",
        &who("alice"),
        Vec::new(),
        vec![Deletion {
            path: a.clone(),
            base: Some(head.id),
        }],
        "remove a".into(),
    )
    .await
    .unwrap();
    policy(exclusive, Some(p2.id)).await;
    let request = MergeRequest {
        source: "side".into(),
        target: Some("main".into()),
        fast_forward: FastForward::Allow,
        message: None,
        expect_target: None,
        resolutions: Vec::new(),
    };
    let preview = h.svc.merge_preview(&request).await.unwrap();
    assert!(
        preview.conflicts.is_empty(),
        "side {side:?} changed only b: {:?}",
        preview.conflicts
    );
}

const FILES: usize = 7;
/// Paths one conversion commit takes here, so that a cut falls between two of them.
const CHUNK: usize = 3;

fn big(i: usize) -> RepoPath {
    path(&format!("Big/f{i:02}.bin"))
}

/// `named` only makes the text another one.
fn folder_policy(exclusive: &[usize], named: &str) -> String {
    if exclusive.is_empty() {
        return format!("# {named}\n{HEAD}");
    }
    let paths: Vec<String> = exclusive
        .iter()
        .map(|i| format!("\"{}\"", big(*i)))
        .collect();
    format!(
        "# {named}\n{HEAD}[exclusive]\npaths = [{}]\n",
        paths.join(", ")
    )
}

async fn set_policy(h: &Harness, exclusive: &[usize], named: &str) {
    write_policy(h, &folder_policy(exclusive, named))
        .await
        .await
        .unwrap();
}

/// Takes `by`'s lock on the policy file, which only its first version goes without.
async fn lock_policy(h: &Harness, branch: &str, by: &str, base: Option<RevisionId>) {
    if base.is_some() {
        let (file, holder) = (path(POLICY), user(by));
        let lock = h.svc.checkout_on(branch, &file, &holder, base);
        lock.await.unwrap();
    }
}

/// The check-in of `text` as the policy, to run when awaited.
async fn write_policy(
    h: &Harness,
    text: &str,
) -> impl Future<Output = crate::Result<crate::Revision>> + use<> {
    let base = h.svc.revision_on("main", &path(POLICY)).await.unwrap();
    let c = blob(h, text).await;
    lock_policy(h, "main", "alice", base.as_ref().map(|r| r.id)).await;
    let svc = h.svc.clone();
    async move {
        svc.checkin_on(
            "main",
            &who("alice"),
            &path(POLICY),
            c,
            FileMode::Regular,
            base.map(|r| r.id),
            "policy".into(),
        )
        .await
    }
}

/// Runs `write` until the server has read a branch `skip` times and stops it there; false when it finished before.
async fn stop_at(
    hooked: &super::HookedMeta,
    skip: usize,
    write: impl Future<Output = crate::Result<crate::Revision>> + Send + 'static,
) -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};
    let fired = Arc::new(AtomicBool::new(false));
    let seen = fired.clone();
    hooked.after_branch_read(
        skip,
        Box::new(move || {
            Box::pin(async move {
                seen.store(true, Ordering::SeqCst);
                std::future::pending::<()>().await;
            })
        }),
    );
    let task = tokio::spawn(write);
    while !fired.load(Ordering::SeqCst) && !task.is_finished() {
        tokio::task::yield_now().await;
    }
    let stopped = fired.load(Ordering::SeqCst);
    if stopped {
        task.abort();
        let _ = task.await;
    } else {
        task.await.unwrap().unwrap();
    }
    hooked.after_branch_read(usize::MAX, Box::new(|| Box::pin(async {})));
    stopped
}

async fn owes(store: &Store, repo: &RepoId) -> bool {
    let owing = store.pending_policies(100, &[]).await.unwrap();
    owing.contains(repo)
}

async fn converted(h: &Harness, i: usize) -> usize {
    let revs = h.svc.history(&big(i)).await.unwrap();
    revs.iter()
        .filter(|r| r.mode == Some(Mode::Exclusive))
        .count()
}

/// Stops one change of mode at every point in turn, each time followed by the policy that makes `last` exclusive. Returns
/// how many of the stops fell between two conversion commits.
async fn cut_everywhere(store: &Store, cut_to_exclusive: bool, last: &[usize]) -> usize {
    let all: Vec<usize> = (0..FILES).collect();
    let mut halfway = 0;
    let mut cut = 0;
    for skip in 0.. {
        let ctx = format!("to exclusive {cut_to_exclusive}, then {last:?}, cut at {skip}");
        let hooked = super::HookedMeta::over(store.clone());
        let objects = Arc::new(MemoryObjectStore::new());
        let repo = RepoId::new(format!("cut-{cut_to_exclusive}-{}-{skip}", last.len()));
        let server = || {
            let meta = hooked.clone() as Store;
            let mut h = harness_on(meta, objects.clone(), repo.clone(), HEAD);
            let svc = Arc::into_inner(h.svc).unwrap();
            h.svc = Arc::new(svc.with_conversion_chunk(CHUNK));
            h
        };
        let h = server();
        let before: &[usize] = if cut_to_exclusive { &[] } else { &all };
        set_policy(&h, &[], "start").await;
        let mut entries = Vec::new();
        for i in 0..FILES {
            entries.push(ChangeEntry {
                path: big(i),
                content: blob(&h, &format!("file {i}")).await,
                file_mode: FileMode::Regular,
                base: None,
            });
        }
        let first = changes_on(
            &h,
            "main",
            &who("bob"),
            entries,
            Vec::new(),
            "folder".into(),
        )
        .await
        .unwrap()[0]
            .commit;
        if !cut_to_exclusive {
            set_policy(&h, &all, "before").await;
            for i in [0, 1] {
                let base = h.svc.head(&big(i)).await.unwrap().map(|r| r.id);
                h.svc.checkout(&big(i), &user("bob"), base).await.unwrap();
            }
        }
        h.clock.advance(chrono::Duration::seconds(5));
        let turned: &[usize] = if cut_to_exclusive { &all } else { &[] };
        let write = write_policy(&h, &folder_policy(turned, "cut")).await;
        if !stop_at(&hooked, skip, write).await {
            break;
        }
        if !owes(store, &repo).await {
            continue;
        }
        cut += 1;
        let half = converted(&h, 0).await != converted(&h, FILES - 1).await;
        halfway += usize::from(half);

        // Another server, with nothing cached, takes over after an edit and a second change of mode.
        let other = server();
        other.clock.advance(chrono::Duration::seconds(10));
        let mut edited = None;
        if !cut_to_exclusive {
            let base = other.svc.head(&big(2)).await.unwrap().map(|r| r.id);
            let c = blob(&other, "edited").await;
            let done = checkin_on(
                &other,
                "main",
                &who("bob"),
                &big(2),
                c,
                FileMode::Regular,
                base,
                "edit".into(),
            )
            .await;
            edited = Some(done.unwrap_or_else(|e| panic!("{ctx}: {e}")).commit);
        }
        other.clock.advance(chrono::Duration::seconds(5));
        set_policy(&other, last, "last").await;
        let settled = crate::access::Principal::unrestricted(user("@policy-upgrade"));
        other.svc.apply_pending_policy(&settled).await.unwrap();
        assert!(!owes(store, &repo).await, "{ctx}");
        assert!(other.svc.locks().await.unwrap().is_empty(), "{ctx}");

        let snap = other.svc.snapshot_on("main").await.unwrap();
        for i in 0..FILES {
            let p = big(i);
            let exclusive = last.contains(&i);
            let want = if exclusive {
                Mode::Exclusive
            } else {
                Mode::Shared
            };
            let entry = snap.entries.iter().find(|e| e.path == p).unwrap();
            let now = (
                entry.mode,
                entry.revision.as_ref().is_some_and(|r| r.deleted),
            );
            assert_eq!(now, (want, false), "{ctx}: {p}");
            let text = match edited {
                Some(_) if i == 2 => "edited".to_string(),
                _ => format!("file {i}"),
            };
            let (_, bytes) = other.svc.read(&p, None).await.unwrap();
            assert_eq!(bytes, text.into_bytes(), "{ctx}: {p}");
            let made = converted(&other, i).await;
            // Going on as exclusive is one stretch; a stretch that had ended may have been converted or not.
            let allowed = match (cut_to_exclusive, exclusive) {
                (true, true) => 1..=1,
                (true, false) => 0..=1,
                (false, true) => 2..=2,
                (false, false) => before.len().min(1)..=1,
            };
            assert!(allowed.contains(&made), "{ctx}: {p} converted {made} times");
            let filter = CommitFilter {
                path: Some(p.clone()),
                ..Default::default()
            };
            let page = other
                .svc
                .commits_filtered("main", None, &filter, None, Some(50))
                .await
                .unwrap();
            let mut by_people: Vec<_> = page
                .commits
                .iter()
                .filter(|c| !c.message.starts_with("Convert to exclusive"))
                .map(|c| c.id)
                .collect();
            by_people.reverse();
            let mut want = vec![first];
            want.extend(edited.filter(|_| i == 2));
            assert_eq!(by_people, want, "{ctx}: {p}: the log");
        }
        // Turned exclusive once more, each file that was shared gets exactly one more numbered version.
        let mut want = Vec::new();
        for i in 0..FILES {
            want.push(converted(&other, i).await + usize::from(!last.contains(&i)));
        }
        set_policy(&other, &all, "again").await;
        for (i, want) in want.into_iter().enumerate() {
            assert_eq!(converted(&other, i).await, want, "{ctx}: f{i} again");
        }
        let report = other.svc.verify(None, true).await.unwrap();
        assert!(report.problems.is_empty(), "{ctx}: {:?}", report.problems);
    }
    assert!(cut > 0, "no run stopped inside the change");
    halfway
}

/// A server stopped at any point of a change of mode, and the mode changed again before another server resumed: every
/// file ends in the mode of the last policy, with its content, its log and one numbered version for each stretch.
pub async fn a_conversion_cut_short_and_overtaken_by_another_change_settles_in_the_last_mode(
    store: Store,
) {
    let all: Vec<usize> = (0..FILES).collect();
    let some: Vec<usize> = (0..FILES).step_by(3).collect();
    let runs = [
        (true, all.as_slice()),
        (true, &some),
        (true, &[]),
        (false, &all),
        (false, &some),
    ];
    let runs = runs.map(|(to_exclusive, last)| cut_everywhere(&store, to_exclusive, last));
    let halfway: usize = futures_util::future::join_all(runs).await.into_iter().sum();
    assert!(halfway > 0, "no run stopped between two conversion commits");
}

/// The 50th change of mode of a folder costs about what the first did, counted in calls to the store.
pub async fn the_fiftieth_change_of_mode_costs_what_the_first_did(store: Store) {
    const FOLDER: usize = 8;
    let counting = super::CountingStore::new(store);
    let h = harness_on(
        counting.clone() as Store,
        Arc::new(MemoryObjectStore::new()),
        RepoId::new("cost"),
        HEAD,
    );
    let policy = |exclusive: bool| {
        format!(
            "{HEAD}{}",
            if exclusive {
                "[exclusive]\npaths = [\"Big/\"]\n"
            } else {
                ""
            }
        )
    };
    let change = async |exclusive: bool| {
        let base = h
            .svc
            .revision_on("main", &path(POLICY))
            .await
            .unwrap()
            .map(|r| r.id);
        let c = blob(&h, &policy(exclusive)).await;
        lock_policy(&h, "main", "alice", base).await;
        counting.take();
        checkin_on(
            &h,
            "main",
            &who("alice"),
            &path(POLICY),
            c,
            FileMode::Regular,
            base,
            "policy".into(),
        )
        .await
        .unwrap();
        counting.take()
    };
    change(false).await;
    let mut entries = Vec::new();
    for i in 0..FOLDER {
        let id = blob(&h, &format!("file {i}")).await;
        entries.push(ChangeEntry {
            path: path(&format!("Big/f{i:03}.bin")),
            content: id,
            file_mode: FileMode::Regular,
            base: None,
        });
    }
    changes_on(
        &h,
        "main",
        &who("bob"),
        entries,
        Vec::new(),
        "the folder".into(),
    )
    .await
    .unwrap();
    let mut costs = Vec::new();
    for n in 1..=50 {
        h.clock.advance(chrono::Duration::seconds(1));
        costs.push(change(n % 2 == 1).await);
    }
    let (first, second) = (costs[0], costs[1]);
    let (late, late_second) = (costs[48], costs[49]);
    let slack = |early: usize| early + early / 4 + 10;
    assert!(
        late <= slack(first),
        "to exclusive: first {first}, 49th {late} calls; all {costs:?}"
    );
    assert!(
        late_second <= slack(second),
        "to shared: second {second}, 50th {late_second} calls; all {costs:?}"
    );
    let revisions = h.svc.history(&path("Big/f000.bin")).await.unwrap();
    assert_eq!(
        revisions
            .iter()
            .filter(|r| r.mode == Some(Mode::Exclusive))
            .count(),
        25
    );
}

/// Calls to the store of a merge preview and of a conversion, for `files` files that each have commits of their own.
async fn calls_for(store: &Store, files: usize) -> (usize, usize) {
    let counting = super::CountingStore::new(store.clone());
    let h = harness_on(
        counting.clone() as Store,
        Arc::new(MemoryObjectStore::new()),
        RepoId::new(format!("calls-{files}")),
        HEAD,
    );
    let all: Vec<usize> = (0..files).collect();
    let edit = async |round: usize, locked: bool| {
        for i in 0..files {
            let base = h.svc.head(&big(i)).await.unwrap().map(|r| r.id);
            if locked {
                let alice = user("alice");
                h.svc.checkout(&big(i), &alice, base).await.unwrap();
            }
            let c = blob(&h, &format!("{i} in round {round}")).await;
            let said = "edit".to_string();
            checkin_on(
                &h,
                "main",
                &who("alice"),
                &big(i),
                c,
                FileMode::Regular,
                base,
                said,
            )
            .await
            .unwrap();
        }
    };
    set_policy(&h, &[], "start").await;
    edit(0, false).await;
    h.svc
        .create_branch(&who("alice"), "side", Some("main"))
        .await
        .unwrap();
    let c = blob(&h, "beside").await;
    let beside = path("beside.txt");
    checkin_on(
        &h,
        "side",
        &who("alice"),
        &beside,
        c,
        FileMode::Regular,
        None,
        "beside".into(),
    )
    .await
    .unwrap();
    edit(1, false).await;
    set_policy(&h, &all, "exclusive").await;
    edit(2, true).await;
    counting.take();
    let preview = h
        .svc
        .merge_preview(&MergeRequest {
            source: "side".into(),
            target: Some("main".into()),
            fast_forward: FastForward::Allow,
            message: None,
            expect_target: None,
            resolutions: Vec::new(),
        })
        .await
        .unwrap();
    assert!(preview.conflicts.is_empty(), "{:?}", preview.conflicts);
    let merge = counting.take();
    set_policy(&h, &[], "shared").await;
    let write = write_policy(&h, &folder_policy(&all, "exclusive again")).await;
    counting.take();
    write.await.unwrap();
    (merge, counting.take())
}

/// A merge and a conversion ask the store about all files at once, also when each file has commits of its own.
pub async fn a_merge_and_a_conversion_cost_the_same_calls_for_any_number_of_files(store: Store) {
    let (few, many) = (calls_for(&store, 3).await, calls_for(&store, 15).await);
    assert_eq!(few, many, "calls of a merge preview and a conversion");
}

/// pyn#2574: a file a stale branch added landed on an exclusive path; what the branch commits to it later without a lock
/// replaces or removes it by no way of merging.
pub async fn a_stale_branchs_later_version_never_replaces_an_exclusive_file_by_itself(
    store: Store,
) {
    let changes = ["edits", "removes", "makes executable"];
    let cases = changes.into_iter().flat_map(|c| [(c, false), (c, true)]);
    for (n, (change, update)) in cases.enumerate() {
        let h = harness_on(
            store.clone(),
            Arc::new(MemoryObjectStore::new()),
            RepoId::new(format!("stale-{n}")),
            HEAD,
        );
        let p = big(0);
        let request = |source: &str, target: &str| MergeRequest {
            source: source.into(),
            target: Some(target.into()),
            fast_forward: FastForward::Allow,
            message: None,
            expect_target: None,
            resolutions: Vec::new(),
        };
        set_policy(&h, &[], "start").await;
        h.svc
            .create_branch(&who("bob"), "side", Some("main"))
            .await
            .unwrap();
        set_policy(&h, &[0], "exclusive").await;
        let c = blob(&h, "new").await;
        let new = checkin_on(
            &h,
            "side",
            &who("bob"),
            &p,
            c,
            FileMode::Regular,
            None,
            "new".into(),
        )
        .await
        .unwrap();
        h.svc
            .merge(&who("bob"), request("side", "main"))
            .await
            .unwrap();
        let (entries, gone) = match change == "removes" {
            true => (
                Vec::new(),
                vec![Deletion {
                    path: p.clone(),
                    base: Some(new.id),
                }],
            ),
            false => (
                vec![ChangeEntry {
                    path: p.clone(),
                    content: match change {
                        "edits" => blob(&h, "unlocked").await,
                        _ => c,
                    },
                    file_mode: match change {
                        "edits" => FileMode::Regular,
                        _ => FileMode::Executable,
                    },
                    base: Some(new.id),
                }],
                Vec::new(),
            ),
        };
        changes_on(&h, "side", &who("bob"), entries, gone, "unlocked".into())
            .await
            .unwrap();
        let ctx = format!("bob {change} it, updated first {update}");
        let before = h.svc.head_of("main").await.unwrap();
        if update {
            // Up to date with main, the branch is ahead of it and would fast-forward.
            h.svc
                .merge(&who("bob"), request("main", "side"))
                .await
                .unwrap_or_else(|e| panic!("{ctx}: {e}"));
        }
        let err = h
            .svc
            .merge(&who("bob"), request("side", "main"))
            .await
            .expect_err(&ctx);
        match update {
            true => assert!(
                matches!(&err, PynError::LockRequired(q) if *q == p),
                "{ctx}: {err}"
            ),
            false => {
                assert!(
                    matches!(&err, PynError::MergeConflict(q) if *q == [p.clone()]),
                    "{ctx}: {err}"
                );
            }
        }
        assert_eq!(h.svc.head_of("main").await.unwrap(), before, "{ctx}");
        let (head, bytes) = h.svc.read(&p, None).await.unwrap();
        assert_eq!(bytes, b"new", "{ctx}");
        assert_eq!(head.file_mode, FileMode::Regular, "{ctx}");
    }
}

/// pyn#2567: main removed a file the branch left alone; a merge made locally takes main's side, pushed to either branch.
pub async fn a_pushed_merge_takes_the_side_that_changed_an_exclusive_file(store: Store) {
    for to_main in [true, false] {
        let h = harness_on(
            store.clone(),
            Arc::new(MemoryObjectStore::new()),
            RepoId::new(format!("pushed-{to_main}")),
            HEAD,
        );
        let edit = async |branch: &str, p: &RepoPath, text: &str| {
            let base = h.svc.revision_on(branch, p).await.unwrap().map(|r| r.id);
            let c = blob(&h, text).await;
            let alice = who("alice");
            checkin_on(
                &h,
                branch,
                &alice,
                p,
                c,
                FileMode::Regular,
                base,
                text.into(),
            )
            .await
            .unwrap();
        };
        set_policy(&h, &[0], "start").await;
        edit("main", &big(0), "a").await;
        edit("main", &big(1), "b").await;
        h.svc
            .create_branch(&who("alice"), "side", Some("main"))
            .await
            .unwrap();
        edit("side", &big(1), "b on side").await;
        set_policy(&h, &[], "shared").await;
        let base = h.svc.head(&big(0)).await.unwrap().map(|r| r.id);
        let gone = vec![Deletion { path: big(0), base }];
        changes_on(&h, "main", &who("alice"), Vec::new(), gone, "remove".into())
            .await
            .unwrap();
        set_policy(&h, &[0], "exclusive again").await;
        let policy = h.svc.revision_on("main", &path(POLICY)).await.unwrap();
        let mut files = Files::new();
        set(&mut files, POLICY, policy.unwrap().content);
        set(&mut files, big(1).as_str(), blob(&h, "b on side").await);
        let main = h.svc.head_of("main").await.unwrap().unwrap();
        let side = h.svc.head_of("side").await.unwrap().unwrap();
        let (parents, branch) = match to_main {
            true => (vec![main, side], "main"),
            false => (vec![side, main], "side"),
        };
        let merge = build_merge(&files, parents, "merge", 1);
        h.svc
            .push_commits_recorded(&who("alice"), branch, objects(&[&merge]))
            .await
            .unwrap_or_else(|e| panic!("pushed to {branch}: {e}"));
        let snap = h.svc.snapshot_on(branch).await.unwrap();
        let left: Vec<String> = snap.entries.iter().map(|e| e.path.to_string()).collect();
        assert_eq!(left, [POLICY, big(1).as_str()], "{branch}");
    }
}

/// A local commit: the policy it has, the file it edits and its date.
type Local = (String, Option<(RepoPath, &'static str)>, i64);

/// `commits` on top of main, as a client builds them.
async fn local_commits(h: &Harness, commits: &[Local]) -> PushObjects {
    let mut tip = h.svc.head_of("main").await.unwrap();
    let mut files = Files::new();
    for e in h.svc.snapshot_on("main").await.unwrap().entries {
        set(&mut files, e.path.as_str(), e.content);
    }
    let mut built = Vec::new();
    for (policy, edit, date) in commits {
        set(&mut files, POLICY, blob(h, policy).await);
        if let Some((p, text)) = edit {
            set(&mut files, p.as_str(), blob(h, text).await);
        }
        let commit = build(&files, tip, "policy", *date);
        tip = Some(commit.id);
        built.push(commit);
    }
    objects(&built.iter().collect::<Vec<_>>())
}

/// `lock_policy` at the version main has.
async fn lock_head_policy(h: &Harness, by: &str) {
    let base = h.svc.revision_on("main", &path(POLICY)).await.unwrap();
    lock_policy(h, "main", by, base.map(|r| r.id)).await;
}

async fn put(h: &Harness, p: &RepoPath, text: &str) -> crate::Revision {
    let number = h.svc.head(p).await.unwrap().map(|r| r.id);
    let base = super::base_of(h, "main", p, number).await;
    let c = blob(h, text).await;
    let said = text.to_string();
    let bob = who("bob");
    h.svc
        .checkin_based("main", &bob, p, c, FileMode::Regular, &base, said)
        .await
        .unwrap()
        .revision
}

async fn entries_of(h: &Harness, action: AuditAction) -> Vec<crate::AuditEvent> {
    let query = AuditQuery {
        action: Some(action),
        limit: 1000,
        ..Default::default()
    };
    h.svc.audit(&query).await.unwrap()
}

/// pyn#2575: "make shared" and its undo pushed together leave a held file as it was, whatever dates the client gave them;
/// with a shared version in between the file is converted and the lock released.
pub async fn policies_pushed_together_take_effect_at_one_moment(store: Store) {
    let f = big(0);
    for (n, (dates, edited)) in [
        ([-3600, -3500], false),
        ([864_000, 777_600], false),
        ([-3500, -3600], true),
    ]
    .into_iter()
    .enumerate()
    {
        let h = harness_on(
            store.clone(),
            Arc::new(MemoryObjectStore::new()),
            RepoId::new(format!("one-moment-{n}")),
            HEAD,
        );
        set_policy(&h, &[], "start").await;
        put(&h, &f, "first").await;
        set_policy(&h, &[0], "exclusive").await;
        let held = h.svc.head(&f).await.unwrap().unwrap();
        let bob = user("bob");
        let now = crate::Clock::now(&*h.clock).timestamp() - T0;
        let mut commits = vec![
            (folder_policy(&[], "shared"), None, now + dates[0]),
            (folder_policy(&[0], "undone"), None, now + dates[1]),
        ];
        if edited {
            let edit = Some((f.clone(), "edited while shared"));
            commits.insert(1, (folder_policy(&[], "shared"), edit, now));
        }
        let pushed = local_commits(&h, &commits).await;
        h.svc.checkout(&f, &bob, Some(held.id)).await.unwrap();
        let lock = h.svc.locks().await.unwrap();
        lock_head_policy(&h, "alice").await;
        h.svc
            .push_commits_recorded(&who("alice"), "main", pushed)
            .await
            .unwrap();
        let head = h.svc.head(&f).await.unwrap().unwrap();
        if edited {
            assert_eq!(head.mode, Some(Mode::Exclusive), "{n}");
            assert_eq!(
                h.svc.read(&f, None).await.unwrap().1,
                b"edited while shared"
            );
            assert!(h.svc.locks().await.unwrap().is_empty(), "{n}");
            assert_eq!(entries_of(&h, AuditAction::ForceUnlock).await.len(), 1);
            let now = entries_of(&h, AuditAction::ModeConverted).await.remove(0);
            let made = format!("; conversion revision r{}", head.id);
            assert!(now.detail.ends_with(&made), "{now:?}");
        } else {
            assert_eq!(head.id, held.id, "{n}");
            assert_eq!(h.svc.locks().await.unwrap(), lock, "{n}");
            put(&h, &f, "bob's work").await;
        }
    }
}

/// pyn#2575: a branch merged between "make shared" and its undo, all in one push, ends as three pushes do: converted if
/// the file is there, and the lock on it released unless the merge left the file at main's revision (pyn#2697).
pub async fn a_side_merged_between_two_policies_counts_as_in_three_pushes(store: Store) {
    let f = big(0);
    let now = [Some("side"), Some("main"), None];
    let cases = [true, false].map(|locked| now.map(|text| (locked, text)));
    for (n, (locked, text)) in cases.into_iter().flatten().enumerate() {
        let mut ends = Vec::new();
        for together in [true, false] {
            let ctx = format!("side under a lock {locked}, leaves {text:?}, together {together}");
            let h = harness_on(
                store.clone(),
                Arc::new(MemoryObjectStore::new()),
                RepoId::new(format!("merged-between-{n}-{together}")),
                HEAD,
            );
            set_policy(&h, &[], "start").await;
            put(&h, &f, "first").await;
            let fork = async || {
                let alice = who("alice");
                let made = h.svc.create_branch(&alice, "side", Some("main"));
                made.await.unwrap();
            };
            if !locked {
                fork().await;
            }
            put(&h, &f, "main").await;
            set_policy(&h, &[0], "exclusive").await;
            if locked {
                fork().await;
            }
            let base = h.svc.revision_on("side", &f).await.unwrap().map(|r| r.id);
            let (carol, bob) = (user("carol"), user("bob"));
            if locked {
                let lock = h.svc.checkout_on("side", &f, &carol, base);
                lock.await.unwrap();
            }
            let (mut entries, mut gone) = (Vec::new(), Vec::new());
            match text {
                Some(text) => entries.push(ChangeEntry {
                    path: f.clone(),
                    content: blob(&h, text).await,
                    file_mode: FileMode::Regular,
                    base,
                }),
                None => gone.push(Deletion {
                    path: f.clone(),
                    base,
                }),
            }
            let carol = who("carol");
            let done = changes_on(&h, "side", &carol, entries, gone, "side".into());
            let side = done.await.unwrap()[0].commit;
            let held = h.svc.revision_on("main", &f).await.unwrap().unwrap();
            h.svc.checkout(&f, &bob, Some(held.id)).await.unwrap();

            let mut files = Files::new();
            set(&mut files, f.as_str(), held.content);
            let shared = blob(&h, &folder_policy(&[], "shared")).await;
            set(&mut files, POLICY, shared);
            let tip = h.svc.head_of("main").await.unwrap();
            let first = build(&files, tip, "policy", 1);
            match text {
                Some(text) => set(&mut files, f.as_str(), blob(&h, text).await),
                None => drop(files.remove(f.as_str())),
            }
            let merge = build_merge(&files, vec![first.id, side], "merge", 2);
            let undone = blob(&h, &folder_policy(&[0], "undone")).await;
            set(&mut files, POLICY, undone);
            let last = build(&files, Some(merge.id), "policy", 3);
            let pushes = match together {
                true => vec![vec![&first, &merge, &last]],
                false => vec![vec![&first], vec![&merge], vec![&last]],
            };
            for parts in pushes {
                if parts.iter().any(|c| c.id == first.id || c.id == last.id) {
                    lock_head_policy(&h, "alice").await;
                }
                let alice = who("alice");
                let pushed = h.svc.push_commits_recorded(&alice, "main", objects(&parts));
                pushed.await.unwrap_or_else(|e| panic!("{ctx}: {e}"));
            }
            if text == Some("main") {
                not_history(&h, &store, merge.id, &f, &ctx).await;
            }
            let head = h.svc.revision_on("main", &f).await.unwrap();
            assert_eq!(head.is_some(), text.is_some(), "{ctx}");
            if let Some((text, head)) = text.zip(head.as_ref()) {
                assert_eq!(head.mode, Some(Mode::Exclusive), "{ctx}");
                assert_eq!(h.svc.read(&f, None).await.unwrap().1, text.as_bytes());
                let entry = entries_of(&h, AuditAction::ModeConverted).await.remove(0);
                let made = format!("; conversion revision r{}", head.id);
                assert!(entry.detail.ends_with(&made), "{ctx}: {entry:?}");
            }
            // In one push a merge of an equal shared write leaves the file as main had it, so its lock stays.
            let kept = together && !locked && text == Some("main");
            assert_eq!(
                h.svc.locks().await.unwrap().len(),
                usize::from(kept),
                "{ctx}"
            );
            let forced = entries_of(&h, AuditAction::ForceUnlock).await.len();
            assert_eq!(forced, usize::from(!kept), "{ctx}");
            ends.push((head.map(|r| r.id), converted(&h, 0).await));
        }
        // The file the merge left alone was never converted back, so one push makes one revision less.
        if locked || text != Some("main") {
            assert_eq!(ends[0], ends[1], "side under a lock {locked}, {text:?}");
        }
    }
}

/// Commits `text` to `f` on `main`, under a lock.
async fn put_locked(h: &Harness, f: &RepoPath, text: &str) -> crate::Revision {
    let number = h.svc.revision_on("main", f).await.unwrap().map(|r| r.id);
    let base = super::base_of(h, "main", f, number).await;
    let (locker, bob) = (user("bob"), who("bob"));
    let lock = h.svc.checkout_on("main", f, &locker, number);
    lock.await.unwrap();
    let content = blob(h, text).await;
    let done = h.svc.checkin_based(
        "main",
        &bob,
        f,
        content,
        FileMode::Regular,
        &base,
        text.to_string(),
    );
    done.await.unwrap().revision
}

/// Commits `text` to `f` on the branch `side`, under a lock.
async fn write_side(h: &Harness, f: &RepoPath, text: &str) -> crate::Revision {
    let base = h.svc.revision_on("side", f).await.unwrap().map(|r| r.id);
    let (locker, carol) = (user("carol"), who("carol"));
    take_on(h, "side", f, &locker).await;
    let entry = ChangeEntry {
        path: f.clone(),
        content: blob(h, text).await,
        file_mode: FileMode::Regular,
        base,
    };
    let done = changes_on(h, "side", &carol, vec![entry], Vec::new(), text.into());
    done.await.unwrap().remove(0)
}

/// Takes the lock on `f` as `branch` holds it: by number, or by commit for a file without one.
async fn take_on(h: &Harness, branch: &str, f: &RepoPath, by: &crate::UserId) {
    let number = h.svc.revision_on(branch, f).await.unwrap().map(|r| r.id);
    if number.is_some() {
        h.svc.checkout_on(branch, f, by, number).await.unwrap();
    } else {
        let head = h.svc.head_of(branch).await.unwrap().unwrap().to_hex();
        h.svc.checkout_from(branch, f, by, &head).await.unwrap();
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Route {
    Server,
    Pushed,
    FastForward,
}

const ROUTES: [Route; 3] = [Route::Server, Route::Pushed, Route::FastForward];

/// Merges `source` into `target` by `route`, leaving `big(0)` with `text` where the two disagree.
async fn merge_by(
    h: &Harness,
    route: Route,
    by: &str,
    text: &str,
    (source, target): (&str, &str),
    resolved: bool,
) -> crate::Result<()> {
    if route == Route::Pushed {
        return pushed_merge(h, by, text, (source, target)).await;
    }
    let resolutions = match resolved {
        true => vec![Resolution {
            path: big(0),
            content: blob(h, text).await,
            file_mode: FileMode::Regular,
        }],
        false => Vec::new(),
    };
    let request = MergeRequest {
        source: source.to_string(),
        target: Some(target.to_string()),
        fast_forward: match route {
            Route::FastForward => FastForward::Only,
            _ => FastForward::Never,
        },
        message: None,
        expect_target: None,
        resolutions,
    };
    h.svc.merge(&who(by), request).await.map(drop)
}

/// The files of `branch`'s head with `big(0)` holding `text`.
async fn files_with(h: &Harness, branch: &str, text: &str) -> Files {
    let mut files = Files::new();
    set(&mut files, big(0).as_str(), blob(h, text).await);
    let tip = h.svc.head_of(branch).await.unwrap().unwrap();
    let file = path(POLICY_PATH);
    let policy = h.store.file_at(h.svc.repo(), &tip, &file);
    let policy = policy.await.unwrap().unwrap().content;
    set(&mut files, POLICY_PATH, policy);
    files
}

async fn pushed_merge(
    h: &Harness,
    by: &str,
    text: &str,
    (source, target): (&str, &str),
) -> crate::Result<()> {
    let tip = h.svc.head_of(target).await?.unwrap();
    let from = h.svc.head_of(source).await?.unwrap();
    let files = files_with(h, target, text).await;
    let merge = build_merge(&files, vec![tip, from], text, 2);
    let by = who(by);
    let done = h.svc.push_commits_recorded(&by, target, objects(&[&merge]));
    done.await.map(drop)
}

/// Merges `main` into `side` leaving `w`, under carol's lock, which is given up after.
async fn resolve_on_side(h: &Harness, pushed: bool) {
    let f = big(0);
    let carol = user("carol");
    take_on(h, "side", &f, &carol).await;
    let route = if pushed { Route::Pushed } else { Route::Server };
    let done = merge_by(h, route, "carol", "w", ("main", "side"), true).await;
    done.unwrap();
    // The write may have given the lock up already.
    let _ = h.svc.release(&f, &carol).await;
    assert!(h.svc.locks().await.unwrap().is_empty());
}

fn refused(done: &crate::Result<()>) -> bool {
    matches!(
        done,
        Err(PynError::LockRequired(_) | PynError::NotLocked(_))
    )
}

/// pyn#2697: content equal to the default branch's, written on a side that never had it, waives no lock.
pub async fn equal_content_never_seen_does_not_waive_the_lock(store: Store) {
    let f = big(0);
    for case in 0..24 {
        let (existing, rewritten) = (case & 1 != 0, case & 2 != 0);
        let resolved_by_push = case & 4 != 0;
        let route = ROUTES[case / 8];
        let ctx = format!(
            "{route:?}, existing {existing}, rewritten {rewritten}, pushed side {resolved_by_push}"
        );
        let h = harness_on(
            store.clone(),
            Arc::new(MemoryObjectStore::new()),
            RepoId::new(format!("never-seen-{case}")),
            HEAD,
        );
        set_policy(&h, &[0], "start").await;
        if existing {
            put_locked(&h, &f, "old").await;
        }
        let alice = who("alice");
        let made = h.svc.create_branch(&alice, "side", Some("main"));
        made.await.unwrap();
        let mut held = put_locked(&h, &f, "x").await;
        if rewritten {
            put_locked(&h, &f, "z").await;
            held = put_locked(&h, &f, "x").await;
        }
        write_side(&h, &f, "x").await;
        write_side(&h, &f, "y").await;
        resolve_on_side(&h, resolved_by_push).await;
        let done = merge_by(&h, route, "alice", "w", ("side", "main"), false).await;
        assert!(refused(&done), "{ctx}: {done:?}");
        let head = h.svc.revision_on("main", &f).await.unwrap().unwrap();
        assert_eq!(head.id, held.id, "{ctx}");
    }
}

/// The same history made with git and pushed in one push or commit by commit.
pub async fn equal_content_never_seen_is_refused_in_one_push_or_several(store: Store) {
    let f = big(0);
    for case in 0..4 {
        let (together, existing) = (case & 1 != 0, case & 2 != 0);
        let ctx = format!("together {together}, existing {existing}");
        let h = harness_on(
            store.clone(),
            Arc::new(MemoryObjectStore::new()),
            RepoId::new(format!("never-seen-pushed-{case}")),
            HEAD,
        );
        set_policy(&h, &[0], "start").await;
        if existing {
            put_locked(&h, &f, "old").await;
        }
        let alice = who("alice");
        let made = h.svc.create_branch(&alice, "side", Some("main"));
        made.await.unwrap();
        let root = h.svc.head_of("main").await.unwrap().unwrap();
        put_locked(&h, &f, "x").await;
        let tip = h.svc.head_of("main").await.unwrap().unwrap();
        let x = build(&files_with(&h, "main", "x").await, Some(root), "x", 1);
        let y = build(&files_with(&h, "main", "y").await, Some(x.id), "y", 2);
        let w = files_with(&h, "main", "w").await;
        let resolved = build_merge(&w, vec![y.id, tip], "resolved", 3);
        let merged = build_merge(&w, vec![tip, resolved.id], "merged", 4);
        let done = if together {
            let all = objects(&[&x, &y, &resolved, &merged]);
            let done = h.svc.push_commits_recorded(&alice, "main", all);
            done.await.map(drop)
        } else {
            for commit in [&x, &y, &resolved] {
                let carol = user("carol");
                take_on(&h, "side", &f, &carol).await;
                let part = objects(&[commit]);
                let by = who("carol");
                let done = h.svc.push_commits_recorded(&by, "side", part);
                done.await.unwrap();
                let _ = h.svc.release(&f, &carol).await;
            }
            let part = objects(&[&merged]);
            let done = h.svc.push_commits_recorded(&alice, "main", part);
            done.await.map(drop)
        };
        assert!(refused(&done), "{ctx}: {done:?}");
    }
}

/// A file last written while shared is edited only by a write whose history had that version.
pub async fn equal_content_does_not_stand_for_an_unnumbered_file(store: Store) {
    let f = big(0);
    for (n, route) in ROUTES.into_iter().enumerate() {
        let h = harness_on(
            store.clone(),
            Arc::new(MemoryObjectStore::new()),
            RepoId::new(format!("never-seen-shared-{n}")),
            HEAD,
        );
        set_policy(&h, &[0], "start").await;
        put_locked(&h, &f, "old").await;
        let alice = who("alice");
        let made = h.svc.create_branch(&alice, "side", Some("main"));
        made.await.unwrap();
        // The side keeps the exclusive policy it started with, so its writes are numbered.
        lock_head_policy(&h, "alice").await;
        set_policy(&h, &[], "shared").await;
        put(&h, &f, "x").await;
        lock_head_policy(&h, "alice").await;
        set_policy(&h, &[0], "exclusive").await;
        write_side(&h, &f, "x").await;
        write_side(&h, &f, "y").await;
        resolve_on_side(&h, false).await;
        let done = merge_by(&h, route, "alice", "w", ("side", "main"), false).await;
        assert!(refused(&done), "{route:?}: {done:?}");
    }
}

/// pyn#2767: a check-in of what a numbered shared path has already changes no file, so the path keeps its number. Other
/// content, or the same as an executable, ends it.
pub async fn an_identical_checkin_to_a_shared_path_keeps_its_number(store: Store) {
    let (f, other) = (big(0), path("Source/other.txt"));
    for (n, file_mode) in [FileMode::Regular, FileMode::Executable]
        .into_iter()
        .enumerate()
    {
        let h = harness_on(
            store.clone(),
            Arc::new(MemoryObjectStore::new()),
            RepoId::new(format!("identical-checkin-{n}")),
            HEAD,
        );
        set_policy(&h, &[0], "start").await;
        let old = put_locked(&h, &f, "same").await;
        lock_head_policy(&h, "alice").await;
        set_policy(&h, &[], "shared").await;
        for p in [&f, &other] {
            let made = put(&h, p, "same").await;
            assert!(!made.numbered());
            let at = store.revision_at(h.svc.repo(), &made.commit, &f).await;
            assert_eq!(
                at.unwrap().map(|r| r.id),
                Some(old.id),
                "at the check-in of {p}"
            );
        }
        let text = if n == 0 { "changed" } else { "same" };
        let content = blob(&h, text).await;
        let base = super::base_of(&h, "main", &f, Some(old.id)).await;
        let (bob, said) = (who("bob"), "last".to_string());
        let done = h
            .svc
            .checkin_based("main", &bob, &f, content, file_mode, &base, said);
        let made = done.await.unwrap().revision;
        let at = store.revision_at(h.svc.repo(), &made.commit, &f).await;
        assert!(at.unwrap().is_none(), "{file_mode:?}");
    }
}

/// `merge` did not change `f` itself, so no read of the file's history names it.
async fn not_history(h: &Harness, store: &Store, merge: ObjectId, f: &RepoPath, ctx: &str) {
    let repo = h.svc.repo();
    let tip = h.svc.head_of("main").await.unwrap().unwrap();
    let (dir, name) = f.as_str().rsplit_once('/').unwrap();
    for at in [merge, tip] {
        let file = store.file_at(repo, &at, f).await.unwrap().unwrap();
        assert_ne!(file.commit, merge, "{ctx}");
        let changes = store.last_changes(repo, &at, Some(&path(dir))).await;
        let changed = changes.unwrap().get(&(name.to_string(), false)).copied();
        assert_ne!(changed, Some(merge), "{ctx}");
    }
    let at = h.svc.read_at(Some("main"), None).await.unwrap();
    let log = h.svc.path_log_at(&at, f, None, None).await.unwrap();
    assert!(log.revisions.iter().all(|v| v.commit() != merge), "{ctx}");
}

/// pyn#2697: a side that wrote the same content before main's version did is no later write: the held file keeps its lock.
pub async fn an_older_write_of_the_same_content_on_a_side_keeps_the_lock(store: Store) {
    let f = big(0);
    let h = harness_on(
        store.clone(),
        Arc::new(MemoryObjectStore::new()),
        RepoId::new("older-side-write"),
        HEAD,
    );
    set_policy(&h, &[], "start").await;
    put(&h, &f, "first").await;
    let alice = who("alice");
    let made = h.svc.create_branch(&alice, "side", Some("main"));
    made.await.unwrap();
    let entry = ChangeEntry {
        path: f.clone(),
        content: blob(&h, "main").await,
        file_mode: FileMode::Regular,
        base: h.svc.revision_on("side", &f).await.unwrap().map(|r| r.id),
    };
    let done = changes_on(&h, "side", &alice, vec![entry], Vec::new(), "side".into());
    let side = done.await.unwrap()[0].commit;
    put(&h, &f, "main").await;
    set_policy(&h, &[0], "exclusive").await;
    let held = h.svc.revision_on("main", &f).await.unwrap().unwrap();
    let bob = user("bob");
    h.svc.checkout(&f, &bob, Some(held.id)).await.unwrap();
    let lock = h.svc.locks().await.unwrap();

    let mut files = Files::new();
    set(&mut files, f.as_str(), held.content);
    let shared = blob(&h, &folder_policy(&[], "shared")).await;
    set(&mut files, POLICY, shared);
    let tip = h.svc.head_of("main").await.unwrap();
    let first = build(&files, tip, "policy", 1);
    let merge = build_merge(&files, vec![first.id, side], "merge", 2);
    let undone = blob(&h, &folder_policy(&[0], "undone")).await;
    set(&mut files, POLICY, undone);
    let last = build(&files, Some(merge.id), "policy", 3);
    lock_head_policy(&h, "alice").await;
    h.svc
        .push_commits_recorded(&alice, "main", objects(&[&first, &merge, &last]))
        .await
        .unwrap();
    let head = h.svc.revision_on("main", &f).await.unwrap().unwrap();
    assert_eq!(head.id, held.id);
    assert_eq!(h.svc.locks().await.unwrap(), lock);
    not_history(&h, &store, merge.id, &f, "older side write").await;
}

/// pyn#2697: a side's equal write that an earlier merge already brought in is not written again by the next one.
pub async fn an_equal_write_already_merged_keeps_the_lock(store: Store) {
    let f = big(0);
    let h = harness_on(
        store.clone(),
        Arc::new(MemoryObjectStore::new()),
        RepoId::new("merged-side-write"),
        HEAD,
    );
    set_policy(&h, &[], "start").await;
    put(&h, &f, "first").await;
    let alice = who("alice");
    let made = h.svc.create_branch(&alice, "side", Some("main"));
    made.await.unwrap();
    let fork = h.svc.head_of("main").await.unwrap();
    let mut side_files = Files::new();
    let start = blob(&h, &folder_policy(&[], "start")).await;
    set(&mut side_files, POLICY, start);
    put(&h, &f, "main").await;
    set_policy(&h, &[0], "exclusive").await;
    let held = h.svc.revision_on("main", &f).await.unwrap().unwrap();

    set(&mut side_files, f.as_str(), held.content);
    let side = build(&side_files, fork, "side", 1);
    let mut files = Files::new();
    set(&mut files, f.as_str(), held.content);
    let exclusive = blob(&h, &folder_policy(&[0], "exclusive")).await;
    set(&mut files, POLICY, exclusive);
    h.svc
        .push_commits_recorded(&alice, "side", objects(&[&side]))
        .await
        .unwrap();
    let merge = MergeRequest {
        source: "side".to_string(),
        target: Some("main".to_string()),
        fast_forward: FastForward::Allow,
        message: None,
        expect_target: None,
        resolutions: Vec::new(),
    };
    h.svc.merge(&alice, merge).await.unwrap();
    let merged = h.svc.head_of("main").await.unwrap().unwrap();
    let bob = user("bob");
    h.svc.checkout(&f, &bob, Some(held.id)).await.unwrap();
    let lock = h.svc.locks().await.unwrap();
    set(&mut side_files, "other", blob(&h, "other").await);
    let other = build(&side_files, Some(side.id), "other", 3);

    let shared = blob(&h, &folder_policy(&[], "shared")).await;
    set(&mut files, POLICY, shared);
    let first = build(&files, Some(merged), "policy", 4);
    set(&mut files, "other", blob(&h, "other").await);
    let again = build_merge(&files, vec![first.id, other.id], "merge again", 5);
    let undone = blob(&h, &folder_policy(&[0], "undone")).await;
    set(&mut files, POLICY, undone);
    let last = build(&files, Some(again.id), "policy", 6);
    lock_head_policy(&h, "alice").await;
    let pushed = objects(&[&other, &first, &again, &last]);
    h.svc
        .push_commits_recorded(&alice, "main", pushed)
        .await
        .unwrap();
    let head = h.svc.revision_on("main", &f).await.unwrap().unwrap();
    assert_eq!(head.id, held.id);
    assert_eq!(h.svc.locks().await.unwrap(), lock);
}

/// pyn#2697: a merge that brings a file into a folder its first parent does not have is not in the file's history.
pub async fn a_merge_into_a_missing_folder_is_not_the_files_history(store: Store) {
    let f = big(0);
    let h = harness_on(
        store.clone(),
        Arc::new(MemoryObjectStore::new()),
        RepoId::new("into-a-missing-folder"),
        HEAD,
    );
    let alice = who("alice");
    set_policy(&h, &[], "start").await;
    put(&h, &f, "first").await;
    // The path has revisions, so a later unnumbered version ends its numbers.
    set_policy(&h, &[0], "exclusive").await;
    set_policy(&h, &[], "shared").await;
    let base = h.svc.revision_on("main", &f).await.unwrap().map(|r| r.id);
    let gone = vec![Deletion {
        path: f.clone(),
        base,
    }];
    let done = changes_on(&h, "main", &alice, Vec::new(), gone, "gone".into());
    done.await.unwrap();
    let made = h.svc.create_branch(&alice, "side", Some("main"));
    made.await.unwrap();
    let entry = ChangeEntry {
        path: f.clone(),
        content: blob(&h, "back").await,
        file_mode: FileMode::Regular,
        base: None,
    };
    let done = changes_on(&h, "side", &alice, vec![entry], Vec::new(), "back".into());
    let side = done.await.unwrap()[0].commit;
    put(&h, &path("other"), "other").await;
    let merge = MergeRequest {
        source: "side".to_string(),
        target: Some("main".to_string()),
        fast_forward: FastForward::Allow,
        message: None,
        expect_target: None,
        resolutions: Vec::new(),
    };
    h.svc.merge(&alice, merge).await.unwrap();
    let merged = h.svc.head_of("main").await.unwrap().unwrap();
    assert_ne!(merged, side);
    not_history(&h, &store, merged, &f, "missing folder").await;
    let file = store.file_at(h.svc.repo(), &merged, &f).await.unwrap();
    assert_eq!(file.unwrap().commit, side);
}

/// pyn#2575: the change to exclusive could not be applied, somebody locked the file and the next policy makes it shared
/// again: the lock goes when that one is applied.
pub async fn a_lock_taken_under_a_policy_never_applied_goes_with_the_next(store: Store) {
    use std::sync::atomic::Ordering;
    let hooked = super::HookedMeta::over(store.clone());
    let repo = RepoId::new("never-applied");
    let objects_at = Arc::new(MemoryObjectStore::new());
    let h = harness_on(hooked.clone() as Store, objects_at, repo.clone(), HEAD);
    set_policy(&h, &[], "start").await;
    let first_put = put(&h, &big(0), "first").await.commit.to_hex();
    let first = write_policy(&h, &folder_policy(&[0], "exclusive")).await;
    hooked.sizes_fail.store(true, Ordering::SeqCst);
    first.await.unwrap_err();
    assert!(owes(&store, &repo).await);
    let bob = user("bob");
    h.svc
        .checkout_from("main", &big(0), &bob, &first_put)
        .await
        .unwrap();
    set_policy(&h, &[], "shared again").await;
    assert!(!owes(&store, &repo).await);
    assert!(h.svc.locks().await.unwrap().is_empty());
    assert_eq!(entries_of(&h, AuditAction::ForceUnlock).await.len(), 1);
}

/// An imported history that once had a policy file: the first policy commit starts from the rules in force without one,
/// also when an upgrade applied the removal, and replays none of the old policies.
pub async fn a_policy_after_a_removed_one_starts_from_the_rules_without_a_file(store: Store) {
    for upgraded in [false, true] {
        let rules = folder_policy(if upgraded { &[] } else { &[0] }, "server");
        let h = harness_on(
            store.clone(),
            Arc::new(MemoryObjectStore::new()),
            RepoId::new(format!("removed-{upgraded}")),
            &rules,
        );
        let f = big(0);
        let mut files = Files::new();
        set(&mut files, f.as_str(), blob(&h, "first").await);
        let old = folder_policy(if upgraded { &[0] } else { &[] }, "imported");
        set(&mut files, POLICY, blob(&h, &old).await);
        let first = build(&files, None, "with a policy", 1);
        files.remove(POLICY);
        let second = build(&files, Some(first.id), "policy removed", 2);
        let imported = objects(&[&first, &second]);
        let alice = who("alice");
        h.svc
            .push_commits_recorded(&alice, "main", imported)
            .await
            .unwrap();
        if upgraded {
            // As the server that still enforced the removed file left it.
            let repo = h.svc.repo();
            store.set_applied_policy(repo, &first.id).await.unwrap();
            assert!(h.svc.settle_removed_policy(second.id).await.unwrap());
            put(&h, &f, "edited while shared").await;
        } else {
            let base = h.svc.head(&f).await.unwrap().map(|r| r.id);
            h.svc.checkout(&f, &user("bob"), base).await.unwrap();
        }
        let before = h.svc.head(&f).await.unwrap();
        set_policy(&h, &[0], "filed again").await;
        let head = h.svc.head(&f).await.unwrap().unwrap();
        assert_eq!(head.mode, Some(Mode::Exclusive));
        // A file edited while shared has no number, so the conversion gives it its first.
        match before {
            Some(before) => assert_eq!((head.id, head.base), (before.id, before.base)),
            None => assert!(upgraded && head.numbered() && head.base.is_none()),
        }
        if !upgraded {
            put(&h, &f, "bob's work").await;
            assert!(entries_of(&h, AuditAction::ModeConverted).await.is_empty());
            assert_eq!(entries_of(&h, AuditAction::PolicyChanged).await.len(), 1);
        }
    }
}

/// An import marks its policy as applied with the push, so a server that stops right after leaves nothing owed.
pub async fn an_import_stopped_after_its_push_owes_no_policy(store: Store) {
    let hooked = super::HookedMeta::over(store.clone());
    let repo = RepoId::new("stopped-import");
    let objects_at = Arc::new(MemoryObjectStore::new());
    let h = harness_on(hooked.clone() as Store, objects_at, repo.clone(), HEAD);
    let mut files = Files::new();
    set(&mut files, big(0).as_str(), blob(&h, "first").await);
    set(
        &mut files,
        POLICY,
        blob(&h, &folder_policy(&[], "old")).await,
    );
    let first = build(&files, None, "shared", 1);
    let exclusive = folder_policy(&[0], "new");
    set(&mut files, POLICY, blob(&h, &exclusive).await);
    let second = build(&files, Some(first.id), "exclusive", 2);
    let parts = objects(&[&first, &second]);
    let (svc, stopped) = (h.svc.clone(), Arc::new(tokio::sync::Notify::new()));
    let seen = stopped.clone();
    hooked.on_pushed(Box::new(move || {
        Box::pin(async move {
            seen.notify_one();
            std::future::pending::<()>().await;
        })
    }));
    let push = tokio::spawn(async move {
        svc.push_commits_recorded(&who("alice"), "main", parts)
            .await
    });
    stopped.notified().await;
    push.abort();
    let _ = push.await;
    assert!(!owes(&store, &repo).await);
    h.svc.load_policy().await.unwrap();
    let head = h.svc.head(&big(0)).await.unwrap().unwrap();
    let bob = user("bob");
    h.svc.checkout(&big(0), &bob, Some(head.id)).await.unwrap();
    set_policy(&h, &[0, 1], "next").await;
    assert_eq!(h.svc.head(&big(0)).await.unwrap().unwrap().id, head.id);
    assert_eq!(h.svc.locks().await.unwrap().len(), 1);
}

/// What a stopped server left is applied before the next policy commit, in the name of the first one's author.
pub async fn a_change_left_by_a_stopped_server_is_logged_under_its_author(store: Store) {
    for skip in 0.. {
        let hooked = super::HookedMeta::over(store.clone());
        let repo = RepoId::new(format!("author-{skip}"));
        let objects_at = Arc::new(MemoryObjectStore::new());
        let h = harness_on(hooked.clone() as Store, objects_at, repo.clone(), HEAD);
        set_policy(&h, &[], "start").await;
        put(&h, &big(0), "first").await;
        let write = write_policy(&h, &folder_policy(&[0], "alice's")).await;
        assert!(stop_at(&hooked, skip, write).await, "never owed");
        if !owes(&store, &repo).await {
            continue;
        }
        // The conversion it lacked lands first, so a push built before it is behind.
        let carol = who("carol");
        let next = async || {
            let commits = [(folder_policy(&[], "carol's"), None, 1)];
            local_commits(&h, &commits).await
        };
        let push = |next| h.svc.push_commits_recorded(&carol, "main", next);
        lock_head_policy(&h, "carol").await;
        let behind = push(next().await).await.unwrap_err();
        assert!(matches!(behind, PynError::NotFastForward(_)), "{behind}");
        push(next().await).await.unwrap();
        let by = |n: usize, detail: &str| {
            let events = entries_of(&h, AuditAction::ModeConverted);
            let detail = detail.to_string();
            async move {
                let e = events.await.remove(n);
                assert!(e.detail.starts_with(&detail), "{e:?}");
                e.actor.to_string()
            }
        };
        let r2 = super::policy_named(&h.svc, 2).await;
        let r3 = super::policy_named(&h.svc, 3).await;
        let became = format!("shared -> exclusive by policy {r2}");
        assert_eq!(by(1, &became).await, "alice");
        let ended = format!("exclusive -> shared by policy {r3}");
        assert_eq!(by(0, &ended).await, "carol");
        return;
    }
}

/// A push of many policies costs the store a steady number of calls for each commit, not one change of policy for each.
pub async fn a_push_of_many_policies_applies_one_change(store: Store) {
    let mut calls = Vec::new();
    for n in [10, 40] {
        let counting = super::CountingStore::new(store.clone());
        let h = harness_on(
            counting.clone() as Store,
            Arc::new(MemoryObjectStore::new()),
            RepoId::new(format!("many-policies-{n}")),
            HEAD,
        );
        set_policy(&h, &[], "start").await;
        for i in 0..4 {
            put(&h, &big(i), "file").await;
        }
        let commits: Vec<_> = (0..n)
            .map(|i| {
                let turned: &[usize] = if i % 2 == 0 { &[0, 1, 2, 3] } else { &[] };
                (folder_policy(turned, &format!("{i}")), None, i64::from(i))
            })
            .collect();
        let pushed = local_commits(&h, &commits).await;
        lock_head_policy(&h, "alice").await;
        counting.take();
        h.svc
            .push_commits_recorded(&who("alice"), "main", pushed)
            .await
            .unwrap();
        calls.push(counting.take());
    }
    assert!(calls[1] - calls[0] <= 45, "30 more commits: {calls:?}");
}

/// pyn#2697: a side commit pushed with its merge wrote the path while it was shared, so the merge gives it no number
/// of its own, whether the branch has the same content at r1 or no file there.
pub async fn a_side_write_pushed_with_its_merge_takes_no_number(store: Store) {
    for new in [false, true] {
        let (f, g) = (big(0), big(1));
        let h = harness_on(
            store.clone(),
            Arc::new(MemoryObjectStore::new()),
            RepoId::new(format!("pushed-side-write-{new}")),
            HEAD,
        );
        set_policy(&h, &[], "start").await;
        put(&h, &f, "first").await;
        let fork = h.svc.head_of("main").await.unwrap();
        put(&h, &f, "main").await;
        set_policy(&h, &[0, 1], "exclusive").await;
        let tip = h.svc.head_of("main").await.unwrap();
        let held = h.svc.revision_on("main", &f).await.unwrap().unwrap();

        let (at, content) = match new {
            true => (&g, blob(&h, "added").await),
            false => (&f, held.content),
        };
        let shared = blob(&h, &folder_policy(&[], "start")).await;
        let mut side_files = Files::new();
        set(&mut side_files, POLICY, shared);
        let first = blob(&h, "first").await;
        set(&mut side_files, f.as_str(), first);
        set(&mut side_files, at.as_str(), content);
        let side = build(&side_files, fork, "side", 1);
        let exclusive = blob(&h, &folder_policy(&[0, 1], "exclusive")).await;
        let mut files = Files::new();
        set(&mut files, POLICY, exclusive);
        set(&mut files, f.as_str(), held.content);
        set(&mut files, at.as_str(), content);
        let merge = build_merge(&files, vec![tip.unwrap(), side.id], "merge", 2);
        let alice = who("alice");
        h.svc
            .push_commits_recorded(&alice, "main", objects(&[&side, &merge]))
            .await
            .unwrap();

        let head = h.svc.revision_on("main", at).await.unwrap();
        let head = head.unwrap_or_else(|| panic!("new {new}: no number"));
        assert_eq!(head.id, RevisionId(1), "new {new}");
        assert_eq!(head.content, content, "new {new}");
        let bob = user("bob");
        let by_number = h.svc.checkout_on("main", at, &bob, Some(head.id)).await;
        by_number.unwrap_or_else(|e| panic!("new {new}: {e}"));
        h.svc.release(at, &bob).await.unwrap();
        let by_commit = h
            .svc
            .checkout_from("main", at, &bob, &merge.id.to_string())
            .await;
        by_commit.unwrap_or_else(|e| panic!("new {new}: {e}"));
    }
}

/// pyn#2697: pushed with its merge, a side commit's shared write is still reported with the push, and its shared
/// removal still conflicts with the exclusive file the merge keeps.
pub async fn a_side_write_pushed_with_its_merge_is_reported_and_its_removal_judged(store: Store) {
    for removal in [false, true] {
        let f = big(0);
        let h = harness_on(
            store.clone(),
            Arc::new(MemoryObjectStore::new()),
            RepoId::new(format!("pushed-side-change-{removal}")),
            HEAD,
        );
        set_policy(&h, &[], "start").await;
        put(&h, &f, "first").await;
        let fork = h.svc.head_of("main").await.unwrap();
        if removal {
            set_policy(&h, &[0], "exclusive").await;
        } else {
            put(&h, &big(1), "main").await;
        }
        let tip = h.svc.head_of("main").await.unwrap();

        let mut side_files = Files::new();
        let shared = folder_policy(&[], "start");
        set(&mut side_files, POLICY, blob(&h, &shared).await);
        let content = blob(&h, "side").await;
        let mut files = Files::new();
        if removal {
            let exclusive = folder_policy(&[0], "exclusive");
            set(&mut files, POLICY, blob(&h, &exclusive).await);
            set(&mut files, f.as_str(), blob(&h, "first").await);
        } else {
            set(&mut side_files, f.as_str(), content);
            set(&mut files, POLICY, blob(&h, &shared).await);
            set(&mut files, f.as_str(), content);
            set(&mut files, big(1).as_str(), blob(&h, "main").await);
        }
        let side = build(&side_files, fork, "side", 1);
        let merge = build_merge(&files, vec![tip.unwrap(), side.id], "merge", 2);
        let pushed = h
            .svc
            .push_commits_recorded(&who("alice"), "main", objects(&[&side, &merge]))
            .await;

        if removal {
            let refused = matches!(pushed, Err(PynError::MergeConflict(_)));
            assert!(refused, "{pushed:?}");
        } else {
            let revisions = pushed.unwrap().revisions;
            let written = revisions.iter().filter(|r| r.commit == side.id);
            assert_eq!(written.count(), 1, "{revisions:?}");
        }
    }
}
