//! The pushes `pyn convert --home pyn` makes. A plan is cut once, judged as the server will judge it and then sent as it
//! is; when the server would refuse one way to cut the history, the others are tried before the move is refused.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::hash::{Hash as _, Hasher as _};
use std::rc::Rc;
use std::time::{Duration, Instant};

use pyn_object::ObjectId;
use pyn_proto::Mode;

use super::convert_history::History;
use super::convert_model::{ReadPolicy, Reason, Refusal, Ruled, Server};
use crate::policy::{POLICY_PATH, Policy};

const MAX_REPORTED: usize = 8;
const MAX_REPORTED_OF_BRANCH: usize = 3;
const MAX_REPORTED_BRANCHES: usize = 10;
/// Most plans judged for one set of branches, and most commits judged over all of them.
const MAX_PLANS: usize = 400;
const MAX_JUDGED: usize = 2_000_000;
/// How long a search may be silent.
const SILENT_TIME: Duration = Duration::from_secs(2);
/// Most times one way to cut the history is corrected.
const MAX_REPAIRS: usize = 12;

/// What one push may hold.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    pub commits: usize,
    pub merges: usize,
    pub changes: usize,
    pub bytes: usize,
}

impl Limits {
    /// Small enough for a push to take a moment and for a proxy to let it through.
    pub const USUAL: Self = Self {
        commits: 2_000,
        merges: 50,
        changes: 20_000,
        bytes: 16 << 20,
    };
    /// As much as the server takes, but no more commits than it records in a reasonable time.
    pub const MOST: Self = Self {
        commits: 2_000,
        merges: 50,
        changes: super::convert_model::MAX_PUSH_CHANGES,
        bytes: 44 << 20,
    };
}

/// What the search for a plan has spent, over all the sets of branches it was made for.
pub(super) struct Search {
    judged: Cell<usize>,
    began: Cell<Instant>,
    told: Cell<bool>,
    limit: Duration,
}

impl Search {
    /// The longest a search goes on, so that a refusal does not take minutes.
    pub const USUAL_LIMIT: Duration = Duration::from_secs(30);

    pub fn new(limit: Duration) -> Self {
        Self {
            limit,
            judged: Cell::new(0),
            began: Cell::new(Instant::now()),
            told: Cell::new(false),
        }
    }

    /// Gives the next question a search of its own.
    pub fn restart(&self) {
        self.judged.set(0);
        self.began.set(Instant::now());
        self.told.set(false);
    }

    fn count(&self, commits: usize) {
        self.judged.set(self.judged.get() + commits);
        if self.began.get().elapsed() > SILENT_TIME && !self.told.replace(true) {
            eprintln!(
                "Looking for an order of pushes the server takes, for at most {} seconds...",
                self.limit.as_secs()
            );
        }
    }

    fn spent(&self) -> bool {
        self.judged.get() >= MAX_JUDGED || self.began.get().elapsed() >= self.limit
    }
}

/// One request of the move.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) enum Step {
    /// Commits oldest first, with those a merge brings in before it, and the folders the server lacks.
    Push {
        branch: String,
        commits: Vec<usize>,
        trees: Vec<ObjectId>,
        /// The whole default branch as the first push, which the server takes as an import.
        whole: bool,
    },
    Create {
        branch: String,
        at: usize,
    },
    /// Removes a branch made only to carry merged-in commits.
    Drop {
        branch: String,
    },
}

/// One way to cut the history.
#[derive(Debug, Clone)]
struct Cut {
    limits: Limits,
    /// Merged-in commits go along with the merge, where it has room for them.
    inline: bool,
    /// Commits that do not hold the default branch's first policy file go before it.
    unfiled_first: bool,
    /// The commit whose first-parent line goes first.
    first: Option<usize>,
    /// Commits that begin a push.
    breaks: BTreeSet<usize>,
    /// The default branch goes whole, first.
    whole: bool,
}

struct Planner<'a> {
    history: &'a History,
    branches: &'a [(String, usize)],
    /// The commits on the default branch's first-parent line that change the policy file.
    policy: &'a HashSet<usize>,
    /// The commits off that line that change it.
    beside_policy: &'a HashSet<usize>,
    cut: &'a Cut,
    sent: HashSet<usize>,
    sent_trees: HashSet<ObjectId>,
    default_at: Option<usize>,
    done: HashSet<&'a str>,
    temps: Vec<String>,
    /// The last number given to a temporary branch.
    number: usize,
    steps: Vec<Step>,
}

