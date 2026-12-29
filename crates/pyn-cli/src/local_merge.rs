//! A `pyn pull` that stopped on conflicts in a workspace with local commits (docs/concepts/commits.md): the merge or
//! rebase in progress, and how it is concluded or given up. It shares the record, the markers and the commands of
//! `pyn merge` (docs/concepts/merging.md); the server is not involved until the result is pushed.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use anyhow::{Context, Result, bail};
use pyn_git::Expect;
use pyn_gitwork::{Entry, Pathspec};
use pyn_object::{Commit, Kind, ObjectId, Signature};
use pyn_proto as api;
use serde::{Deserialize, Serialize};

use crate::backend::Backend;
use crate::git_home::clean_message;
use crate::git_home::meld;
use crate::git_home::todo::{Cmd, Flag, Item};
use crate::incoming::{self, Blocked, Held, Seen};
use crate::local_branches::DETACHED;
use crate::local_commit::{author, logged, signature};
use crate::local_refs::{Moves, Reason};
use crate::local_store::{ALGORITHM, Files, LocalStore, build_trees, file_mode, parse_id};
use crate::local_sync::{
    BranchStart, CaseMove, Conflict, Joined, Judge, Rejected, Sides as Entries, Step, api_mode,
    case_moves, dirty_paths, has_no_lock, my_locks, publish_start,
};
use crate::merging::{self, MergeState, STATE_VERSION, Touched};
use crate::policy::POLICY_PATH;
use crate::restore_notes;
use crate::snapshot::short;
use crate::spelling::Names;
use crate::staging::{self, Index};
use crate::taken::{self, Fate, Taken};
use crate::workspace::{FileState, Workspace, hash_of, set_read_only};
use crate::{autostash, localfile, sync};

/// What a pull that has stopped can be told to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Abort,
    Continue,
    Skip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Op {
    Merge,
    Rebase,
    Pick,
    Revert,
    /// `pyn rebase` over unpublished local commits.
    Rewrite,
}

impl Op {
    fn command(self) -> &'static str {
        match self {
            Op::Pick => "pyn cherry-pick",
            Op::Revert => "pyn revert",
            Op::Rewrite => "pyn rebase",
            _ => "pyn pull",
        }
    }

    /// The command word of a pick, revert or rebase.
    pub fn noun(self) -> &'static str {
        match self {
            Op::Revert => "revert",
            Op::Rewrite => "rebase",
            _ => "cherry-pick",
        }
    }

    fn replays(self) -> bool {
        matches!(self, Op::Pick | Op::Revert | Op::Rewrite)
    }

    /// What the reflog calls the moves of this operation.
    fn action(self) -> &'static str {
        match self {
            Op::Rebase => "pull --rebase",
            _ => self.noun(),
        }
    }

    /// Whether the branch moves once, at the end, as after a rebase on a detached HEAD.
    fn moves_once(self) -> bool {
        matches!(self, Op::Rebase | Op::Rewrite)
    }

    /// Whether each commit made is announced as it is made.
    fn announces(self) -> bool {
        matches!(self, Op::Pick | Op::Revert)
    }
}

/// One command of a replay: a commit to apply, or an `exec` line or `break`.
pub type Move = Item;

fn move_line(item: &Move) -> String {
    match (item.cmd, item.id) {
        (Cmd::Pick, Some(id)) => id.to_hex(),
        (Cmd::Exec, _) => format!("exec {}", item.arg),
        (Cmd::Break, _) => "break".into(),
        (cmd, Some(id)) => format!("{} {}", cmd.word(), id.to_hex()),
        (cmd, None) => cmd.word().to_string(),
    }
}

fn parse_move(line: &str) -> Result<Move> {
    let line = line.trim();
    let (first, rest) = line
        .split_once(char::is_whitespace)
        .map_or((line, ""), |(w, r)| (w, r.trim()));
    match (first, rest) {
        ("", _) => bail!("the record has an empty step"),
        ("break", "") => Ok(Item::with_arg(Cmd::Break, "")),
        ("exec", line) if !line.is_empty() => Ok(Item::exec(line)),
        (hex, "") => Ok(Item::pick(id_of(hex)?)),
        (word, hex) => {
            let cmd = Cmd::from_word(word)
                .with_context(|| format!("unknown command '{word}' in the record"))?;
            Ok(Item {
                cmd,
                ..Item::pick(id_of(hex)?)
            })
        }
    }
}

/// One side of a conflicted path: a blob of the local store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Side {
    id: String,
    mode: api::FileMode,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ours: Option<Side>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    theirs: Option<Side>,
    #[serde(default)]
    exclusive: bool,
}

/// A file put aside: what it was at the tip and what the working tree held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OldStash {
    base: Side,
    stash: Side,
}

/// The part of the merge record that only a pull knows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalOp {
    op: Op,
    /// The local tip when the pull started.
    orig: String,
    /// The fetched tip.
    theirs: String,
    /// The merged tree with a placeholder for each conflicted path: what the working tree holds apart from them.
    result_tree: String,
    #[serde(default)]
    sides: BTreeMap<String, Sides>,
    /// Rebase: the tip of the replayed commits so far, the commit being replayed and those still to come.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current: Option<String>,
    #[serde(default)]
    todo: Vec<String>,
    #[serde(default)]
    total: usize,
    #[serde(default)]
    dropped: usize,
    /// Cherry-pick: add the `(cherry picked from commit ...)` line to each message.
    #[serde(default)]
    origin: bool,
    /// Rebase: stopped on `edit`, `break` or an `exec`, not on a conflict.
    #[serde(default)]
    paused: bool,
    #[serde(default)]
    no_ff: bool,
    /// The changes put aside by a pyn that kept them only here.
    #[serde(
        default,
        rename = "autostash",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    old_autostash: BTreeMap<String, OldStash>,
    /// A merge started by `pyn merge`, not by a pull.
    #[serde(default)]
    by_merge: bool,
    #[serde(default)]
    trace: Trace,
    /// What the workspace recorded at the start of files that were not at the branch's commit, and of the exclusive files
    /// this has written: an abort goes back to that, not to the commit.
    #[serde(default)]
    before: BTreeMap<String, FileState>,
}

/// What the reflogs need to know of a replay that stopped.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trace {
    /// Rebase: the commit it started on.
    #[serde(default)]
    base: String,
    /// Cherry-pick and revert: the commits made so far, each as `<id> <message>`.
    #[serde(default)]
    made: Vec<String>,
}

impl LocalOp {
    pub fn name(&self) -> &'static str {
        match self.op {
            Op::Merge if self.by_merge => "merge",
            Op::Merge => "pull",
            Op::Rebase => "rebase",
            Op::Pick => "cherry-pick",
            Op::Revert => "revert",
            Op::Rewrite => "rebase",
        }
    }

    /// The command whose `--abort` gives this up.
    pub(crate) fn command(&self) -> &'static str {
        match self.by_merge {
            true => "pyn merge",
            false => self.op.command(),
        }
    }

    /// Whether the branch counts as unmoved until this ends.
    pub fn merges(&self) -> bool {
        self.op == Op::Merge
    }

    pub fn rebases(&self) -> bool {
        self.op.moves_once()
    }

    pub fn paused(&self) -> bool {
        self.paused
    }

    pub fn how_to_end(&self) -> String {
        if self.paused {
            return "go on with `pyn rebase --continue`, or give the rebase up with `pyn rebase --abort`"
                .into();
        }
        match self.op {
            Op::Merge if self.by_merge => {
                "conclude it with `pyn commit` or give it up with `pyn merge --abort`".into()
            }
            Op::Merge => "conclude it with `pyn commit` or give it up with `pyn pull --abort`".into(),
            Op::Rebase => {
                "conclude this step with `pyn commit` (or `pyn pull --continue`), drop the commit with `pyn pull --skip`, \
                 or give the rebase up with `pyn pull --abort`"
                    .into()
            }
            Op::Pick | Op::Revert | Op::Rewrite => {
                let cmd = self.op.command();
                format!(
                    "conclude this step with `pyn commit` (or `{cmd} --continue`), drop the commit with `{cmd} --skip`, \
                     or give the {} up with `{cmd} --abort`",
                    self.name()
                )
            }
        }
    }

    pub fn header(&self) -> String {
        if self.paused {
            let stop = self
                .current
                .as_deref()
                .and_then(|l| l.split_whitespace().next())
                .filter(|w| matches!(*w, "break" | "exec"))
                .unwrap_or("edit");
            return format!(
                "You are rebasing (stopped at {stop}, {} left).\n  \
                 (use \"pyn rebase --continue\" when you are done, \"pyn rebase --abort\" to give up the rebase)\n",
                self.todo.len()
            );
        }
        match self.op {
            Op::Merge if self.by_merge => {
                "  (use \"pyn merge --abort\" to abort the merge)\n".into()
            }
            Op::Merge => "  (use \"pyn pull --abort\" to abort the merge)\n".into(),
            Op::Rebase => {
                let at = self.total.saturating_sub(self.todo.len());
                format!(
                    "You are rebasing your local commits (commit {at} of {}, {} left).\n  \
                     (use \"pyn pull --skip\" to drop this commit, \"pyn pull --abort\" to give up the rebase)\n",
                    self.total,
                    self.todo.len()
                )
            }
            Op::Pick | Op::Revert | Op::Rewrite => {
                let at = self.total.saturating_sub(self.todo.len());
                let cmd = self.op.command();
                let doing = match self.op {
                    Op::Pick => "cherry-picking",
                    Op::Revert => "reverting",
                    _ => "rebasing",
                };
                format!(
                    "You are {doing} (commit {at} of {}, {} left).\n  \
                     (use \"{cmd} --skip\" to drop this commit, \"{cmd} --abort\" to give up)\n",
                    self.total,
                    self.todo.len()
                )
            }
        }
    }
}

fn id_of(hex: &str) -> Result<ObjectId> {
    parse_id(hex)
}

pub(crate) fn flat(store: &LocalStore, commit: Option<ObjectId>) -> Result<Files> {
    let tree = store.tree_of(commit)?;
    Ok(store
        .repo()
        .flatten(tree.as_ref(), &Pathspec::default())?
        .into_iter()
        .collect())
}

fn flat_tree(store: &LocalStore, tree: &ObjectId) -> Result<Files> {
    Ok(store
        .repo()
        .flatten(Some(tree), &Pathspec::default())?
        .into_iter()
        .collect())
}

fn side(entry: Option<Entry>) -> Result<Option<Side>> {
    entry
        .map(|e| {
            Ok(Side {
                id: e.id.to_hex(),
                mode: api_mode(e.mode)?,
            })
        })
        .transpose()
}

