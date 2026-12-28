//! What a pyn server makes of the pushes `pyn convert --home pyn` plans, judged before any is sent. It follows the
//! server's push (`pyn-core` `service/push.rs`, `push_merge.rs` and the store's) for one pusher without locks.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use pyn_object::{ObjectId, Presence, fold_key};
use pyn_proto::Mode;

use super::convert_history::{Change, History, Version};
use crate::policy::{POLICY_PATH, Policy};

/// How deep bases of bases are merged, as the server's `MAX_BASE_DEPTH`.
const MAX_BASE_DEPTH: u8 = 4;
/// Most file changes across the commits of one push.
pub(super) const MAX_PUSH_CHANGES: usize = 50_000;
/// What the server takes of an import, the first push to a repository with no commits.
pub(super) const MAX_IMPORT_COMMITS: usize = 20_000;
pub(super) const MAX_IMPORT_MERGES: usize = 500;
pub(super) const MAX_IMPORT_CHANGES: usize = 250_000;

/// A policy and the modes it was asked for, as matching a path against every glob is slow.
pub(super) struct Ruled {
    policy: Policy,
    modes: RefCell<HashMap<usize, Mode>>,
}

impl Ruled {
    pub fn new(policy: Policy) -> Rc<Self> {
        Rc::new(Self {
            policy,
            modes: RefCell::default(),
        })
    }

    fn sharing_refusal(&self) -> Option<String> {
        self.policy.sharing_refusal()
    }

    pub fn locks_something(&self) -> bool {
        self.policy.locks_something()
    }

    pub(super) fn mode(&self, history: &History, path: usize) -> Mode {
        let mut modes = self.modes.borrow_mut();
        let mode = || self.policy.mode_for(history.text(path));
        *modes.entry(path).or_insert_with(mode)
    }
}

/// The policy a file's content is, or why it is none.
pub(super) type ReadPolicy<'a> = &'a dyn Fn(&ObjectId) -> Result<Rc<Ruled>, String>;

/// Why the server refuses a commit of a push.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Reason {
    /// It changes a file that needs a lock.
    Locked {
        path: usize,
        merge: bool,
    },
    /// It adds back a file the branch has deleted, which takes a lock.
    Readded {
        path: usize,
        merge: bool,
    },
    /// It leaves an exclusive file that both sides of the merge changed as the first parent has it.
    Unsettled {
        path: usize,
    },
    RemovesPolicy,
    BadPolicy(String),
    /// It puts in force a policy that shares the policy file and is still in force where the push ends.
    SharedPolicy(String),
    /// It changes the policy file and the default branch gets it after another branch did.
    LatePolicy,
    /// It builds on a commit of the default branch that the server has put its own mode change on.
    Converted {
        by: usize,
        path: usize,
    },
    /// It gives a file a second spelling, or another spelling and other content at once.
    Spelling {
        path: usize,
        existing: usize,
    },
    /// It restores a revision the server does not have by that number.
    Restore {
        path: usize,
    },
    TooLarge,
    /// The plan sends it where the server cannot take it.
    Misplaced,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Refusal {
    pub commit: usize,
    pub reason: Reason,
}

/// A version of a file, numbered across all files in the order the server makes them.
struct Rev {
    commit: usize,
    version: Version,
    shared: bool,
    base: Option<usize>,
}

/// The file's version in the branch as the pushed commits before a merge leave it.
#[derive(Clone)]
enum Pointer {
    Existing(usize),
    /// One this push makes, after the `roots`.
    New {
        version: Version,
        roots: Vec<usize>,
    },
}

struct Chain {
    start: usize,
    tips: Vec<usize>,
    ours: HashMap<usize, Pointer>,
}

enum Verdict {
    Keep,
    Adopt,
    Revive,
    Conflict,
}

#[derive(Default)]
struct Merged {
    news: Vec<(usize, Version)>,
    adopted: Vec<(usize, usize)>,
    /// Paths and the line revision recorded for each.
    lines: Vec<(usize, usize)>,
    /// Takes the branch's line revision does not lead to, which need a lock.
    unfollowed: Vec<usize>,
    unsettled: Vec<usize>,
}

/// One commit of a push as the server records it.
struct Judged {
    commit: usize,
    items: Vec<(usize, Version, Mode)>,
    adopted: Vec<(usize, usize)>,
    /// The policy file's bootstrap, which needs no lock.
    unlocked: bool,
    known: bool,
    side: bool,
}

type Rules = (Rc<Ruled>, Option<usize>);

pub(super) struct Server<'a> {
    history: &'a History,
    policy_path: Option<usize>,
    read: ReadPolicy<'a>,
    default: &'a str,
    /// What applies without a policy file, before and after the default branch has one.
    unfiled: [Rc<Ruled>; 2],
    applied: Rules,
    heads: HashMap<String, usize>,
    revs: Vec<Rev>,
    /// The versions made of each path, oldest first: the number the server gives one is its place here.
    made: HashMap<usize, Vec<usize>>,
    /// The commits that point a path anew, oldest first.
    points: HashMap<usize, Vec<(usize, usize)>>,
    stored: HashMap<usize, Vec<usize>>,
    /// The commits that record a line revision other than the one they show, oldest first.
    lined: HashMap<usize, Vec<(usize, usize)>>,
    converted: Option<(usize, usize)>,
    /// Whether the policy after the first one was asked for.
    asked: std::cell::Cell<bool>,
}

impl<'a> Server<'a> {
    /// An empty repository whose default branch is `default`, under `before` until that has a policy file. `after` is
    /// the policy of a commit without one from then on.
    pub fn new(
        history: &'a History,
        read: ReadPolicy<'a>,
        default: &'a str,
        (before, after): (Rc<Ruled>, Rc<Ruled>),
    ) -> Self {
        Self {
            history,
            policy_path: history.find(POLICY_PATH),
            read,
            default,
            applied: (Rc::clone(&before), None),
            unfiled: [before, after],
            heads: HashMap::new(),
            revs: Vec::new(),
            made: HashMap::new(),
            points: HashMap::new(),
            stored: HashMap::new(),
            lined: HashMap::new(),
            converted: None,
            asked: Default::default(),
        }
    }

