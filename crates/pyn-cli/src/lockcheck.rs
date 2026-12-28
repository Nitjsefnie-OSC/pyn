//! Client-side view of exclusive paths that lack the signed-in user's lock: a convenience, the server is the authority.

use std::collections::{BTreeMap, HashSet};

use anyhow::Result;
use pyn_proto as api;

use crate::backend::Backend;
use crate::lock_view::LockView;
use crate::workspace::Workspace;

/// An exclusive path the user cannot publish: `holder` is the other account holding it, or none when no live lock exists.
pub(crate) struct Gap {
    pub path: String,
    pub holder: Option<String>,
}

impl Gap {
    /// The one warning every command gives for a path it cannot publish.
    pub fn note(&self) -> String {
        match &self.holder {
            Some(h) => format!(
                "note: {} is locked by {h}; your change cannot be pushed or merged with their version",
                self.path
            ),
            None => format!(
                "note: {} needs its lock before it can be pushed: `pyn lock {}`",
                self.path, self.path
            ),
        }
    }

    pub fn describe(&self) -> String {
        match &self.holder {
            Some(h) => format!("{} is locked by {h}", self.path),
            None => format!(
                "{} is exclusive and you hold no live lock on it (never taken, or the lease lapsed)",
                self.path
            ),
        }
    }
}

/// How to push the other changes of `commits` while someone else holds `held`, keeping the edit; `target` is the commit
/// before them, and `first` the commands that go before the reset, each with its "then".
pub(crate) fn take_out<'a>(
    ws: &Workspace,
    held: impl IntoIterator<Item = &'a str>,
    commits: &str,
    (first, target): (&str, &str),
) -> Result<String> {
    let held: Vec<&str> = held.into_iter().collect();
    let path = match held[..] {
        [one] => crate::taken::typed(ws, one)?,
        _ => "<path>...".into(),
    };
    Ok(format!(
        "To push your other work and keep the edit, take the file out of {commits}: run {first}`pyn reset --soft {target}`, then \
         `pyn restore --staged {path}`, then `pyn commit` if `pyn status` lists staged changes, then push. Commit the \
         file again once you hold its lock."
    ))
}

pub(crate) struct Locks {
    pub me: String,
    pub files: BTreeMap<String, api::FileEntry>,
}

impl Locks {
    pub fn fetch(backend: &dyn Backend) -> Result<Self> {
        Ok(Self {
            me: backend.whoami()?,
            files: backend
                .list_files()?
                .into_iter()
                .map(|e| (e.path.clone(), e))
                .collect(),
        })
    }

    /// The gap of `path`, using `declared` for a path the server does not list yet. A `new` file, one the branch lacks
    /// in every spelling, has none unless someone else holds its lock.
    pub fn gap(&self, path: &str, declared: Option<api::Mode>, new: bool) -> Option<Gap> {
        let entry = self.files.get(path);
        let mode = entry.map(|e| e.mode).or(declared)?;
        if mode != api::Mode::Exclusive {
            return None;
        }
        let lock = entry.and_then(|e| e.lock.as_ref());
        match lock {
            Some(l) if l.held_by(&self.me) => None,
            Some(l) => Some(Gap {
                path: path.to_string(),
                holder: Some(match &l.agent {
                    Some(a) => format!("your agent {}", a.name),
                    None => l.holder().to_string(),
                }),
            }),
            None => (!new && !holds_spelling(self.files.values(), &self.me, path)).then(|| Gap {
                path: path.to_string(),
                holder: None,
            }),
        }
    }
}

/// Whether `me` holds a lock on `path` under another spelling; a lock covers all of them.
pub(crate) fn holds_spelling<'a>(
    entries: impl IntoIterator<Item = &'a api::FileEntry>,
    me: &str,
    path: &str,
) -> bool {
    let key = pyn_object::fold_key(path);
    entries.into_iter().any(|e| {
        e.lock.as_ref().is_some_and(|l| l.held_by(me)) && pyn_object::fold_key(&e.path) == key
    })
}

/// The most `pyn edit` waits for the server before going on as without one.
pub(crate) const LOOKUP_LIMIT: std::time::Duration = std::time::Duration::from_secs(3);

