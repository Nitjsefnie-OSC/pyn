//! The order `git log` lists commits in, shared by every store so a listing never depends on arrival order.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

use pyn_object::ObjectId;

/// One commit as the walk sees it: its id, committer time in seconds and parents.
pub type LogNode = (ObjectId, i64, Vec<ObjectId>);

/// Commits newest committer time first, ties in the order they were queued, a parent only after a child
/// that reached it. With `tip` the walk starts there; without, it starts at every commit that has no
/// child, in the order given. Parents missing from `nodes` are skipped.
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
    let mut heap: BinaryHeap<(i64, Reverse<usize>)> = BinaryHeap::new();
    let mut queued: Vec<ObjectId> = Vec::new();
    let mut seen: HashSet<ObjectId> = HashSet::new();
    let mut out = Vec::new();
    let mut pending: Vec<ObjectId> = seeds.into_iter().rev().collect();
    loop {
        while let Some(id) = pending.pop() {
            if let Some((time, _)) = by_id.get(&id)
                && seen.insert(id)
            {
                heap.push((*time, Reverse(queued.len())));
                queued.push(id);
            }
        }
        let Some((_, Reverse(i))) = heap.pop() else {
            break;
        };
        let Some(id) = queued.get(i).copied() else {
            continue;
        };
        out.push(id);
        if let Some((_, parents)) = by_id.get(&id) {
            pending.extend(parents.iter().rev().copied());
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