fn name(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

pub(crate) fn write_trees(store: &LocalStore, files: &Files) -> Result<ObjectId> {
    let (tree, trees) = build_trees(files)?;
    let bodies: Vec<&[u8]> = trees.iter().map(|(_, body)| body.as_slice()).collect();
    store.repo().objects().write_all(Kind::Tree, &bodies)?;
    Ok(tree)
}

/// `files` without what a work tree never gets: local state and `.pyn` links, which stay in the commit.
fn held_back_out(files: &Files) -> Files {
    let mut work = files.clone();
    work.retain(|path, e| e.mode.is_file() && !pyn_gitwork::skip_entry(path, e.mode));
    work
}

/// Brings the working tree from `from` to `to`, with `working` bytes where given; only `force` paths may overwrite
/// uncommitted changes and `editable` ones stay writable. A file in `taken` that is carried stays as it is. Returns the
/// paths written.
pub(crate) fn materialize(
    store: &LocalStore,
    remote: &dyn Backend,
    ws: &Workspace,
    (from, to): (&Files, &Files),
    working: &BTreeMap<Vec<u8>, Vec<u8>>,
    (force, editable): (&BTreeSet<String>, &BTreeSet<String>),
    taken: &Taken,
) -> Result<BTreeSet<String>> {
    let (from, to) = (&held_back_out(from), &held_back_out(to));
    let mut keys: BTreeSet<Vec<u8>> = from
        .keys()
        .chain(to.keys())
        .filter(|k| from.get(*k) != to.get(*k))
        .cloned()
        .collect();
    keys.extend(working.keys().cloned());
    keys.extend(
        force
            .iter()
            .map(|n| n.clone().into_bytes())
            .filter(|k| from.contains_key(k) || to.contains_key(k)),
    );
    let names: Vec<String> = keys.iter().map(|k| name(k)).collect();
    let here = |kept: bool| {
        names
            .iter()
            .zip(&keys)
            .filter(move |(_, k)| to.contains_key(*k) == kept)
            .map(|(n, _)| n.as_str())
    };
    ws.check_replacing(
        names.iter().map(String::as_str),
        here(true),
        &here(false).collect(),
    )?;
    ws.check_collisions(to.keys())?;
    let mut state = ws.load_state()?;
    let mut seen = BTreeMap::new();
    let mut left = BTreeSet::new();
    let (mut blocked, mut untracked) = (Blocked::default(), BTreeSet::new());
    let index = Index::load(ws)?;
    let names_here = Names::of(ws, &state, &index)?;
    let mut newer = BTreeSet::new();
    for (n, k) in names.iter().zip(&keys) {
        let found = names_here.seen(ws, n)?;
        let known = state.get(n);
        let wanted = to.get(k).map(|e| e.id.to_hex());
        match taken
            .fate(n, wanted.as_deref())
            .filter(|_| !force.contains(n))
        {
            Some(Fate::Carried) => {
                left.insert(n.clone());
                continue;
            }
            Some(Fate::InTheWay) if found.recorded(ws, n, known)? => {
                newer.insert(n.clone());
                continue;
            }
            _ => {}
        }
        if !force.contains(n) && found.exists() && !found.recorded(ws, n, known)? {
            let target = match (working.get(k), to.get(k)) {
                (Some(bytes), Some(e)) => Some((hash_of(bytes), api_mode(e.mode)?)),
                (None, Some(e)) => Some((e.id.to_hex(), api_mode(e.mode)?)),
                (_, None) => None,
            };
            match (known, target) {
                // The record already is the target, so the edit is one of it.
                (Some(s), Some((hash, mode)))
                    if !working.contains_key(k)
                        && !s.legacy
                        && s.hash == hash
                        && !localfile::mode_differs(mode, s.file_mode) =>
                {
                    left.insert(n.clone());
                }
                (Some(_), _) => {
                    let held = Held::of(true, index.entries.contains_key(n));
                    blocked.shared.insert(n.clone(), held);
                }
                (None, Some((hash, mode))) if !found.is(mode, &hash) => {
                    untracked.insert(n.clone());
                }
                (None, Some(_)) => {}
                // Not the operation's file to remove.
                (None, None) => {
                    left.insert(n.clone());
                }
            }
        }
        seen.insert(n.clone(), found);
    }
    // A file that is here in another case has to go before one of this case can come.
    for (n, _) in
        (names.iter().zip(&keys)).filter(|(n, k)| to.contains_key(*k) && !left.contains(*n))
    {
        if let Some(old) = names_here.other(ws, n)
            && (left.contains(old) || !keys.contains(old.as_bytes()))
        {
            match state.contains_key(old) {
                true => drop(newer.insert(old.to_string())),
                false => drop(blocked.shared.insert(old.to_string(), Held::StagedNew)),
            }
        }
    }
    if !untracked.is_empty() {
        let listed = remote.list_files().unwrap_or_default();
        for path in untracked {
            let held = Held::of(false, index.entries.contains_key(&path));
            let entry = listed.iter().find(|e| e.path == path);
            match entry.filter(|e| e.mode == api::Mode::Exclusive) {
                Some(entry) => {
                    let choice = !incoming::locked_by_other(remote, entry)?;
                    blocked.exclusive.insert(path, (held, choice));
                }
                None if ws.is_ignored(&path)? => {}
                None => {
                    blocked.shared.insert(path, held);
                }
            }
        }
    }
    blocked.refuse("the operation", true)?;
    if !newer.is_empty() {
        let newer: Vec<String> = newer.into_iter().collect();
        let hint = match taken.at {
            Some(at) => format!("\n{}", taken::put_back(ws, store, at, &newer)?),
            None => String::new(),
        };
        return Err(Rejected(format!(
            "error: the operation would replace a revision that your branch does not have by one that does not build on \
             it:\n\t{}\nnothing was changed{hint}",
            newer.join("\n\t"),
        ))
        .into());
    }
    let mut written = BTreeSet::new();
    let (gone, kept) = (here(false).collect(), here(true));
    names_here.respell_folders(ws, &gone, kept);
    let mut order: Vec<(&String, &Vec<u8>)> = names.iter().zip(&keys).collect();
    order.sort_by_key(|(_, key)| to.contains_key(*key));
    order.retain(|(name, _)| !left.contains(*name));
    for (name, key) in order {
        let found = seen.get(name).unwrap_or(&Seen::NOTHING);
        let abs = ws.abs(name);
        let was_read_only = ws.has(name)
            && std::fs::symlink_metadata(&abs)
                .is_ok_and(|m| m.is_file() && m.permissions().readonly());
        match to.get(key) {
            Some(entry) => {
                let bytes = match working.get(key) {
                    Some(b) => b.clone(),
                    None => store.blob(remote, &entry.id.to_hex())?,
                };
                found.check(ws, name)?;
                set_read_only(&abs, false)?;
                ws.write_file(name, &bytes)?;
                let mode = api_mode(entry.mode)?;
                localfile::apply(&abs, name, mode)?;
                if was_read_only && !editable.contains(name) {
                    ws.lock_down(&abs)?;
                }
                let hash = hash_of(&bytes);
                match state.get_mut(name) {
                    Some(known) => {
                        if !working.contains_key(key) {
                            known.hash = hash;
                            known.legacy = false;
                            known.file_mode = mode;
                        }
                    }
                    None => {
                        state.insert(
                            name.clone(),
                            FileState {
                                revision: Some(0),
                                hash,
                                legacy: false,
                                mode: "shared".into(),
                                file_mode: mode,
                                base: None,
                                exclusive_hash: None,
                            },
                        );
                    }
                }
            }
            None => {
                incoming::remove(ws, name, found)?;
                state.remove(name);
            }
        }
        written.insert(name.clone());
    }
    ws.save_state(&state)?;
    Ok(written)
}

/// Records the revisions of the exclusive files that a rebase from `orig` to `tip` brought, as `tip` has them.
fn record_revisions(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    (orig, tip): (ObjectId, ObjectId),
) -> Result<()> {
    let (before, after) = (flat(store, Some(orig))?, flat(store, Some(tip))?);
    let mut state = ws.load_state()?;
    let brought: BTreeSet<String> = (state.iter())
        .filter(|(path, k)| {
            let now = after.get(path.as_bytes());
            taken::is_exclusive(k) && now != before.get(path.as_bytes()) && taken::is_at(k, now)
        })
        .map(|(path, _)| path.clone())
        .collect();
    if brought.is_empty() || store.standalone() {
        return Ok(());
    }
    for entry in crate::local_switch::entries_at(backend, store, &tip)? {
        if let Some(known) = state.get_mut(&entry.path)
            && brought.contains(&entry.path)
            && entry.revision > Some(0)
        {
            known.revision = entry.revision;
        }
    }
    ws.save_state(&state)
}

/// The content id and mode the workspace records of each file while `op` is stopped on a conflict; none at a pause,
/// where it records the branch's tip.
pub(crate) fn recorded_files(
    store: &LocalStore,
    op: &LocalOp,
) -> Result<Option<BTreeMap<String, (String, api::FileMode)>>> {
    if op.paused {
        return Ok(None);
    }
    let mut out = BTreeMap::new();
    for (path, entry) in flat_tree(store, &id_of(&op.result_tree)?)? {
        if !entry.mode.is_file() || pyn_gitwork::skip_entry(&path, entry.mode) {
            continue;
        }
        out.insert(name(&path), (entry.id.to_hex(), api_mode(entry.mode)?));
    }
    for (path, sides) in &op.sides {
        if let Some(ours) = &sides.ours {
            out.insert(path.clone(), (ours.id.clone(), ours.mode));
        }
    }
    Ok(Some(out))
}

/// What a stopped merge needs to be recorded: the commits it joins and the message of the merge commit.
pub struct Stop {
    pub orig: ObjectId,
    pub theirs: ObjectId,
    pub message: String,
}

fn conflict_lines(conflicts: &BTreeMap<Vec<u8>, Conflict>, kept: &[String]) -> (String, bool) {
    let mut text = String::new();
    for path in kept {
        text.push_str(&format!("Kept your version of {path}: you hold its lock\n"));
    }
    let mut exclusive = false;
    for (path, c) in conflicts {
        let path = name(path);
        text.push_str(&if c.exclusive {
            exclusive = true;
            format!("CONFLICT (exclusive): {path} is exclusive and changed on both sides\n")
        } else if c.ours.is_none() || c.theirs.is_none() {
            format!("CONFLICT (modify/delete): {path} was removed on one side and changed on the other\n")
        } else if c.working.is_some() {
            format!("CONFLICT (content): Merge conflict in {path}\n")
        } else {
            format!("CONFLICT (binary or file mode): {path} cannot be merged; the working tree has your side\n")
        });
    }
    (text, exclusive)
}

const RESOLVE: &str = "fix conflicts, stage each with `pyn add <path>` (a file you deleted is staged the same way), then run `pyn commit`";
const SIDES: &str = "hint: To keep the version of a file on one side, use `pyn checkout --ours|--theirs -- <path>`.";
const LOCKS: &str = "hint: An exclusive file needs its lock to be concluded, unless the server shares it: choose a side, then `pyn lock <path>`.";

fn sides_of(conflicts: &BTreeMap<Vec<u8>, Conflict>) -> Result<BTreeMap<String, Sides>> {
    conflicts
        .iter()
        .map(|(p, c)| {
            Ok((
                name(p),
                Sides {
                    ours: side(c.ours)?,
                    theirs: side(c.theirs)?,
                    exclusive: c.exclusive,
                },
            ))
        })
        .collect()
}

/// Writes a stopped merge or replay into the working tree and records it; the caller reports it.
#[allow(clippy::too_many_arguments)]
fn record(
    store: &LocalStore,
    backend: &dyn Backend,
    ws: &Workspace,
    branch: &str,
    disk: &Files,
    files: &Files,
    conflicts: &BTreeMap<Vec<u8>, Conflict>,
    (mut op, taken): (LocalOp, &Taken),
    message: String,
) -> Result<()> {
    let source = match op.op {
        Op::Pick | Op::Revert | Op::Rewrite => op.op.noun().to_string(),
        _ => format!("origin/{branch}"),
    };
    let working: BTreeMap<Vec<u8>, Vec<u8>> = conflicts
        .iter()
        .filter_map(|(p, c)| c.working.clone().map(|w| (p.clone(), w)))
        .collect();
    let editable: BTreeSet<String> = conflicts.keys().map(|p| name(p)).collect();
    let before = ws.load_state()?;
    let written = materialize(
        store,
        backend,
        ws,
        (disk, files),
        &working,
        (&BTreeSet::new(), &editable),
        taken,
    )?;
    for (path, known) in before {
        if taken::is_exclusive(&known) && !known.legacy && written.contains(&path) {
            op.before.entry(path).or_insert(known);
        }
    }
    let mut paths = BTreeMap::new();
    let touched = if op.paused { BTreeSet::new() } else { written };
    for path in touched.iter().chain(editable.iter()) {
        let c = conflicts.get(path.as_bytes());
        paths.insert(
            path.clone(),
            Touched {
                mode: if c.is_some_and(|c| c.exclusive) {
                    "exclusive".into()
                } else {
                    "shared".into()
                },
                conflict: c.map(|c| c.label.to_string()),
                ours: None,
                theirs: None,
                line_head: None,
                removed: false,
                written: None,
            },
        );
    }
    Index::default().save(ws)?;
    merging::save(
        ws,
        &MergeState {
            version: STATE_VERSION,
            branch: branch.to_string(),
            source,
            source_commit: op.theirs.clone(),
            target_commit: op.orig.clone(),
            message,
            no_ff: false,
            paths,
            local: Some(op),
        },
    )
}

/// Records a merge of `stop.theirs` into the local branch as in progress, conflicts marked in the working tree;
/// `by_merge` is `pyn merge` rather than a pull.
pub fn record_merge(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    branch: &str,
    stop: Stop,
    joined: &Joined,
    by_merge: bool,
) -> Result<()> {
    let result_tree = write_trees(store, &joined.files)?;
    let disk = flat(store, Some(stop.orig))?;
    let op = LocalOp {
        op: Op::Merge,
        orig: stop.orig.to_hex(),
        theirs: stop.theirs.to_hex(),
        result_tree: result_tree.to_hex(),
        sides: sides_of(&joined.conflicts)?,
        tip: None,
        current: None,
        todo: Vec::new(),
        total: 0,
        dropped: 0,
        origin: false,
        paused: false,
        no_ff: false,
        old_autostash: BTreeMap::new(),
        by_merge,
        trace: Trace::default(),
        before: elsewhere(ws, &disk)?,
    };
    let taken = Taken::find(
        (backend, ws),
        store,
        &ws.load_state()?,
        (stop.orig, &disk),
        &[stop.theirs],
        !by_merge,
    )?;
    record(
        store,
        backend,
        ws,
        branch,
        &disk,
        &joined.files,
        &joined.conflicts,
        (op, &taken),
        stop.message,
    )
}

/// The records of the files that are not as the commit with `files` has them.
fn elsewhere(ws: &Workspace, files: &Files) -> Result<BTreeMap<String, FileState>> {
    let mut state = ws.load_state()?;
    state.retain(|path, k| !k.legacy && !taken::is_at(k, files.get(path.as_bytes())));
    Ok(state)
}

/// What a merge that stopped on conflicts says; `abort` is the command that gives it up.
pub fn stopped_text(joined: &Joined, abort: &str) -> String {
    let (mut text, exclusive) = conflict_lines(&joined.conflicts, &joined.kept);
    text.push_str(&format!("Automatic merge failed; {RESOLVE}.\n{SIDES}\n"));
    if exclusive {
        text.push_str(&format!("{LOCKS}\n"));
    }
    text.push_str(&format!(
        "hint: To put everything back as it was, run `{abort}`."
    ));
    text
}

/// Leaves a merge of the local branch and the fetched commits in progress, with markers in the conflicted files.
pub fn stop_merge(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    branch: &str,
    stop: Stop,
    joined: Joined,
) -> Result<()> {
    record_merge(backend, ws, store, branch, stop, &joined, false)?;
    Err(Rejected(stopped_text(&joined, "pyn pull --abort")).into())
}

/// The local commits being replayed onto the fetched tip.
struct Run {
    op: Op,
    origin: bool,
    orig: ObjectId,
    onto: ObjectId,
    tip: ObjectId,
    todo: VecDeque<Move>,
    total: usize,
    dropped: usize,
    no_ff: bool,
    /// The commit the replay started on.
    base: ObjectId,
    /// Cherry-pick and revert: every commit made, for the reflog of the branch.
    made: Moves,
    /// The moves the reflog of `HEAD` does not have yet.
    fresh: Moves,
    /// See [`LocalOp::before`].
    before: BTreeMap<String, FileState>,
}

impl Run {
    fn new(op: Op, orig: ObjectId, onto: ObjectId, tip: ObjectId, todo: VecDeque<Move>) -> Self {
        Run {
            op,
            origin: false,
            orig,
            onto,
            tip,
            total: todo.len(),
            todo,
            dropped: 0,
            no_ff: false,
            base: tip,
            made: Moves::new(),
            fresh: Moves::new(),
            before: BTreeMap::new(),
        }
    }

    /// The record of this run stopped at `current`: on conflicts, or `paused` on `edit`, `break` or `exec`.
    fn record_of(
        &self,
        result_tree: ObjectId,
        current: &Move,
        sides: BTreeMap<String, Sides>,
        paused: bool,
    ) -> LocalOp {
        LocalOp {
            op: self.op,
            origin: self.origin,
            orig: self.orig.to_hex(),
            theirs: self.onto.to_hex(),
            result_tree: result_tree.to_hex(),
            sides,
            tip: Some(self.tip.to_hex()),
            current: Some(move_line(current)),
            todo: self.todo.iter().map(move_line).collect(),
            total: self.total,
            dropped: self.dropped,
            paused,
            no_ff: self.no_ff,
            old_autostash: BTreeMap::new(),
            by_merge: false,
            trace: Trace {
                base: self.base.to_hex(),
                made: (self.made.iter())
                    .map(|(id, why)| format!("{id} {why}"))
                    .collect(),
            },
            before: self.before.clone(),
        }
    }

    /// Notes a commit made, for the reflogs.
    fn step(&mut self, id: ObjectId, why: String) {
        if !self.op.moves_once() {
            self.made.push((id, why.clone()));
        }
        self.fresh.push((id, why));
    }

    /// Notes a commit taken as it is; those right after the start belong to it, as git skips them.
    fn pass(&mut self, id: ObjectId, cmd: Cmd) {
        let start = format!("{} (start)", self.op.action());
        match self.fresh.last_mut() {
            Some((at, why)) if cmd == Cmd::Pick && why.starts_with(&start) => *at = id,
            _ => {
                let why = format!("{}: fast-forward", self.op.action());
                self.fresh.push((id, why));
            }
        }
    }

    /// How the reflogs record the end of this run on `branch`.
    fn end(&mut self, branch: &str) -> Reason {
        let mut head = std::mem::take(&mut self.fresh);
        let mut own = std::mem::take(&mut self.made);
        if self.op.moves_once() {
            let finish = format!("{} (finish)", self.op.action());
            if branch != DETACHED {
                head.push((
                    self.tip,
                    format!("{finish}: returning to refs/heads/{branch}"),
                ));
            }
            if self.tip != self.orig {
                let line = format!("{finish}: refs/heads/{branch} onto {}", self.base);
                own.push((self.tip, line));
            }
        }
        Reason::head_only(head).with_own(self.orig, own)
    }
}

enum Replayed {
    Done(Run),
    Stopped {
        run: Run,
        current: Move,
        files: Files,
        conflicts: BTreeMap<Vec<u8>, Conflict>,
        kept: Vec<String>,
    },
    /// `edit` after its commit was made, `break`, or an `exec` line to run.
    Paused {
        run: Run,
        item: Move,
        files: Files,
    },
}

fn subject(message: &[u8]) -> String {
    crate::commit_format::subject_and_body(&String::from_utf8_lossy(message)).0
}

/// Replays the commands of `run.todo` over its tip, stopping at the first that has a conflict.
fn replay(
    store: &LocalStore,
    backend: &dyn Backend,
    ws: &Workspace,
    (who, branch): (&Signature, &str),
    mut run: Run,
) -> Result<Replayed> {
    let repo = store.repo();
    let mut judge = Judge::new(backend, run.onto);
    if !run.op.replays() {
        judge.keep_locked(ws);
    }
    let mut files = flat(store, Some(run.tip))?;
    let mut parent_tree = repo.commit(&run.tip)?.tree;
    while let Some(item) = run.todo.pop_front() {
        let cmd = item.cmd;
        match cmd {
            Cmd::Noop | Cmd::Drop | Cmd::Comment => continue,
            Cmd::Break | Cmd::Exec => return Ok(Replayed::Paused { run, item, files }),
            _ => {}
        }
        let id = item.id.context("a command without a commit")?;
        let commit = repo.commit(&id)?;
        let stops = cmd == Cmd::Edit;
        let same_parent = commit.parents.first() == Some(&run.tip);
        if run.op == Op::Rewrite
            && matches!(cmd, Cmd::Pick | Cmd::Edit)
            && same_parent
            && !run.no_ff
        {
            run.tip = id;
            run.pass(id, cmd);
            files = flat_tree(store, &commit.tree)?;
            parent_tree = commit.tree;
            if stops {
                return Ok(Replayed::Paused { run, item, files });
            }
            continue;
        }
        let parent = store.tree_of(commit.parents.first().copied())?;
        // A revert merges with the commit as the base and its parent as the incoming side.
        let (before, after) = match run.op {
            Op::Revert => (Some(commit.tree), parent),
            _ => (parent, Some(commit.tree)),
        };
        // Read before the loop below puts the commit's own changes into `files`.
        let ours_policy = files.get(POLICY_PATH.as_bytes()).map(|e| e.id);
        let theirs_policy = match &after {
            Some(tree) => repo.entry_at(tree, POLICY_PATH.as_bytes())?.map(|e| e.id),
            None => None,
        };
        judge.set_policy_files((ours_policy, theirs_policy));
        let mut sides = vec![run.tip, id];
        if run.op == Op::Revert {
            // What it brings back is as the parent has it.
            sides.extend(commit.parents.first());
        }
        judge.set_sides(sides);
        let theirs_label = format!("{} ({})", short(&id.to_hex()), subject(&commit.message));
        let (mut conflicts, mut kept) = (BTreeMap::new(), Vec::new());
        let changes = repo.diff_trees(before.as_ref(), after.as_ref(), &Pathspec::default())?;
        // Only a commit touching a name one side no longer has can meet a rename.
        let gone = (changes.iter())
            .any(|c| c.new.is_none() || c.old.is_some() && !files.contains_key(&c.path));
        let moves = if gone && ws.case_insensitive()? {
            let tree = |t: Option<ObjectId>| t.map_or(Ok(Files::new()), |t| flat_tree(store, &t));
            case_moves(&tree(before)?, &files, &tree(after)?)
        } else {
            Vec::new()
        };
        let moved: BTreeSet<&Vec<u8>> = moves.iter().flat_map(CaseMove::names).collect();
        let mut todo: Vec<(&Vec<u8>, Entries)> = Vec::new();
        for m in &moves {
            todo.push((&m.new, m.sides));
        }
        for change in changes.iter().filter(|c| !moved.contains(&c.path)) {
            let ours = files.get(&change.path).copied();
            todo.push((&change.path, (change.old, ours, change.new)));
        }
        for m in &moves {
            judge.renamed(m);
            set_entry(&mut files, &m.ours_at, None);
        }
        for (path, sides) in todo {
            let labels = ("HEAD", theirs_label.as_str());
            match store.join_path(backend, &mut judge, path, sides, true, labels)? {
                Step::Take(entry) => set_entry(&mut files, path, entry),
                Step::Kept(entry) => {
                    set_entry(&mut files, path, entry);
                    kept.push(name(path));
                }
                Step::Conflict(c) => {
                    set_entry(&mut files, path, c.placeholder);
                    conflicts.insert(path.clone(), c);
                }
            }
        }
        if cmd.melds() {
            std::fs::create_dir_all(meld_dir(ws))?;
            let head_id = run.tip;
            let head = repo.commit(&head_id)?;
            let text = meld::add(
                &meld_dir(ws),
                &String::from_utf8_lossy(&head.message),
                &String::from_utf8_lossy(&commit.message),
                cmd,
                Flag::None,
                &id,
            )?;
            if conflicts.is_empty() {
                let tree = write_trees(store, &files)?;
                let message = melded_message(ws, more_melds(&run), &text)?;
                let before = store.tree_of(head.parents.first().copied())?;
                let mut restores = restore_notes::carried(
                    store,
                    &head.extra_headers,
                    (tree, before),
                    Some(head.tree),
                )?;
                restores.extend(restore_notes::carried(
                    store,
                    &commit.extra_headers,
                    (tree, before),
                    Some(commit.tree),
                )?);
                let record = Commit {
                    tree,
                    parents: head.parents,
                    author: head.author,
                    committer: who.clone(),
                    extra_headers: restores,
                    message,
                };
                run.tip = repo
                    .objects()
                    .write(Kind::Commit, &record.encode(ALGORITHM)?)?;
                let action = format!("{} ({})", run.op.action(), cmd.word());
                run.step(run.tip, logged(&action, &record.message));
                crate::edit_base::adopt_replayed(
                    backend,
                    ws,
                    store,
                    branch,
                    &run.tip,
                    (head_id, &[head_id, id]),
                )?;
                parent_tree = tree;
                if !more_melds(&run) {
                    meld::clear(&meld_dir(ws));
                }
                continue;
            }
        }
        if !conflicts.is_empty() {
            return Ok(Replayed::Stopped {
                run,
                current: item,
                files,
                conflicts,
                kept,
            });
        }
        for path in kept {
            println!("Kept your version of {path}: you hold its lock");
        }
        let tree = write_trees(store, &files)?;
        // As in git, a rebase keeps a commit that was made empty and drops one that becomes empty.
        if tree == parent_tree && !(run.op.moves_once() && parent == Some(commit.tree)) {
            run.dropped += 1;
            if run.op.replays() {
                println!(
                    "{} changes nothing here and is dropped",
                    short(&id.to_hex())
                );
            }
            continue;
        }
        let message = if cmd == Cmd::Reword {
            crate::local_rebase::edit_message(ws, &commit.message)?
        } else {
            replayed_message(run.op, run.origin, &id, commit.message)
        };
        let restores = match run.op {
            Op::Revert => Vec::new(),
            _ => restore_notes::carried(
                store,
                &commit.extra_headers,
                (tree, Some(parent_tree)),
                Some(commit.tree),
            )?,
        };
        let under = run.tip;
        let record = Commit {
            tree,
            parents: vec![under],
            author: replayed_author(store, run.op, who, commit.author)?,
            committer: who.clone(),
            extra_headers: restores,
            message,
        };
        run.tip = repo
            .objects()
            .write(Kind::Commit, &record.encode(ALGORITHM)?)?;
        let action = match run.op.moves_once() {
            true => format!("{} ({})", run.op.action(), cmd.word()),
            false => run.op.action().to_string(),
        };
        run.step(run.tip, logged(&action, &record.message));
        crate::edit_base::adopt_replayed(backend, ws, store, branch, &run.tip, (under, &[id]))?;
        parent_tree = tree;
        if run.op.announces() {
            print_pick(branch, &run.tip, &record.message);
        }
        if stops {
            return Ok(Replayed::Paused { run, item, files });
        }
    }
    Ok(Replayed::Done(run))
}

fn meld_dir(ws: &Workspace) -> std::path::PathBuf {
    ws.dir.join("local_only").join("state").join("rebase-meld")
}

fn more_melds(run: &Run) -> bool {
    run.todo.front().is_some_and(|item| item.cmd.melds())
}

/// The message of the commit a squash chain makes now: the collected text while more members follow, then the first
/// message alone when only fixups joined it, else what the person makes of the collected text.
fn melded_message(ws: &Workspace, more: bool, text: &str) -> Result<Vec<u8>> {
    if more {
        return Ok(text.as_bytes().to_vec());
    }
    if let Ok(only) = std::fs::read(meld_dir(ws).join(meld::FIXUP)) {
        return Ok(only);
    }
    crate::local_rebase::edit_message(ws, text.as_bytes())
}

fn set_entry(files: &mut Files, path: &[u8], entry: Option<Entry>) {
    match entry {
        Some(entry) => files.insert(path.to_vec(), entry),
        None => files.remove(path),
    };
}

fn replayed_message(op: Op, origin: bool, id: &ObjectId, message: Vec<u8>) -> Vec<u8> {
    match op {
        Op::Revert => crate::local_pick::revert_message(&message, id, None),
        _ if origin => crate::local_pick::with_origin(message, id),
        _ => message,
    }
}

/// A revert is the reverting person's change; anything else keeps its author.
fn replayed_author(
    store: &LocalStore,
    op: Op,
    who: &Signature,
    original: Signature,
) -> Result<Signature> {
    if op == Op::Revert {
        author(store, who)
    } else {
        Ok(original)
    }
}

fn print_pick(branch: &str, id: &ObjectId, message: &[u8]) {
    println!("[{branch} {}] {}", short(&id.to_hex()), subject(message));
}

/// The commits a cherry-pick or revert applies on top of `tip`; `onto` is the commit whose modes the server is asked about
/// first.
pub struct Pick {
    pub op: Op,
    pub commits: Vec<ObjectId>,
    pub tip: ObjectId,
    pub onto: ObjectId,
    pub origin: bool,
}

/// Applies the commits one after the other; a conflict leaves the cherry-pick in progress.
pub fn begin_pick(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    branch: &str,
    pick: Pick,
    who: &Signature,
) -> Result<()> {
    let mut run = Run::new(
        pick.op,
        pick.tip,
        pick.onto,
        pick.tip,
        pick.commits.into_iter().map(Item::pick).collect(),
    );
    run.origin = pick.origin;
    let disk = flat(store, Some(pick.tip))?;
    run.before = elsewhere(ws, &disk)?;
    proceed(backend, ws, store, (branch, who), run, Resume::new(&disk))
}

/// Replays the local commits onto the fetched tip; a conflict leaves the rebase in progress.
pub fn begin_rebase(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    branch: &str,
    outgoing: crate::local_sync::Outgoing,
    onto: ObjectId,
    who: &Signature,
) -> Result<()> {
    for id in &outgoing.commits {
        if store.repo().commit(id)?.parents.len() > 1 {
            return Err(Rejected(format!(
                "local commit {} is a merge commit, which cannot be rebased; use `pyn pull` to merge\nnothing was changed",
                short(&id.to_hex())
            ))
            .into());
        }
    }
    let Some(&orig) = outgoing.commits.last() else {
        bail!("there are no local commits to rebase");
    };
    let mut run = Run::new(
        Op::Rebase,
        orig,
        onto,
        onto,
        outgoing.commits.into_iter().map(Item::pick).collect(),
    );
    let start = format!("{} (start): checkout {onto}", run.op.action());
    run.fresh.push((onto, start));
    let disk = flat(store, Some(orig))?;
    run.before = elsewhere(ws, &disk)?;
    proceed(backend, ws, store, (branch, who), run, Resume::new(&disk))
}

/// The commands of a `pyn rebase` over unpublished commits: replayed over `base` from the local tip `tip`;
/// `published` is the commit whose modes the server is asked about first.
pub struct Rewrite {
    pub moves: Vec<Move>,
    pub base: ObjectId,
    /// What the person called the base.
    pub start: String,
    pub tip: ObjectId,
    pub published: ObjectId,
    pub no_ff: bool,
}

/// Replays the commands over the base; a conflict leaves the rebase in progress.
pub fn begin_rewrite(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    branch: &str,
    rewrite: Rewrite,
    who: &Signature,
) -> Result<()> {
    let _ = std::fs::remove_dir_all(meld_dir(ws));
    let mut run = Run::new(
        Op::Rewrite,
        rewrite.tip,
        rewrite.published,
        rewrite.base,
        rewrite.moves.into(),
    );
    run.no_ff = rewrite.no_ff;
    let start = format!("{} (start): checkout {}", run.op.action(), rewrite.start);
    run.fresh.push((run.base, start));
    let disk = flat(store, Some(rewrite.tip))?;
    run.before = elsewhere(ws, &disk)?;
    proceed(backend, ws, store, (branch, who), run, Resume::new(&disk))
}

/// Where `proceed` starts: the files on disk, and whether to stop at the tip first (an `edit` whose conflict was
/// just resolved).
struct Resume<'a> {
    disk: &'a Files,
    halt: bool,
}

