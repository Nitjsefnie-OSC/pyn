//! The commit walk of `git log to..from -- path`, step for step as git's `limit_list` runs it: commits leave a queue
//! newest committer time first, and what is uninteresting (`to` and its ancestors) is only known for the commits the
//! walk has marked by then, so the answer can depend on dates.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

/// Pops of uninteresting commits git keeps going for once only they are left, to catch clock skew.
const SLOP: u8 = 5;

/// Commits by index: committer time and parents.
pub struct RangeGraph {
    pub time: Vec<i64>,
    pub up: Vec<Vec<usize>>,
}

/// What a popped commit turned out to be and which parents the walk goes on with.
pub struct Verdict {
    pub shown: bool,
    pub follow: Vec<usize>,
    /// How many of its parents were compared; git reads no further than the first one the commit equals.
    pub compared: usize,
}

/// Judges a commit against its parents given as (parent, relevant, held).
#[must_use]
pub fn judge<H: PartialEq>(mine: &Option<H>, parents: &[(usize, bool, Option<H>)]) -> Verdict {
    let all = || parents.iter().map(|p| p.0).collect();
    if parents.is_empty() {
        return Verdict {
            shown: mine.is_some(),
            follow: Vec::new(),
            compared: 0,
        };
    }
    let same = parents
        .iter()
        .enumerate()
        .find(|(_, (_, rel, held))| *rel && held == mine);
    if let Some((at, (parent, ..))) = same {
        return Verdict {
            shown: false,
            follow: vec![*parent],
            compared: at + 1,
        };
    }
    let shown =
        parents.iter().any(|(_, rel, _)| *rel) || parents.iter().any(|(_, _, held)| held != mine);
    Verdict {
        shown,
        follow: all(),
        compared: parents.len(),
    }
}

/// The queue of one walk: `pop` yields a commit, the caller judges it and reports the parents through `follow`.
pub struct RangeWalk {
    graph: RangeGraph,
    bottom: Option<usize>,
    heap: BinaryHeap<(i64, Reverse<usize>)>,
    queued: Vec<usize>,
    out: HashSet<usize>,
    seen: HashSet<usize>,
    parsed: HashSet<usize>,
    cut: HashMap<usize, Vec<usize>>,
    date: i64,
    slop: u8,
}

impl RangeWalk {
    /// A walk from `from` that leaves `to` and its ancestors out; `to` stays a parent a commit can equal.
    #[must_use]
    pub fn new(graph: RangeGraph, to: Option<usize>, from: &[usize]) -> Self {
        let mut walk = Self {
            graph,
            bottom: to,
            heap: BinaryHeap::new(),
            queued: Vec::new(),
            out: HashSet::new(),
            seen: HashSet::new(),
            parsed: HashSet::new(),
            cut: HashMap::new(),
            date: i64::MAX,
            slop: SLOP,
        };
        if let Some(t) = to {
            walk.parsed.insert(t);
            walk.mark_parents(t);
            walk.out.insert(t);
        }
        for c in to.iter().chain(from) {
            walk.parsed.insert(*c);
            walk.enqueue(*c);
        }
        walk
    }

    fn enqueue(&mut self, c: usize) {
        if self.seen.insert(c) {
            let time = self.graph.time.get(c).copied().unwrap_or_default();
            self.heap.push((time, Reverse(self.queued.len())));
            self.queued.push(c);
        }
    }

    fn parents_of(&self, c: usize) -> &[usize] {
        if !self.parsed.contains(&c) {
            return &[];
        }
        self.cut
            .get(&c)
            .or_else(|| self.graph.up.get(c))
            .map_or(&[][..], Vec::as_slice)
    }

    fn mark_parents(&mut self, c: usize) {
        let mut stack: Vec<usize> = self.parents_of(c).to_vec();
        while let Some(p) = stack.pop() {
            if self.out.insert(p) {
                stack.extend_from_slice(self.parents_of(p));
            }
        }
    }

    /// The next commit that is still interesting, or `None` once git would stop.
    pub fn pop(&mut self) -> Option<usize> {
        loop {
            let (_, Reverse(i)) = self.heap.pop()?;
            let c = *self.queued.get(i)?;
            if !self.out.contains(&c) {
                return Some(c);
            }
            let parents = self.parents_of(c).to_vec();
            for p in parents {
                self.out.insert(p);
                self.parsed.insert(p);
                self.mark_parents(p);
                self.enqueue(p);
            }
            self.mark_parents(c);
            if !self.still_interesting() {
                self.heap.clear();
                return None;
            }
        }
    }

    fn still_interesting(&mut self) -> bool {
        let Some((newest, _)) = self.heap.peek() else {
            return false;
        };
        if self.date <= *newest || !self.heap.iter().all(|(_, Reverse(i))| self.is_out_at(*i)) {
            self.slop = SLOP;
        } else {
            self.slop -= 1;
        }
        self.slop > 0
    }

    fn is_out_at(&self, queued: usize) -> bool {
        self.queued
            .get(queued)
            .is_some_and(|c| self.out.contains(c))
    }

    /// Each parent of `c` with whether it is relevant now.
    #[must_use]
    pub fn parents(&self, c: usize) -> Vec<(usize, bool)> {
        self.graph
            .up
            .get(c)
            .into_iter()
            .flatten()
            .map(|p| (*p, !self.out.contains(p) || Some(*p) == self.bottom))
            .collect()
    }

    pub fn follow(&mut self, c: usize, v: &Verdict) {
        let all = self.graph.up.get(c).cloned().unwrap_or_default();
        self.parsed.extend(all.iter().take(v.compared));
        self.cut.insert(c, v.follow.clone());
        for p in &v.follow {
            self.parsed.insert(*p);
            self.enqueue(*p);
        }
        self.date = self.graph.time.get(c).copied().unwrap_or_default();
    }

    /// Whether `c` is uninteresting now; a commit judged earlier can still turn out to be.
    #[must_use]
    pub fn is_out(&self, c: usize) -> bool {
        self.out.contains(&c)
    }

    /// The commits waiting in the queue.
    pub fn waiting(&self) -> impl Iterator<Item = usize> + '_ {
        self.heap
            .iter()
            .filter_map(|(_, Reverse(i))| self.queued.get(*i).copied())
    }
}