    /// Whether the last push made the server put a commit of its own on the default branch.
    pub fn converted(&self) -> bool {
        self.converted.is_some()
    }

    /// Whether a commit without a policy was judged after the default branch got one.
    pub fn asked_after(&self) -> bool {
        self.asked.get()
    }

    pub fn create_branch(&mut self, name: &str, at: usize) -> Vec<Refusal> {
        self.heads.insert(name.to_string(), at);
        if self.stored.contains_key(&at) {
            return Vec::new();
        }
        vec![Refusal {
            commit: at,
            reason: Reason::Misplaced,
        }]
    }

    fn pointer(&self, commit: usize, path: usize) -> Option<usize> {
        // a parent is recorded before its children, so the last one on the line is the nearest
        let set = self.points.get(&path)?;
        set.iter()
            .rev()
            .find(|(at, _)| self.history.on_line(*at, commit))
            .map(|(_, rev)| *rev)
    }

    /// The revision of the path's line the version in `commit` came from (decision #2784).
    fn line(&self, commit: usize, path: usize) -> Option<usize> {
        let shown = self.pointer(commit, path);
        let lined = self.lined.get(&path).and_then(|set| {
            set.iter()
                .rev()
                .find(|(at, _)| self.history.on_line(*at, commit))
        });
        let Some(&(at, rev)) = lined else {
            return shown;
        };
        let newer = self.points.get(&path).is_some_and(|set| {
            set.iter().any(|(by, _)| {
                *by != at && self.history.on_line(*by, commit) && self.history.on_line(at, *by)
            })
        });
        if newer { shown } else { Some(rev) }
    }

    fn version(&self, rev: usize) -> Version {
        self.revs.get(rev).and_then(|r| r.version)
    }

    fn commit_of(&self, rev: usize) -> usize {
        self.revs.get(rev).map_or(usize::MAX, |r| r.commit)
    }

    /// The file at `path` in `commit`, unless it has none there.
    fn live(&self, commit: usize, path: usize) -> Option<usize> {
        self.pointer(commit, path)
            .filter(|r| self.version(*r).is_some())
    }

    fn rules_of(&self, rev: usize) -> Rc<Ruled> {
        let read = self.version(rev).and_then(|(_, id)| (self.read)(&id).ok());
        read.unwrap_or_else(|| Ruled::new(Policy::none()))
    }

    fn unfiled(&self) -> Rc<Ruled> {
        let head = self.heads.get(self.default);
        let filed = head
            .zip(self.policy_path)
            .is_some_and(|(h, p)| self.pointer(*h, p).is_some());
        if filed {
            self.asked.set(true);
        }
        let [before, after] = &self.unfiled;
        Rc::clone(if filed { after } else { before })
    }

    /// The newest version of the policy file in `commit`'s history that the default branch's history made.
    fn policy_at(&self, commit: usize) -> Option<usize> {
        let (path, tip) = (self.policy_path?, *self.heads.get(self.default)?);
        let top = self.pointer(commit, path)?;
        let by_default = |r: usize| self.history.is_ancestor(self.commit_of(r), tip);
        if by_default(top) {
            return Some(top);
        }
        let made = self.made.get(&path)?.iter().rev().copied();
        made.filter(|r| *r < top && self.history.is_ancestor(self.commit_of(*r), commit))
            .find(|r| by_default(*r))
    }

    fn rules_at(&self, commit: Option<usize>) -> Rules {
        match commit.and_then(|c| self.policy_at(c)) {
            Some(rev) => (self.rules_of(rev), Some(rev)),
            None => (self.unfiled(), None),
        }
    }

    /// The newest policy of the stored commits that `commit`, perhaps one of this push's `fresh` ones, builds on.
    fn policy_beside(&self, fresh: &HashSet<usize>, commit: usize) -> Option<usize> {
        let (mut newest, mut stack, mut seen) = (None, vec![commit], HashSet::new());
        while let Some(at) = stack.pop() {
            if !seen.insert(at) {
                continue;
            }
            if fresh.contains(&at) {
                stack.extend(self.history.parents(at));
            } else {
                newest = newest.max(self.policy_at(at));
            }
        }
        newest
    }