impl<'a> Resume<'a> {
    fn new(disk: &'a Files) -> Self {
        Resume { disk, halt: false }
    }
}

/// The commit message line `edit` and `break` stops report.
fn stop_line(store: &LocalStore, tip: &ObjectId) -> Result<String> {
    let commit = store.repo().commit(tip)?;
    Ok(format!(
        "{} ({})",
        short(&tip.to_hex()),
        subject(&commit.message)
    ))
}

/// Runs an `exec` line in the working tree root; a failure, or changes it leaves behind, stops the rebase.
fn run_exec(ws: &Workspace, line: &str) -> Result<()> {
    eprintln!("Executing: {line}");
    let ran = crate::workspace_lock::released(ws, || {
        std::process::Command::new("sh")
            .arg("-c")
            .arg(line)
            .current_dir(&ws.root)
            .status()
    })?;
    if !ran.is_ok_and(|s| s.success()) {
        return Err(Rejected(format!(
            "warning: execution failed: {line}\nYou can fix the problem, and then run\n\n  pyn rebase --continue\n"
        ))
        .into());
    }
    if !dirty_paths(ws)?.is_empty() || !Index::load(ws)?.entries.is_empty() {
        return Err(Rejected(format!(
            "error: execution succeeded: {line}\nbut left changes to the index and/or the working tree.\nCommit your changes, or put them back with `pyn checkout -- <path>`, and run\n\n  pyn rebase --continue\n"
        ))
        .into());
    }
    Ok(())
}

