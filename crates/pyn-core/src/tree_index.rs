//! The index record beside a stored folder tree (decision #2556): for each entry, the number of the commit that last
//! changed it and, for a folder, the record of its own tree; a file may also carry the commit of its exclusive revision.
//! Entries follow the tree's order; commits are named by their short per-repository number.

use std::collections::{BTreeSet, HashMap};

use pyn_object::TreeEntry;

use crate::ObjectId;

use crate::error::{PynError, Result};

/// The answer for one entry; `child` is 0 for anything but a folder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Slot {
    /// The last change to the tree entry, which path logs follow.
    pub last: u64,
    pub child: u64,
    /// The commit of the file's exclusive revision where that is not `last`, else 0.
    pub stamp: u64,
}

impl Slot {
    /// The commit that made what the file holds now.
    #[must_use]
    pub fn current(&self) -> u64 {
        if self.stamp == 0 {
            self.last
        } else {
            self.stamp
        }
    }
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
    /// A folder equal to a later parent's while an earlier parent has a different folder of that name: it keeps the
    /// later parent's last change, and its record is built against the folders of `dirs`, in parent order, that parent last.
    Rebuilt {
        last: u64,
        dirs: Vec<(usize, usize)>,
    },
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
                        if e.mode.is_tree() && !dirs.is_empty() {
                            dirs.push((p, at));
                            return Answer::Rebuilt {
                                last: slot.last,
                                dirs,
                            };
                        }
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

/// What one level of two folder trees differs by, against the old one.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Level {
    /// Names that appear, vanish or change between file and folder.
    pub changed: Vec<Vec<u8>>,
    /// Folders on both sides with different contents: name, old tree, new tree.
    pub below: Vec<(Vec<u8>, ObjectId, ObjectId)>,
}

/// Compares two trees by name, as the presence events of a commit are made against its first parent.
#[must_use]
pub fn diff_level(old: &[TreeEntry], new: &[TreeEntry]) -> Level {
    let before: HashMap<&[u8], &TreeEntry> = old.iter().map(|e| (e.name.as_slice(), e)).collect();
    let mut level = Level::default();
    for e in new {
        match before.get(e.name.as_slice()) {
            None => level.changed.push(e.name.clone()),
            Some(o) if o.mode.is_tree() != e.mode.is_tree() => level.changed.push(e.name.clone()),
            Some(o) if e.mode.is_tree() && o.id != e.id => {
                level.below.push((e.name.clone(), o.id, e.id));
            }
            Some(_) => {}
        }
    }
    let now: std::collections::HashSet<&[u8]> = new.iter().map(|e| e.name.as_slice()).collect();
    level.changed.extend(
        old.iter()
            .filter(|e| !now.contains(e.name.as_slice()))
            .map(|e| e.name.clone()),
    );
    level
}

/// The name of an entry under `prefix` as a path; None for a name that is not UTF-8.
#[must_use]
pub fn join(prefix: &str, name: &[u8]) -> Option<String> {
    let name = std::str::from_utf8(name).ok()?;
    Some(if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}/{name}")
    })
}

/// The presence events of a commit's tree `new` against its first parent's `old` (none for a root commit): the topmost
/// name of each entry that appears, vanishes or changes between file and folder. None when a tree cannot be read.
pub fn presence_events(
    old: Option<ObjectId>,
    new: ObjectId,
    trees: &mut dyn FnMut(&ObjectId) -> Option<Vec<TreeEntry>>,
) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut level = vec![(String::new(), old, new)];
    while !level.is_empty() {
        let mut next = Vec::new();
        for (prefix, old, new) in level {
            if old == Some(new) {
                continue;
            }
            let now = trees(&new)?;
            let before = match old {
                Some(id) => trees(&id)?,
                None => Vec::new(),
            };
            let step = diff_level(&before, &now);
            out.extend(step.changed.iter().filter_map(|n| join(&prefix, n)));
            for (name, o, n) in step.below {
                if let Some(path) = join(&prefix, &name) {
                    next.push((path, Some(o), n));
                }
            }
        }
        level = next;
    }
    Some(out)
}