    /// Takes `commits`, side commits before the merges that bring them in, as one push to `branch`. Every reason the
    /// server refuses it for is returned, and what follows is judged as if the locks had been held.
    pub fn push(&mut self, branch: &str, commits: &[usize]) -> Vec<Refusal> {
        let h = self.history;
        let mut out = BTreeSet::new();
        let line = first_parent_line(h, commits);
        let on_default = branch == self.default;
        let head = self.heads.get(branch).copied();
        let Some(first) = commits.iter().copied().find(|c| line.contains(c)) else {
            return Vec::new();
        };
        let start = h.first(first);
        if let Some((by, path)) = self.converted.filter(|_| on_default) {
            out.insert(Refusal {
                commit: first,
                reason: Reason::Converted { by, path },
            });
        }
        let placed = match (head, start) {
            (Some(head), Some(start)) => h.on_line(start, head) || h.is_ancestor(start, head),
            (Some(_), None) => false,
            (None, Some(start)) => !on_default && self.stored.contains_key(&start),
            (None, None) => on_default || self.stored.is_empty(),
        };
        let tip = if on_default { head } else { head.or(start) };
        let beside = commits.iter().any(|c| !line.contains(c));
        let fresh: HashSet<usize> = commits
            .iter()
            .copied()
            .filter(|c| !self.stored.contains_key(c))
            .collect();
        let pending = |c: usize| beside && fresh.contains(&c);
        let (mut rules, mut rules_id) = if on_default {
            let at = tip.zip(self.policy_path);
            let filed = at.and_then(|(tip, path)| self.pointer(tip, path));
            let rules = filed.map_or_else(|| Rc::clone(&self.applied.0), |r| self.rules_of(r));
            (rules, None)
        } else {
            self.rules_at(tip)
        };
        let mut has_policy = on_default
            && tip
                .zip(self.policy_path)
                .is_some_and(|(t, p)| self.pointer(t, p).is_some());
        let merges = line.iter().any(|c| h.second(*c).is_some());
        let mut chain = start.filter(|_| merges).map(|start| Chain {
            start,
            tips: std::iter::once(start)
                .chain(head.filter(|h| *h != start))
                .collect(),
            ours: HashMap::new(),
        });
        // The commits whose history the branch has, with what each merge of the push brought in.
        let mut past: Vec<usize> = tip.into_iter().chain(start).collect();
        past.retain(|c| self.stored.contains_key(c));
        let mut side_rules: HashMap<usize, Rules> = HashMap::new();
        let mut judged: Vec<Judged> = Vec::new();
        let (mut policies, mut arrivals) = (Vec::new(), Vec::new());
        // the policy the push leaves in force and the commit that brings it
        let mut landed: Option<(usize, Rc<Ruled>)> = None;
        let mut total = 0;
        let mut previous = None;
        // the server looks a restored version up among those it had before the push
        let stored = self.revs.len();
        for &commit in commits {
            let refuse = |reason| Refusal { commit, reason };
            let (parent, second) = (h.first(commit), h.second(commit));
            let known = !fresh.contains(&commit);
            let lost = |p: &usize| !self.stored.contains_key(p);
            let beside_only = second.is_some_and(|s| fresh.contains(&s) && !beside);
            if h.parents(commit).iter().any(lost)
                || beside_only
                || second.is_some() && start.is_none()
            {
                out.insert(refuse(Reason::Misplaced));
            }
            let changes = h.changes(commit);
            if !line.contains(&commit) {
                let found = parent.and_then(|p| match side_rules.get(&p) {
                    Some((rules, id)) => Some((Rc::clone(rules), *id)),
                    None if pending(p) => Some((Rc::clone(&rules), rules_id)),
                    None => None,
                });
                let (mut rules, mut rules_id) = found.unwrap_or_else(|| self.rules_at(parent));
                let merged = match parent.zip(second) {
                    Some((first, second)) => {
                        if let Some(theirs) = self.policy_beside(&fresh, second)
                            && Some(theirs) > rules_id
                        {
                            (rules, rules_id) = (self.rules_of(theirs), Some(theirs));
                        }
                        let mut own = Chain {
                            start: first,
                            tips: vec![first],
                            ours: HashMap::new(),
                        };
                        self.merge(&mut own, (first, second), changes, &rules)
                    }
                    None => plain(changes),
                };
                let items = self.items(&merged.news, &rules);
                if items.iter().any(|(p, ..)| Some(*p) == self.policy_path) {
                    out.insert(refuse(Reason::Misplaced));
                }
                let unsettled = merged.unsettled.iter().copied();
                out.extend(unsettled.map(|path| refuse(Reason::Unsettled { path })));
                out.extend(self.restores(commit, &items, stored));
                total += items.len() + merged.adopted.len();
                self.record(commit, &items, &merged);
                out.extend(needs_lock(&merged).map(refuse));
                side_rules.insert(commit, (rules, rules_id));
                judged.push(Judged {
                    commit,
                    items,
                    adopted: merged.adopted,
                    unlocked: false,
                    known: false,
                    side: true,
                });
                continue;
            }
            if previous.is_some() && previous != parent {
                out.insert(refuse(Reason::Misplaced));
            }
            previous = Some(commit);
            if known {
                past.push(commit);
            }
            let touches = |p: usize| Some(p) == self.policy_path;
            if known && on_default && changes.iter().any(|c| touches(c.path)) {
                out.insert(refuse(Reason::LatePolicy));
            }
            let mut arriving = None;
            let merged = match (second, chain.as_mut()) {
                (Some(second), Some(chain)) => {
                    if !on_default
                        && let Some(theirs) = self.policy_beside(&fresh, second)
                        && Some(theirs) > rules_id
                    {
                        (rules, rules_id) = (self.rules_of(theirs), Some(theirs));
                    }
                    let first = parent.unwrap_or(chain.start);
                    let merged = self.merge(chain, (first, second), changes, &rules);
                    let unheld = self.unheld_arrivals((tip, &past), &merged, &rules, on_default);
                    let locked = unheld.map(|(path, readded)| match readded {
                        true => Reason::Readded { path, merge: true },
                        false => Reason::Locked { path, merge: true },
                    });
                    out.extend(locked.map(refuse));
                    past.push(second);
                    if on_default
                        && let Some((_, rev)) = merged.adopted.iter().find(|(p, _)| touches(*p))
                    {
                        match self.version(*rev) {
                            _ if known => out.insert(refuse(Reason::LatePolicy)),
                            None => out.insert(refuse(Reason::RemovesPolicy)),
                            Some(_) if pending(self.commit_of(*rev)) => {
                                out.insert(refuse(Reason::Misplaced))
                            }
                            Some((_, id)) => match (self.read)(&id) {
                                Ok(read) => {
                                    arriving = Some((*rev, read));
                                    false
                                }
                                Err(why) => out.insert(refuse(Reason::BadPolicy(why))),
                            },
                        };
                    }
                    merged
                }
                _ => plain(changes),
            };
            let unsettled = merged.unsettled.iter().copied();
            out.extend(unsettled.map(|path| refuse(Reason::Unsettled { path })));
            let mut items = self.items(&merged.news, &rules);
            let mut own_policy = None;
            if on_default && let Some(item) = items.iter_mut().find(|(p, ..)| touches(*p)) {
                match item.1.map(|(_, id)| (self.read)(&id)) {
                    None => {
                        out.insert(refuse(Reason::RemovesPolicy));
                    }
                    Some(Err(why)) => {
                        out.insert(refuse(Reason::BadPolicy(why)));
                    }
                    Some(Ok(read)) => {
                        if !has_policy {
                            item.2 = read.mode(h, item.0);
                        }
                        own_policy = Some(read);
                    }
                }
            }
            if !known {
                out.extend(self.restores(commit, &items, stored));
            }
            if second.is_none()
                && let Some(chain) = chain.as_mut()
            {
                for (path, version, _) in &items {
                    let roots = self.roots(chain, *path);
                    let version = *version;
                    chain.ours.insert(*path, Pointer::New { version, roots });
                }
            }
            if let Some((rev, read)) = arriving {
                has_policy = true;
                rules = Rc::clone(&read);
                landed = Some((commit, Rc::clone(&read)));
                arrivals.push((commit, rev, read));
            }
            let unlocked = own_policy.is_some() && !has_policy;
            total += items.len() + merged.adopted.len();
            if !known {
                self.record(commit, &items, &merged);
                out.extend(needs_lock(&merged).map(refuse));
            }
            if let Some(read) = own_policy {
                has_policy = true;
                rules = Rc::clone(&read);
                landed = Some((commit, Rc::clone(&read)));
                let rev = self.policy_path.and_then(|p| self.made.get(&p)?.last());
                if let Some(rev) = rev.filter(|_| !known) {
                    policies.push((commit, *rev, read));
                }
            }
            judged.push(Judged {
                commit,
                items,
                adopted: merged.adopted,
                unlocked,
                known,
                side: false,
            });
        }
        if let Some((commit, why)) = landed.and_then(|(c, p)| Some((c, p.sharing_refusal()?))) {
            out.insert(Refusal {
                commit,
                reason: Reason::SharedPolicy(why),
            });
        }
        if !placed {
            out.insert(Refusal {
                commit: first,
                reason: Reason::Misplaced,
            });
        }
        if total > MAX_PUSH_CHANGES {
            out.insert(Refusal {
                commit: previous.unwrap_or(first),
                reason: Reason::TooLarge,
            });
        }
        out.extend(self.locked(&judged, head, start));
        for c in judged.iter().filter(|c| !c.known) {
            out.extend(self.respelled(c));
        }
        if let Some(tip) = previous {
            if head.is_some_and(|h| !self.history.is_ancestor(h, tip)) {
                out.insert(Refusal {
                    commit: tip,
                    reason: Reason::Misplaced,
                });
            }
            self.heads.insert(branch.to_string(), tip);
            for (commit, rev, read) in policies.into_iter().chain(arrivals) {
                self.apply(tip, commit, rev, read);
            }
        }
        out.into_iter().collect()
    }