/// Carries a rebase or cherry-pick on from `run` with the files of `start` on disk: to its end, to the next
/// conflict, or to the next `edit`, `break` or failed `exec`.
fn proceed(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    (branch, who): (&str, &Signature),
    mut run: Run,
    start: Resume<'_>,
) -> Result<()> {
    let mut at = match store.tip(branch)? {
        Some(now) if run.op == Op::Rewrite => now,
        _ => run.orig,
    };
    let mut disk = start.disk.clone();
    let mut halt = start.halt;
    let pulls = run.op == Op::Rebase;
    let targets = [run.onto, run.base];
    loop {
        let replayed = if std::mem::take(&mut halt) {
            let item = Item {
                cmd: Cmd::Edit,
                ..Item::pick(run.tip)
            };
            let files = flat(store, Some(run.tip))?;
            Replayed::Paused { run, item, files }
        } else {
            replay(store, backend, ws, (who, branch), run)?
        };
        match replayed {
            Replayed::Done(mut done) => {
                let end = flat(store, Some(done.tip))?;
                let from = (done.orig, &disk);
                let state = ws.load_state()?;
                let taken = Taken::find((backend, ws), store, &state, from, &targets, pulls)?;
                materialize(
                    store,
                    backend,
                    ws,
                    (&disk, &end),
                    &BTreeMap::new(),
                    (&BTreeSet::new(), &BTreeSet::new()),
                    &taken,
                )?;
                let reason = done.end(branch);
                store.move_branch((branch, "pulling"), Expect::Id(at), &done.tip, reason)?;
                merging::clear(ws)?;
                Index::default().save(ws)?;
                let _ = std::fs::remove_dir_all(meld_dir(ws));
                if done.op == Op::Rewrite {
                    record_revisions(backend, ws, store, (done.orig, done.tip))?;
                    println!("Successfully rebased and updated refs/heads/{branch}.");
                    autostash::put_back(backend, ws, store)?;
                }
                if done.op.replays() {
                    return Ok(());
                }
                println!(
                    "Rebased {} local commit(s) onto {}{}",
                    done.total.saturating_sub(done.dropped),
                    short(&done.onto.to_hex()),
                    if done.dropped > 0 {
                        format!(" ({} became empty and was dropped)", done.dropped)
                    } else {
                        String::new()
                    }
                );
                let updated = sync::update_pulled(backend, ws, &done.onto.to_hex());
                return autostash::settle(updated, autostash::put_back(backend, ws, store));
            }
            Replayed::Stopped {
                run: stopped,
                current,
                files,
                conflicts,
                kept,
            } => {
                let cmd = stopped.op.command();
                let id = current.id.context("a stop without a commit")?;
                let commit = store.repo().commit(&id)?;
                let result_tree = write_trees(store, &files)?;
                let op = stopped.record_of(result_tree, &current, sides_of(&conflicts)?, false);
                let from = (stopped.orig, &disk);
                let state = ws.load_state()?;
                let taken = Taken::find((backend, ws), store, &state, from, &targets, pulls)?;
                let message = match std::fs::read(meld_dir(ws).join(meld::SQUASH)) {
                    Ok(text) if current.cmd.melds() => String::from_utf8_lossy(&text).into_owned(),
                    _ => String::from_utf8_lossy(&replayed_message(
                        stopped.op,
                        stopped.origin,
                        &id,
                        commit.message.clone(),
                    ))
                    .into_owned(),
                };
                let at_n = stopped.total.saturating_sub(stopped.todo.len());
                let (mut text, exclusive) = conflict_lines(&conflicts, &kept);
                text.push_str(&format!(
                    "error: could not apply {} ({}), commit {at_n} of {}\n{RESOLVE} (or `{cmd} --continue`).\n{SIDES}\n",
                    short(&id.to_hex()),
                    subject(&commit.message),
                    stopped.total
                ));
                if exclusive {
                    text.push_str(&format!("{LOCKS}\n"));
                }
                text.push_str(&format!(
                    "hint: To drop this commit, run `{cmd} --skip`; to put everything back as it was, `{cmd} --abort`."
                ));
                record(
                    store,
                    backend,
                    ws,
                    branch,
                    &disk,
                    &files,
                    &conflicts,
                    (op, &taken),
                    message,
                )?;
                store.log_head(&Reason::head_only(stopped.fresh))?;
                return Err(Rejected(text).into());
            }
            Replayed::Paused {
                run: paused,
                item,
                files,
            } => {
                run = paused;
                let result_tree = write_trees(store, &files)?;
                let op = run.record_of(result_tree, &item, BTreeMap::new(), true);
                let state = ws.load_state()?;
                let from = (run.orig, &disk);
                let taken = Taken::find((backend, ws), store, &state, from, &targets, pulls)?;
                record(
                    store,
                    backend,
                    ws,
                    branch,
                    &disk,
                    &files,
                    &BTreeMap::new(),
                    (op, &taken),
                    String::new(),
                )?;
                let reason = Reason::head_only(std::mem::take(&mut run.fresh));
                store.move_tip(branch, at, run.tip, reason)?;
                at = run.tip;
                disk = files;
                match item.cmd {
                    Cmd::Exec => {
                        run_exec(ws, &item.arg)?;
                        if let Some(now) = store.tip(branch)? {
                            run.tip = now;
                            at = now;
                            disk = flat(store, Some(now))?;
                        }
                    }
                    Cmd::Break => {
                        eprintln!("Stopped at {}", stop_line(store, &run.tip)?);
                        return Ok(());
                    }
                    _ => {
                        eprintln!("Stopped at {}", stop_line(store, &run.tip)?);
                        eprintln!(
                            "You can change files and add commits now with `pyn add` and `pyn commit`.\n\nOnce you are satisfied, run\n\n  pyn rebase --continue"
                        );
                        return Ok(());
                    }
                }
            }
        }
    }
}