#[derive(Default)]
struct Open {
    commits: Vec<usize>,
    trees: Vec<ObjectId>,
    merges: usize,
    changes: usize,
    bytes: usize,
}

impl<'a> Planner<'a> {
    fn default(&self) -> &'a str {
        self.branches.first().map_or("", |(name, _)| name)
    }

    /// A branch of the repository that ends at `tip` and is not sent yet, or a temporary one.
    fn name_for(&mut self, tip: usize) -> String {
        let own = self.branches.iter().skip(1);
        let mut own = own.filter(|(name, at)| *at == tip && !self.done.contains(name.as_str()));
        if let Some((name, _)) = own.next() {
            self.done.insert(name);
            return name.clone();
        }
        let taken = |name: &str| {
            let inside = |a: &str, b: &str| a.strip_prefix(b).is_some_and(|r| r.starts_with('/'));
            let clashes = |(b, _): &(String, usize)| b == name || inside(b, name);
            self.branches.iter().any(clashes)
        };
        let name = loop {
            self.number += 1;
            let name = format!("pyn-convert-{}", self.number);
            if !taken(&name) {
                break name;
            }
        };
        self.temps.push(name.clone());
        name
    }

    /// The commits `branch` lacks on the first-parent line of `tip`, oldest first.
    fn chain(&self, on_default: bool, tip: usize) -> Vec<usize> {
        let held = |c: &usize| match on_default {
            true => self.default_at.is_some_and(|d| self.history.on_line(*c, d)),
            false => self.sent.contains(c),
        };
        let mut chain: Vec<usize> = self.history.line(tip).take_while(|c| !held(c)).collect();
        chain.reverse();
        chain
    }

    /// The commits `second` brings that are neither sent nor in `have`, parents first.
    fn side(&self, second: usize, have: &HashSet<usize>) -> Vec<usize> {
        let (mut seen, mut stack) = (BTreeSet::new(), vec![second]);
        while let Some(c) = stack.pop() {
            if !self.sent.contains(&c) && !have.contains(&c) && seen.insert(c) {
                stack.extend(self.history.parents(c));
            }
        }
        seen.into_iter().collect()
    }

    fn weigh(&self, commits: &[usize], known_trees: &HashSet<ObjectId>) -> Open {
        let mut out = Open::default();
        let mut seen = HashSet::new();
        for node in commits.iter().filter_map(|c| self.history.node(*c)) {
            out.merges += usize::from(node.parents.len() > 1);
            out.changes += node.changes.len();
            out.bytes += node.bytes;
            for tree in &node.trees {
                if !self.sent_trees.contains(tree)
                    && !known_trees.contains(tree)
                    && seen.insert(*tree)
                {
                    out.bytes += self.history.tree_bytes(tree);
                    out.trees.push(*tree);
                }
            }
        }
        out.commits = commits.to_vec();
        out
    }

    fn fits(&self, open: &Open, more: &Open) -> bool {
        let limits = self.cut.limits;
        open.commits.len() + more.commits.len() <= limits.commits
            && open.merges + more.merges <= limits.merges
            && open.changes + more.changes <= limits.changes
            && open.bytes + more.bytes <= limits.bytes
    }

    /// Sends what `branch` needs to end at `tip`, after whatever has to be there before.
    fn push(&mut self, branch: &str, tip: usize) {
        let h = self.history;
        let on_default = branch == self.default();
        let groups = loop {
            let chain = self.chain(on_default, tip);
            let mut have: HashSet<usize> = HashSet::new();
            let mut groups: Vec<Vec<usize>> = Vec::new();
            let mut sent_first = false;
            for &c in &chain {
                let mut before = None;
                // the server takes a policy change only in the default branch's own push of a commit it does not hold
                if !on_default && self.policy.contains(&c) && !self.sent.contains(&c) {
                    before = Some((true, c));
                }
                let second = h.second(c).filter(|_| !self.sent.contains(&c));
                let mut group = second.map_or_else(Vec::new, |s| self.side(s, &have));
                if let Some(at) = group.iter().rev().find(|c| self.policy.contains(c)) {
                    before = Some((true, *at));
                } else if let Some(second) = second.filter(|_| !group.is_empty()) {
                    let alone = self.weigh(&group, &HashSet::new());
                    let room = self.weigh(&[c], &HashSet::new());
                    if !self.cut.inline
                        || !self.fits(&alone, &room)
                        || group.iter().any(|c| self.beside_policy.contains(c))
                    {
                        before = Some((false, second));
                    }
                }
                match before {
                    Some((true, at)) => self.push(self.default(), at),
                    Some((false, second)) => {
                        let name = self.name_for(second);
                        self.push(&name, second);
                    }
                    None => {}
                }
                sent_first |= before.is_some();
                group.push(c);
                have.extend(group.iter().copied());
                groups.push(group);
            }
            // what went before may hold part of the line
            if !sent_first {
                break groups;
            }
        };
        if groups.is_empty() {
            if !on_default {
                self.steps.push(Step::Create {
                    branch: branch.to_string(),
                    at: tip,
                });
            }
            return;
        }
        let mut open = Open::default();
        let mut open_trees = HashSet::new();
        for group in groups {
            let Some(&own) = group.last() else { continue };
            let mut more = self.weigh(&group, &open_trees);
            let rooted = open.commits.first().is_some_and(|c| h.first(*c).is_none());
            let inside = h.second(own).is_some_and(|s| open.commits.contains(&s));
            // the server accounts a merge against the commit before the push, so a push holding the root has none
            let alone =
                rooted && h.second(own).is_some() || inside || self.cut.breaks.contains(&own);
            if !open.commits.is_empty() && (alone || !self.fits(&open, &more)) {
                self.close(branch, &mut open);
                open_trees.clear();
                more = self.weigh(&group, &open_trees);
            }
            open.commits.extend(more.commits);
            open_trees.extend(more.trees.iter().copied());
            open.trees.extend(more.trees);
            open.merges += more.merges;
            open.changes += more.changes;
            open.bytes += more.bytes;
        }
        self.close(branch, &mut open);
        if on_default {
            self.default_at = Some(tip);
        }
    }

    fn close(&mut self, branch: &str, open: &mut Open) {
        let Open { commits, trees, .. } = std::mem::take(open);
        if commits.is_empty() {
            return;
        }
        self.sent.extend(commits.iter().copied());
        self.sent_trees.extend(trees.iter().copied());
        self.steps.push(Step::Push {
            branch: branch.to_string(),
            commits,
            trees,
            whole: false,
        });
    }

    /// Sends everything the default branch holds as one push.
    fn push_whole(&mut self) {
        let Some((name, tip)) = self.branches.first() else {
            return;
        };
        let mut commits: Vec<usize> = self.history.ancestors(*tip).into_iter().collect();
        commits.sort_unstable();
        let trees = self.weigh(&commits, &HashSet::new()).trees;
        self.sent.extend(commits.iter().copied());
        self.sent_trees.extend(trees.iter().copied());
        self.default_at = Some(*tip);
        self.done.insert(name);
        self.steps.push(Step::Push {
            branch: name.clone(),
            commits,
            trees,
            whole: true,
        });
    }

    /// Sends the commits that do not hold the commit adding the policy file, under what applies before it.
    fn push_unfiled(&mut self) {
        let h = self.history;
        let Some((_, tip)) = self.branches.first() else {
            return;
        };
        let Some(added) = h.line(*tip).filter(|c| self.policy.contains(c)).min() else {
            return;
        };
        let mut holding = HashSet::from([added]);
        for c in added..h.len() {
            if h.parents(c).iter().any(|p| holding.contains(p)) {
                holding.insert(c);
            }
        }
        let before = h.first(added);
        let held = before.map_or_else(HashSet::new, |c| h.ancestors(c));
        let (mut early, mut seen) = (Vec::new(), HashSet::new());
        let mut stack: Vec<usize> = self.branches.iter().rev().map(|(_, tip)| *tip).collect();
        while let Some(c) = stack.pop() {
            if !seen.insert(c) {
                continue;
            }
            if holding.contains(&c) {
                stack.extend(h.parents(c).iter().rev());
            } else if !held.contains(&c) {
                early.push(c);
            }
        }
        if early.is_empty() {
            return;
        }
        if let Some(before) = before {
            self.push(self.default(), before);
        }
        for tip in early {
            if !self.sent.contains(&tip) {
                let name = self.name_for(tip);
                self.push(&name, tip);
            }
        }
    }

    fn run(mut self) -> Vec<Step> {
        if self.cut.whole {
            self.push_whole();
        }
        if let Some(first) = self.cut.first {
            let on_default = self
                .branches
                .first()
                .is_some_and(|(_, tip)| self.history.on_line(first, *tip));
            let name = match on_default {
                true => self.default().to_string(),
                false => self.name_for(first),
            };
            self.push(&name, first);
        }
        if self.cut.unfiled_first {
            self.push_unfiled();
        }
        for (name, tip) in self.branches {
            if !self.done.contains(name.as_str()) {
                self.push(name, *tip);
            }
        }
        let temps = std::mem::take(&mut self.temps);
        let drops = temps.into_iter().map(|branch| Step::Drop { branch });
        self.steps.extend(drops);
        self.steps
    }
}