    /// Takes the whole history of `branch` as the first push to the empty repository: the server asks for no lock and
    /// judges every commit under the policy of the tip.
    pub fn import(&mut self, branch: &str, commits: &[usize]) -> Vec<Refusal> {
        let h = self.history;
        let Some(&tip) = commits.last() else {
            return Vec::new();
        };
        let set = self.policy_path.and_then(|path| {
            let changes = |c| Some((c, h.changes(c).iter().find(|x| x.path == path)?.new));
            h.line(tip).find_map(changes)
        });
        let filed = set.and_then(|(_, new)| new);
        let rules = match filed.map(|(_, id)| (self.read)(&id)) {
            Some(Ok(read)) => read,
            Some(Err(why)) => {
                return vec![Refusal {
                    commit: tip,
                    reason: Reason::BadPolicy(why),
                }];
            }
            None => Rc::clone(&self.applied.0),
        };
        let mut out = BTreeSet::new();
        if let Some((commit, why)) = set.and_then(|(c, _)| Some((c, rules.sharing_refusal()?))) {
            out.insert(Refusal {
                commit,
                reason: Reason::SharedPolicy(why),
            });
        }
        let (mut total, mut merges) = (0, 0);
        for &commit in commits {
            let changes = h.changes(commit);
            let merged = match h.first(commit).zip(h.second(commit)) {
                Some((first, second)) => {
                    merges += 1;
                    let mut own = Chain {
                        start: first,
                        tips: vec![first],
                        ours: HashMap::new(),
                    };
                    self.merge(&mut own, (first, second), changes, &rules)
                }
                None => plain(changes),
            };
            let items = self.items(&merged.news, &rules);
            out.extend(self.restores(commit, &items, self.revs.len()));
            total += items.len() + merged.adopted.len();
            self.record(commit, &items, &merged);
            out.extend(self.respelled(&Judged {
                commit,
                items,
                adopted: merged.adopted,
                unlocked: false,
                known: false,
                side: false,
            }));
        }
        if commits.len() > MAX_IMPORT_COMMITS
            || merges > MAX_IMPORT_MERGES
            || total > MAX_IMPORT_CHANGES
        {
            out.insert(Refusal {
                commit: tip,
                reason: Reason::TooLarge,
            });
        }
        self.heads.insert(branch.to_string(), tip);
        let rev = self.policy_path.and_then(|path| self.pointer(tip, path));
        if let Some(rev) = rev.filter(|_| filed.is_some()) {
            self.applied = (rules, Some(rev));
        }
        out.into_iter().collect()
    }

    /// The policy the server applies, which says what may be locked.
    pub fn applied(&self) -> Rc<Ruled> {
        Rc::clone(&self.applied.0)
    }

    /// Whether the server has no commit, so that a push to the default branch is an import.
    pub fn empty(&self) -> bool {
        self.stored.is_empty()
    }

    fn items(&self, news: &[(usize, Version)], rules: &Ruled) -> Vec<(usize, Version, Mode)> {
        news.iter()
            .map(|(path, new)| (*path, *new, rules.mode(self.history, *path)))
            .collect()
    }