/// The files a commit's tree `new` adds, changes or removes against every one of its `parents`: what a merge took
/// whole from one side is not its own change. None when a tree cannot be read.
pub fn changed_files(
    new: ObjectId,
    parents: &[ObjectId],
    trees: &mut dyn FnMut(&ObjectId) -> Option<Vec<TreeEntry>>,
) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let before = parents.iter().copied().map(Some).collect();
    let mut left = vec![(String::new(), Some(new), before)];
    while let Some((prefix, new, before)) = left.pop() {
        let before: Vec<Option<ObjectId>> = before;
        if before.contains(&new) {
            continue;
        }
        let mut read = |id: Option<ObjectId>| id.map_or(Some(Vec::new()), |id| trees(&id));
        let now = read(new)?;
        let old = before
            .into_iter()
            .map(&mut read)
            .collect::<Option<Vec<_>>>()?;
        fn named(side: &[TreeEntry]) -> HashMap<&[u8], &TreeEntry> {
            side.iter().map(|e| (e.name.as_slice(), e)).collect()
        }
        let by_name = named(&now);
        let sides: Vec<_> = old.iter().map(|side| named(side)).collect();
        let names: BTreeSet<&[u8]> = std::iter::once(&by_name)
            .chain(&sides)
            .flat_map(|side| side.keys().copied())
            .collect();
        for name in names {
            let Some(path) = join(&prefix, name) else {
                continue;
            };
            let file = |e: Option<&TreeEntry>| {
                let e = e.filter(|e| !e.mode.is_tree())?;
                Some((e.mode, e.id))
            };
            let folder = |e: Option<&TreeEntry>| e.filter(|e| e.mode.is_tree()).map(|e| e.id);
            let here = by_name.get(name).copied();
            let there: Vec<_> = sides.iter().map(|side| side.get(name).copied()).collect();
            let changed = match file(here) {
                Some(held) => there.iter().all(|e| file(*e) != Some(held)),
                None => !there.is_empty() && there.iter().all(|e| file(*e).is_some()),
            };
            if changed {
                out.push(path.clone());
            }
            let below = folder(here);
            let under: Vec<_> = there.into_iter().map(folder).collect();
            if below.is_some() || under.iter().any(Option::is_some) {
                left.push((path, below, under));
            }
        }
    }
    Some(out)
}

/// A commit, by its number in the repository, at which a path first named by an event changed presence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathEvent {
    pub path: String,
    pub seq: u64,
}

/// `path` and each folder above it, outermost first.
#[must_use]
pub fn prefixes(path: &str) -> Vec<String> {
    let mut out: Vec<String> = path
        .match_indices('/')
        .filter_map(|(i, _)| path.get(..i).map(str::to_string))
        .collect();
    out.push(path.to_string());
    out
}

/// Packs a record as LEB128 numbers: each entry's last change and folder record. A record with a stamped entry starts
/// with 0, which no commit number is, and holds each entry's stamp too.
#[must_use]
pub fn encode(slots: &[Slot]) -> Vec<u8> {
    let stamped = slots.iter().any(|s| s.stamp != 0);
    let mut out = Vec::with_capacity(slots.len() * 3);
    if stamped {
        put(&mut out, 0);
    }
    for s in slots {
        put(&mut out, s.last);
        put(&mut out, s.child);
        if stamped {
            put(&mut out, s.stamp);
        }
    }
    out
}