/// `pyn edit` on a workspace: names who holds the files and asks before making them writable. Says nothing and goes on
/// when the server cannot be reached.
pub(crate) fn guard_edit(
    backend: &dyn Backend,
    ws: &crate::workspace::Workspace,
    paths: &[String],
    yes: bool,
) -> Result<()> {
    if backend.pyn_server("edit").is_err() {
        return Ok(());
    };
    let state = ws.load_state()?;
    let Ok(locks) = crate::transport::within(LOOKUP_LIMIT, || Locks::fetch(backend)) else {
        return Ok(());
    };
    let taken: Vec<Gap> = state
        .keys()
        .filter(|k| {
            paths.iter().any(|p| {
                let under = format!("{}/", p.trim_end_matches('/'));
                p.is_empty() || *k == p || k.starts_with(&under)
            })
        })
        .filter_map(|k| locks.gap(k, None, false))
        .filter(|g| g.holder.is_some())
        .collect();
    if taken.is_empty() || yes {
        taken.iter().for_each(|g| eprintln!("{}", g.note()));
        return Ok(());
    }
    taken.iter().for_each(|g| eprintln!("{}", g.note()));
    if !crate::can_ask() {
        return Err(crate::agents::Coded {
            code: "confirmation_required",
            message: "someone else holds these files; pass --yes to make them writable anyway"
                .into(),
        }
        .into());
    }
    let mut err = std::io::stderr();
    if !crate::pr::ask(
        "Make them writable anyway? [y/N] ",
        &mut std::io::stdin().lock(),
        &mut err,
    )? {
        anyhow::bail!("not confirmed; nothing was made writable");
    }
    Ok(())
}

/// The fold keys of the files `paths` names, for telling a new file from another spelling of one.
pub(crate) fn fold_keys<'a>(paths: impl IntoIterator<Item = &'a str>) -> HashSet<String> {
    paths.into_iter().map(pyn_object::fold_key).collect()
}

/// Prints, for each path, why it cannot be published yet; says nothing when the server cannot be asked. Returns the server's listing it read.
pub(crate) fn note_offline(backend: &dyn Backend, paths: &[&String]) -> Option<Locks> {
    if paths.is_empty() {
        return None;
    }
    let locks = Locks::fetch(backend).ok()?;
    for gap in paths.iter().filter_map(|p| locks.gap(p, None, false)) {
        eprintln!("{}", gap.note());
    }
    Some(locks)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, mode: api::Mode, owner: Option<&str>) -> api::FileEntry {
        api::FileEntry {
            path: path.into(),
            mode,
            revision: Some(1),
            content: None,
            file_mode: api::FileMode::Regular,
            lock: owner.map(|o| api::Lock {
                yours: None,
                agent: None,
                path: path.into(),
                owner: Some(o.into()),
                identity: None,
                acquired_at: Some(chrono::Utc::now()),
                expires_at: Some(chrono::Utc::now()),
                unmerged_changes: Vec::new(),
            }),
        }
    }

    fn locks(entries: Vec<api::FileEntry>) -> Locks {
        Locks {
            me: "alice".into(),
            files: entries.into_iter().map(|e| (e.path.clone(), e)).collect(),
        }
    }

    #[test]
    fn only_exclusive_paths_without_my_lock_are_gaps() {
        let l = locks(vec![
            entry("a", api::Mode::Exclusive, None),
            entry("b", api::Mode::Exclusive, Some("bob")),
            entry("c", api::Mode::Exclusive, Some("alice")),
            entry("d", api::Mode::Shared, None),
        ]);
        assert!(l.gap("a", None, false).is_some_and(|g| g.holder.is_none()));
        assert!(l.gap("a", None, true).is_none(), "a new file needs no lock");
        assert!(
            l.gap("b", None, true).is_some(),
            "unless someone else holds it"
        );
        assert_eq!(
            l.gap("b", None, false).unwrap().holder.as_deref(),
            Some("bob")
        );
        assert!(l.gap("c", None, false).is_none() && l.gap("d", None, false).is_none());
    }

    #[test]
    fn my_lock_on_another_spelling_leaves_no_gap() {
        let l = locks(vec![
            entry("art/hero.png", api::Mode::Exclusive, Some("alice")),
            entry("art/map.png", api::Mode::Exclusive, Some("bob")),
        ]);
        let exclusive = Some(api::Mode::Exclusive);
        assert!(l.gap("art/Hero.png", exclusive, false).is_none());
        assert!(l.gap("art/Map.png", exclusive, false).is_some());
    }

    #[test]
    fn an_unlisted_path_uses_the_declared_mode() {
        let l = locks(Vec::new());
        assert!(l.gap("x", None, false).is_none());
        assert!(l.gap("x", Some(api::Mode::Exclusive), false).is_some());
        assert!(l.gap("x", Some(api::Mode::Shared), false).is_none());
    }
}