    fn record(&mut self, commit: usize, items: &[(usize, Version, Mode)], merged: &Merged) {
        let parent = self.history.first(commit);
        for (path, rev) in &merged.lines {
            self.lined.entry(*path).or_default().push((commit, *rev));
        }
        let mut paths = Vec::with_capacity(items.len() + merged.adopted.len());
        for (path, rev) in &merged.adopted {
            self.points.entry(*path).or_default().push((commit, *rev));
            paths.push(*path);
        }
        for (path, version, mode) in items {
            let base = parent.and_then(|p| self.pointer(p, *path));
            let rev = self.revs.len();
            self.revs.push(Rev {
                commit,
                version: *version,
                shared: *mode == Mode::Shared,
                base,
            });
            self.made.entry(*path).or_default().push(rev);
            self.points.entry(*path).or_default().push((commit, rev));
            paths.push(*path);
        }
        paths.extend(merged.lines.iter().map(|(path, _)| *path));
        self.stored.insert(commit, paths);
    }

    /// The server's check of the `pyn-restored-from` headers, for an exclusive file against the version they number.
    fn restores(
        &self,
        commit: usize,
        items: &[(usize, Version, Mode)],
        stored: usize,
    ) -> Vec<Refusal> {
        let restores = self.history.node(commit).map_or(&[][..], |n| &n.restores);
        let good = |path: usize, number: u64| {
            let Some((_, Some((_, content)), mode)) = items.iter().find(|(p, ..)| *p == path)
            else {
                return false;
            };
            let at = usize::try_from(number).ok().and_then(|n| n.checked_sub(1));
            let source = at.and_then(|n| self.made.get(&path)?.get(n));
            let source = source.filter(|r| **r < stored);
            *mode == Mode::Shared
                || source
                    .and_then(|r| self.version(*r))
                    .is_some_and(|(_, id)| id == *content)
        };
        restores
            .iter()
            .filter(|(path, number)| !good(*path, *number))
            .map(|(path, _)| Refusal {
                commit,
                reason: Reason::Restore { path: *path },
            })
            .collect()
    }

    fn roots(&self, chain: &Chain, path: usize) -> Vec<usize> {
        match chain.ours.get(&path) {
            Some(Pointer::Existing(rev)) => vec![*rev],
            Some(Pointer::New { roots, .. }) => roots.clone(),
            None => self.pointer(chain.start, path).into_iter().collect(),
        }
    }

    fn descends(&self, rev: usize, from: usize) -> bool {
        let mut at = self.revs.get(rev).and_then(|r| r.base);
        while let Some(base) = at.filter(|b| *b >= from) {
            if base == from {
                return true;
            }
            at = self.revs.get(base).and_then(|r| r.base);
        }
        rev > from
            && self
                .history
                .is_ancestor(self.commit_of(from), self.commit_of(rev))
    }

    /// The verdict on a path both sides have, and whether it is a take `from`, the branch's line revision, does not
    /// lead to.
    fn exclusive_verdict(
        &self,
        chain: &Chain,
        (ours, from, to): (&Pointer, usize, usize),
        theirs: usize,
        (first, second, path): (usize, usize, usize),
    ) -> (Verdict, bool) {
        let h = self.history;
        let shared = |r: usize| self.revs.get(r).is_some_and(|r| r.shared);
        let version = match ours {
            Pointer::Existing(r) => self.version(*r),
            Pointer::New { version, .. } => *version,
        };
        if version == self.version(theirs) {
            return (Verdict::Keep, false);
        }
        if let Pointer::Existing(o) = ours
            && shared(*o)
            && !h.is_ancestor(self.commit_of(*o), second)
        {
            return (Verdict::Conflict, false);
        }
        let made_by = self.commit_of(theirs);
        if shared(theirs) && !chain.tips.iter().any(|t| h.is_ancestor(made_by, *t)) {
            return (Verdict::Conflict, false);
        }
        let revived = matches!(ours, Pointer::New { roots, .. }
            if self.version(theirs).is_none() && roots.iter().all(|r| self.version(*r).is_none()));
        let lost = match revived {
            true => Verdict::Revive,
            false => Verdict::Conflict,
        };
        let held = |r: usize| self.revs.get(r).is_some_and(|r| r.shared);
        if held(from) || held(to) {
            // A version made while the path was shared goes by which side follows which.
            return match () {
                () if self.descends(from, to) => (Verdict::Keep, false),
                () if self.descends(to, from) => (Verdict::Adopt, false),
                () => (lost, false),
            };
        }
        let base = self.base_version((first, second), path, 0);
        match () {
            () if base == Some(self.version(theirs)) => (Verdict::Keep, false),
            () if base == Some(version) => (Verdict::Adopt, !self.descends(to, from)),
            () => (lost, false),
        }
    }

    /// The version of `path` at the base of a merge of `a` and `b`, two bases merged over their own, as the server
    /// folds them; `None` where the bases changed it differently.
    fn base_version(&self, (a, b): (usize, usize), path: usize, depth: u8) -> Option<Version> {
        let at = |c: usize| self.live(c, path).and_then(|r| self.version(r));
        let bases = self.merge_bases(a, b);
        let Some((&first, rest)) = bases.split_first() else {
            return Some(None);
        };
        let mut found = at(first);
        for &next in rest {
            let other = at(next);
            if other == found {
                continue;
            }
            let inner = match depth < MAX_BASE_DEPTH {
                true => self.base_version((first, next), path, depth + 1)?,
                false => None,
            };
            if inner == found {
                found = other;
            } else if inner != other {
                return None;
            }
        }
        Some(found)
    }