fn open(ws: &Workspace) -> Result<(LocalStore, MergeState, LocalOp)> {
    let Some(mut state) = merging::load(ws)? else {
        bail!("there is no pull in progress");
    };
    let Some(op) = state.local.take() else {
        bail!(
            "the merge in progress was not made by `pyn pull`; use `pyn merge --abort` or `pyn commit`"
        );
    };
    let store = LocalStore::open(ws).context("the local store is missing")?;
    adopt_old_stash(ws, &store, &op)?;
    Ok((store, state, op))
}

/// Records the changes that an older pyn put aside as this one does, so that they come back the same way.
fn adopt_old_stash(ws: &Workspace, store: &LocalStore, op: &LocalOp) -> Result<()> {
    if op.old_autostash.is_empty() || autostash::exists(ws) {
        return Ok(());
    }
    let tip = id_of(&op.orig)?;
    let mut edited = flat(store, Some(tip))?;
    for (path, old) in &op.old_autostash {
        edited.insert(
            path.clone().into_bytes(),
            Entry {
                mode: file_mode(old.stash.mode),
                id: id_of(&old.stash.id)?,
            },
        );
    }
    autostash::adopt(ws, store, tip, &edited)
}

fn in_progress(ws: &Workspace) -> Result<Option<Op>> {
    Ok(merging::load(ws)?.and_then(|s| s.local).map(|l| l.op))
}

/// Stops a cherry-pick or revert command when none of its kind is in progress.
pub fn require_op(ws: &Workspace, op: Op) -> Result<()> {
    match in_progress(ws)? {
        Some(found) if found == op => Ok(()),
        Some(found) if found.replays() => bail!(
            "a {} is in progress, not a {}; use `{} --continue`, `--skip` or `--abort`",
            found.noun(),
            op.noun(),
            found.command()
        ),
        _ => bail!("there is no {} in progress", op.noun()),
    }
}

