//! The order `git log` lists commits in, shared by every store so a listing never depends on arrival order.
//! Server listings time a commit as git's corrected commit time does, so a paged walk never repeats one.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

use pyn_object::ObjectId;

use crate::{PynError, Result};

/// The longest cursor issued or read: it goes in a request line, which proxies cap at 8 KB.
const CURSOR_MAX_BYTES: usize = 4096;

/// One commit as the walk sees it: its id, committer time in seconds and parents.
pub type LogNode = (ObjectId, i64, Vec<ObjectId>);

/// Commits waiting to be listed: newest time first, ties in the order they were queued.
#[derive(Debug, Clone, Default)]
pub struct LogQueue {
    heap: BinaryHeap<(i64, Reverse<usize>)>,
    queued: Vec<(ObjectId, u64)>,
    seen: HashSet<ObjectId>,
}

impl LogQueue {
    /// Queues a commit once; `number` is what `waiting` names it by.
    pub fn push(&mut self, id: ObjectId, number: u64, time: i64) {
        if self.seen.insert(id) {
            self.heap.push((time, Reverse(self.queued.len())));
            self.queued.push((id, number));
        }
    }

    /// The commit listed next.
    #[must_use]
    pub fn peek(&self) -> Option<ObjectId> {
        let (_, Reverse(i)) = self.heap.peek()?;
        self.queued.get(*i).map(|q| q.0)
    }

    pub fn pop(&mut self) -> Option<ObjectId> {
        let (_, Reverse(i)) = self.heap.pop()?;
        self.queued.get(i).map(|q| q.0)
    }

    /// Takes the next commit and queues those of its parents that `nodes` holds.
    pub fn advance(&mut self, nodes: &HashMap<ObjectId, Queued>) -> Option<ObjectId> {
        let id = self.pop()?;
        for parent in nodes.get(&id).map_or(&[][..], |n| n.parents.as_slice()) {
            if let Some(p) = nodes.get(parent) {
                self.push(*parent, p.number, p.time);
            }
        }
        Some(id)
    }

    /// The numbers of the waiting commits, in the order they would be listed.
    #[must_use]
    pub fn waiting(&self) -> Vec<u64> {
        let mut heap = self.heap.clone();
        std::iter::from_fn(|| heap.pop())
            .filter_map(|(_, Reverse(i))| self.queued.get(i).map(|q| q.1))
            .collect()
    }
}

/// One commit as a `LogQueue` walk needs it.
#[derive(Debug, Clone)]
pub struct Queued {
    pub number: u64,
    /// The corrected commit time.
    pub time: i64,
    pub parents: Vec<ObjectId>,
}

/// Where a commit listing goes on. The string form is opaque to clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitCursor {
    /// After this commit in the listing.
    After(ObjectId),
    /// The commits still to walk, by number, in the order they would be listed.
    Waiting(Vec<u64>),
}

impl CommitCursor {
    /// Where to go on after `last` with `waiting` left to walk; names `last` alone when `waiting` is too long.
    #[must_use]
    pub fn resume(waiting: Vec<u64>, last: Option<ObjectId>) -> Self {
        let cursor = Self::Waiting(waiting);
        match last {
            Some(last) if cursor.encode().len() > CURSOR_MAX_BYTES => Self::After(last),
            _ => cursor,
        }
    }

    #[must_use]
    pub fn encode(&self) -> String {
        match self {
            Self::After(id) => id.to_hex(),
            // Each number as its difference from the one before, which is short for neighbours.
            Self::Waiting(numbers) => {
                let mut last = 0;
                let steps: Vec<String> = numbers
                    .iter()
                    .map(|n| {
                        let step = i128::from(*n) - i128::from(last);
                        last = *n;
                        step.to_string()
                    })
                    .collect();
                format!("w{}", steps.join("."))
            }
        }
    }

    /// The `Waiting` cursor `s` spells; `None` when it is something else, such as a commit id.
    pub fn decode_waiting(s: &str) -> Option<Result<Self>> {
        let rest = s.strip_prefix('w')?;
        let mut last = 0u64;
        let numbers: Option<Vec<u64>> = (s.len() <= CURSOR_MAX_BYTES)
            .then(|| {
                rest.split('.')
                    .map(|step| {
                        last = last.checked_add_signed(step.parse().ok()?)?;
                        Some(last)
                    })
                    .collect()
            })
            .flatten();
        Some(
            numbers
                .map(Self::Waiting)
                .ok_or_else(|| PynError::InvalidRequest(format!("invalid commit cursor {s:?}"))),
        )
    }
}

/// git's corrected commit time of each node: its committer time, raised to one above each parent's.
#[must_use]
pub fn corrected_times(nodes: &[LogNode]) -> HashMap<ObjectId, i64> {
    let by_id: HashMap<&ObjectId, (i64, &[ObjectId])> = nodes
        .iter()
        .map(|(id, t, parents)| (id, (*t, parents.as_slice())))
        .collect();
    let mut out: HashMap<ObjectId, i64> = HashMap::with_capacity(nodes.len());
    for (start, ..) in nodes {
        let mut stack = vec![*start];
        while let Some(&id) = stack.last() {
            let Some(&(time, parents)) = by_id.get(&id).filter(|_| !out.contains_key(&id)) else {
                stack.pop();
                continue;
            };
            let below = parents
                .iter()
                .find(|p| by_id.contains_key(p) && !out.contains_key(p));
            if let Some(parent) = below {
                stack.push(*parent);
                continue;
            }
            let above = parents.iter().filter_map(|p| out.get(p));
            let time = above.fold(time, |t, p| t.max(p.saturating_add(1)));
            out.insert(id, time);
            stack.pop();
        }
    }
    out
}

/// Commits newest time first, ties in the order they were queued, a parent only after a child that reached it.
/// With `tip` the walk starts there; without, it starts at every commit that has no child, in the order given.
/// Parents missing from `nodes` are skipped.
#[must_use]
pub fn log_order(nodes: &[LogNode], tip: Option<&ObjectId>) -> Vec<ObjectId> {
    let by_id: HashMap<&ObjectId, (i64, &[ObjectId])> = nodes
        .iter()
        .map(|(id, t, parents)| (id, (*t, parents.as_slice())))
        .collect();
    let seeds: Vec<ObjectId> = match tip {
        Some(t) => vec![*t],
        None => {
            let children: HashSet<&ObjectId> = nodes.iter().flat_map(|n| &n.2).collect();
            nodes
                .iter()
                .map(|n| n.0)
                .filter(|id| !children.contains(id))
                .collect()
        }
    };
    let mut queue = LogQueue::default();
    let push = |queue: &mut LogQueue, id: &ObjectId| {
        if let Some((time, _)) = by_id.get(id) {
            queue.push(*id, 0, *time);
        }
    };
    for id in &seeds {
        push(&mut queue, id);
    }
    let mut out = Vec::new();
    while let Some(id) = queue.pop() {
        out.push(id);
        if let Some((_, parents)) = by_id.get(&id) {
            for parent in *parents {
                push(&mut queue, parent);
            }
        }
    }
    out
}

/// The ids after `before` in `order`; all of them when `before` is `None`, none when it is not listed.
#[must_use]
pub fn after_cursor<'a>(order: &'a [ObjectId], before: Option<&ObjectId>) -> &'a [ObjectId] {
    match before {
        None => order,
        Some(b) => order
            .iter()
            .position(|id| id == b)
            .and_then(|i| order.get(i + 1..))
            .unwrap_or_default(),
    }
}