    /// The common ancestors of `a` and `b` that are no ancestor of another, ordered by id.
    fn merge_bases(&self, a: usize, b: usize) -> Vec<usize> {
        const BOTH: u8 = 3;
        const BELOW: u8 = 4;
        let h = self.history;
        let mut flags = HashMap::from([(a, 1u8)]);
        *flags.entry(b).or_default() |= 2;
        // Parents have lower numbers, so a commit is met after all of its children here.
        let mut queue: BTreeSet<usize> = [a, b].into();
        let mut bases = Vec::new();
        while queue
            .iter()
            .any(|c| flags.get(c).is_some_and(|f| f & BELOW == 0))
        {
            let Some(at) = queue.pop_last() else { break };
            let mut flag = flags.get(&at).copied().unwrap_or(0);
            if flag & BOTH == BOTH {
                if flag & BELOW == 0 {
                    bases.push(at);
                }
                flag |= BELOW;
            }
            for &parent in h.parents(at) {
                *flags.entry(parent).or_default() |= flag;
                queue.insert(parent);
            }
        }
        bases.sort_by_key(|c| h.node(*c).map(|n| n.id.to_hex()));
        bases
    }

    /// The paths the merge of `second` may move: any other has one version on both sides.
    fn merge_paths(&self, chain: &Chain, second: usize, changes: &[Change]) -> Vec<usize> {
        let h = self.history;
        let fork = h.fork(chain.start, second);
        let mut paths = BTreeSet::new();
        for side in [chain.start, second] {
            for commit in h.line(side).take_while(|c| Some(*c) != fork) {
                paths.extend(self.stored.get(&commit).into_iter().flatten().copied());
            }
        }
        paths.retain(|p| self.live(chain.start, *p).is_some() || self.live(second, *p).is_some());
        paths.extend(chain.ours.keys());
        paths.extend(changes.iter().map(|c| c.path));
        let mut paths: Vec<usize> = paths.into_iter().collect();
        paths.sort_by(|a, b| h.text(*a).cmp(h.text(*b)));
        paths
    }

    /// The versions a merge makes and those of the merged side it points at, as the server accounts them.
    fn merge(
        &self,
        chain: &mut Chain,
        (first, second): (usize, usize),
        changes: &[Change],
        rules: &Ruled,
    ) -> Merged {
        let mut out = Merged::default();
        let diff: HashMap<usize, Version> = changes.iter().map(|c| (c.path, c.new)).collect();
        let mut update = Vec::new();
        for path in self.merge_paths(chain, second, changes) {
            let ours = chain
                .ours
                .get(&path)
                .cloned()
                .or_else(|| self.pointer(chain.start, path).map(Pointer::Existing));
            let theirs = self.pointer(second, path);
            let (from, to) = (self.line(first, path), self.line(second, path));
            let change = diff.get(&path).copied();
            if change.is_none()
                && let (Some(Pointer::Existing(o)), Some(t)) = (&ours, theirs)
                && *o == t
                && from == to
            {
                continue;
            }
            let held = match &ours {
                Some(Pointer::Existing(r)) => self.version(*r),
                Some(Pointer::New { version, .. }) => *version,
                None => None,
            };
            let merged = change.unwrap_or(held);
            let mode = rules.mode(self.history, path);
            let mut unfollowed = false;
            let verdict = match (&ours, theirs) {
                (_, None) => Verdict::Keep,
                (None, Some(_)) => Verdict::Adopt,
                (Some(o), Some(t)) => match (mode, o) {
                    (Mode::Exclusive, o) => {
                        let lines = (o, from.unwrap_or(t), to.unwrap_or(t));
                        let at = (first, second, path);
                        let (verdict, unled) = self.exclusive_verdict(chain, lines, t, at);
                        unfollowed = unled;
                        verdict
                    }
                    (Mode::Shared, Pointer::Existing(o)) if *o < t => Verdict::Adopt,
                    (Mode::Shared, _) => Verdict::Keep,
                },
            };
            let merged_line = match (&verdict, &ours, theirs) {
                (Verdict::Keep, Some(_), Some(t))
                    if held == self.version(t) && mode == Mode::Exclusive =>
                {
                    from.max(to)
                }
                (Verdict::Keep, _, _) => from,
                (Verdict::Adopt, _, _) => to,
                (Verdict::Revive | Verdict::Conflict, ..) => None,
            };
            let expected = match verdict {
                Verdict::Adopt => theirs.and_then(|t| self.version(t)),
                _ => held,
            };
            let is_new = match verdict {
                Verdict::Conflict => {
                    if merged == held {
                        out.unsettled.push(path);
                    }
                    true
                }
                Verdict::Revive => true,
                _ => merged != expected,
            };
            if is_new {
                // nothing to remove where neither side has the file
                if merged.is_none()
                    && held.is_none()
                    && theirs.and_then(|t| self.version(t)).is_none()
                {
                    continue;
                }
                let mut roots = self.roots(chain, path);
                roots.extend(theirs);
                out.news.push((path, merged));
                let version = merged;
                update.push((path, Pointer::New { version, roots }));
                continue;
            }
            let shown = match &ours {
                Some(Pointer::Existing(r)) => Some(*r),
                _ => self.pointer(first, path),
            };
            let takes = matches!(verdict, Verdict::Adopt);
            if takes && unfollowed {
                out.unfollowed.push(path);
            }
            let mut written = None;
            if takes
                && let Some(t) = theirs
                && shown != Some(t)
            {
                update.push((path, Pointer::Existing(t)));
                out.adopted.push((path, t));
                written = Some(t);
            }
            if mode == Mode::Exclusive
                && let Some(line) = merged_line
                && Some(line) != written.or(from)
            {
                out.lines.push((path, line));
            }
        }
        chain.ours.extend(update);
        chain.tips.push(second);
        out
    }