/// Stops a pull command while a cherry-pick or revert is in progress.
pub fn require_pull(ws: &Workspace) -> Result<()> {
    if let Some(op) = in_progress(ws)?.filter(|o| o.replays()) {
        bail!(
            "a {} is in progress, not a pull; use `{} --continue`, `--skip` or `--abort`",
            op.noun(),
            op.command()
        );
    }
    Ok(())
}

/// Records the staged resolutions as what the working tree holds.
fn adopt(ws: &Workspace, index: &Index) -> Result<()> {
    let mut state = ws.load_state()?;
    for (path, staged) in &index.entries {
        if staged.deleted {
            state.remove(path);
        } else if let Some(known) = state.get_mut(path) {
            known.hash = staged.hash.clone();
            known.legacy = false;
            known.file_mode = staged.file_mode;
        }
    }
    ws.save_state(&state)
}

/// Concludes the pull in progress with the staged resolutions: the merge commit, or the replayed commit and the rest.
pub fn finish(
    backend: &dyn Backend,
    ws: &Workspace,
    message: Option<String>,
    allow_empty: bool,
) -> Result<()> {
    autostash::ended(ws, finish_op(backend, ws, message, allow_empty))
}

/// The staged paths that are as the server's tip of the branch has them and need no lock to conclude `op`: push goes
/// through, or names a way. The server refuses a merge that only chooses between two of its own versions without the
/// lock, so in a merge a local commit must have changed the path. A replay on a branch the server lacks, and so with no
/// tip there, needs the lock that the push of such a commit will need.
fn concludes_unlocked(
    backend: &dyn Backend,
    store: &LocalStore,
    branch: &str,
    index: &Index,
    op: &LocalOp,
    heads: &[ObjectId],
) -> Result<BTreeSet<String>> {
    let api = backend.pyn_server("commit")?;
    let on = |tip: &ObjectId| store.base_on_server(api, api.branch.as_deref(), *tip);
    let mut published = store.published(branch)?;
    // As after a deletion of the branch from here.
    if published.is_none()
        && let Some(tip) = heads.first()
    {
        published = on(tip)?.1;
    }
    let Some(published) = published else {
        return Ok(BTreeSet::new());
    };
    let head = flat(store, Some(published))?;
    let mut same: BTreeSet<String> = index
        .entries
        .iter()
        .filter(|(path, staged)| match head.get(path.as_bytes()) {
            Some(entry) => {
                !staged.deleted
                    && staged.hash == entry.id.to_hex()
                    && file_mode(staged.file_mode) == entry.mode
            }
            None => staged.deleted,
        })
        .map(|(path, _)| path.clone())
        .collect();
    if op.op == Op::Merge && !same.is_empty() {
        let changed = crate::edit_base::changed_locally(store, heads)?;
        same.retain(|path| changed.contains(path));
    } else if !same.is_empty() && branch != DETACHED {
        let changed = crate::edit_base::changed_locally(store, heads)?;
        let sent = |path: &String| changed.contains(path) && head.contains_key(path.as_bytes());
        // Without the server the push is what tells.
        if same.iter().any(sent)
            && let Some(tip) = heads.first()
            && on(tip).is_ok_and(|(found, _)| found.is_none())
        {
            same.retain(|path| !sent(path));
        }
    }
    Ok(same)
}

/// Refuses to conclude `op` on the branch `local`, whose tip was `orig`, without the locks of `missing`. A file the
/// server shares needs none, unless the push is judged by what the server lacks: a branch that starts where the file is
/// exclusive, or for a merge commit the branch itself or a policy change on the default branch.
fn require_locks<'a>(
    backend: &dyn Backend,
    store: &LocalStore,
    (op, local, orig): (&LocalOp, &str, ObjectId),
    missing: impl Iterator<Item = &'a String>,
) -> Result<()> {
    let mut missing = missing.peekable();
    if missing.peek().is_none() {
        return Ok(());
    }
    let api = backend.pyn_server("commit")?;
    let tip = op.tip.as_deref().map_or(Ok(orig), id_of)?;
    let (found, base) = store.base_on_server(api, api.branch.as_deref(), tip)?;
    let has_branch = found.is_some();
    let branch = api.branch.as_deref().filter(|_| has_branch);
    let start = base.filter(|_| !has_branch && local != DETACHED);
    let begun = start.map(|at| BranchStart::at(backend, &at)).transpose()?;
    let (mut withheld, mut unlocked) = (Vec::new(), Vec::new());
    for path in missing {
        let waits = begun.as_ref().is_some_and(|u| u.withholds(path));
        let shared = has_no_lock(api, branch, path)?;
        let exclusive =
            (begun.as_ref()).is_some_and(|u| u.mode(path) == Some(api::Mode::Exclusive));
        if !waits && !shared {
            unlocked.push(format!("\t`pyn lock {path}`"));
        } else if op.merges() || !shared || exclusive {
            withheld.push(format!("\t{path}"));
        }
    }
    if !unlocked.is_empty() {
        bail!(
            "an exclusive file that both sides changed needs your lock to be concluded; take it with:\n{}\nthen commit again",
            unlocked.join("\n")
        );
    }
    if withheld.is_empty() {
        return Ok(());
    }
    let lacks = match branch {
        None => "this branch".to_string(),
        Some(branch) => {
            let changed = crate::edit_base::changed_locally(store, &[orig])?;
            if !changed.contains(POLICY_PATH) || branch != crate::branch::server_default(api)? {
                return Ok(());
            }
            format!("this branch's change of {POLICY_PATH}")
        }
    };
    let command = op.command();
    let publish = match start {
        _ if local == DETACHED => String::new(),
        Some(at) => {
            let to = api.branch.as_deref().unwrap_or(local);
            let steps = publish_start(store, (local, to), true, &at)?;
            format!(", publish the branch where it starts with {steps}, then start again")
        }
        None => ", publish the branch with `pyn push`, then start again".to_string(),
    };
    bail!(
        "the server does not have {lacks}, which decides whether an exclusive file that both sides changed needs your \
         lock to be concluded:\n{}\ngive this up with `{command} --abort`{publish}",
        withheld.join("\n")
    )
}

fn finish_op(
    backend: &dyn Backend,
    ws: &Workspace,
    message: Option<String>,
    allow_empty: bool,
) -> Result<()> {
    let (store, state, op) = open(ws)?;
    if op.paused {
        return resume(backend, ws, &store, &state, &op);
    }
    let index = Index::load(ws)?;
    merging::check_resolved(&state, &index)?;
    if matches!(op.op, Op::Rebase | Op::Rewrite) {
        refuse_unstaged(ws, op.op.command())?;
    }
    let (orig, theirs) = (id_of(&op.orig)?, id_of(&op.theirs)?);
    // A replay has made its commits up to `tip` so far.
    let heads = match op.tip.as_deref() {
        Some(tip) => vec![id_of(tip)?],
        None => vec![orig, theirs],
    };
    let unlocked = concludes_unlocked(backend, &store, &state.branch, &index, &op, &heads)?;
    let exclusive: Vec<&String> = op
        .sides
        .iter()
        .filter(|(p, s)| s.exclusive && state.paths.contains_key(*p) && !unlocked.contains(*p))
        .map(|(p, _)| p)
        .collect();
    if !exclusive.is_empty() {
        let mine = my_locks(backend)?;
        let missing = exclusive.into_iter().filter(|p| !mine.contains(*p));
        require_locks(backend, &store, (&op, &state.branch, orig), missing)?;
    }
    let at = crate::edit_base::server_commit_under(&store, &state.branch, &[orig, theirs])?;
    let landing = (state.branch.as_str(), &[orig, theirs][..]);
    crate::edit_base::refuse_local_merge(backend, ws, landing, |p| {
        state.paths.get(p).is_some_and(|t| t.conflict.is_some())
    })?;
    let mut files = flat_tree(&store, &id_of(&op.result_tree)?)?;
    let mut resolved = BTreeMap::new();
    for (path, staged) in &index.entries {
        if staged.deleted {
            files.remove(path.as_bytes());
            if state.paths.get(path).is_some_and(|t| t.conflict.is_some()) {
                resolved.insert(path.clone(), None);
            }
            continue;
        }
        let bytes = std::fs::read(staging::content_path(ws, &staged.hash))
            .with_context(|| format!("reading the staged content of {path}"))?;
        let id = store.repo().objects().write(Kind::Blob, &bytes)?;
        if state.paths.get(path).is_some_and(|t| t.conflict.is_some()) {
            resolved.insert(path.clone(), Some(id.to_hex()));
        }
        files.insert(
            path.clone().into_bytes(),
            Entry {
                mode: file_mode(staged.file_mode),
                id,
            },
        );
    }
    let tree = write_trees(&store, &files)?;
    let who = signature(backend, Some(ws))?;
    let repo = store.repo();
    match op.op {
        Op::Merge => {
            let record = Commit {
                tree,
                parents: vec![orig, theirs],
                author: author(&store, &who)?,
                committer: who,
                extra_headers: Vec::new(),
                message: clean_message(&[message.unwrap_or(state.message)]),
            };
            let tip = repo
                .objects()
                .write(Kind::Commit, &record.encode(ALGORITHM)?)?;
            crate::edit_base::record_choices(
                backend,
                ws,
                &store,
                (tip, [orig, theirs]),
                (true, at),
                &resolved,
            )?;
            let reason = Reason::new(&tip, &logged("commit (merge)", &record.message));
            store.move_branch((&state.branch, "pulling"), Expect::Id(orig), &tip, reason)?;
            adopt(ws, &index)?;
            Index::default().save(ws)?;
            merging::clear(ws)?;
            println!("Merge made by the 'ort' strategy.");
            let updated = if op.by_merge {
                // `update` would bring in server commits the branch has not merged.
                crate::local_switch::bring_to(backend, ws, &store, (Some(orig), &tip))
            } else {
                sync::update_pulled(backend, ws, &op.theirs)
            };
            autostash::settle(updated, autostash::put_back(backend, ws, &store))
        }
        Op::Rebase | Op::Pick | Op::Revert | Op::Rewrite => {
            let item = parse_move(
                op.current
                    .as_deref()
                    .context("the rebase has no current commit")?,
            )?;
            let cmd = item.cmd;
            let current = item.id.context("the rebase has no current commit")?;
            let picked = repo.commit(&current)?;
            let tip = id_of(op.tip.as_deref().context("the rebase has no tip")?)?;
            let mut run = run_of(&op, tip)?;
            if cmd.melds() {
                let head = repo.commit(&tip)?;
                let message = match message {
                    Some(m) => clean_message(&[m]),
                    None => {
                        let text = std::fs::read_to_string(meld_dir(ws).join(meld::SQUASH))
                            .context("the squash chain has no collected message")?;
                        melded_message(ws, more_melds(&run), &text)?
                    }
                };
                let parent = store.tree_of(head.parents.first().copied())?;
                let mut restores = restore_notes::carried(
                    &store,
                    &head.extra_headers,
                    (tree, parent),
                    Some(head.tree),
                )?;
                restores.extend(restore_notes::carried(
                    &store,
                    &picked.extra_headers,
                    (tree, parent),
                    Some(picked.tree),
                )?);
                let record = Commit {
                    tree,
                    parents: head.parents,
                    author: head.author,
                    committer: who.clone(),
                    extra_headers: restores,
                    message,
                };
                run.tip = repo
                    .objects()
                    .write(Kind::Commit, &record.encode(ALGORITHM)?)?;
                run.step(run.tip, logged("rebase (continue)", &record.message));
            } else if !allow_empty && tree == repo.commit(&tip)?.tree {
                run.dropped += 1;
            } else {
                let message = match message {
                    Some(m) => clean_message(&[m]),
                    None if cmd == Cmd::Reword => {
                        crate::local_rebase::edit_message(ws, &picked.message)?
                    }
                    None => replayed_message(op.op, op.origin, &current, picked.message),
                };
                // A revert undoes the restore, so it carries nothing of it.
                let was = (op.op != Op::Revert).then_some(picked.tree);
                let parent = Some(repo.commit(&tip)?.tree);
                let restores = match was {
                    Some(_) => {
                        restore_notes::carried(&store, &picked.extra_headers, (tree, parent), was)?
                    }
                    None => Vec::new(),
                };
                let record = Commit {
                    tree,
                    parents: vec![tip],
                    author: replayed_author(&store, op.op, &who, picked.author)?,
                    committer: who.clone(),
                    extra_headers: restores,
                    message,
                };
                run.tip = repo
                    .objects()
                    .write(Kind::Commit, &record.encode(ALGORITHM)?)?;
                let action = match op.op {
                    Op::Pick => "commit (cherry-pick)",
                    Op::Revert => "commit",
                    Op::Rebase => "pull --rebase (continue)",
                    _ => "rebase (continue)",
                };
                run.step(run.tip, logged(action, &record.message));
                if op.op.announces() {
                    print_pick(&state.branch, &run.tip, &record.message);
                }
            }
            crate::edit_base::adopt_replayed(
                backend,
                ws,
                &store,
                &state.branch,
                &run.tip,
                (tip, &[tip, current]),
            )?;
            crate::edit_base::record_choices(
                backend,
                ws,
                &store,
                (run.tip, [tip, current]),
                (false, at),
                &resolved,
            )?;
            // Last: until here a failure leaves the squash chain to be continued.
            if cmd.melds() && !more_melds(&run) {
                let _ = std::fs::remove_dir_all(meld_dir(ws));
            }
            adopt(ws, &index)?;
            let mut start = Resume::new(&files);
            start.halt = cmd == Cmd::Edit;
            proceed(backend, ws, &store, (&state.branch, &who), run, start)
        }
    }
}

