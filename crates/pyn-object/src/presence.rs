//! Which writes of a chain of commits change a file rather than add one (decision #2172), for the server and the CLI.

use std::collections::HashSet;

use crate::fold::fold_key;

/// The files a chain of commits has met, by `fold_key`, and which of them the chain made from nothing.
#[derive(Debug, Default, Clone)]
pub struct Presence {
    present: HashSet<String>,
    created: HashSet<String>,
}

impl Presence {
    /// `held` are the paths the branch being written and the commit the chain starts from have or have deleted
    /// (decision #2666).
    pub fn new(held: impl IntoIterator<Item = String>) -> Self {
        Self {
            present: held.into_iter().collect(),
            created: HashSet::new(),
        }
    }

    /// Adds paths the history held, as a merge brings its second parent's; what the chain made stays new.
    pub fn hold(&mut self, held: impl IntoIterator<Item = String>) {
        self.present.extend(held);
    }

    /// Judges the next commit: whether each of its writes, `(path, removes)`, changes a file. `merged` are the files of
    /// a merge's second parent; `pushed` is false for a commit already stored, whose additions stay files after it.
    pub fn commit(
        &mut self,
        writes: &[(&str, bool)],
        merged: &HashSet<String>,
        pushed: bool,
    ) -> Vec<bool> {
        let keys: Vec<String> = writes.iter().map(|(path, _)| fold_key(path)).collect();
        let changes = keys
            .iter()
            .map(|k| merged.contains(k) || (self.present.contains(k) && !self.created.contains(k)))
            .collect();
        for (key, (_, removes)) in keys.into_iter().zip(writes) {
            if pushed && !removes && !self.present.contains(&key) && !merged.contains(&key) {
                self.created.insert(key.clone());
            }
            self.present.insert(key);
        }
        for key in merged {
            self.created.remove(key);
            self.present.insert(key.clone());
        }
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(of: &[&str]) -> HashSet<String> {
        of.iter().map(|p| fold_key(p)).collect()
    }

    #[test]
    fn only_what_the_chain_made_stays_new() {
        let none = HashSet::new();
        let mut chain = Presence::new(keys(&["Old"]));
        assert_eq!(
            chain.commit(&[("old", false), ("a", false)], &none, true),
            [true, false]
        );
        assert_eq!(chain.commit(&[("A", true)], &none, true), [false]);
        assert_eq!(chain.commit(&[("a", false)], &keys(&["a"]), true), [true]);
        assert_eq!(chain.commit(&[("a", false)], &none, true), [true]);
    }

    #[test]
    fn a_stored_commit_makes_files_for_the_ones_after_it() {
        let none = HashSet::new();
        let mut chain = Presence::new([]);
        assert_eq!(chain.commit(&[("a", false)], &none, false), [false]);
        assert_eq!(chain.commit(&[("a", false)], &none, true), [true]);
    }
}
