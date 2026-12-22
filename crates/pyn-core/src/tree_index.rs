//! The index record beside a stored folder tree (decision #2556): for each entry, the number of the commit that last
//! changed it and, for a folder, the record of its own tree. Entries follow the tree's order; commits are named by
//! their short per-repository number.

use std::collections::HashMap;

use pyn_object::TreeEntry;

use crate::error::{PynError, Result};

/// The answer for one entry; `child` is 0 for anything but a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
    pub last: u64,
    pub child: u64,
}

/// What one parent has at the folder being indexed: its tree's entries and the record that goes with them.
#[derive(Debug, Clone, Copy)]
pub struct Before<'a> {
    pub entries: &'a [TreeEntry],
    pub slots: &'a [Slot],
}

/// How an entry of the new tree is answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// Equal to an entry of a parent: its answer is taken over, as is its record for a folder.
    Kept(Slot),
    /// Changed by this commit; a folder is indexed in turn against these (parent, entry) positions, the parents' folders
    /// of the same name.
    Own { dirs: Vec<(usize, usize)> },
}

/// Answers each of `entries` against `parents`, in parent order: the first parent holding an equal entry (same mode and
/// id) gives its answer, otherwise the commit is the last change, as git's history simplification does.
#[must_use]
pub fn resolve(entries: &[TreeEntry], parents: &[Before<'_>]) -> Vec<Answer> {
    let by_name: Vec<HashMap<&[u8], usize>> = parents
        .iter()
        .map(|p| {
            p.entries
                .iter()
                .enumerate()
                .map(|(i, e)| (e.name.as_slice(), i))
                .collect()
        })
        .collect();
    entries
        .iter()
        .map(|e| {
            let mut dirs = Vec::new();
            for (p, (parent, names)) in parents.iter().zip(&by_name).enumerate() {
                let Some(&at) = names.get(e.name.as_slice()) else {
                    continue;
                };
                let Some(old) = parent.entries.get(at) else {
                    continue;
                };
                if old.mode == e.mode && old.id == e.id {
                    if let Some(slot) = parent.slots.get(at) {
                        return Answer::Kept(*slot);
                    }
                } else if old.mode.is_tree() && e.mode.is_tree() {
                    dirs.push((p, at));
                }
            }
            Answer::Own { dirs }
        })
        .collect()
}

/// Packs a record: for each entry, its last change and its folder record, as LEB128 numbers.
#[must_use]
pub fn encode(slots: &[Slot]) -> Vec<u8> {
    let mut out = Vec::with_capacity(slots.len() * 3);
    for s in slots {
        put(&mut out, s.last);
        put(&mut out, s.child);
    }
    out
}

/// Reads a record of `count` entries; anything else is a corrupt row.
pub fn decode(body: &[u8], count: usize) -> Result<Vec<Slot>> {
    let bad = || PynError::Storage("an index record is corrupt".into());
    let mut rest = body;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let last = take(&mut rest).ok_or_else(bad)?;
        let child = take(&mut rest).ok_or_else(bad)?;
        out.push(Slot { last, child });
    }
    if rest.is_empty() { Ok(out) } else { Err(bad()) }
}

fn put(out: &mut Vec<u8>, mut n: u64) {
    loop {
        let low = u8::try_from(n & 0x7f).unwrap_or_default();
        n >>= 7;
        if n == 0 {
            out.push(low);
            return;
        }
        out.push(low | 0x80);
    }
}

fn take(rest: &mut &[u8]) -> Option<u64> {
    let mut n = 0u64;
    for shift in (0..64).step_by(7) {
        let (&b, tail) = rest.split_first()?;
        *rest = tail;
        n |= u64::from(b & 0x7f).checked_shl(shift)?;
        if b & 0x80 == 0 {
            return Some(n);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use pyn_object::{Algorithm, FileMode, ObjectId};

    use super::*;

    fn entry(name: &str, mode: FileMode, n: u8) -> TreeEntry {
        TreeEntry {
            mode,
            name: name.as_bytes().to_vec(),
            id: ObjectId::from_hex(Algorithm::Sha256, &format!("{n:064x}")).unwrap(),
        }
    }

    #[test]
    fn records_round_trip_and_a_wrong_length_is_refused() {
        let slots = vec![
            Slot { last: 1, child: 0 },
            Slot {
                last: 300,
                child: 70_000,
            },
            Slot {
                last: u64::MAX,
                child: 0,
            },
        ];
        assert_eq!(decode(&encode(&slots), 3).unwrap(), slots);
        assert!(decode(&encode(&slots), 2).is_err());
        assert!(decode(&encode(&slots), 4).is_err());
    }

    #[test]
    fn an_equal_entry_takes_the_first_parents_answer_and_a_changed_one_is_ours() {
        let kept = Slot { last: 4, child: 0 };
        let other = Slot { last: 2, child: 0 };
        let old = [
            entry("a", FileMode::Regular, 1),
            entry("b", FileMode::Regular, 2),
        ];
        let side = [
            entry("a", FileMode::Regular, 9),
            entry("b", FileMode::Regular, 2),
        ];
        let new = [
            entry("a", FileMode::Regular, 9),
            entry("b", FileMode::Regular, 2),
            entry("c", FileMode::Regular, 3),
        ];
        let first = Before {
            entries: &old,
            slots: &[Slot { last: 1, child: 0 }, kept],
        };
        let second = Before {
            entries: &side,
            slots: &[other, other],
        };
        assert_eq!(
            resolve(&new, &[first, second]),
            vec![
                Answer::Kept(other),
                Answer::Kept(kept),
                Answer::Own { dirs: Vec::new() }
            ]
        );
    }

    #[test]
    fn a_changed_folder_is_indexed_against_the_parents_folders_of_that_name() {
        let old = [entry("d", FileMode::Tree, 1)];
        let new = [entry("d", FileMode::Tree, 2)];
        let parent = Before {
            entries: &old,
            slots: &[Slot { last: 1, child: 7 }],
        };
        assert_eq!(
            resolve(&new, &[parent]),
            vec![Answer::Own { dirs: vec![(0, 0)] }]
        );
        let file = [entry("d", FileMode::Regular, 2)];
        let parent = Before {
            entries: &old,
            slots: &[Slot { last: 1, child: 7 }],
        };
        assert_eq!(
            resolve(&file, &[parent]),
            vec![Answer::Own { dirs: Vec::new() }]
        );
    }
}