/// What the move is planned from: `branches` (name on the server and tip, the default first) go to an empty repository.
pub(super) struct Job<'a> {
    pub history: &'a History,
    pub branches: &'a [(String, usize)],
    /// The policy of the repository when it exists; a new one takes everything as shared until the history has a policy.
    pub target: Option<Rc<Ruled>>,
    pub read_policy: ReadPolicy<'a>,
    pub limits: Limits,
    /// How many locks the pusher may hold at once.
    pub lock_limit: usize,
    pub search: &'a Search,
}

/// A plan and what the server would refuse of it, by the step that is refused.
pub(super) struct Judged {
    pub steps: Vec<Step>,
    pub refused: BTreeMap<usize, Vec<Refusal>>,
    /// The files to lock before a step, which adds them back after a deletion.
    pub locks: BTreeMap<usize, Vec<usize>>,
    /// Whether the server puts a commit of its own on the default branch.
    pub converts: bool,
    /// Whether the server's initial policy, which it does not tell, plays a part, so that it may refuse an earlier step.
    pub unsure: bool,
    /// Whether another initial policy might have let through all that is refused.
    guessed: bool,
    /// Whether ways to cut the history were left when the search ended.
    given_up: bool,
}

impl Judged {
    /// The lower, the better to report: what is certain, then what is wrong in itself and not in the order, then the
    /// fewest refusals.
    fn rank(&self) -> (bool, bool, usize) {
        let all = self.refusals();
        let order = |r: &&Refusal| {
            matches!(
                r.reason,
                Reason::Converted { .. }
                    | Reason::LatePolicy
                    | Reason::Misplaced
                    | Reason::SharedPolicy(_)
            )
        };
        (self.guessed, all.iter().any(order), all.len())
    }