/// The run a record describes, continued from `tip`.
fn run_of(op: &LocalOp, tip: ObjectId) -> Result<Run> {
    let todo: VecDeque<Move> = op
        .todo
        .iter()
        .map(|t| parse_move(t))
        .collect::<Result<_>>()?;
    Ok(Run {
        op: op.op,
        origin: op.origin,
        orig: id_of(&op.orig)?,
        onto: id_of(&op.theirs)?,
        tip,
        todo,
        total: op.total,
        dropped: op.dropped,
        no_ff: op.no_ff,
        base: id_of(&op.trace.base).unwrap_or(tip),
        made: (op.trace.made.iter())
            .filter_map(|line| line.split_once(' '))
            .map(|(id, why)| Ok((id_of(id)?, why.to_string())))
            .collect::<Result<_>>()?,
        fresh: Moves::new(),
        before: op.before.clone(),
    })
}

/// Puts every uncommitted change back to what the tip holds.
fn discard_changes(
    store: &LocalStore,
    backend: &dyn Backend,
    ws: &Workspace,
    tip: ObjectId,
) -> Result<Files> {
    let files = flat(store, Some(tip))?;
    let dirty: BTreeSet<String> = dirty_paths(ws)?.into_iter().collect();
    let mut recorded = files.clone();
    for (path, known) in elsewhere(ws, &files)? {
        recorded.insert(path.into_bytes(), taken::entry_of(&known)?);
    }
    materialize(
        store,
        backend,
        ws,
        (&recorded, &recorded),
        &BTreeMap::new(),
        (&dirty, &BTreeSet::new()),
        &Taken::default(),
    )?;
    Index::default().save(ws)?;
    Ok(files)
}

/// Stops a rebase from going on over edits that are not staged.
fn refuse_unstaged(ws: &Workspace, command: &str) -> Result<()> {
    let edited: Vec<String> = autostash::unstaged(ws)?.into_iter().collect();
    if edited.is_empty() {
        return Ok(());
    }
    Err(Rejected(format!(
        "error: you have uncommitted changes that are not staged:\n\t{}\n\
         stage them with `pyn add`, or put them back with `pyn checkout -- <path>`, then run `{command} --continue`",
        edited.join("\n\t")
    ))
    .into())
}

/// `--continue` on a stop at `edit`, `break` or `exec`: the commits made since are kept and the rest is replayed.
fn resume(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    state: &MergeState,
    op: &LocalOp,
) -> Result<()> {
    if !Index::load(ws)?.entries.is_empty() {
        bail!(
            "you have staged changes in your working tree; commit them with `pyn commit`, or take them out with `pyn restore --staged`, then run `pyn rebase --continue` again"
        );
    }
    refuse_unstaged(ws, op.op.command())?;
    let tip = store
        .tip(&state.branch)?
        .context("the rebase has no branch tip")?;
    let disk = flat(store, Some(tip))?;
    let who = signature(backend, Some(ws))?;
    proceed(
        backend,
        ws,
        store,
        (&state.branch, &who),
        run_of(op, tip)?,
        Resume::new(&disk),
    )
}

/// Drops the commit a rebase stopped on and goes on with the next; at an `edit`, `break` or `exec` stop it only
/// puts the uncommitted changes back.
pub fn skip(backend: &dyn Backend, ws: &Workspace) -> Result<()> {
    autostash::ended(ws, skip_op(backend, ws))
}

fn skip_op(backend: &dyn Backend, ws: &Workspace) -> Result<()> {
    let (store, state, op) = open(ws)?;
    if op.op == Op::Merge {
        bail!("`--skip` drops a commit of a rebase or cherry-pick; there is none in progress");
    }
    let who = signature(backend, Some(ws))?;
    if op.paused {
        let tip = store
            .tip(&state.branch)?
            .context("the rebase has no branch tip")?;
        let back = discard_changes(&store, backend, ws, tip)?;
        return proceed(
            backend,
            ws,
            &store,
            (&state.branch, &who),
            run_of(&op, tip)?,
            Resume::new(&back),
        );
    }
    let tip = id_of(op.tip.as_deref().context("the rebase has no tip")?)?;
    if let Some(line) = op.current.as_deref()
        && parse_move(line)?.cmd.melds()
    {
        meld::drop_last(&meld_dir(ws));
    }
    let mut disk = flat_tree(&store, &id_of(&op.result_tree)?)?;
    let back = flat(&store, Some(tip))?;
    let mut touched: BTreeSet<String> = state.paths.keys().cloned().collect();
    let mut to = back.clone();
    let orig = flat(&store, Some(id_of(&op.orig)?))?;
    let records = as_before(ws, &op, (&mut disk, &mut to), &orig, &mut touched)?;
    materialize(
        &store,
        backend,
        ws,
        (&disk, &to),
        &BTreeMap::new(),
        (&touched, &BTreeSet::new()),
        &Taken::default(),
    )?;
    put_records(ws, records)?;
    let mut index = Index::load(ws)?;
    index.entries.retain(|p, _| !touched.contains(p));
    index.save(ws)?;
    let mut run = run_of(&op, tip)?;
    run.dropped += 1;
    proceed(
        backend,
        ws,
        &store,
        (&state.branch, &who),
        run,
        Resume::new(&back),
    )
}

/// Makes `back`, the files an operation goes back to, and `disk`, what it left, tell the truth about the files that are
/// not at a commit: one that was elsewhere at the start goes back there, one brought in since stays. Returns the records
/// that go with them.
fn as_before(
    ws: &Workspace,
    op: &LocalOp,
    (disk, back): (&mut Files, &mut Files),
    orig: &Files,
    touched: &mut BTreeSet<String>,
) -> Result<BTreeMap<String, FileState>> {
    let mut records = BTreeMap::new();
    let mut state = ws.load_state()?;
    for (path, was) in &op.before {
        let now = state.remove(path);
        let key = path.as_bytes();
        if let Some(now) = now.filter(|k| k.revision != was.revision) {
            let entry = taken::entry_of(&now)?;
            disk.insert(key.to_vec(), entry);
            back.insert(key.to_vec(), entry);
            touched.remove(path);
            records.insert(path.clone(), now);
        } else if back.get(key) == orig.get(key) {
            back.insert(key.to_vec(), taken::entry_of(was)?);
            if !touched.contains(path) {
                disk.insert(key.to_vec(), taken::entry_of(was)?);
            }
            records.insert(path.clone(), was.clone());
        }
    }
    for (path, known) in state {
        let key = path.as_bytes();
        // What the operation itself creates is recorded at no revision.
        let brought = match touched.contains(&path) {
            true => {
                taken::is_exclusive(&known) && known.revision > Some(0) && !orig.contains_key(key)
            }
            false => !known.legacy && !taken::is_at(&known, disk.get(key)),
        };
        if brought {
            let entry = taken::entry_of(&known)?;
            disk.insert(key.to_vec(), entry);
            back.insert(key.to_vec(), entry);
            touched.remove(&path);
            records.insert(path, known);
        }
    }
    Ok(records)
}

fn put_records(ws: &Workspace, records: BTreeMap<String, FileState>) -> Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    let mut state = ws.load_state()?;
    state.extend(records);
    ws.save_state(&state)
}

/// Gives the pull up: the working tree is what it was, and nothing in the local store or on the server changed.
pub fn abort(backend: &dyn Backend, ws: &Workspace) -> Result<()> {
    autostash::ended(ws, abort_op(backend, ws))
}