/// Reads a record of `count` entries; anything else is a corrupt row.
pub fn decode(body: &[u8], count: usize) -> Result<Vec<Slot>> {
    let bad = || PynError::Storage("an index record is corrupt".into());
    let (stamped, mut rest) = match body.split_first() {
        Some((0, rest)) => (true, rest),
        _ => (false, body),
    };
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let last = take(&mut rest).ok_or_else(bad)?;
        let child = take(&mut rest).ok_or_else(bad)?;
        let stamp = if stamped {
            take(&mut rest).ok_or_else(bad)?
        } else {
            0
        };
        out.push(Slot { last, child, stamp });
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
            Slot {
                last: 1,
                child: 0,
                stamp: 0,
            },
            Slot {
                last: 300,
                child: 70_000,
                stamp: 400,
            },
            Slot {
                last: u64::MAX,
                child: 0,
                stamp: 0,
            },
        ];
        assert_eq!(decode(&encode(&slots), 3).unwrap(), slots);
        assert!(decode(&encode(&slots), 2).is_err());
        assert!(decode(&encode(&slots), 4).is_err());
    }

    #[test]
    fn an_equal_entry_takes_the_first_parents_answer_and_a_changed_one_is_ours() {
        let kept = Slot {
            last: 4,
            child: 0,
            stamp: 0,
        };
        let other = Slot {
            last: 2,
            child: 0,
            stamp: 0,
        };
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
            slots: &[
                Slot {
                    last: 1,
                    child: 0,
                    stamp: 0,
                },
                kept,
            ],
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
    fn a_folder_equal_to_a_later_parent_but_not_an_earlier_one_is_rebuilt_against_both() {
        let first = [entry("d", FileMode::Tree, 1)];
        let second = [entry("d", FileMode::Tree, 2)];
        let new = [entry("d", FileMode::Tree, 2)];
        let slots = [Slot {
            last: 5,
            child: 7,
            stamp: 0,
        }];
        let parents = [
            Before {
                entries: &first,
                slots: &[Slot {
                    last: 3,
                    child: 6,
                    stamp: 0,
                }],
            },
            Before {
                entries: &second,
                slots: &slots,
            },
        ];
        assert_eq!(
            resolve(&new, &parents),
            vec![Answer::Rebuilt {
                last: 5,
                dirs: vec![(0, 0), (1, 0)]
            }]
        );
        let file = [entry("d", FileMode::Regular, 1)];
        let parents = [
            Before {
                entries: &file,
                slots: &[Slot {
                    last: 3,
                    child: 0,
                    stamp: 0,
                }],
            },
            parents[1],
        ];
        assert_eq!(
            resolve(&new, &parents),
            vec![Answer::Kept(slots[0])],
            "an earlier file of that name does not matter"
        );
    }

    #[test]
    fn only_the_topmost_name_is_an_event_and_equal_folders_are_not_entered() {
        let trees: HashMap<ObjectId, Vec<TreeEntry>> = [
            (
                entry("", FileMode::Tree, 1).id,
                vec![
                    entry("a", FileMode::Tree, 2),
                    entry("same", FileMode::Tree, 9),
                    entry("flip", FileMode::Tree, 8),
                    entry("gone", FileMode::Regular, 3),
                ],
            ),
            (
                entry("", FileMode::Tree, 11).id,
                vec![
                    entry("a", FileMode::Tree, 12),
                    entry("same", FileMode::Tree, 9),
                    entry("flip", FileMode::Regular, 8),
                    entry("new", FileMode::Tree, 13),
                ],
            ),
            (
                entry("", FileMode::Tree, 2).id,
                vec![entry("x", FileMode::Regular, 4)],
            ),
            (
                entry("", FileMode::Tree, 12).id,
                vec![
                    entry("x", FileMode::Regular, 5),
                    entry("y", FileMode::Regular, 6),
                ],
            ),
        ]
        .into();
        let mut read = |id: &ObjectId| trees.get(id).cloned();
        let id = |n| entry("", FileMode::Tree, n).id;
        let mut got = presence_events(Some(id(1)), id(11), &mut read).unwrap();
        got.sort();
        assert_eq!(got, ["a/y", "flip", "gone", "new"]);
        let mut all = presence_events(None, id(2), &mut read).unwrap();
        all.sort();
        assert_eq!(all, ["x"]);
        assert_eq!(prefixes("a/b/c"), ["a", "a/b", "a/b/c"]);
    }

    #[test]
    fn a_changed_folder_is_indexed_against_the_parents_folders_of_that_name() {
        let old = [entry("d", FileMode::Tree, 1)];
        let new = [entry("d", FileMode::Tree, 2)];
        let parent = Before {
            entries: &old,
            slots: &[Slot {
                last: 1,
                child: 7,
                stamp: 0,
            }],
        };
        assert_eq!(
            resolve(&new, &[parent]),
            vec![Answer::Own { dirs: vec![(0, 0)] }]
        );
        let file = [entry("d", FileMode::Regular, 2)];
        let parent = Before {
            entries: &old,
            slots: &[Slot {
                last: 1,
                child: 7,
                stamp: 0,
            }],
        };
        assert_eq!(
            resolve(&file, &[parent]),
            vec![Answer::Own { dirs: Vec::new() }]
        );
    }

    #[test]
    fn a_change_counts_only_against_every_parent() {
        let id = |n: u8| ObjectId::from_hex(Algorithm::Sha256, &format!("{n:064x}")).unwrap();
        let file = |name, n| entry(name, FileMode::Regular, n);
        let trees = HashMap::from([
            (
                id(1),
                vec![file("gone", 10), file("kept", 11), file("was", 12)],
            ),
            (id(2), vec![file("kept", 13), file("was", 12)]),
            (
                id(3),
                vec![file("kept", 11), entry("was", FileMode::Tree, 4)],
            ),
            (id(4), vec![file("in", 14)]),
        ]);
        let mut read = |id: &ObjectId| trees.get(id).cloned();
        let mut changed = |new, parents: &[ObjectId]| {
            let mut out = changed_files(new, parents, &mut read).unwrap();
            out.sort();
            out
        };
        assert_eq!(changed(id(3), &[id(1)]), ["gone", "was", "was/in"]);
        // "kept" and "gone" are as one parent has them.
        assert_eq!(changed(id(3), &[id(1), id(2)]), ["was", "was/in"]);
    }
}