    fn refusals(&self) -> BTreeSet<&Refusal> {
        self.refused.values().flatten().collect()
    }
}

impl Job<'_> {
    fn default(&self) -> &str {
        self.branches.first().map_or("", |(name, _)| name)
    }

    /// Judges a plan. The server's initial policy follows once the default branch has a policy file, and where it is not
    /// known the plan has to be good whether that makes everything exclusive or shared.
    fn judge(&self, steps: Vec<Step>) -> Judged {
        let shared = || Ruled::new(Policy::shared());
        let (before, known) = match &self.target {
            // a policy that locks nothing may be an import policy, which hides the initial one
            Some(target) => (
                Rc::clone(target),
                target.locks_something().then(|| Rc::clone(target)),
            ),
            None => (shared(), None),
        };
        let after = known.clone().unwrap_or_else(|| Ruled::new(Policy::none()));
        let (mut found, asked) = self.judge_under(steps, (Rc::clone(&before), after));
        if !asked || known.is_some() {
            return found;
        }
        let steps = std::mem::take(&mut found.steps);
        let (mut other, _) = self.judge_under(steps, (before, shared()));
        other.unsure = true;
        // what is refused either way is certain
        let either: BTreeSet<Refusal> = found.refusals().into_iter().cloned().collect();
        let mut certain = other.refused.clone();
        certain.retain(|_, all| {
            all.retain(|r| either.contains(r));
            !all.is_empty()
        });
        other.guessed = certain.is_empty() && !(either.is_empty() && other.refused.is_empty());
        if !certain.is_empty() {
            other.refused = certain;
        } else if !found.refused.is_empty() {
            other.refused = found.refused;
        }
        other.converts |= found.converts;
        other
    }

    fn judge_under(&self, steps: Vec<Step>, policies: (Rc<Ruled>, Rc<Ruled>)) -> (Judged, bool) {
        let mut server = Server::new(self.history, self.read_policy, self.default(), policies);
        let mut refused = BTreeMap::new();
        let mut locks = BTreeMap::new();
        for (at, step) in steps.iter().enumerate() {
            let found = match step {
                Step::Push {
                    branch,
                    commits,
                    whole,
                    ..
                } => {
                    let first = server.empty() && branch == self.default();
                    let applied = server.applied();
                    let mut found = match whole {
                        true => server.import(branch, commits),
                        false => server.push(branch, commits),
                    };
                    found.extend(self.oversized(step));
                    // the first push takes no lock; a later one may lock what it adds back
                    let readded: BTreeSet<usize> = found
                        .iter()
                        .filter_map(|r| match r.reason {
                            Reason::Readded { path, .. } => {
                                self.history.same_file(path).first().copied()
                            }
                            _ => None,
                        })
                        .collect();
                    let lockable = readded.len() <= self.lock_limit
                        && readded
                            .iter()
                            .all(|p| applied.mode(self.history, *p) == Mode::Exclusive);
                    if first || lockable {
                        found.retain(|r| !matches!(r.reason, Reason::Readded { .. }));
                        if !first && !readded.is_empty() {
                            locks.insert(at, readded.into_iter().collect());
                        }
                    }
                    found
                }
                Step::Create { branch, at } => server.create_branch(branch, *at),
                Step::Drop { .. } => Vec::new(),
            };
            if !found.is_empty() {
                refused.insert(at, found);
            }
        }
        let judged = Judged {
            steps,
            refused,
            locks,
            converts: server.converted(),
            unsure: false,
            guessed: false,
            given_up: false,
        };
        (judged, server.asked_after())
    }

    fn oversized(&self, step: &Step) -> Option<Refusal> {
        let Step::Push { commits, trees, .. } = step else {
            return None;
        };
        let nodes = commits.iter().filter_map(|c| self.history.node(*c));
        let bytes = nodes.map(|n| n.bytes).sum::<usize>()
            + trees
                .iter()
                .map(|t| self.history.tree_bytes(t))
                .sum::<usize>();
        (bytes > Limits::MOST.bytes).then_some(Refusal {
            commit: *commits.last()?,
            reason: Reason::TooLarge,
        })
    }

    /// The first plan found that the server takes whole, else the one it refuses the fewest commits of.
    pub fn choose(&self) -> Judged {
        let h = self.history;
        let policy_path = h.find(POLICY_PATH);
        let (mut policy, mut beside_policy) = (HashSet::new(), HashSet::new());
        for c in 0..h.len() {
            if h.changes(c).iter().any(|c| Some(c.path) == policy_path) {
                let on_default = self
                    .branches
                    .first()
                    .is_some_and(|(_, tip)| h.on_line(c, *tip));
                if on_default {
                    policy.insert(c);
                } else {
                    beside_policy.insert(c);
                }
            }
        }
        let mut seen = HashSet::new();
        let mut plan = |cut: &Cut| {
            let planner = Planner {
                history: h,
                branches: self.branches,
                policy: &policy,
                beside_policy: &beside_policy,
                cut,
                sent: HashSet::new(),
                sent_trees: HashSet::new(),
                default_at: None,
                done: HashSet::new(),
                temps: Vec::new(),
                number: 0,
                steps: Vec::new(),
            };
            let steps = planner.run();
            let mut hash = std::hash::DefaultHasher::new();
            steps.hash(&mut hash);
            seen.insert(hash.finish()).then(|| self.judge(steps))
        };
        let mut cuts = std::collections::VecDeque::new();
        let mut wide = vec![self.limits];
        if self.limits.commits == Limits::USUAL.commits {
            wide.push(Limits::MOST);
        }
        let ways = |first: Option<usize>, limits: Limits| {
            [true, false].into_iter().flat_map(move |inline| {
                [true, false].map(|unfiled_first| Cut {
                    limits,
                    inline,
                    unfiled_first,
                    first,
                    breaks: BTreeSet::new(),
                    whole: false,
                })
            })
        };
        for limits in &wide {
            cuts.extend(ways(None, *limits));
        }
        let mut best: Option<Judged> = None;
        let mut firsts = HashSet::new();
        let mut plans = 0;
        while let Some(mut cut) = cuts.pop_front() {
            for _ in 0..MAX_REPAIRS {
                // ways that differ by name only were judged already
                let Some(found) = plan(&cut) else { break };
                plans += 1;
                self.search.count(h.len());
                if found.refused.is_empty() {
                    return found;
                }
                let before = cut.breaks.clone();
                for refusal in found.refusals() {
                    if firsts.insert(refusal.commit) {
                        cuts.extend(ways(Some(refusal.commit), self.limits));
                    }
                    match refusal.reason {
                        Reason::Locked { path, .. } | Reason::Readded { path, .. } => {
                            if let Some(added) = self.added(refusal.commit, path) {
                                // both commits go in one push, so nothing between them begins another
                                let between = |b: &usize| {
                                    h.on_line(added, *b) && h.on_line(*b, refusal.commit)
                                };
                                cut.breaks.retain(|b| !between(b));
                                cut.breaks.insert(added);
                            }
                        }
                        Reason::Converted { by, path } => {
                            cut.breaks.insert(by);
                            // a file that only comes after the policy is exclusive from its start when that goes alone
                            let next = h.line(refusal.commit).find(|c| h.first(*c) == Some(by));
                            if let Some(next) = next.filter(|_| !self.holds(by, path)) {
                                let mut alone = cut.clone();
                                alone.breaks.insert(next);
                                cuts.push_back(alone);
                            }
                        }
                        // the version it restores has to be there before the push
                        // a push that begins there may reach the commit that unshares the policy
                        Reason::Restore { .. } | Reason::SharedPolicy(_) => {
                            cut.breaks.insert(refusal.commit);
                        }
                        _ => {}
                    }
                }
                // a merge that begins a push is accounted against its first parent alone
                let merges = found.refusals().into_iter().map(|r| r.commit);
                let merges: Vec<usize> = merges.filter(|c| h.second(*c).is_some()).collect();
                if merges.iter().any(|c| !cut.breaks.contains(c)) {
                    let mut apart = cut.clone();
                    apart.breaks.extend(merges);
                    cuts.push_back(apart);
                }
                let heavy = |r: &&Refusal| r.reason == Reason::TooLarge;
                if found.refusals().iter().any(heavy) && cut.limits.changes > 1_000 {
                    let mut smaller = cut.clone();
                    smaller.limits.changes /= 4;
                    smaller.limits.bytes /= 4;
                    cuts.push_front(smaller);
                }
                if best.as_ref().is_none_or(|b| found.rank() < b.rank()) {
                    best = Some(found);
                }
                if cut.breaks == before || plans >= MAX_PLANS || self.search.spent() {
                    break;
                }
            }
            if plans >= MAX_PLANS || self.search.spent() {
                if let Some(best) = best.as_mut().filter(|_| !cuts.is_empty()) {
                    best.given_up = true;
                }
                break;
            }
        }
        // a new repository takes the default branch as its first push, which adds files back without a lock and is
        // judged by the policy at its end
        let whole_may_do = best.as_ref().is_none_or(|b| {
            let mut all = b.refused.values().flatten();
            all.all(|r| matches!(r.reason, Reason::Readded { .. } | Reason::SharedPolicy(_)))
        });
        if self.target.is_none() && whole_may_do {
            let found = plan(&Cut {
                limits: Limits::MOST,
                inline: true,
                unfiled_first: false,
                first: None,
                breaks: BTreeSet::new(),
                whole: true,
            });
            if let Some(found) = found.filter(|f| f.refused.is_empty()) {
                return found;
            }
        }
        best.unwrap_or_else(|| self.judge(Vec::new()))
    }

    /// Whether `commit` has a file at `path`.
    fn holds(&self, commit: usize, path: usize) -> bool {
        let h = self.history;
        let set = |c| h.changes(c).iter().find(|c| c.path == path);
        let last = h.line(commit).find_map(set);
        last.is_some_and(|c| c.new.is_some())
    }

    /// The commit on the line before `commit` that added the file it changes: in one push, the file is new in both.
    fn added(&self, commit: usize, path: usize) -> Option<usize> {
        let h = self.history;
        // a new spelling of a file that was there adds none
        let adds = |c: usize| {
            let changes = h.changes(c).iter();
            let mut own = changes.filter(|c| h.same_file(path).contains(&c.path));
            own.clone().next().is_some() && own.all(|c| c.old.is_none())
        };
        h.line(commit).skip(1).find(|c| adds(*c))
    }
}