    /// The adopted exclusive files that bring a deleted path back, or on the default branch replace content they were
    /// not edited from, with whether each is brought back.
    fn unheld_arrivals(
        &self,
        (tip, past): (Option<usize>, &[usize]),
        merged: &Merged,
        rules: &Ruled,
        on_default: bool,
    ) -> impl Iterator<Item = (usize, bool)> {
        let content = |r: usize| self.version(r).map(|(_, id)| id);
        let mut moves = Vec::new();
        if let Some(tip) = tip {
            let exclusive = merged
                .adopted
                .iter()
                .filter(|(p, _)| rules.mode(self.history, *p) == Mode::Exclusive);
            moves.extend(exclusive.map(|(p, new)| (*p, self.live(tip, *p), *new)));
        }
        let gone: Vec<(usize, usize)> = moves
            .iter()
            .filter(|(_, _, new)| content(*new).is_none())
            .filter_map(|(p, old, _)| Some((*p, (*old)?)))
            .collect();
        let mut out = Vec::new();
        for (path, old, new) in moves {
            if content(new).is_none() {
                continue;
            }
            match old {
                Some(old) => {
                    let line = merged.lines.iter().find(|(p, _)| *p == path);
                    let to = line.map_or(new, |(_, rev)| *rev);
                    let from = tip.and_then(|t| self.line(t, path)).unwrap_or(old);
                    if on_default
                        && content(old) != content(new)
                        && !self.edited_from(path, to, from)
                    {
                        out.push((path, false));
                    }
                }
                None if tip.is_some_and(|tip| self.readds(tip, past, path, new)) => {
                    out.push((path, true));
                }
                None => {
                    let renamed = gone.iter().any(|(p, old)| {
                        self.history.same_file(path).contains(p) && content(*old) != content(new)
                    });
                    if on_default && renamed {
                        out.push((path, false));
                    }
                }
            }
        }
        out.into_iter()
    }

    /// Whether `commit` has a file at `path` in any spelling.
    fn present(&self, commit: usize, path: usize) -> bool {
        let spellings = self.history.same_file(path);
        spellings.iter().any(|p| self.live(commit, *p).is_some())
    }

    /// The commits in the history of `roots` that added or removed the file against every parent.
    fn changes_in(&self, roots: &[usize], path: usize) -> Vec<usize> {
        let h = self.history;
        let points = h.same_file(path).iter().filter_map(|p| self.points.get(p));
        let mut found: Vec<usize> = points.flatten().map(|(at, _)| *at).collect();
        found.sort_unstable();
        found.dedup();
        found.retain(|&at| {
            let here = self.present(at, path);
            let changed = match h.parents(at) {
                [] => here,
                parents => parents.iter().all(|p| self.present(*p, path) != here),
            };
            changed && roots.iter().any(|r| h.is_ancestor(at, *r))
        });
        found
    }

    /// Whether `new` puts a file at a path the history of `past` had and `tip` has not, without being written as
    /// exclusive on top of every change there.
    fn readds(&self, tip: usize, past: &[usize], path: usize, new: usize) -> bool {
        if self.present(tip, path) {
            return false;
        }
        let changes = self.changes_in(past, path);
        if changes.is_empty() {
            return false;
        }
        let written = self.revs.get(new).filter(|r| !r.shared);
        let first = written.and_then(|r| self.history.first(r.commit));
        !first.is_some_and(|f| changes.iter().all(|c| self.history.is_ancestor(*c, f)))
    }

    fn edited_from(&self, path: usize, new: usize, old: usize) -> bool {
        let mut at = new;
        while at > old && self.version(at).is_some() {
            let Some(base) = self.revs.get(at).and_then(|r| r.base) else {
                break;
            };
            // A version a merge took from another line goes back along that line.
            let first = self.history.first(self.commit_of(at));
            let from = first.and_then(|c| self.line(c, path));
            at = from.filter(|f| *f < at).unwrap_or(base);
        }
        at == old
    }

