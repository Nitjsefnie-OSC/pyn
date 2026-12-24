//! Files that are here at a newer revision than the last commit has: `pyn lock` and `pyn update <path>` bring one in
//! and leave the branch where it is. Such a file is no edit; it is carried along like one until the branch has it too.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use anyhow::Result;
use pyn_gitwork::Entry;
use pyn_object::ObjectId;

use crate::backend::Backend;
use crate::lines::Lines;
use crate::local_store::{Files, LocalStore, file_mode, parse_id};
use crate::local_switch;
use crate::localfile;
use crate::workspace::{FileState, Workspace};

type State = BTreeMap<String, FileState>;

pub(crate) fn is_exclusive(known: &FileState) -> bool {
    known.mode == "exclusive"
}

/// The entry of a tree that has the file as `known` records it.
pub(crate) fn entry_of(known: &FileState) -> Result<Entry> {
    Ok(Entry {
        mode: file_mode(known.file_mode),
        id: parse_id(&known.hash)?,
    })
}

/// Whether `known` records the file as `entry` has it.
pub(crate) fn is_at(known: &FileState, entry: Option<&Entry>) -> bool {
    entry.is_some_and(|e| {
        e.id.to_hex() == known.hash
            && crate::local_sync::api_mode(e.mode)
                .is_ok_and(|mode| !localfile::mode_differs(mode, known.file_mode))
    })
}

/// The records `wanted` picks that the commit `at`, whose files are `files`, does not build on. With no answer from the
/// server an exclusive record that differs counts as newer, so nothing is put back on a guess.
pub(crate) fn newer(
    (backend, lines): (&dyn Backend, &mut Lines<'_>),
    store: &LocalStore,
    state: &State,
    (at, files): (ObjectId, &Files),
    wanted: impl Fn(&str, &FileState) -> bool,
) -> Result<State> {
    if store.standalone() {
        return Ok(State::new());
    }
    // `pyn update` brings no older shared file, so a shared record that differs is kept without a question.
    let (mut out, shared): (State, State) = state
        .iter()
        .filter(|(path, k)| !k.legacy && !is_at(k, files.get(path.as_bytes())))
        .filter(|(path, k)| (k.revision != Some(0) || !is_exclusive(k)) && wanted(path, k))
        .map(|(path, k)| (path.clone(), k.clone()))
        .partition(|(_, k)| is_exclusive(k));
    if out.is_empty() {
        return Ok(shared);
    }
    let (entries, failed) = local_switch::entries_checked(backend, store, &at)?;
    if failed {
        out.extend(shared);
        return Ok(out);
    }
    let there: BTreeMap<&str, u64> = entries
        .iter()
        .filter_map(|e| Some((e.path.as_str(), e.revision?)))
        .collect();
    // The store knows most files that are older, which saves asking the server about each.
    let lower = out
        .iter()
        .filter(|(path, k)| {
            let there = there.get(path.as_str());
            k.revision
                .is_some_and(|mine| there.is_some_and(|r| *r > mine))
        })
        .map(|(path, k)| (path.clone(), (k.hash.clone(), k.file_mode)))
        .collect();
    let mut older = crate::state_repair::had_before(store, &at, &lower)?;
    let unsure = out.iter().filter_map(|(path, k)| {
        let mine = k.revision?;
        let there = there.get(path.as_str());
        let asked = !older.contains(path) && there.is_none_or(|r| *r < mine);
        asked.then(|| (path.clone(), mine))
    });
    let unsure: Vec<_> = unsure.collect();
    lines.find(&unsure, &[])?;
    for (path, known) in &out {
        // With no number there is nothing to compare, so the record stays.
        let Some(mine) = known.revision else {
            continue;
        };
        let is_newer = match there.get(path.as_str()) {
            _ if older.contains(path) => continue,
            // Both are of one revision, and the commit has an edit of it.
            Some(revision) if *revision == mine => false,
            Some(revision) => !lines.includes(path, *revision, (mine, Some(&known.hash)))?,
            // The commit may have deleted it since.
            None => match lines.of(path, mine)? {
                Some(line) => !store.reaches(at, &parse_id(&line.commit)?)?,
                None => true,
            },
        };
        if !is_newer {
            older.insert(path.clone());
        }
    }
    out.retain(|path, _| !older.contains(path));
    out.extend(shared);
    Ok(out)
}

/// What a command that goes from one commit to others does with the exclusive files that are newer than the first.
#[derive(Default)]
pub(crate) struct Taken {
    /// Each such file, with what becomes of it for the content ids (none for no file) that are known to come before or
    /// after it.
    files: BTreeMap<String, (FileState, BTreeMap<Option<String>, Fate>)>,
    /// Whether any other version replaces it, as in a pull, which brings the newest. Otherwise it is in the way.
    replaced: bool,
    /// The commit they are newer than.
    pub(crate) at: Option<ObjectId>,
}

/// What becomes of a taken file. A later version replaces it as an update does, and only an edit of it is in the way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fate {
    Carried,
    Replaced,
    InTheWay,
}