/// What stands in the way of a move: the default branch's own refusal, or the branches to leave out with theirs.
pub(super) enum Blocked {
    Default(Judged),
    /// A branch the search had no time left for has no plan.
    Branches(Vec<(String, Option<Judged>)>),
}

impl Job<'_> {
    /// Why no plan was found: without the branches this names, the rest of the history moves.
    pub fn blocked(&self) -> Blocked {
        let (default, others) = self.branches.split_at(1.min(self.branches.len()));
        let mut kept = default.to_vec();
        let attempt = |branches: &[(String, usize)]| {
            Job {
                history: self.history,
                branches,
                target: self.target.clone(),
                read_policy: self.read_policy,
                limits: self.limits,
                lock_limit: self.lock_limit,
                search: self.search,
            }
            .choose()
        };
        let alone = attempt(&kept);
        if !alone.refused.is_empty() {
            return Blocked::Default(alone);
        }
        let mut out = Vec::new();
        for branch in others {
            if self.search.spent() {
                out.push((branch.0.clone(), None));
                continue;
            }
            kept.push(branch.clone());
            let found = attempt(&kept);
            if !found.refused.is_empty() {
                kept.pop();
                out.push((branch.0.clone(), Some(found)));
            }
        }
        Blocked::Branches(out)
    }
}

