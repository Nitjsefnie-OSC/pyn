//! What each commit of an import points its paths at: a persistent map from a path's number to a revision's, whose copies
//! share everything they have in common, so keeping many commits costs what they change and comparing two skips the rest.

use std::sync::Arc;

const LEAF: usize = 64;
const FAN: usize = 32;
/// The path numbers a map can hold.
const CAPACITY: usize = LEAF * FAN * FAN * FAN;
const _: () = assert!(crate::types::MAX_IMPORT_CHANGES < CAPACITY);

type Leaf = [Option<Slot>; LEAF];
type Inner<T> = [Option<Arc<T>>; FAN];

/// A revision's number in its import, kept as one more so that an empty entry costs no extra room.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Slot(std::num::NonZeroU32);

/// Numbers given out in order, from 0, up to the capacity of a map.
#[derive(Clone, Default)]
pub struct PathMap {
    root: Inner<Inner<Inner<Leaf>>>,
}

fn at(path: u32) -> [usize; 4] {
    let n = path as usize;
    [
        n / (LEAF * FAN * FAN) % FAN,
        n / (LEAF * FAN) % FAN,
        n / LEAF % FAN,
        n % LEAF,
    ]
}

/// The shared child at `i`, made if there is none and copied if another map holds it too.
fn child<T: Clone>(node: &mut Inner<T>, i: usize, empty: impl FnOnce() -> T) -> Option<&mut T> {
    let slot = node.get_mut(i)?;
    Some(Arc::make_mut(slot.get_or_insert_with(|| Arc::new(empty()))))
}

/// Calls `f` with each place where the two nodes hold different children.
fn unlike<T>(a: &Inner<T>, b: &Inner<T>, mut f: impl FnMut(usize, Option<&T>, Option<&T>)) {
    for (i, (a, b)) in a.iter().zip(b).enumerate() {
        let same = match (a, b) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if !same {
            f(i, a.as_deref(), b.as_deref());
        }
    }
}

fn none<T>() -> Inner<T> {
    std::array::from_fn(|_| None)
}

impl PathMap {
    pub fn get(&self, path: u32) -> Option<u32> {
        let [a, b, c, d] = at(path);
        let leaf = self.root.get(a)?.as_ref()?.get(b)?.as_ref()?.get(c)?;
        let slot = (*leaf.as_ref()?.get(d)?)?;
        Some(slot.0.get() - 1)
    }

    /// Points `path` at `revision`; `None` when either is over what a map holds.
    pub fn set(&mut self, path: u32, revision: u32) -> Option<()> {
        if path as usize >= CAPACITY {
            return None;
        }
        let slot = Slot(std::num::NonZeroU32::new(revision.checked_add(1)?)?);
        let [a, b, c, d] = at(path);
        let inner = child(child(&mut self.root, a, none)?, b, none)?;
        *child(inner, c, || [None; LEAF])?.get_mut(d)? = Some(slot);
        Some(())
    }

    /// The paths the two maps point at different revisions, in the order of their numbers.
    pub fn differing(&self, other: &Self) -> Vec<u32> {
        let (mut out, blank, bare, empty) = (Vec::new(), none(), none(), [None; LEAF]);
        unlike(&self.root, &other.root, |a, x, y| {
            let (x, y) = (x.unwrap_or(&blank), y.unwrap_or(&blank));
            unlike(x, y, |b, x, y| {
                let (x, y) = (x.unwrap_or(&bare), y.unwrap_or(&bare));
                unlike(x, y, |c, x, y| {
                    let (x, y) = (x.unwrap_or(&empty), y.unwrap_or(&empty));
                    let first = ((a * FAN + b) * FAN + c) * LEAF;
                    for (d, _) in x.iter().zip(y).enumerate().filter(|(_, (x, y))| x != y) {
                        out.extend(u32::try_from(first + d));
                    }
                });
            });
        });
        out
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn it_holds_what_a_plain_map_does_and_finds_the_differences() {
        let mut next = 7u64;
        let mut random = |below: u32| {
            next = next.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            u32::try_from((next >> 33) % u64::from(below)).unwrap()
        };
        let (mut map, mut plain) = (PathMap::default(), BTreeMap::new());
        for _ in 0..5_000 {
            let (path, revision) = (random(300_000), random(1_000));
            map.set(path, revision).unwrap();
            plain.insert(path, revision);
        }
        let (mut other, mut other_plain) = (map.clone(), plain.clone());
        assert!(map.differing(&other).is_empty());
        for _ in 0..300 {
            let (path, revision) = (random(300_000), random(1_000));
            other.set(path, revision).unwrap();
            other_plain.insert(path, revision);
        }
        for path in 0..300_000 {
            assert_eq!(map.get(path), plain.get(&path).copied());
            assert_eq!(other.get(path), other_plain.get(&path).copied());
        }
        let wanted: Vec<u32> = (0..300_000)
            .filter(|p| plain.get(p) != other_plain.get(p))
            .collect();
        assert_eq!(map.differing(&other), wanted);
        assert_eq!(other.differing(&map), wanted);
        assert_eq!(PathMap::default().differing(&map).len(), plain.len());
    }

    #[test]
    fn a_copy_shares_everything_but_the_path_it_changes() {
        let mut map = PathMap::default();
        for path in 0..100_000 {
            map.set(path, 0).unwrap();
        }
        let mut copy = map.clone();
        copy.set(40_000, 1).unwrap();
        let leaves = |m: &PathMap| -> Vec<*const Leaf> {
            let inner = m.root.iter().flatten().flat_map(|n| n.iter().flatten());
            let leaves = inner.flat_map(|n| n.iter().flatten());
            leaves.map(Arc::as_ptr).collect()
        };
        let (a, b) = (leaves(&map), leaves(&copy));
        assert_eq!(a.len(), 100_000usize.div_ceil(LEAF));
        assert_eq!(a.iter().zip(&b).filter(|(a, b)| a != b).count(), 1);
    }

    #[test]
    fn a_path_over_the_capacity_is_refused() {
        let mut map = PathMap::default();
        let over = u32::try_from(CAPACITY).unwrap();
        assert!(map.set(over, 0).is_none());
        assert!(map.set(over - 1, u32::MAX).is_none());
        assert_eq!(map.get(over - 1), None);
        assert!(map.set(over - 1, 5).is_some());
        assert_eq!(map.get(over - 1), Some(5));
    }
}