    /// The exclusive files the push changes or brings back, under the commits that change them.
    fn locked(&self, judged: &[Judged], head: Option<usize>, start: Option<usize>) -> Vec<Refusal> {
        let h = self.history;
        let mut exclusive = HashSet::new();
        for c in judged {
            let bootstrap = |p: usize| c.unlocked && Some(p) == self.policy_path;
            let locked = c.items.iter().filter(|(_, _, m)| *m == Mode::Exclusive);
            exclusive.extend(locked.map(|(p, ..)| *p).filter(|p| !bootstrap(*p)));
        }
        if exclusive.is_empty() {
            return Vec::new();
        }
        let keys: BTreeMap<String, usize> = exclusive
            .iter()
            .map(|p| (fold_key(h.text(*p)), *p))
            .collect();
        let made: HashSet<usize> = judged
            .iter()
            .filter(|c| !c.known)
            .map(|c| c.commit)
            .collect();
        // As the server's `PathKeys`: true for a live file, false for one only in the history.
        let stored = |c: Option<usize>| -> HashMap<String, bool> {
            let Some(c) = c.filter(|c| !made.contains(c)) else {
                return HashMap::new();
            };
            let held = keys.iter().filter_map(|(key, p)| {
                let live = self.present(c, *p);
                let held = live || !self.changes_in(&[c], *p).is_empty();
                held.then(|| (key.clone(), live))
            });
            held.collect()
        };
        let (at_head, at_start) = (stored(head), stored(start));
        let mut line = Presence::new(at_head.keys().chain(at_start.keys()).cloned());
        let mut files: HashMap<usize, HashMap<String, bool>> = HashMap::new();
        let mut sides: HashMap<usize, Presence> = HashMap::new();
        let mut changed: Vec<(usize, usize)> = Vec::new();
        // a set is moved to its last child, so a long push does not copy it for every commit
        let mut children: HashMap<usize, usize> = HashMap::new();
        for parent in judged.iter().flat_map(|c| h.parents(c.commit)) {
            *children.entry(*parent).or_default() += 1;
        }
        for c in judged {
            let (parent, second) = (h.first(c.commit), h.second(c.commit));
            for p in h.parents(c.commit) {
                children.entry(*p).and_modify(|left| *left -= 1);
            }
            let last = parent.filter(|p| children.get(p) == Some(&0));
            let write = |(p, v, _): &(usize, Version, Mode)| (h.text(*p), v.is_none());
            let writes: Vec<(&str, bool)> = c.items.iter().map(write).collect();
            let at = |c: Option<usize>| match c.and_then(|c| files.get(&c)) {
                Some(found) => found.clone(),
                None => stored(c),
            };
            let brought = second.map_or_else(HashMap::new, |s| at(Some(s)));
            let held: Vec<String> = brought.keys().cloned().collect();
            let merged: HashSet<String> = brought
                .into_iter()
                .filter_map(|(key, live)| live.then_some(key))
                .collect();
            let verdicts = if c.side {
                let own = match last {
                    Some(p) => sides.remove(&p),
                    None => parent.and_then(|p| sides.get(&p).cloned()),
                };
                let mut side = own.unwrap_or_else(|| Presence::new(at(parent).into_keys()));
                let verdicts = side.commit(&writes, &merged, true);
                side.hold(held.iter().cloned());
                sides.insert(c.commit, side);
                verdicts
            } else {
                let verdicts = line.commit(&writes, &merged, !c.known);
                line.hold(held.iter().cloned());
                verdicts
            };
            if !c.known {
                let moved = last.and_then(|p| files.remove(&p));
                let mut after = moved.unwrap_or_else(|| match parent {
                    Some(p) => files.get(&p).cloned().unwrap_or_else(|| stored(parent)),
                    None => HashMap::new(),
                });
                let adopted = c
                    .adopted
                    .iter()
                    .map(|(p, r)| (h.text(*p), self.version(*r).is_none()));
                let all: Vec<_> = writes.iter().copied().chain(adopted).collect();
                for removes in [true, false] {
                    for (path, _) in all.iter().filter(|(_, r)| *r == removes) {
                        let key = fold_key(path);
                        if keys.contains_key(&key) {
                            after.insert(key, !removes);
                        }
                    }
                }
                for key in held {
                    after.entry(key).or_default();
                }
                files.insert(c.commit, after);
            }
            for ((path, ..), changes) in c.items.iter().zip(verdicts) {
                if changes && exclusive.contains(path) {
                    changed.push((c.commit, *path));
                }
            }
        }
        changed
            .into_iter()
            .map(|(commit, path)| {
                let merge = h.second(commit).is_some();
                let before = h.parents(commit).iter().any(|p| self.present(*p, path));
                let reason = match before {
                    true => Reason::Locked { path, merge },
                    false => Reason::Readded { path, merge },
                };
                Refusal { commit, reason }
            })
            .collect()
    }

    /// The server's same-path rule: no second spelling of a file, and no other content with a new spelling.
    fn respelled(&self, c: &Judged) -> Vec<Refusal> {
        let h = self.history;
        let (parent, second) = (h.first(c.commit), h.second(c.commit));
        let content = |v: Version| v.map(|(_, id)| id);
        let at = |commit: Option<usize>, path: usize| {
            let rev = commit.and_then(|c| self.live(c, path))?;
            content(self.version(rev))
        };
        let written = c.items.iter().map(|(p, v, _)| (*p, content(*v)));
        let adopted = c
            .adopted
            .iter()
            .map(|(p, r)| (*p, content(self.version(*r))));
        let changes: HashMap<usize, Option<ObjectId>> = written.chain(adopted).collect();
        let mut out = Vec::new();
        for (&path, new) in &changes {
            let twins = h.same_path(path);
            let Some(new) = new.filter(|_| twins.len() > 1 && at(parent, path).is_none()) else {
                continue;
            };
            let theirs = |p: usize| at(second, p).is_some();
            for &twin in twins.iter().filter(|t| **t != path) {
                let before = at(parent, twin);
                let after = changes.get(&twin).copied().unwrap_or(before);
                let refused = match after {
                    Some(_) => !(theirs(path) && theirs(twin)),
                    None => before.is_some_and(|b| b != new) && (!theirs(path) || theirs(twin)),
                };
                if refused {
                    out.push(Refusal {
                        commit: c.commit,
                        reason: Reason::Spelling {
                            path,
                            existing: twin,
                        },
                    });
                }
            }
        }
        out
    }

    /// Puts a policy in force; the files it makes exclusive get a commit of the server's on top of the branch.
    fn apply(&mut self, tip: usize, commit: usize, rev: usize, new: Rc<Ruled>) {
        if self.applied.1.is_some_and(|current| current >= rev) {
            return;
        }
        let old = std::mem::replace(&mut self.applied, (Rc::clone(&new), Some(rev))).0;
        for path in 0..self.history.path_count() {
            if old.mode(self.history, path) == Mode::Shared
                && new.mode(self.history, path) == Mode::Exclusive
                && let Some(live) = self.live(tip, path)
            {
                self.converted.get_or_insert((commit, path));
                let made = self.revs.len();
                self.revs.push(Rev {
                    commit: tip,
                    version: self.version(live),
                    shared: false,
                    base: Some(live),
                });
                self.made.entry(path).or_default().push(made);
            }
        }
    }
}

/// The refusals for a merge's takes that need a lock.
fn needs_lock(merged: &Merged) -> impl Iterator<Item = Reason> {
    let paths = merged.unfollowed.iter();
    paths.map(|&path| Reason::Locked { path, merge: true })
}

fn plain(changes: &[Change]) -> Merged {
    Merged {
        news: changes.iter().map(|c| (c.path, c.new)).collect(),
        ..Merged::default()
    }
}

/// The commits of a push that its branch moves along: the rest come in through its merges.
pub(super) fn first_parent_line(history: &History, commits: &[usize]) -> HashSet<usize> {
    let all: HashSet<usize> = commits.iter().copied().collect();
    if commits.iter().all(|c| history.second(*c).is_none()) {
        return all;
    }
    let tip = commits.last().copied();
    tip.into_iter()
        .flat_map(|tip| history.line(tip))
        .take_while(|c| all.contains(c))
        .collect()
}