fn abort_op(backend: &dyn Backend, ws: &Workspace) -> Result<()> {
    let (store, state, op) = open(ws)?;
    let orig = id_of(&op.orig)?;
    let at = store.tip(&state.branch)?;
    let orig_files = flat(&store, Some(orig))?;
    let mut back = orig_files.clone();
    let mut touched: BTreeSet<String> = state.paths.keys().cloned().collect();
    let rebase = matches!(op.op, Op::Rebase | Op::Rewrite);
    let mut disk = if op.paused {
        flat(&store, at)?
    } else {
        flat_tree(&store, &id_of(&op.result_tree)?)?
    };
    let merged = disk.clone();
    let records = as_before(ws, &op, (&mut disk, &mut back), &orig_files, &mut touched)?;
    if !rebase {
        merging::refuse_edits_after(ws, &state, |path, _| {
            [merged.get(path.as_bytes()), back.get(path.as_bytes())]
                .into_iter()
                .flatten()
                .map(|e| {
                    Ok(merging::Version {
                        content: e.id.to_hex(),
                        file_mode: api_mode(e.mode)?,
                    })
                })
                .collect()
        })?;
    }
    if rebase {
        // The rebase started clean, so whatever changed since goes with it.
        touched.extend(autostash::unstaged(ws)?);
        touched.extend(Index::load(ws)?.entries.into_keys());
    }
    // A file the workspace does not record is not the operation's to overwrite.
    let known = ws.load_state()?;
    let mut force: BTreeSet<String> = touched
        .iter()
        .filter(|p| known.contains_key(*p) || !ws.has(p))
        .cloned()
        .collect();
    force.extend(written_by_the_operation(
        &store,
        backend,
        ws,
        (&disk, &back),
    )?);
    materialize(
        &store,
        backend,
        ws,
        (&disk, &back),
        &BTreeMap::new(),
        (&force, &BTreeSet::new()),
        &Taken::default(),
    )?;
    put_records(ws, records)?;
    let mut index = Index::load(ws)?;
    if rebase {
        index = Index::default();
    } else {
        index.entries.retain(|p, _| !touched.contains(p));
    }
    index.save(ws)?;
    let why = match op.op {
        Op::Rebase | Op::Rewrite => {
            let to = match state.branch.as_str() {
                DETACHED => orig.to_hex(),
                branch => format!("refs/heads/{branch}"),
            };
            format!("{} (abort): returning to {to}", op.op.action())
        }
        Op::Merge => "reset: moving to HEAD".into(),
        Op::Pick | Op::Revert => format!("reset: moving to {orig}"),
    };
    let back = Reason::head_only(vec![(orig, why)]);
    match at {
        Some(now) if op.op == Op::Rewrite => store.move_tip(&state.branch, now, orig, back)?,
        _ => store.log_head(&back)?,
    }
    merging::clear(ws)?;
    let _ = std::fs::remove_dir_all(meld_dir(ws));
    println!(
        "The {} was given up; your branch is back at {}",
        op.name(),
        short(&op.orig)
    );
    autostash::put_back(backend, ws, &store)
}

/// Paths whose file holds the bytes of either side of an abort: an operation cut off while writing files leaves some
/// that its state does not record, and overwriting what it wrote loses nothing.
fn written_by_the_operation(
    store: &LocalStore,
    backend: &dyn Backend,
    ws: &Workspace,
    (disk, back): (&Files, &Files),
) -> Result<BTreeSet<String>> {
    let mut own = BTreeSet::new();
    for key in disk.keys().chain(back.keys()) {
        let path = name(key);
        let abs = ws.abs(&path);
        if !ws.has(&path) || !std::fs::symlink_metadata(&abs).is_ok_and(|m| m.is_file()) {
            continue;
        }
        let (_, bytes) = localfile::read(&abs)?;
        for entry in [disk.get(key), back.get(key)].into_iter().flatten() {
            if store.blob(backend, &entry.id.to_hex())? == bytes {
                own.insert(path.clone());
                break;
            }
        }
    }
    Ok(own)
}

/// Forgets the rebase in progress: the branch stays where the replay left it and the files are not touched.
pub fn quit(ws: &Workspace) -> Result<()> {
    autostash::ended(ws, quit_op(ws))
}

fn quit_op(ws: &Workspace) -> Result<()> {
    let (store, state, op) = open(ws)?;
    let at = store
        .tip(&state.branch)?
        .context("the rebase has no branch tip")?;
    let orig = id_of(&op.orig)?;
    store.log_quit(&state.branch, orig, at)?;
    merging::clear(ws)?;
    let _ = std::fs::remove_dir_all(meld_dir(ws));
    println!(
        "The rebase was forgotten; branch '{}' stays at {} (it was at {} before the rebase)",
        state.branch,
        short(&at.to_hex()),
        short(&op.orig)
    );
    autostash::keep(ws, &store)
}

/// Lets `edit` change the commands still to do; the numbering follows the new count.
pub fn edit_todo(
    ws: &Workspace,
    edit: impl FnOnce(&str, &[Move]) -> Result<Vec<Move>>,
) -> Result<()> {
    let (_, mut state, mut op) = open(ws)?;
    let todo: Vec<Move> = op
        .todo
        .iter()
        .map(|t| parse_move(t))
        .collect::<Result<_>>()?;
    let edited = edit(&state.branch, &todo)?;
    op.total = op.total.saturating_sub(op.todo.len()) + edited.len();
    op.todo = edited.iter().map(move_line).collect();
    state.local = Some(op);
    merging::save(ws, &state)
}

/// Takes one side of a conflicted path into the working tree, as `pyn checkout --ours|--theirs -- <path>`; in a
/// rebase `--ours` is the fetched side and `--theirs` the commit being replayed.
pub fn take_side(
    backend: &dyn Backend,
    ws: &Workspace,
    theirs: bool,
    paths: &[String],
) -> Result<()> {
    let (store, state, op) = open(ws)?;
    for path in paths {
        if !state.paths.get(path).is_some_and(|t| t.conflict.is_some()) {
            bail!("{path} is not unmerged");
        }
        let sides = op
            .sides
            .get(path)
            .context("the pull recorded no sides of this path")?;
        let Some(side) = (if theirs { &sides.theirs } else { &sides.ours }) else {
            bail!("{path} does not exist on that side of the merge");
        };
        let bytes = store.blob(backend, &side.id)?;
        let abs = ws.dest(path)?;
        set_read_only(&abs, false)?;
        ws.write_file(path, &bytes)?;
        localfile::apply(&abs, path, side.mode)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_record_round_trips_through_toml() {
        let mut sides = BTreeMap::new();
        sides.insert(
            "Content/m.umap".to_string(),
            Sides {
                ours: Some(Side {
                    id: "ab".repeat(32),
                    mode: api::FileMode::Regular,
                }),
                theirs: None,
                exclusive: true,
            },
        );
        let op = LocalOp {
            op: Op::Rebase,
            orig: "cd".repeat(32),
            theirs: "ef".repeat(32),
            result_tree: "01".repeat(32),
            sides,
            tip: Some("23".repeat(32)),
            current: Some("45".repeat(32)),
            todo: vec!["67".repeat(32)],
            total: 3,
            dropped: 1,
            origin: false,
            paused: false,
            no_ff: false,
            old_autostash: BTreeMap::new(),
            by_merge: false,
            trace: Trace::default(),
            before: BTreeMap::new(),
        };
        let state = MergeState {
            version: STATE_VERSION,
            branch: "main".into(),
            source: "origin/main".into(),
            source_commit: op.theirs.clone(),
            target_commit: op.orig.clone(),
            message: "m".into(),
            no_ff: false,
            paths: BTreeMap::new(),
            local: Some(op.clone()),
        };
        let back: MergeState = toml::from_str(&toml::to_string_pretty(&state).unwrap()).unwrap();
        assert_eq!(back.local, Some(op));
    }

    #[test]
    fn a_step_is_a_bare_id_for_a_pick_and_a_word_and_id_otherwise() {
        let id = ObjectId::from_hex(pyn_object::Algorithm::Sha256, &"ab".repeat(32)).unwrap();
        for cmd in [Cmd::Pick, Cmd::Reword, Cmd::Squash, Cmd::Fixup, Cmd::Edit] {
            let item = Item {
                cmd,
                ..Item::pick(id)
            };
            let back = parse_move(&move_line(&item)).unwrap();
            assert_eq!((back.cmd, back.id), (cmd, Some(id)));
        }
        assert_eq!(move_line(&Item::pick(id)), id.to_hex());
        let exec = parse_move("exec make -j4 && echo done").unwrap();
        assert_eq!(
            (exec.cmd, exec.arg.as_str()),
            (Cmd::Exec, "make -j4 && echo done")
        );
        assert_eq!(move_line(&exec), "exec make -j4 && echo done");
        assert_eq!(parse_move("break").unwrap().cmd, Cmd::Break);
        assert!(parse_move("").is_err());
        assert!(parse_move("exec").is_err());
        assert!(parse_move(&format!("nope {id}")).is_err());
    }

    #[test]
    fn the_header_counts_the_commits_of_a_rebase() {
        let op = LocalOp {
            op: Op::Rebase,
            orig: String::new(),
            theirs: String::new(),
            result_tree: String::new(),
            sides: BTreeMap::new(),
            tip: None,
            current: None,
            todo: vec!["a".into()],
            total: 3,
            dropped: 0,
            origin: false,
            paused: false,
            no_ff: false,
            old_autostash: BTreeMap::new(),
            by_merge: false,
            trace: Trace::default(),
            before: BTreeMap::new(),
        };
        assert!(op.header().contains("commit 2 of 3, 1 left"));
    }

    #[test]
    fn a_state_file_with_more_steps_left_than_in_total_still_has_a_header() {
        let op = LocalOp {
            op: Op::Pick,
            orig: String::new(),
            theirs: String::new(),
            result_tree: String::new(),
            sides: BTreeMap::new(),
            tip: None,
            current: None,
            todo: vec!["a".into(), "b".into()],
            total: 1,
            dropped: 0,
            origin: false,
            paused: false,
            no_ff: false,
            old_autostash: BTreeMap::new(),
            by_merge: false,
            trace: Trace::default(),
            before: BTreeMap::new(),
        };
        assert!(op.header().contains("commit 0 of 1, 2 left"));
        let rebase = LocalOp {
            op: Op::Rebase,
            ..op
        };
        assert!(rebase.header().contains("commit 0 of 1, 2 left"));
    }
}