impl Taken {
    /// The files that are newer than the commit `at`, whose files are `files`, for a command that brings `targets`.
    pub(crate) fn find(
        (backend, ws): (&dyn Backend, &Workspace),
        store: &LocalStore,
        state: &State,
        (at, files): (ObjectId, &Files),
        targets: &[ObjectId],
        replaced: bool,
    ) -> Result<Self> {
        let mut lines = Lines::new(backend, ws, Some(store));
        let newer = newer((backend, &mut lines), store, state, (at, files), |_, k| {
            is_exclusive(k)
        })?;
        let mut found = Self {
            files: BTreeMap::new(),
            replaced,
            at: Some(at),
        };
        if newer.is_empty() {
            return Ok(found);
        }
        let mut lists = Vec::new();
        for target in targets.iter().filter(|t| **t != at) {
            lists.push((*target, local_switch::entries_at(backend, store, target)?));
        }
        for (target, entries) in &lists {
            let there: BTreeMap<&str, u64> = entries
                .iter()
                .filter_map(|e| Some((e.path.as_str(), e.revision?)))
                .collect();
            let there = |path: &str| there.get(path).copied();
            let gone = newer.keys().map(String::as_str);
            let gone: Vec<&str> = gone.filter(|path| there(path).is_none()).collect();
            lines.read_gone(store, *target, &gone)?;
            let later = newer.iter().filter_map(|(path, k)| {
                let revision = there(path).filter(|r| Some(*r) > k.revision)?;
                Some((path.clone(), revision))
            });
            lines.find(&later.collect::<Vec<_>>(), &[])?;
        }
        for (path, known) in newer {
            let own = files.get(path.as_bytes()).map(|e| e.id.to_hex());
            let mut fates = BTreeMap::from([(own, Fate::Carried)]);
            for (target, entries) in &lists {
                let there = entries.iter().find(|e| e.path == path);
                let content = there.map(|e| e.content.clone());
                if fates.contains_key(&content) || content.as_ref() == Some(&known.hash) {
                    continue;
                }
                match lines.order(store, (*target, &path, there), &known)? {
                    Some(Ordering::Less) => fates.insert(content, Fate::Carried),
                    Some(_) => fates.insert(content, Fate::Replaced),
                    None => None,
                };
            }
            found.files.insert(path, (known, fates));
        }
        Ok(found)
    }

    /// What becomes of the file at `path` when the command brings `content` there; `None` for a file that is not a
    /// taken one, or that is wanted just as it is.
    pub(crate) fn fate(&self, path: &str, content: Option<&str>) -> Option<Fate> {
        let (known, fates) = self.files.get(path)?;
        if content == Some(known.hash.as_str()) {
            return None;
        }
        let other = match self.replaced {
            true => Fate::Replaced,
            false => Fate::InTheWay,
        };
        let found = fates.get(&content.map(str::to_string));
        Some(found.copied().unwrap_or(other))
    }
}

/// The way out when the taken files `paths` are in the way on the branch whose last commit is `at`: the command that puts
/// each back to the branch's version.
pub(crate) fn put_back(
    ws: &Workspace,
    store: &LocalStore,
    at: ObjectId,
    paths: &[String],
) -> Result<String> {
    let flat = |id| crate::local_merge::flat(store, Some(id));
    let own = flat(at)?;
    let mut bases = Vec::new();
    for base in local_switch::newest_known(store, &at, &store.on_server()?)? {
        bases.push((base, flat(base)?));
    }
    let mut out = String::from(
        "hint: these came from the server with `pyn lock` or `pyn update`, and the version that would replace them does \
         not build on them; the server keeps them, so put your branch's version back and run the command again:",
    );
    for path in paths {
        let key = path.as_bytes();
        let same = bases
            .iter()
            .find(|(_, files)| files.get(key) == own.get(key));
        if let Some((base, _)) = same.or(bases.first()) {
            let base = base.to_hex();
            let base = crate::snapshot::short(&base);
            let path = typed(ws, path)?;
            out.push_str(&format!("\n\tpyn update --revision {base} {path}"));
        }
    }
    Ok(out)
}

/// `path` as it is typed in a shell in the current folder.
pub(crate) fn typed(ws: &Workspace, path: &str) -> Result<String> {
    let here = ws.repo_prefix(&std::env::current_dir()?, ".")?;
    let path = crate::short_status::relative(here.as_bytes(), path.as_bytes());
    let mut path = String::from_utf8_lossy(&path).into_owned();
    if path.starts_with('-') {
        path.insert_str(0, "./");
    }
    let plain = |c: char| c.is_alphanumeric() || "/._-+@%:,".contains(c);
    Ok(match path.chars().all(plain) {
        true => path,
        false => pyn_git::sq_quote(&path),
    })
}