/// The first `most` lines and how many there are after them.
fn capped(mut lines: Vec<String>, most: usize) -> Vec<String> {
    let more = lines.len().saturating_sub(most);
    lines.truncate(most);
    if more > 0 {
        lines.push(format!("{more} more commits"));
    }
    lines
}

/// How a refusal is told to the person, whose branch names these are.
pub(super) struct Report<'a> {
    pub history: &'a History,
    /// Whether the history goes to a repository that exists, whose policy judges it too.
    pub existing: bool,
    pub target: Target,
}

/// Where the move can go instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Target {
    /// Nowhere better: the history itself is in the way.
    Same,
    /// A repository that does not exist yet takes the whole history.
    New,
    /// A repository that does not exist yet takes what is left once the listed is dealt with.
    NewWithout,
}

impl Report<'_> {
    fn short(&self, commit: usize) -> String {
        let hex = self
            .history
            .node(commit)
            .map_or_else(String::new, |n| n.id.to_hex());
        hex.get(..12).unwrap_or(&hex).to_string()
    }

    /// What is wrong with each refused commit, one entry per commit and kind.
    fn lines(&self, found: &Judged) -> Vec<String> {
        let h = self.history;
        let mut files: BTreeMap<(usize, &str), Vec<&str>> = BTreeMap::new();
        let mut out = Vec::new();
        for Refusal { commit, reason } in found.refusals() {
            let said = match reason {
                Reason::Locked { path, .. }
                | Reason::Readded { path, .. }
                | Reason::Unsettled { path } => {
                    let mut own = h.changes(*commit).iter().filter(|c| c.path == *path);
                    let removes = own.next().is_some_and(|c| c.new.is_none());
                    let verb = match reason {
                        Reason::Locked { merge: false, .. } if removes => "deletes",
                        Reason::Locked { merge: false, .. } => "changes",
                        Reason::Readded { .. } => "adds back",
                        _ => "merges a change to",
                    };
                    files
                        .entry((*commit, verb))
                        .or_default()
                        .push(h.text(*path));
                    continue;
                }
                Reason::RemovesPolicy => format!("deletes {POLICY_PATH}"),
                Reason::SharedPolicy(why) => {
                    format!("would end a push with a policy the server does not take: {why}")
                }
                Reason::BadPolicy(why) => format!(
                    "has a {POLICY_PATH} the server does not take: {}",
                    why.lines().next().unwrap_or_default()
                ),
                Reason::Converted { by, path } => format!(
                    "comes in a later push than commit {}, which makes {} exclusive, and the server adds a commit of its \
                     own there",
                    self.short(*by),
                    h.text(*path)
                ),
                Reason::Spelling { path, existing } => format!(
                    "adds {} where {} is, or was with other content",
                    h.text(*path),
                    h.text(*existing)
                ),
                Reason::Restore { path } => format!(
                    "says it restores an older {}, which the server will not have by that number",
                    h.text(*path)
                ),
                Reason::TooLarge => "is too large for one push".to_string(),
                Reason::LatePolicy | Reason::Misplaced => {
                    format!("cannot be sent in an order the server takes, with its {POLICY_PATH}")
                }
            };
            out.push((*commit, said));
        }
        for ((commit, verb), mut paths) in files {
            paths.sort_unstable();
            paths.dedup();
            let more = match paths.len() {
                0 | 1 => String::new(),
                n => format!(" and {} more", n - 1),
            };
            let first = paths.first().copied().unwrap_or_default();
            out.push((commit, format!("{verb} {first}{more}")));
        }
        out.sort();
        out.into_iter()
            .map(|(commit, what)| format!("commit {} {what}", self.short(commit)))
            .collect()
    }

    /// The refusal: each commit with its branch, then what can be done. `default` is the default branch's name.
    pub fn refusal(&self, blocked: &Blocked, default: &str) -> String {
        let (found, listed): (Vec<&Judged>, Vec<String>) = match blocked {
            Blocked::Default(found) => {
                let lines = capped(self.lines(found), MAX_REPORTED).into_iter();
                let named = lines.map(|l| format!("default branch '{default}': {l}"));
                (vec![found], named.collect())
            }
            Blocked::Branches(all) => {
                let mut listed = Vec::new();
                for (name, found) in all.iter().take(MAX_REPORTED_BRANCHES) {
                    let untried = || vec!["not tried".to_string()];
                    let lines = found.as_ref().map(|f| self.lines(f));
                    let lines = capped(lines.unwrap_or_else(untried), MAX_REPORTED_OF_BRANCH);
                    listed.extend(lines.iter().map(|l| format!("branch '{name}': {l}")));
                }
                if all.len() > MAX_REPORTED_BRANCHES {
                    let more = all.len() - MAX_REPORTED_BRANCHES;
                    listed.push(format!("and {more} more branches"));
                }
                (all.iter().filter_map(|(_, f)| f.as_ref()).collect(), listed)
            }
        };
        let given_up = match blocked {
            Blocked::Default(found) => found.given_up,
            Blocked::Branches(all) => all
                .iter()
                .any(|(_, f)| f.as_ref().is_none_or(|f| f.given_up)),
        };
        let any = |test: fn(&Reason) -> bool| {
            let mut all = found.iter().flat_map(|f| f.refusals());
            all.any(|r| test(&r.reason))
        };
        let mut text = match given_up {
            true => "the search for an order of pushes the server takes was given up, so there may be one; it would refuse \
                     part of this history in the best one found",
            false => "the server would refuse part of this history",
        }
        .to_string();
        let locked = |r: &Reason| {
            matches!(
                r,
                Reason::Locked { .. } | Reason::Readded { .. } | Reason::Unsettled { .. }
            )
        };
        if any(locked) {
            let own = self.history.find(POLICY_PATH).is_some();
            let policy = match (self.existing, own) {
                (true, true) => format!("the repository's policy or the {POLICY_PATH} in it"),
                (true, false) => "the repository's policy".to_string(),
                _ => format!("the {POLICY_PATH} in it"),
            };
            text.push_str(&format!(
                ": {policy} makes files exclusive, a change to one needs a lock unless the same push adds the file, and a \
                 history move takes no locks"
            ));
        }
        for l in &listed {
            text.push_str(&format!("\n  {l}"));
        }
        if any(|r| matches!(r, Reason::Spelling { .. })) {
            text.push_str(
                "\nOn the server a path has one spelling, and a commit may change it only where the content stays the same.",
            );
        }
        let new = "\nConvert into a repository that does not exist yet";
        match self.target {
            Target::Same => {}
            Target::New => return format!("{text}{new}, which takes the whole history."),
            Target::NewWithout => text.push_str(&format!("{new}, after this:")),
        }
        match blocked {
            Blocked::Branches(_) => text.push_str(
                "\nLeave each listed branch out of the move: keep its commits under a tag (`pyn tag --no-sign \
                 keep/<branch> <branch>`; a tag on commits that do not move stays in .git), switch off it, delete it (`pyn branch -D <branch>`), and \
                 make its changes on the server afterwards.",
            ),
            Blocked::Default(_) => {
                let by_file = |r: &Reason| {
                    matches!(
                        r,
                        Reason::Spelling { .. } | Reason::Restore { .. } | Reason::TooLarge
                    )
                };
                text.push_str(
                    "\nLeaving a branch out does not help with the default branch's history: rewrite it ",
                );
                text.push_str(&if any(by_file) {
                    "so that no commit does what is listed.".to_string()
                } else {
                    format!(
                        "so that no commit touches {POLICY_PATH}, and keep the file in the folder untracked; it is sent \
                         after the history."
                    )
                });
            }
        }
        text
    }
}
