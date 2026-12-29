//! `fetch`, `pull` and `push` of a workspace with `local_store` on (docs/concepts/commits.md): commits and trees travel
//! git-encoded, every id is verified by hashing, and a push is accepted or refused as a whole.

use std::cmp::Reverse;
use std::collections::hash_map::Entry as HashEntry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use pyn_git::Expect;
use pyn_gitwork::{Entry, Pathspec};
use pyn_merge::{Outcome, merge_text, render_markers};
use pyn_object::{
    Commit, FileMode, Kind, ObjectId, Presence, RESTORED_FROM, hash_object, parse_tree,
};
use pyn_proto as api;

use crate::backend::Backend;
use crate::branch;
use crate::client::Api;
use crate::client::{ApiError, HttpError};
use crate::forwarded;
use crate::git_home::ServerPush;
use crate::incoming::{Plan, Request, Seen};
use crate::lines::Lines;
use crate::local_branch_merge::unfiled_policy;
use crate::local_branches::{DETACHED, deleted_refs};
use crate::local_commit::signature;
use crate::local_merge::{self, Control};
use crate::local_refs::Reason;
use crate::local_store::{ALGORITHM, Files, LocalStore, Trees, build_trees, parse_id};
use crate::local_switch::newest_known;
use crate::lock_view::LockView;
use crate::lockcheck::{Gap, Locks};
use crate::paging::Pager;
use crate::policy::{POLICY_PATH, Policy};
use crate::push_tags::Ref;
use crate::route::route;
use crate::snapshot::{self, short};
use crate::staging::Index;
use crate::stranded;
use crate::transport::Method;
use crate::workspace::{Workspace, hash_of, set_read_only};
use crate::{autostash, localfile, merging, packed, sync, transfer};
use pyn_pack::FrameKind;

/// A refusal reported the way git reports one: the message, then exit status 1.
#[derive(Debug)]
pub struct Rejected(pub String);

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Rejected {}

/// A refusal that git ends with status 1 but that keeps pyn's `fatal:` wording.
#[derive(Debug)]
pub struct Declined(pub String);

impl std::fmt::Display for Declined {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Declined {}

/// A push the server refused over a lock: reported like `Rejected`, with the exit status of the other lock refusals.
#[derive(Debug)]
pub struct LockRejected(pub String);

impl std::fmt::Display for LockRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LockRejected {}

/// The fetched branches, and the commit whose files a fetch for a pull listed.
type FetchedPinned = (Vec<(String, Fetched)>, Option<Pinned>);

/// Blobs of a packed fetch written to the store together, and the most bytes of them held before they are.
const BLOB_BATCH: usize = 256;
const BLOB_BATCH_BYTES: usize = 32 << 20;

/// Each fetched branch and its head on the server.
pub(crate) type Heads = BTreeMap<String, Option<String>>;

/// What a packed fetch told besides its objects: the branch heads, the commit whose blobs it sent, and that commit's
/// files when they were asked for.
pub(crate) struct PackedFetch {
    pub heads: Heads,
    pub blobs_at: Option<String>,
    pub files: Option<Vec<api::FileEntry>>,
}

/// A commit whose small blobs are in the store, with its files as the server lists them.
pub(crate) struct Pinned {
    pub commit: ObjectId,
    pub files: Vec<api::FileEntry>,
}

pub struct Fetched {
    pub previous: Option<ObjectId>,
    pub head: Option<ObjectId>,
}

/// Local commits the server lacks, oldest first, and the commit they build on.
pub struct Outgoing {
    pub commits: Vec<ObjectId>,
    pub base: Option<ObjectId>,
    /// `commits` and the side commits their merges bring in that the server lacks, parents first.
    pub order: Vec<ObjectId>,
}

fn tracking_ref(branch: &str) -> String {
    format!("refs/remotes/origin/{branch}")
}

/// What one outgoing commit changes or deletes, `(path, removes)`, and the files of its second parent.
pub(crate) struct Written {
    pub(crate) commit: ObjectId,
    pub(crate) side: bool,
    pub(crate) paths: Vec<(String, bool)>,
    /// The blob each written (not removed) path gets.
    pub(crate) blobs: HashMap<String, ObjectId>,
    pub(crate) merged: HashSet<String>,
}

fn fold_keys<'a>(paths: impl IntoIterator<Item = &'a Vec<u8>>) -> HashSet<String> {
    paths
        .into_iter()
        .map(|p| pyn_object::fold_key(&String::from_utf8_lossy(p)))
        .collect()
}

pub(crate) fn local_ref(branch: &str) -> String {
    format!("refs/heads/{branch}")
}

fn decode(data: &str, what: &str) -> Result<Vec<u8>> {
    STANDARD
        .decode(data)
        .with_context(|| format!("{what} from the server is not valid base64"))
}

/// The body of an object the server sent, only if it hashes to the id it came with.
pub(crate) fn verified(kind: Kind, id: &str, data: &str) -> Result<(ObjectId, Vec<u8>)> {
    let wanted = parse_id(id)?;
    let body = decode(data, &format!("{} {id}", kind.name()))?;
    if hash_object(ALGORITHM, kind, &body)? != wanted {
        bail!(
            "{} {id} does not match its content; the server's answer is refused and nothing was stored",
            kind.name()
        );
    }
    Ok((wanted, body))
}

pub(crate) fn api_mode(mode: FileMode) -> Result<api::FileMode> {
    Ok(match mode {
        FileMode::Regular => api::FileMode::Regular,
        FileMode::Executable => api::FileMode::Executable,
        FileMode::Symlink => api::FileMode::Symlink,
        _ => bail!("a submodule entry cannot be handled"),
    })
}

fn encode(id: &ObjectId, body: &[u8]) -> api::PushObject {
    api::PushObject {
        id: id.to_hex(),
        data: STANDARD.encode(body),
    }
}

impl LocalStore {
    /// Every commit reachable from `from`, itself included.
    pub(crate) fn ancestors(&self, from: Option<ObjectId>) -> Result<HashSet<ObjectId>> {
        self.reach(from.into_iter().collect())
    }

    pub(crate) fn reach(&self, from: Vec<ObjectId>) -> Result<HashSet<ObjectId>> {
        let mut known = HashSet::new();
        let mut queue = from;
        while let Some(id) = queue.pop() {
            if known.insert(id) {
                queue.extend(self.repo().commit(&id)?.parents);
            }
        }
        Ok(known)
    }

    /// Whether `target` is reachable from `from`; stops at the first sight of it, so a fast-forward reads only what is new.
    pub(crate) fn reaches(&self, from: ObjectId, target: &ObjectId) -> Result<bool> {
        let (mut known, mut queue) = (HashSet::new(), vec![from]);
        while let Some(id) = queue.pop() {
            if id == *target {
                return Ok(true);
            }
            if known.insert(id) {
                queue.extend(self.repo().commit(&id)?.parents);
            }
        }
        Ok(false)
    }

    pub(crate) fn tree_of(&self, commit: Option<ObjectId>) -> Result<Option<ObjectId>> {
        Ok(match commit {
            Some(id) => Some(self.repo().commit(&id)?.tree),
            None => None,
        })
    }

    /// The first-parent chain of local commits the server lacks, `None` if none; a merge may only merge in commits
    /// the server has.
    pub fn outgoing(&self, branch: &str) -> Result<Option<Outgoing>> {
        self.outgoing_to(self.tip(branch)?, self.published(branch)?)
    }

    /// Like `outgoing`, for a tip and the server's tip of the branch it goes to.
    pub fn outgoing_to(
        &self,
        tip: Option<ObjectId>,
        published: Option<ObjectId>,
    ) -> Result<Option<Outgoing>> {
        self.outgoing_with(tip, published, || false)
    }

    /// Like `outgoing_to`; where `takes_sides` says the server accepts them, unpushed merged commits go along.
    pub(crate) fn outgoing_with(
        &self,
        tip: Option<ObjectId>,
        published: Option<ObjectId>,
        takes_sides: impl FnOnce() -> bool,
    ) -> Result<Option<Outgoing>> {
        let known = self.ancestors(published)?;
        let Some(mut outgoing) = self.first_parents(tip, &known)? else {
            return Ok(None);
        };
        let mut stored = self.on_server()?;
        stored.extend(known.iter().copied());
        let mut missing = None;
        for id in outgoing.commits.iter().rev() {
            let parents = self.repo().commit(id)?.parents;
            if let Some(local) = parents.iter().skip(1).find(|p| !stored.contains(p)) {
                missing = Some((*id, *local));
                break;
            }
        }
        let Some((id, local)) = missing else {
            return Ok(Some(outgoing));
        };
        if !takes_sides() {
            let holds = self
                .heads()?
                .into_iter()
                .find(|(_, tip)| *tip == local)
                .map_or("<branch>".to_string(), |(name, _)| name);
            bail!(
                "merge commit {} merges {}, which the server does not have; push that history first \
                 (`pyn push origin {holds}`)",
                short(&id.to_hex()),
                short(&local.to_hex())
            );
        }
        outgoing.order = self.parents_first(&outgoing.commits, &stored, &known)?;
        Ok(Some(outgoing))
    }

    /// The `line` commits and every commit they merge that is not `stored`, each after its parents.
    fn parents_first(
        &self,
        line: &[ObjectId],
        stored: &HashSet<ObjectId>,
        known: &HashSet<ObjectId>,
    ) -> Result<Vec<ObjectId>> {
        let on_line: HashSet<&ObjectId> = line.iter().collect();
        let (mut order, mut seen) = (Vec::new(), HashSet::new());
        let mut stack: Vec<(ObjectId, bool)> =
            line.last().map(|id| (*id, false)).into_iter().collect();
        while let Some((id, done)) = stack.pop() {
            if done {
                order.push(id);
                continue;
            }
            if !seen.insert(id) {
                continue;
            }
            stack.push((id, true));
            for parent in self.repo().commit(&id)?.parents.into_iter().rev() {
                let send = on_line.contains(&parent) || !stored.contains(&parent);
                if send && !known.contains(&parent) {
                    stack.push((parent, false));
                }
            }
        }
        Ok(order)
    }

    /// The first-parent chain from `tip` down to the first `known` commit, whatever it merges.
    fn first_parents(
        &self,
        tip: Option<ObjectId>,
        known: &HashSet<ObjectId>,
    ) -> Result<Option<Outgoing>> {
        let (mut commits, mut at, mut base) = (Vec::new(), tip, None);
        while let Some(id) = at {
            if known.contains(&id) {
                base = Some(id);
                break;
            }
            commits.push(id);
            at = self.repo().commit(&id)?.parents.first().copied();
        }
        commits.reverse();
        Ok((!commits.is_empty()).then(|| Outgoing {
            order: commits.clone(),
            commits,
            base,
        }))
    }

    /// The fetched `branch` as the server has it now, and its commit that a push of `tip` to it builds on: the branch's
    /// tip as last fetched, or where it was made again without it; for a branch the server lacks, new or deleted there,
    /// its newest commit on the first-parent line.
    pub(crate) fn base_on_server(
        &self,
        api: &Api,
        branch: Option<&str>,
        tip: ObjectId,
    ) -> Result<(Option<api::Branch>, Option<ObjectId>)> {
        let fetched = match branch {
            Some(branch) => self.remote_tip(branch)?,
            None => None,
        };
        // A deletion made elsewhere leaves the remote-tracking ref.
        if let (Some(branch), Some(at)) = (branch, fetched)
            && let Some(found) = branch::find(api, branch)?
        {
            let now = found.commit.as_deref().map(parse_id).transpose()?;
            // Made again at a commit without the fetched ones, which a push moves forward from there.
            let at = match now {
                Some(now) if self.has(&now)? && !self.reaches(now, &at)? => now,
                _ => at,
            };
            return Ok((Some(found), Some(at)));
        }
        let start = match self.first_parents(Some(tip), &self.on_server()?)? {
            None => Some(tip),
            Some(line) => line.base,
        };
        Ok((None, start))
    }

    /// Keeps `at`, which no branch of the server leads to any more, as one of the commits the server holds.
    fn keep_deleted(&self, at: &ObjectId) -> Result<()> {
        match deleted_refs()? {
            Some(deleted) => self.put_quietly(&format!("{deleted}{at}"), Expect::Any, at),
            None => Ok(()),
        }
    }

    /// Every commit of a remote-tracking branch, or of an earlier tip kept for the repository of this run, which
    /// therefore holds it.
    pub(crate) fn on_server(&self) -> Result<HashSet<ObjectId>> {
        let mut tips = self.remote_heads()?;
        if let Some(deleted) = deleted_refs()? {
            tips.extend(self.repo().refs().list(&deleted)?);
        }
        self.reach(tips.into_iter().map(|(_, id)| id).collect())
    }

    /// Stores the commits and trees of a page, all verified first; a commit needs its tree and parents already stored.
    fn store_page(&self, commits: &[api::FetchCommit]) -> Result<()> {
        let mut checked = Vec::new();
        for c in commits {
            let (id, body) = verified(Kind::Commit, &c.id, &c.data)?;
            let trees = c
                .trees
                .iter()
                .map(|t| verified(Kind::Tree, &t.id, &t.data))
                .collect::<Result<Vec<_>>>()?;
            checked.push((id, body, trees));
        }
        let objects = self.repo().objects();
        for (id, body, trees) in checked {
            for (_, bytes) in trees {
                objects.write(Kind::Tree, &bytes)?;
            }
            let record = Commit::parse_lenient(ALGORITHM, &body)
                .with_context(|| format!("commit {id} from the server cannot be read"))?
                .object;
            if !self.has(&record.tree)? {
                bail!("commit {id} came without its tree {}", record.tree);
            }
            if let Some(missing) = record
                .parents
                .iter()
                .find(|p| !self.has(p).unwrap_or(false))
            {
                bail!("commit {id} came without its parent {missing}");
            }
            objects.write(Kind::Commit, &body)?;
        }
        Ok(())
    }

    /// Brings the server's commits and trees for `branches` (every branch if empty) into the store and moves their
    /// remote-tracking refs; the `current` local branch is created from its server branch if the store has none.
    pub fn fetch(
        &self,
        remote: &dyn Backend,
        branches: &[String],
        current: &str,
    ) -> Result<Vec<(String, Fetched)>> {
        Ok(self.fetch_pinned(remote, branches, current, None)?.0)
    }

    /// Like `fetch`; with `blobs` (a server branch and the commit whose files the workspace holds) and packed transfer
    /// it also brings the blobs that branch's head changed since that commit, and its files.
    pub(crate) fn fetch_pinned(
        &self,
        remote: &dyn Backend,
        branches: &[String],
        current: &str,
        blobs: Option<(&str, Option<ObjectId>)>,
    ) -> Result<FetchedPinned> {
        let haves: Vec<String> = self
            .repo()
            .refs()
            .list("refs/remotes/origin/")?
            .iter()
            .map(|(_, id)| id.to_hex())
            .collect();
        let packed = remote
            .pyn_server("fetch")
            .ok()
            .filter(|api| packed::offered(api));
        let (heads, pinned) = match packed {
            Some(api) => {
                let request = api::PackedFetchRequest {
                    branches: branches.to_vec(),
                    haves,
                    blobs_at: blobs.map(|(b, _)| b.to_string()),
                    blobs_since: blobs.and_then(|(_, since)| since).map(|c| c.to_hex()),
                    files: blobs.is_some(),
                };
                let got = self.fetch_packed(api, &request)?;
                let pinned = match (got.blobs_at, got.files) {
                    (Some(at), Some(files)) => Some(Pinned {
                        commit: parse_id(&at)?,
                        files,
                    }),
                    _ => None,
                };
                (got.heads, pinned)
            }
            None => (self.fetch_pages(remote, branches, haves)?, None),
        };
        let api = remote.pyn_server("fetch").ok();
        Ok((self.move_fetched(api, heads, current)?, pinned))
    }

    /// Stores the commits and trees of `branches` (every branch if empty) that are missing; no ref moves.
    pub(crate) fn read_history(&self, remote: &dyn Backend, branches: &[String]) -> Result<()> {
        let refs = self.repo().refs().list("refs/remotes/origin/")?;
        let haves = refs.iter().map(|(_, id)| id.to_hex()).collect();
        self.fetch_pages(remote, branches, haves).map(|_| ())
    }

    fn fetch_pages(
        &self,
        remote: &dyn Backend,
        branches: &[String],
        haves: Vec<String>,
    ) -> Result<Heads> {
        let (mut pager, mut heads) = (Pager::new("fetch"), BTreeMap::new());
        loop {
            let page = remote.fetch_page(&api::FetchRequest {
                branches: branches.to_vec(),
                haves: haves.clone(),
                cursor: pager.cursor().map(str::to_string),
                limit: None,
            })?;
            for r in &page.refs {
                heads.insert(r.branch.clone(), r.head.clone());
            }
            self.store_page(&page.commits)?;
            if !pager.advance(page.commits.len(), page.next)? {
                return Ok(heads);
            }
        }
    }

    /// Stores the objects of a packed fetch as they arrive, each verified against its id; a commit needs its tree
    /// and parents stored before it.
    pub(crate) fn fetch_packed(
        &self,
        api: &Api,
        request: &api::PackedFetchRequest,
    ) -> Result<PackedFetch> {
        let (meta, pack) = packed::fetch(api, request)?;
        let objects = self.repo().objects();
        let mut files = meta.files.then(Vec::new);
        let mut listed = !meta.files;
        let (mut blobs, mut held) = (Vec::new(), 0usize);
        let flush = |blobs: &mut Vec<Vec<u8>>| -> Result<()> {
            let bodies: Vec<&[u8]> = blobs.iter().map(Vec::as_slice).collect();
            objects.write_all(Kind::Blob, &bodies)?;
            blobs.clear();
            Ok(())
        };
        for frame in pack {
            let frame = frame.map_err(|e| {
                anyhow::anyhow!("{e}; the server's answer is refused and no branch moved")
            })?;
            match frame.kind {
                FrameKind::Meta if !listed && let Some(files) = files.as_mut() => {
                    let page: api::PackedFetchFiles = serde_json::from_slice(&frame.body)
                        .context("the server's list of files")?;
                    files.extend(page.files);
                    listed = !page.more;
                    continue;
                }
                FrameKind::Tree => objects.write(Kind::Tree, &frame.body)?,
                FrameKind::Blob => {
                    held += frame.body.len();
                    blobs.push(frame.body);
                    if blobs.len() >= BLOB_BATCH || held >= BLOB_BATCH_BYTES {
                        flush(&mut blobs)?;
                        held = 0;
                    }
                    continue;
                }
                FrameKind::Commit => {
                    let id = frame.object_id();
                    let record = Commit::parse_lenient(ALGORITHM, &frame.body)
                        .with_context(|| format!("commit {id} from the server cannot be read"))?
                        .object;
                    if !self.has(&record.tree)? {
                        bail!("commit {id} came without its tree {}", record.tree);
                    }
                    if let Some(missing) = record
                        .parents
                        .iter()
                        .find(|p| !self.has(p).unwrap_or(false))
                    {
                        bail!("commit {id} came without its parent {missing}");
                    }
                    objects.write(Kind::Commit, &frame.body)?
                }
                other => bail!(
                    "the server's pack holds an unexpected {} frame",
                    other.name()
                ),
            };
        }
        flush(&mut blobs)?;
        if !listed {
            bail!(
                "the server's list of files ended early; the answer is refused and no branch moved"
            );
        }
        Ok(PackedFetch {
            heads: meta.refs.into_iter().map(|r| (r.branch, r.head)).collect(),
            blobs_at: meta.blobs_at,
            files: files
                .map(|f| crate::local_store::without_local_state(f, |e| (&e.path, e.file_mode))),
        })
    }

    /// Moves the remote-tracking ref of each fetched branch, and creates the `current` local branch if it is missing.
    pub(crate) fn move_fetched(
        &self,
        api: Option<&Api>,
        heads: Heads,
        current: &str,
    ) -> Result<Vec<(String, Fetched)>> {
        let refs = self.repo().refs();
        let mut done = Vec::new();
        for (branch, head) in heads {
            let previous = refs.resolve(&tracking_ref(&branch))?;
            let head = head.map(|h| parse_id(&h)).transpose()?;
            if let Some(head) = &head {
                if !self.has(head)? {
                    bail!("the server's head {head} was not among the commits it sent");
                }
                let fetched = self.fetched(previous, head)?;
                self.track(api, &branch, (previous, head), fetched)?;
                if branch == current && refs.resolve(&local_ref(&branch))?.is_none() {
                    refs.set_symbolic("HEAD", &local_ref(&branch))?;
                    let cloned = Reason::new(head, &self.recorder.origin);
                    self.move_ref(&local_ref(&branch), Expect::Absent, head, cloned)?;
                    self.set_upstream(&branch, Some(&branch))?;
                }
            }
            done.push((branch, Fetched { previous, head }));
        }
        Ok(done)
    }

    /// Moves the remote-tracking ref of `branch` to the head a push gave it.
    fn pushed(&self, api: &Api, branch: &str, head: &ObjectId) -> Result<()> {
        let reason = Reason::new(head, "update by push");
        self.track(Some(api), branch, (self.remote_tip(branch)?, head), reason)
    }

    /// Moves the remote-tracking ref of `branch` from `previous` to `head`, and keeps a tip that `head` does not hold,
    /// unless the server says that it lacks it, as after the repository was made again under its old name.
    fn track(
        &self,
        api: Option<&Api>,
        branch: &str,
        (previous, head): (Option<ObjectId>, &ObjectId),
        reason: Reason,
    ) -> Result<()> {
        if let Some(previous) = previous
            && !self.reaches(*head, &previous)?
            && !api.is_some_and(|api| lacks(api, &previous))
        {
            self.keep_deleted(&previous)?;
        }
        self.move_ref(&tracking_ref(branch), Expect::Any, head, reason)
    }

    /// The trees of `id` that `parent` does not hold at the same place, with their bodies.
    fn new_trees(
        &self,
        id: &ObjectId,
        parent: Option<ObjectId>,
        out: &mut Vec<(ObjectId, Vec<u8>)>,
        seen: &mut HashSet<ObjectId>,
        depth: usize,
    ) -> Result<()> {
        if Some(*id) == parent || !seen.insert(*id) {
            return Ok(());
        }
        if depth > pyn_gitwork::MAX_DEPTH {
            bail!(
                "a path is nested more than {} folders deep",
                pyn_gitwork::MAX_DEPTH
            );
        }
        let body = self.repo().objects().read(id)?.data;
        let before: HashMap<Vec<u8>, ObjectId> = match parent {
            Some(p) => parse_tree(ALGORITHM, &self.repo().objects().read(&p)?.data)?
                .into_iter()
                .filter(|e| e.mode.is_tree())
                .map(|e| (e.name, e.id))
                .collect(),
            None => HashMap::new(),
        };
        for entry in parse_tree(ALGORITHM, &body)?
            .into_iter()
            .filter(|e| e.mode.is_tree())
        {
            self.new_trees(
                &entry.id,
                before.get(&entry.name).copied(),
                out,
                seen,
                depth + 1,
            )?;
        }
        out.push((*id, body));
        Ok(())
    }

    /// What a push of `outgoing` sends: the blobs to upload first, each with a path that has it, then the commits
    /// and trees.
    #[allow(clippy::type_complexity)]
    fn plan(
        &self,
        outgoing: &Outgoing,
    ) -> Result<(
        Vec<(ObjectId, String)>,
        Vec<(ObjectId, Vec<u8>)>,
        Vec<(ObjectId, Vec<u8>)>,
    )> {
        let (mut blobs, mut commits, mut trees) = (Vec::new(), Vec::new(), Vec::new());
        let (mut seen_blobs, mut seen_trees) = (HashSet::new(), HashSet::new());
        let mut on_server = None;
        for id in &outgoing.order {
            let commit = self.repo().commit(id)?;
            let before = self.tree_of(commit.parents.first().copied())?;
            let merged_in = match commit.parents.get(1) {
                Some(other) => {
                    let tree = self.tree_of(Some(*other))?;
                    self.repo().flatten(tree.as_ref(), &Pathspec::default())?
                }
                None => Default::default(),
            };
            for change in
                self.repo()
                    .diff_trees(before.as_ref(), Some(&commit.tree), &Pathspec::default())?
            {
                let path = String::from_utf8_lossy(&change.path).into_owned();
                let Some(entry) = change.new else {
                    continue;
                };
                // The server has no content for a submodule.
                if entry.mode == FileMode::Gitlink {
                    continue;
                }
                if merged_in.get(&change.path) == Some(&entry) {
                    continue;
                }
                // A fetch brings the files of a branch's tip alone; the server has those of the commits before it.
                if !self.has(&entry.id)? {
                    if on_server.is_none() {
                        on_server = Some(self.on_server()?);
                    }
                    if on_server.as_ref().is_some_and(|held| held.contains(id)) {
                        continue;
                    }
                }
                if seen_blobs.insert(entry.id) {
                    blobs.push((entry.id, path));
                }
            }
            self.new_trees(&commit.tree, before, &mut trees, &mut seen_trees, 1)?;
            commits.push((*id, self.repo().objects().read(id)?.data));
        }
        Ok((blobs, commits, trees))
    }

    /// The paths the outgoing commits change or delete, leaving out what a merge commit takes from its second parent.
    pub(crate) fn outgoing_paths(
        &self,
        outgoing: &Outgoing,
    ) -> Result<std::collections::BTreeSet<String>> {
        let writes = self.outgoing_writes(outgoing)?;
        Ok(writes
            .into_iter()
            .flat_map(|w| w.paths.into_iter().map(|(path, _)| path))
            .collect())
    }

    /// `outgoing_paths` one commit at a time, oldest first.
    pub(crate) fn outgoing_writes(&self, outgoing: &Outgoing) -> Result<Vec<Written>> {
        let mut out = Vec::new();
        let line: HashSet<&ObjectId> = outgoing.commits.iter().collect();
        for id in &outgoing.order {
            let commit = self.repo().commit(id)?;
            let before = self.tree_of(commit.parents.first().copied())?;
            let merged_in = match commit.parents.get(1) {
                Some(other) => {
                    let tree = self.tree_of(Some(*other))?;
                    self.repo().flatten(tree.as_ref(), &Pathspec::default())?
                }
                None => Default::default(),
            };
            let (mut paths, mut blobs) = (Vec::new(), HashMap::new());
            for change in
                self.repo()
                    .diff_trees(before.as_ref(), Some(&commit.tree), &Pathspec::default())?
            {
                // Submodules are not files: they take no lock and get no version.
                let link = |e: &Option<pyn_gitwork::Entry>| e.is_none_or(|e| !e.mode.is_file());
                if (link(&change.old) && link(&change.new))
                    || change.new.is_some() && merged_in.get(&change.path) == change.new.as_ref()
                {
                    continue;
                }
                let path = String::from_utf8_lossy(&change.path).into_owned();
                let new = change.new.filter(|e| e.mode.is_file());
                if let Some(new) = &new {
                    blobs.insert(path.clone(), new.id);
                }
                paths.push((path, new.is_none()));
            }
            out.push(Written {
                commit: *id,
                side: !line.contains(id),
                paths,
                blobs,
                merged: fold_keys(merged_in.keys()),
            });
        }
        Ok(out)
    }

    /// The fold keys of the files at `commit`.
    fn file_keys(&self, commit: Option<ObjectId>) -> Result<HashSet<String>> {
        let tree = self.tree_of(commit)?;
        let files = self.work_files(tree.as_ref())?;
        Ok(fold_keys(files.keys()))
    }

    /// The outgoing paths that change a file instead of adding one, judged commit by commit as the server does, for
    /// a push onto the server's commit `at`.
    fn changed_files(
        &self,
        outgoing: &Outgoing,
        writes: &[Written],
        at: Option<ObjectId>,
    ) -> Result<HashSet<String>> {
        let stored = self.on_server()?;
        let mut live = self.file_keys(at)?;
        live.extend(self.file_keys(outgoing.base)?);
        let mut changed = HashSet::new();
        // A side commit is judged only against the files the server has: what its own line adds needs no lock.
        for w in writes.iter().filter(|w| w.side) {
            let there = w
                .paths
                .iter()
                .filter(|(p, _)| live.contains(&pyn_object::fold_key(p)));
            changed.extend(there.map(|(p, _)| p.clone()));
        }
        let writes = writes.iter().filter(|w| !w.side);
        let mut chain = Presence::new(live);
        for w in writes {
            let paths: Vec<_> = w
                .paths
                .iter()
                .map(|(p, gone)| (p.as_str(), *gone))
                .collect();
            let verdicts = chain.commit(&paths, &w.merged, !stored.contains(&w.commit));
            let files = w.paths.iter().zip(verdicts).filter(|(_, changes)| *changes);
            changed.extend(files.map(|((path, _), _)| path.clone()));
        }
        Ok(changed)
    }

    /// The unpublished paths of `branch` that change a file instead of adding one, whether or not a push would be
    /// accepted; nothing when none of `paths` can be such a change.
    pub(crate) fn unpublished_changes<'a>(
        &self,
        branch: &str,
        mut paths: impl Iterator<Item = &'a String>,
    ) -> Result<HashSet<String>> {
        let published = self.compared_to(branch)?;
        let known = self.ancestors(published)?;
        let Some(outgoing) = self.first_parents(self.tip(branch)?, &known)? else {
            return Ok(HashSet::new());
        };
        let writes = self.outgoing_writes(&outgoing)?;
        // Only a file that was there before, or that is written twice, is worth judging.
        let mut before = self.file_keys(published)?;
        before.extend(self.file_keys(outgoing.base)?);
        let mut written = HashSet::new();
        for w in &writes {
            before.extend(w.merged.iter().cloned());
            for (path, _) in &w.paths {
                let key = pyn_object::fold_key(path);
                if !written.insert(key.clone()) {
                    before.insert(key);
                }
            }
        }
        if !paths.any(|p| before.contains(&pyn_object::fold_key(p))) {
            return Ok(HashSet::new());
        }
        self.changed_files(&outgoing, &writes, published)
    }

    /// The lowest common ancestors of `a` and `b`: common commits that no other common commit descends from.
    pub(crate) fn merge_bases(&self, a: ObjectId, b: ObjectId) -> Result<Vec<ObjectId>> {
        let (from_a, from_b) = (self.ancestors(Some(a))?, self.ancestors(Some(b))?);
        let common: Vec<ObjectId> = from_a.intersection(&from_b).copied().collect();
        let mut parents = Vec::new();
        for id in &common {
            parents.extend(self.repo().commit(id)?.parents);
        }
        let above = self.reach(parents)?;
        let mut bases: Vec<ObjectId> = common.into_iter().filter(|c| !above.contains(c)).collect();
        bases.sort_by_key(ObjectId::to_hex);
        Ok(bases)
    }

    /// Merges the files of `local` and `theirs` over `base`: clean results are taken, the exclusive paths kept under
    /// the person's lock are `kept`, and a path that needs a decision is a conflict holding a placeholder.
    pub(crate) fn join_trees(
        &self,
        (remote, ws): (&dyn Backend, &Workspace),
        base: Option<ObjectId>,
        local: ObjectId,
        theirs: ObjectId,
        labels: (&str, &str),
    ) -> Result<Joined> {
        let mut judge = Judge::new(remote, theirs);
        judge.keep_locked(ws);
        judge.fold_names(ws.case_insensitive()?);
        judge.set_sides(vec![local, theirs]);
        self.join_judged(remote, &mut judge, (base, local, theirs), labels)
    }

    /// `join_trees` with the modes and locks `judge` answers.
    pub(crate) fn join_judged(
        &self,
        remote: &dyn Backend,
        judge: &mut Judge<'_>,
        (base, local, theirs): (Option<ObjectId>, ObjectId, ObjectId),
        labels: (&str, &str),
    ) -> Result<Joined> {
        let flat = |c: Option<ObjectId>| -> Result<Files> {
            let tree = self.tree_of(c)?;
            Ok(self
                .repo()
                .flatten(tree.as_ref(), &Pathspec::default())?
                .into_iter()
                .collect())
        };
        let (b, o, t) = (flat(base)?, flat(Some(local))?, flat(Some(theirs))?);
        let mut joined = Joined {
            files: o.clone(),
            conflicts: BTreeMap::new(),
            kept: Vec::new(),
            tangled: Vec::new(),
            moves: Vec::new(),
        };
        let moves = if judge.folds {
            case_moves(&b, &o, &t)
        } else {
            Vec::new()
        };
        let moved: std::collections::BTreeSet<&Vec<u8>> =
            moves.iter().flat_map(CaseMove::names).collect();
        let paths: std::collections::BTreeSet<&Vec<u8>> = b
            .keys()
            .chain(o.keys())
            .chain(t.keys())
            .filter(|p| !moved.contains(p))
            .collect();
        let paths = paths.into_iter().map(|path| {
            let sides = (
                b.get(path).copied(),
                o.get(path).copied(),
                t.get(path).copied(),
            );
            (path, sides)
        });
        for m in &moves {
            judge.renamed(m);
            set_entry(&mut joined.files, &m.ours_at, None);
            if m.ours_at == m.old && m.ours_at != m.new {
                joined.moves.push((
                    String::from_utf8_lossy(&m.old).into_owned(),
                    String::from_utf8_lossy(&m.new).into_owned(),
                ));
            }
        }
        for (path, sides) in moves.iter().map(|m| (&m.new, m.sides)).chain(paths) {
            match self.join_path(remote, judge, path, sides, false, labels)? {
                Step::Take(entry) => set_entry(&mut joined.files, path, entry),
                Step::Kept(entry) => {
                    set_entry(&mut joined.files, path, entry);
                    joined.kept.push(String::from_utf8_lossy(path).into_owned());
                }
                Step::Conflict(c) => {
                    set_entry(&mut joined.files, path, c.placeholder);
                    joined.conflicts.insert(path.clone(), c);
                }
            }
        }
        joined.tangled = tangled(&joined.files);
        Ok(joined)
    }

    /// Decides one path from its base, ours and theirs entries; `mine_is_theirs` says which side the person's lock
    /// keeps.
    pub(crate) fn join_path(
        &self,
        remote: &dyn Backend,
        judge: &mut Judge<'_>,
        path: &[u8],
        (base, ours, theirs): (Option<Entry>, Option<Entry>, Option<Entry>),
        mine_is_theirs: bool,
        labels: (&str, &str),
    ) -> Result<Step> {
        if let Some(one) = only_side(base, ours, theirs) {
            return Ok(Step::Take(one));
        }
        let conflict = |label, exclusive, working, placeholder| {
            Step::Conflict(Conflict {
                label,
                exclusive,
                ours,
                theirs,
                placeholder,
                working,
            })
        };
        let linked = |e: Option<Entry>| e.is_some_and(|e| e.mode == FileMode::Gitlink);
        if linked(base) || linked(ours) || linked(theirs) {
            bail!(
                "both sides changed the submodule {}, which pyn cannot merge; merge these branches with git; nothing was changed",
                String::from_utf8_lossy(path)
            );
        }
        let (Some(our), Some(their)) = (ours, theirs) else {
            return Ok(conflict(
                "deleted on one side",
                false,
                None,
                ours.or(theirs),
            ));
        };
        let name = String::from_utf8_lossy(path).into_owned();
        if !self.standalone() && !judge.shared(self, &name)? {
            let mine = if mine_is_theirs { their } else { our };
            return Ok(if judge.kept(self, &name, (&mine.id, mine_is_theirs))? {
                Step::Kept(Some(mine))
            } else {
                conflict("both modified", true, None, ours)
            });
        }
        let label = if base.is_none() {
            "both added"
        } else {
            "both modified"
        };
        let (base, o, t) = merge_modes((base, ours, theirs));
        if let Some(one) = only_side(base, o, t) {
            return Ok(Step::Take(one));
        }
        let merged = match (o, t) {
            (Some(o), Some(t)) => self.merge_content(remote, base, o, t, labels)?,
            _ => Merged::Whole,
        };
        Ok(match merged {
            Merged::Clean(entry) => Step::Take(Some(entry)),
            Merged::Markers(bytes) => conflict(label, false, Some(bytes), o),
            Merged::Whole => conflict(label, false, None, o),
        })
    }

    /// The merge of a file both sides changed: text merged line by line, markers where lines overlap, and the whole
    /// file as the conflict for binary content or differing modes.
    fn merge_content(
        &self,
        remote: &dyn Backend,
        base: Option<Entry>,
        ours: Entry,
        theirs: Entry,
        labels: (&str, &str),
    ) -> Result<Merged> {
        // The target of a link is a path, not text to merge.
        let link = ours.mode == FileMode::Symlink;
        if link || ours.mode != theirs.mode || base.is_some_and(|b| b.mode != ours.mode) {
            return Ok(Merged::Whole);
        }
        let read = |entry: Option<Entry>| -> Result<Vec<u8>> {
            match entry {
                Some(e) => self.blob(remote, &e.id.to_hex()),
                None => Ok(Vec::new()),
            }
        };
        let (base, ours_bytes, theirs_bytes) =
            (read(base)?, read(Some(ours))?, read(Some(theirs))?);
        Ok(match merge_text(&base, &ours_bytes, &theirs_bytes) {
            Outcome::Clean(merged) => {
                let id = self.repo().objects().write(Kind::Blob, &merged)?;
                Merged::Clean(Entry {
                    mode: ours.mode,
                    id,
                })
            }
            Outcome::Conflicted(chunks) => {
                Merged::Markers(render_markers(&chunks, labels.0, "base", labels.1))
            }
            Outcome::BinaryConflict => Merged::Whole,
        })
    }
}

/// A file renamed to the same name in another case: its entries go by the new name, `ours_at` is where ours had it.
pub(crate) struct CaseMove {
    pub old: Vec<u8>,
    pub new: Vec<u8>,
    pub ours_at: Vec<u8>,
    pub sides: Sides,
}

impl CaseMove {
    pub fn names(&self) -> [&Vec<u8>; 2] {
        [&self.old, &self.new]
    }
}

/// The files one side renamed only in case while the other kept or edited them, which are one file on a disk that
/// ignores case: the edit follows the rename.
pub(crate) fn case_moves(b: &Files, o: &Files, t: &Files) -> Vec<CaseMove> {
    let added = |side: &Files| {
        let new = side.keys().filter(|n| !b.contains_key(*n));
        new.filter_map(|n| Some((fold_of(n)?, n.clone())))
            .collect::<HashMap<_, _>>()
    };
    let (in_ours, in_theirs) = (added(o), added(t));
    let mut found: Vec<CaseMove> = Vec::new();
    let mut taken = HashSet::new();
    for (old, base) in b {
        if o.contains_key(old) && t.contains_key(old) {
            continue;
        }
        let Some(key) = fold_of(old) else { continue };
        let renamed = |side: &Files, added: &HashMap<String, Vec<u8>>| {
            let new = added.get(&key).filter(|_| !side.contains_key(old));
            new.cloned()
        };
        let (ours, theirs) = (renamed(o, &in_ours), renamed(t, &in_theirs));
        let (new, ours_at) = match (ours, theirs) {
            (Some(ours), Some(theirs)) if ours == theirs => (ours.clone(), ours),
            (Some(ours), None) if t.get(old).is_some_and(|e| e != base) => (ours.clone(), ours),
            (None, Some(theirs)) if o.get(old).is_some_and(|e| e != base) => (theirs, old.clone()),
            _ => continue,
        };
        if !taken.insert(new.clone()) {
            continue;
        }
        let side = |files: &Files| files.get(&new).or_else(|| files.get(old)).copied();
        let sides = (Some(*base), side(o), side(t));
        found.push(CaseMove {
            old: old.clone(),
            new,
            ours_at,
            sides,
        });
    }
    found
}

fn fold_of(path: &[u8]) -> Option<String> {
    std::str::from_utf8(path).ok().map(pyn_object::fold_key)
}

/// What a path becomes when no more than one side changed it, or both did the same.
fn only_side(
    base: Option<Entry>,
    ours: Option<Entry>,
    theirs: Option<Entry>,
) -> Option<Option<Entry>> {
    match ours == theirs || theirs == base {
        true => Some(ours),
        false => (ours == base).then_some(theirs),
    }
}

/// The entries of a path at the base, in ours and in theirs.
pub(crate) type Sides = (Option<Entry>, Option<Entry>, Option<Entry>);

/// Merges the modes of a file apart from its content, as git does: every side gets the merged one. Links and files that
/// are not on every side stay as they are.
pub(crate) fn merge_modes(sides: Sides) -> Sides {
    let (Some(base), Some(ours), Some(theirs)) = sides else {
        return sides;
    };
    if [base, ours, theirs]
        .iter()
        .any(|e| e.mode == FileMode::Symlink)
    {
        return sides;
    }
    let mode = match ours.mode == base.mode {
        true => theirs.mode,
        false => ours.mode,
    };
    let merged = |e: Entry| Some(Entry { mode, ..e });
    (merged(base), merged(ours), merged(theirs))
}

fn set_entry(files: &mut Files, path: &[u8], entry: Option<Entry>) {
    match entry {
        Some(entry) => files.insert(path.to_vec(), entry),
        None => files.remove(path),
    };
}

/// Files that are a file on one side and a folder on the other.
fn tangled(files: &Files) -> Vec<String> {
    let mut out = Vec::new();
    for name in files.keys() {
        for (at, byte) in name.iter().enumerate() {
            let Some(dir) = name.get(..at) else { break };
            if *byte == b'/' && files.contains_key(dir) {
                out.push(String::from_utf8_lossy(dir).into_owned());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// A path both sides changed that cannot be decided automatically.
pub(crate) struct Conflict {
    pub label: &'static str,
    pub exclusive: bool,
    pub ours: Option<Entry>,
    pub theirs: Option<Entry>,
    /// The entry the merged tree holds until the person resolves the path.
    pub placeholder: Option<Entry>,
    /// What the working tree gets instead of the placeholder's content: text with conflict markers.
    pub working: Option<Vec<u8>>,
}

pub(crate) enum Step {
    Take(Option<Entry>),
    Kept(Option<Entry>),
    Conflict(Conflict),
}

enum Merged {
    Clean(Entry),
    Markers(Vec<u8>),
    Whole,
}

pub(crate) struct Joined {
    pub files: Files,
    pub conflicts: BTreeMap<Vec<u8>, Conflict>,
    pub kept: Vec<String>,
    pub tangled: Vec<String>,
    /// Files of ours edited under a name theirs renamed only in case, as old and new name.
    pub moves: Vec<(String, String)>,
}

/// What the server says about paths of one commit, asked only when a path needs it.
pub(crate) struct Judge<'a> {
    remote: &'a dyn Backend,
    at: ObjectId,
    modes: Option<HashMap<String, bool>>,
    /// The policy file's revision at `at`.
    policy_at: Option<u64>,
    locks: Option<HashSet<String>>,
    /// The revision each path has at the commit, with its content id, as far as it was listed.
    revisions: HashMap<String, (u64, String)>,
    /// The workspace whose records say which revision an edit was made on; with none no version is kept.
    records: Option<&'a Workspace>,
    /// Names that differ only in case are one file on this disk.
    folds: bool,
    /// The old name of each file renamed in case, which the server may not know by the new one.
    old_names: HashMap<String, String>,
    /// See [`Judge::set_sides`].
    sides: Vec<ObjectId>,
    /// The server's newest commits under `sides` but `at`, once a path needed them, in the order they decide.
    newest: Option<Vec<ObjectId>>,
    /// What the server lists at each of those commits, kept for the sides that come next.
    listings: HashMap<ObjectId, Listing>,
    /// The commits the server has, once a path needed them.
    on_server: Option<HashSet<ObjectId>>,
    /// See [`Judge::set_policy_files`]; when not set, a path the server does not list is exclusive.
    policy_files: Option<(Option<ObjectId>, Option<ObjectId>)>,
    /// The policy that follows from `policy_files`, once a path needed it.
    unlisted: Option<Option<Policy>>,
    /// The server's policy for commits with no policy file, once asked for.
    unfiled: Option<Option<Policy>>,
}

impl<'a> Judge<'a> {
    pub(crate) fn new(remote: &'a dyn Backend, at: ObjectId) -> Self {
        Self {
            remote,
            at,
            modes: None,
            policy_at: None,
            locks: None,
            revisions: HashMap::new(),
            records: None,
            folds: false,
            old_names: HashMap::new(),
            sides: Vec::new(),
            newest: None,
            listings: HashMap::new(),
            on_server: None,
            policy_files: None,
            unlisted: None,
            unfiled: None,
        }
    }

    /// Answers from `modes` (per path, whether it is shared) instead of asking the server about `at`.
    pub(crate) fn preset(&mut self, modes: HashMap<String, bool>) {
        self.modes = Some(modes);
    }

    /// Keeps the person's version of an exclusive path both sides changed while they hold its lock, if it was made on
    /// the newest revision by the records of `ws`. Without this it is a conflict even under the lock.
    pub(crate) fn keep_locked(&mut self, ws: &'a Workspace) {
        self.records = Some(ws);
    }

    pub(crate) fn fold_names(&mut self, folds: bool) {
        self.folds = folds;
    }

    pub(crate) fn renamed(&mut self, m: &CaseMove) {
        let text = |p: &[u8]| String::from_utf8_lossy(p).into_owned();
        self.old_names.insert(text(&m.new), text(&m.old));
    }

    /// Names the commits of both sides joined next, ours first. A path takes the mode the server lists at its newest
    /// commit under one of these when `at` does not list it, or lists it as shared under an earlier policy.
    pub(crate) fn set_sides(&mut self, sides: Vec<ObjectId>) {
        self.sides = sides;
        self.newest = None;
    }

    /// Decides a path that no listing has by [`LocalStore::unlisted_policy`], from the policy files our side and the
    /// other have in what is joined next.
    pub(crate) fn set_policy_files(&mut self, files: (Option<ObjectId>, Option<ObjectId>)) {
        self.policy_files = Some(files);
        self.unlisted = None;
    }

    fn shared(&mut self, store: &LocalStore, name: &str) -> Result<bool> {
        if self.modes.is_none() {
            let (_, listed) = self.remote.snapshot(Some(&self.at.to_hex()))?;
            self.policy_at = policy_revision(&listed);
            let mut modes = HashMap::new();
            for e in listed {
                self.revisions
                    .insert(e.path.clone(), (e.revision.unwrap_or_default(), e.content));
                modes.insert(e.path, e.mode == api::Mode::Shared);
            }
            self.modes = Some(modes);
        }
        let modes = self.modes.as_ref();
        let old = self.old_names.get(name);
        let mode = modes.and_then(|m| m.get(name).or_else(|| m.get(old?)));
        match mode.copied() {
            Some(false) => return Ok(false),
            Some(true) => {
                let side = self.listed_at_sides(store, name)?;
                return Ok(side.is_none_or(|(policy, shared)| shared || policy <= self.policy_at));
            }
            None => {}
        }
        let Some(files) = self.policy_files else {
            return Ok(false);
        };
        if let Some((_, shared)) = self.listed_at_sides(store, name)? {
            return Ok(shared);
        }
        if self.unlisted.is_none() {
            let (remote, unfiled) = (self.remote, &mut self.unfiled);
            let policy = store.unlisted_policy(remote, files, || {
                if unfiled.is_none() {
                    *unfiled = Some(unfiled_policy(remote.pyn_server("policy")?)?);
                }
                Ok(unfiled.clone().flatten())
            })?;
            self.unlisted = Some(policy);
        }
        let policy = self.unlisted.as_ref().and_then(Option::as_ref);
        Ok(policy.is_some_and(|p| p.mode_for(name) == api::Mode::Shared))
    }

    /// The policy revision and whether `name` is shared, from the latest listing on either side that has it.
    fn listed_at_sides(
        &mut self,
        store: &LocalStore,
        name: &str,
    ) -> Result<Option<(Option<u64>, bool)>> {
        if self.sides.is_empty() {
            return Ok(None);
        }
        if self.newest.is_none() {
            let on_server = match &mut self.on_server {
                Some(known) => known,
                unread => unread.insert(store.on_server()?),
            };
            let mut newest = Vec::new();
            for side in &self.sides {
                newest.extend(newest_known(store, side, on_server)?);
            }
            newest.retain(|id| *id != self.at);
            for id in &newest {
                if let HashEntry::Vacant(unread) = self.listings.entry(*id) {
                    unread.insert(listing(self.remote, id)?);
                }
            }
            // The sort is stable, so ours stays first among equals.
            newest.sort_by_key(|id| Reverse(self.listings.get(id).map(|(policy, _)| *policy)));
            self.newest = Some(newest);
        }
        let newest = self.newest.as_deref().unwrap_or_default();
        let listed = |path: &str| {
            let mut sides = newest.iter().filter_map(|id| self.listings.get(id));
            sides.find_map(|(policy, modes)| Some((*policy, *modes.get(path)?)))
        };
        Ok(listed(name).or_else(|| listed(self.old_names.get(name)?)))
    }

    /// Whether the person's version `mine` of the exclusive path `name` wins; `is_theirs` says which side has it.
    fn kept(
        &mut self,
        store: &LocalStore,
        name: &str,
        (mine, is_theirs): (&ObjectId, bool),
    ) -> Result<bool> {
        let (Some(ws), Some((head, content))) = (self.records, self.revisions.get(name)) else {
            return Ok(false);
        };
        let Some(side) = self.sides.get(usize::from(is_theirs)) else {
            return Ok(false);
        };
        let made_on = crate::edit_base::MadeOn::new(store).of(*side, name, &mine.to_hex())?;
        let Some(base) = made_on else {
            return Ok(false);
        };
        let mut lines = Lines::new(self.remote, ws, Some(store));
        if !lines.includes(name, base, (*head, Some(content)))? {
            return Ok(false);
        }
        if self.locks.is_none() {
            self.locks = Some(my_locks(self.remote)?);
        }
        Ok(self.locks.as_ref().is_some_and(|l| l.contains(name)))
    }
}

/// The paths the signed-in person holds a lock on.
pub(crate) fn my_locks(remote: &dyn Backend) -> Result<HashSet<String>> {
    let api = remote.pyn_server("pull")?;
    let locks = api.list_locks()?;
    let me = remote.whoami()?;
    Ok(locks
        .into_iter()
        .filter(|l| l.held_by(&me))
        .map(|l| l.path)
        .collect())
}

/// Whether the server has no lock for `path` because it is shared, by the policy of `branch` and by the default
/// branch's; for a branch the server lacks, `None`, by the default branch's alone. It says so only when asked for one: the
/// base here is no file's, so asking never takes the lock. Any other answer, or none, is a no.
pub(crate) fn has_no_lock(api: &Api, branch: Option<&str>, path: &str) -> Result<bool> {
    let body = api::CheckoutRequest {
        path: path.to_string(),
        base_commit: None,
        base_revision: Some(0),
        branch: branch.map(str::to_string),
        take_over: false,
    };
    let ask = api.request(Method::POST, &api.repo_route("/checkout")?);
    let answer = api.send(ask.json(&body));
    Ok(answer.is_err_and(|e| is_code(&e, "not_exclusive")))
}

/// A file as the server lists it: its mode, revision and content.
type Listed = (api::Mode, Option<u64>, Option<String>);

/// What the server goes by for a branch it lacks. It judges the push by the files at its commit where the branch starts,
/// but until it has the branch it grants locks by the default branch's.
pub(crate) struct BranchStart {
    start: HashMap<String, Listed>,
    default: HashMap<String, Listed>,
}

impl BranchStart {
    pub(crate) fn at(backend: &dyn Backend, start: &ObjectId) -> Result<Self> {
        let (_, listed) = backend.snapshot(Some(&start.to_hex()))?;
        let files = backend.pyn_server("push")?.files_on(None)?;
        let listed = listed.into_iter();
        // A path that is only locked has no content.
        let files = files.into_iter().filter(|e| e.content.is_some());
        Ok(Self {
            start: listed
                .map(|e| (e.path, (e.mode, e.revision, Some(e.content))))
                .collect(),
            default: files
                .map(|e| (e.path, (e.mode, e.revision, e.content)))
                .collect(),
        })
    }

    /// The mode `path` has where the branch starts, if it is there.
    pub(crate) fn mode(&self, path: &str) -> Option<api::Mode> {
        self.start.get(path).map(|(mode, ..)| *mode)
    }

    /// Whether the lock for an edit of `path`, a file where the branch starts, can only be had once the server has the
    /// branch.
    pub(crate) fn withholds(&self, path: &str) -> bool {
        let start = self.start.get(path);
        start.is_some() && start != self.default.get(path)
    }
}

/// The commands that put `branch` on the server at its commit `start`, where the local branch `local` starts, and leave
/// `local` following it, so that its locks can be taken.
pub(crate) fn publish_start(
    store: &LocalStore,
    (local, branch): (&str, &str),
    current: bool,
    start: &ObjectId,
) -> Result<String> {
    let helper = store.free_name(&format!("{branch}-start"))?;
    let mut steps = format!(
        "`pyn branch {helper} {}`, `pyn push origin {helper}:{branch}`, `pyn branch -D {helper}`",
        short(&start.to_hex())
    );
    if store.upstream(local)?.as_deref() != Some(branch) {
        steps.push_str(&format!(
            ", `pyn branch --set-upstream-to=origin/{branch} {local}`"
        ));
    }
    if !current {
        steps.push_str(&format!(", `pyn switch {local}`"));
    }
    Ok(steps)
}

/// What gets the lock on `path` that the server `refused` for a branch it lacks, where it went by the default branch's
/// policy and version; `None` where something else is in the way.
pub(crate) fn lock_once_published(
    backend: &dyn Backend,
    ws: &Workspace,
    path: &str,
    refused: &anyhow::Error,
) -> Result<Option<String>> {
    let stale = is_code(refused, "stale_base");
    let shared = is_code(refused, "not_exclusive");
    let local = branch::name(Some(ws));
    let Some(store) = LocalStore::open(ws).filter(|_| stale || shared) else {
        return Ok(None);
    };
    let Some(tip) = store.tip(&local)?.filter(|_| local != DETACHED) else {
        return Ok(None);
    };
    let api = backend.pyn_server("lock")?;
    let up = api.branch.as_deref();
    let (None, Some(start)) = store.base_on_server(api, up, tip)? else {
        return Ok(None);
    };
    let exclusive = || -> Result<bool> {
        let mode = BranchStart::at(backend, &start)?.mode(path);
        Ok(mode == Some(api::Mode::Exclusive))
    };
    if !(stale || exclusive()?) {
        return Ok(None);
    }
    let end = match merging::load(ws)?.and_then(|merge| merge.local) {
        Some(op) => format!(
            "give the {} up with `{} --abort`, ",
            op.name(),
            op.command()
        ),
        None => String::new(),
    };
    let branch = up.unwrap_or(&local);
    let steps = publish_start(&store, (&local, branch), true, &start)?;
    Ok(Some(format!(
        "until the server has '{branch}' it grants locks by its default branch; {end}publish the commit where '{local}' \
         starts with {steps}, then lock again"
    )))
}

/// The policy file's revision at a commit of the server, if it has one, and per path whether it is shared there.
pub(crate) type Listing = (Option<u64>, HashMap<String, bool>);

pub(crate) fn listing(remote: &dyn Backend, commit: &ObjectId) -> Result<Listing> {
    let (_, listed) = remote.snapshot(Some(&commit.to_hex()))?;
    let policy = policy_revision(&listed);
    let modes = listed.into_iter();
    let modes = modes.map(|e| (e.path, e.mode == api::Mode::Shared));
    Ok((policy, modes.collect()))
}

fn policy_revision(listed: &[api::SnapshotEntry]) -> Option<u64> {
    let file = listed.iter().find(|e| e.path == POLICY_PATH);
    file.and_then(|e| e.revision)
}

fn arrow(previous: Option<ObjectId>, head: ObjectId, branch: &str) -> String {
    let (old, new) = (previous.map(|p| p.to_hex()), head.to_hex());
    match old {
        Some(o) => format!(
            "   {}..{}  {branch} -> origin/{branch}",
            short(&o),
            short(&new)
        ),
        None => format!(" * [new branch]      {branch} -> origin/{branch}"),
    }
}

/// `pyn fetch` with `local_store` on: stores what the server has that the store lacks, and touches no file.
pub fn fetch(backend: &dyn Backend, ws: &Workspace) -> Result<Vec<(String, Fetched)>> {
    Ok(fetch_for(backend, ws, false)?.0)
}

/// `fetch`; with `files` (a pull) also the blobs and files of the upstream head that the workspace lacks.
fn fetch_for(backend: &dyn Backend, ws: &Workspace, files: bool) -> Result<FetchedPinned> {
    merging::refuse_during_merge(ws, "fetch")?;
    let current = branch::name(Some(ws));
    let store = LocalStore::open_or_create(ws, &current)?;
    let up = match files && !branch::is_detached(Some(ws)) {
        true => store.upstream(&current)?,
        false => None,
    };
    let blobs = match &up {
        Some(up) => Some((format!("refs/heads/{up}"), store.remote_tip(up)?)),
        None => None,
    };
    let asked = blobs.as_ref().map(|(at, since)| (at.as_str(), *since));
    let gone = |e: &anyhow::Error| {
        ["branch_not_found", "commit_not_found", "ambiguous_commit"]
            .iter()
            .any(|code| is_code(e, code))
    };
    let (fetched, pinned) = match store.fetch_pinned(backend, &[], &current, asked) {
        // The upstream branch is gone from the server (an older server reads `refs/heads/` as a commit): fetch
        // without its blobs.
        Err(e) if asked.is_some() && gone(&e) => (store.fetch(backend, &[], &current)?, None),
        other => other?,
    };
    let mut shown = false;
    for (branch, f) in &fetched {
        let Some(head) = f.head else { continue };
        if f.previous == Some(head) {
            continue;
        }
        if !shown {
            let api = backend.pyn_server("fetch")?;
            println!(
                "From {}/{}",
                api.base,
                api.repo.as_deref().unwrap_or_default()
            );
            shown = true;
        }
        println!("{}", arrow(f.previous, head, branch));
    }
    let api = backend.pyn_server("fetch")?;
    let tags = crate::push_tags::follow(api, &store)?;
    if !tags.is_empty() && !shown {
        println!(
            "From {}/{}",
            api.base,
            api.repo.as_deref().unwrap_or_default()
        );
    }
    for name in tags {
        println!(" * [new tag]         {name} -> {name}");
    }
    Ok((fetched, pinned))
}

/// Whether the server says that the repository has no commit `id`.
fn lacks(api: &Api, id: &ObjectId) -> bool {
    let route = api.repo_route(route("/commits/{}", &[&id.to_hex()]));
    let asked = route.and_then(|route| api.send(api.get(&route)).map(drop));
    asked.is_err_and(|e| is_code(&e, "commit_not_found"))
}

pub(crate) fn is_code(e: &anyhow::Error, code: &str) -> bool {
    e.downcast_ref::<ApiError>().is_some_and(|e| e.code == code)
}

/// Paths changed in the workspace and not yet committed.
pub(crate) fn dirty_paths(ws: &Workspace) -> Result<HashSet<String>> {
    let mut dirty = HashSet::new();
    for (path, known) in ws.load_state()? {
        let abs = ws.abs(&path);
        if ws.has(&path) {
            let (mode, bytes) = localfile::read(&abs)?;
            if known.changed(mode, &bytes) {
                dirty.insert(path);
            }
        }
    }
    Ok(dirty)
}

/// `pyn pull` with `local_store` on: fetch, then fast-forward, merge, or with `rebase` replay the local commits;
/// `autostash` is whether `--autostash` and `--no-autostash` were given. A conflict leaves the merge or rebase in progress.
pub fn pull(
    backend: &dyn Backend,
    ws: &Workspace,
    rebase: bool,
    autostash: (bool, bool),
    control: Option<Control>,
) -> Result<()> {
    if control.is_some() {
        local_merge::require_pull(ws)?;
    }
    match control {
        Some(Control::Abort) => return local_merge::abort(backend, ws),
        Some(Control::Continue) => return local_merge::finish(backend, ws, None, false),
        Some(Control::Skip) => return local_merge::skip(backend, ws),
        None => merging::refuse_during_merge(ws, "pull")?,
    }
    let key = match rebase {
        true => "rebase.autoStash",
        false => "merge.autoStash",
    };
    let aside = match LocalStore::open(ws) {
        Some(store) => autostash::wanted(&store, autostash, key)?,
        None => false,
    };
    if rebase && !aside {
        if let Some(why) = autostash::unclean(ws)? {
            bail!("cannot pull with rebase: {why}");
        }
    } else if !aside && !Index::load(ws)?.entries.is_empty() {
        bail!(
            "you have staged changes; commit or stash them, or take them out with `pyn restore --staged`, before you pull"
        );
    }
    let (_, pinned) = fetch_for(backend, ws, true)?;
    let branch = branch::name(Some(ws));
    let store = LocalStore::open_or_create(ws, &branch)?;
    if aside {
        autostash::put_aside(backend, ws, &store)?;
    }
    let result = integrate(backend, ws, (&store, &branch), rebase, pinned);
    match aside {
        true => autostash::settle(result, autostash::put_back(backend, ws, &store)),
        false => result,
    }
}

/// Brings the fetched commits into the local branch.
fn integrate(
    backend: &dyn Backend,
    ws: &Workspace,
    (store, branch): (&LocalStore, &str),
    rebase: bool,
    pinned: Option<Pinned>,
) -> Result<()> {
    // The listed files are those of the head just fetched only while it is still the fetched tip.
    let pinned = pinned.filter(|p| store.published(branch).ok().flatten() == Some(p.commit));
    sync::refresh_read_only(backend, ws)?;
    if branch::is_detached(Some(ws)) {
        bail!("You are not currently on a branch; switch to one to pull into it");
    }
    let Some(up) = store.upstream(branch)? else {
        bail!(
            "There is no tracking information for the current branch.\n\
             hint: Set it with `pyn branch --set-upstream-to=origin/<branch> {branch}`, or publish the branch with `pyn push -u origin {branch}`"
        );
    };
    let (Some(local), Some(theirs)) = (store.tip(branch)?, store.compared_to(branch)?) else {
        let plan = Plan::make(
            backend,
            ws,
            Request {
                pinned: pinned.as_ref(),
                ..Default::default()
            },
        )?;
        plan.refuse("pull", true)?;
        let done = plan.apply(backend, ws, pinned.as_ref())?;
        match pinned {
            Some(_) => crate::local_store::refresh_fetched(ws)?,
            None => crate::local_store::refresh(backend, ws)?,
        }
        done.print();
        return Ok(());
    };
    let reachable = store.ancestors(Some(local))?;
    if reachable.contains(&theirs) {
        println!("Already up to date.");
        return Ok(());
    }
    let incoming = store.work_files(store.tree_of(Some(theirs))?.as_ref())?;
    pyn_gitwork::check_paths(incoming.keys().map(Vec::as_slice))?;
    ws.check_collisions(incoming.keys())?;
    let at = theirs.to_hex();
    let want = Request {
        pinned: pinned.as_ref(),
        commit: pinned.is_none().then_some(at.as_str()),
        keep_newer: true,
        ..Default::default()
    };
    if store.ancestors(Some(theirs))?.contains(&local) {
        let tip = Some(theirs);
        let plan = Plan::make(backend, ws, Request { tip, ..want })?;
        plan.refuse("pull", true)?;
        let done = plan.apply(backend, ws, pinned.as_ref())?;
        let forward = Reason::new(&theirs, "pull: Fast-forward");
        store.move_branch((branch, "pulling"), Expect::Id(local), &theirs, forward)?;
        println!(
            "Updating {}..{}\nFast-forward",
            short(&local.to_hex()),
            short(&theirs.to_hex())
        );
        crate::local_store::refresh_fetched(ws)?;
        done.print();
        return Ok(());
    }
    let who = signature(backend, Some(ws))?;
    if rebase {
        let Some(outgoing) = store.outgoing(branch)? else {
            bail!("the local branch cannot be related to the fetched commits");
        };
        Plan::make(backend, ws, want)?.refuse("pull", true)?;
        return local_merge::begin_rebase(backend, ws, store, branch, outgoing, theirs, &who);
    }
    let bases = store.merge_bases(local, theirs)?;
    if bases.len() > 1 {
        return Err(Rejected(
            "the local branch and the fetched commits have several merge bases, which a pull does not merge yet\n\
             hint: `pyn pull --rebase` replays your commits instead; nothing was changed"
                .into(),
        )
        .into());
    }
    let base = bases.first().copied();
    let source = format!("origin/{up}");
    let joined = store.join_trees((backend, ws), base, local, theirs, ("HEAD", &source))?;
    if !joined.tangled.is_empty() {
        return Err(Rejected(format!(
            "error: the pull would merge a file and a folder of the same name; nothing was changed\n\t{}",
            joined.tangled.join("\n\t")
        ))
        .into());
    }
    let api = backend.pyn_server("pull")?;
    let url = format!("{}/{}", api.base, api.repo.as_deref().unwrap_or_default());
    let into = if matches!(branch, "main" | "master") {
        String::new()
    } else {
        format!(" into {branch}")
    };
    let message = format!("Merge branch '{up}' of {url}{into}\n");
    if !joined.conflicts.is_empty() {
        Plan::make(backend, ws, want)?.refuse("pull", true)?;
        let stop = local_merge::Stop {
            orig: local,
            theirs,
            message,
        };
        return local_merge::stop_merge(backend, ws, store, branch, stop, joined);
    }
    let (tree, trees) = build_trees(&joined.files)?;
    let repo = store.repo();
    for (_, body) in trees {
        repo.objects().write(Kind::Tree, &body)?;
    }
    let record = Commit {
        tree,
        parents: vec![local, theirs],
        author: who.clone(),
        committer: who,
        extra_headers: Vec::new(),
        message: message.into_bytes(),
    };
    let tip = repo
        .objects()
        .write(Kind::Commit, &record.encode(ALGORITHM)?)?;
    let (merged, edited) = merged_files(store, ws, (local, theirs, tip), &joined.moves)?;
    let want = Request {
        tip: Some(tip),
        carried: &joined.moves,
        ..want
    };
    let mut plan = Plan::make(backend, ws, want)?;
    plan.block(edited);
    plan.refuse("pull", true)?;
    // The branch moves last, as in git: what a failure leaves undone is brought by the next pull.
    let done = plan.apply(backend, ws, pinned.as_ref())?;
    write_merged(store, ws, &merged)?;
    let merge = Reason::new(&tip, "pull: Merge made by the 'ort' strategy.");
    store.move_branch((branch, "pulling"), Expect::Id(local), &tip, merge)?;
    // Keeping one's own version under the lock is a choice made against the fetched one.
    crate::edit_base::record_kept(backend, ws, store, (tip, &theirs), &joined.kept)?;
    for path in joined.kept {
        println!("Kept your version of {path}: you hold its lock");
    }
    println!("Merge made by the 'ort' strategy.");
    crate::local_store::refresh_fetched(ws)?;
    done.print();
    Ok(())
}

/// A file the merge rewrites, with its new content and what was in the workspace.
type MergedFile = (String, Entry, Seen);

/// The files whose content the merge made: the new tip differs from the local one and from the fetched one. With them
/// those that carry uncommitted changes.
fn merged_files(
    store: &LocalStore,
    ws: &Workspace,
    (local, theirs, tip): (ObjectId, ObjectId, ObjectId),
    moves: &[(String, String)],
) -> Result<(Vec<MergedFile>, Vec<String>)> {
    let tree = |c| store.tree_of(Some(c));
    let (local_tree, tip_tree, their_tree) = (tree(local)?, tree(tip)?, tree(theirs)?);
    let theirs_files = store.work_files(their_tree.as_ref())?;
    let state = ws.load_state()?;
    let index = crate::staging::Index::load(ws)?;
    let local_files = store.work_files(local_tree.as_ref())?;
    let (mut out, mut edited) = (Vec::new(), Vec::new());
    for change in
        store
            .repo()
            .diff_trees(local_tree.as_ref(), tip_tree.as_ref(), &Pathspec::default())?
    {
        let path = String::from_utf8_lossy(&change.path).into_owned();
        let carried = moves
            .iter()
            .find(|(_, new)| *new == path)
            .map(|(old, _)| old);
        let Some(new) = change.new else { continue };
        if (change.old.is_none() && carried.is_none())
            || !new.mode.is_file()
            || pyn_gitwork::skip_entry(&change.path, new.mode)
            || theirs_files.get(&change.path) == Some(&new)
        {
            continue;
        }
        if let Some(old) = carried {
            let seen = Seen::at(ws, old)?;
            let was = local_files.get(old.as_bytes());
            let staged = index.entries.contains_key(old.as_str());
            let unchanged = match was {
                Some(was) => {
                    let id = hash_of(&store.repo().blob(&was.id)?);
                    seen.is(api_mode(was.mode)?, &id)
                }
                None => false,
            };
            if staged || (seen.exists() && !unchanged) {
                edited.push(old.clone());
            }
            out.push((path, new, Seen::NOTHING));
            continue;
        }
        let seen = Seen::at(ws, &path)?;
        if seen.exists() && !seen.recorded(ws, &path, state.get(&path))? {
            edited.push(path.clone());
        }
        out.push((path, new, seen));
    }
    Ok((out, edited))
}

fn write_merged(store: &LocalStore, ws: &Workspace, merged: &[MergedFile]) -> Result<()> {
    let mut state = ws.load_state()?;
    for (path, new, seen) in merged {
        let bytes = store.repo().blob(&new.id)?;
        let target = ws.dest(path)?;
        seen.check(ws, path)?;
        set_read_only(&target, false)?;
        ws.write_file(path, &bytes)?;
        let mode = api_mode(new.mode)?;
        localfile::apply(&target, path, mode)?;
        if let Some(known) = state.get_mut(path) {
            known.hash = hash_of(&bytes);
            known.file_mode = mode;
        }
    }
    ws.save_state(&state)
}

/// What the server's refusal means for the person pushing, in git's words where git has them.
pub fn explain_push(err: anyhow::Error, branch: &str) -> anyhow::Error {
    if err
        .downcast_ref::<crate::client::HttpError>()
        .is_some_and(|e| e.status == 413)
    {
        return anyhow::anyhow!(
            "{}; {}\nnothing was pushed; the server is unchanged",
            transfer::refused_by_front("the pyn server", "the push request"),
            transfer::lower_part_size()
        );
    }
    let Some(e) = err.downcast_ref::<ApiError>() else {
        return err;
    };
    let (headline, hint) = match e.code.as_str() {
        "not_fast_forward" | "stale_base" | "merge_stale" => (
            format!(" ! [rejected]        {branch} -> {branch} (non-fast-forward)"),
            "Updates were rejected because the server has commits you do not have locally.\n\
             hint: Run `pyn pull` to bring them in and merge them, then push again.",
        ),
        "lock_required" => (
            format!(" ! [rejected]        {branch} -> {branch} (lock required)"),
            "An exclusive path needs your live lock when you push, also a file added where one was deleted; a lease \
             can lapse while you work.\n\
             hint: Run `pyn lock <path>` for the path named above, then push again.",
        ),
        "lock_held" if let Some(lock) = e.lock.as_ref().filter(|l| l.agent.is_some()) => {
            let hint = if crate::agents::is_agent() {
                "Another agent of your account holds the lock on an exclusive path in your commits."
            } else {
                "One of your agents holds the lock on an exclusive path in your commits.\n\
                 hint: Run `pyn unlock <path>` to release it, or `pyn lock --take-over <path>` to take it, then push again."
            };
            let text = format!(
                " ! [rejected]        {branch} -> {branch} (locked by {})\nerror: failed to push some refs: {}\nhint: {hint}\nnothing was pushed; the server is unchanged",
                crate::agents::holder(lock),
                e.message
            );
            return LockRejected(text).into();
        }
        "lock_held" => (
            format!(" ! [rejected]        {branch} -> {branch} (locked by someone else)"),
            "Another person holds the lock on an exclusive path in your commits.\n\
             hint: Wait for them to release it, or ask them; their version has to come in first.",
        ),
        "object_missing" => (
            format!(" ! [rejected]        {branch} -> {branch} (object missing)"),
            "The server lacks a file the commits need.\nhint: Push again to upload it.",
        ),
        "push_invalid" => (
            format!(" ! [rejected]        {branch} -> {branch} (invalid push)"),
            "The server could not accept the commits as sent.",
        ),
        "push_unsupported" => (
            format!(" ! [rejected]        {branch} -> {branch} (not supported yet)"),
            "The server does not accept this kind of commit yet, for example a submodule, or one that changes nothing on an older server.",
        ),
        "push_too_large" => (
            format!(" ! [rejected]        {branch} -> {branch} (too many file changes)"),
            "The push changes more files than the server accepts at once.\n\
             hint: Push the commits in smaller batches.",
        ),
        "merge_conflict" => (
            format!(" ! [rejected]        {branch} -> {branch} (merge conflict)"),
            "A merge commit settles an exclusive file that both sides changed, or that one side deleted, which needs your lock.\n\
             hint: Take the lock with `pyn lock <path>` for the path named above, then push again.",
        ),
        "storage_limit_reached" => (
            format!(" ! [rejected]        {branch} -> {branch} (storage limit)"),
            "The repository has reached its storage limit.",
        ),
        "leftover_upload_limit_reached" => (
            format!(" ! [rejected]        {branch} -> {branch} (failed upload leftovers)"),
            "Failed uploads have filled the repository's leftover ceiling; an administrator frees them with `pyn-server reclaim-failed-uploads`.",
        ),
        "owner_frozen" => (
            format!(" ! [rejected]        {branch} -> {branch} (owner frozen)"),
            "The owner of this repository is frozen: reads continue, but every write is refused until an administrator unfreezes it.",
        ),
        "forbidden" => (
            format!(" ! [rejected]        {branch} -> {branch} (forbidden)"),
            "You need the checkin permission on this repository, `restore` to push a restore, and `edit_policy` to change `.pyn/pyn.toml` on the default branch.",
        ),
        "invalid_rules" => (
            format!(" ! [rejected]        {branch} -> {branch} (invalid policy)"),
            "The policy file in your commits does not validate.\n\
             hint: Fix `.pyn/pyn.toml` and commit the fix, or drop the bad commit with `pyn reset HEAD~<n>` (see `pyn reset --help`), then push again.",
        ),
        _ => return err,
    };
    let text = format!(
        "{headline}\nerror: failed to push some refs: {}\nhint: {hint}\nnothing was pushed; the server is unchanged",
        e.message
    );
    if matches!(e.code.as_str(), "lock_required" | "lock_held") {
        LockRejected(text).into()
    } else {
        Rejected(text).into()
    }
}

/// `pyn push` with `local_store` on: uploads the blobs, then sends the local commits and trees in one request.
/// Whether a branch is on the server afterwards: a push that only deletes sends none.
pub fn push(backend: &dyn Backend, ws: &Workspace, mut req: ServerPush) -> Result<bool> {
    if req.delete
        && req.refspecs.is_empty()
        && let Some(only) = req.repository.take_if(|r| r != "origin")
    {
        req.refspecs.push(only);
    }
    merging::refuse_during_merge(ws, "push")?;
    let Some(store) = LocalStore::open(ws) else {
        bail!("the local store is empty; run `pyn fetch` first");
    };
    if let Some(remote) = &req.repository
        && remote != "origin"
    {
        bail!("'{remote}' does not appear to be a remote; the server is `origin`");
    }
    if req.delete {
        if req.tags {
            eprintln!("fatal: options '--delete' and '--tags' cannot be used together");
            crate::workspace_lock::exit(128);
        }
        return delete_remote(backend, Some(&store), &req).map(|()| false);
    }
    let api = backend.pyn_server("push")?;
    let sorted = crate::push_tags::sort(api, &store, &branch::name(Some(ws)), &req)?;
    let current = branch::name(Some(ws));
    let mut follow_after = false;
    let pairs: Vec<(String, String)> = if req.refspecs.is_empty() && !req.tags {
        if branch::is_detached(Some(ws)) {
            bail!("You are not currently on a branch; name the branch to push, or switch to one");
        }
        // A clone of an empty repository follows the branch of its name once that push succeeds.
        let unborn = store.upstream(&current)?.is_none()
            && store.published(&current)?.is_none()
            && backend.head_commit()?.is_none();
        let remote = match store.upstream(&current)? {
            Some(remote) => remote,
            None if unborn => {
                follow_after = true;
                current.clone()
            }
            None => {
                if store.tip(&current)?.is_none() {
                    bail!("You are not currently on a branch with commits.");
                }
                bail!(
                    "The current branch {current} has no upstream branch.\n\
                     To push the current branch and set the remote as upstream, use\n\n    pyn push --set-upstream origin {current}"
                );
            }
        };
        vec![(current.clone(), remote)]
    } else {
        sorted.branches
    };
    if req.force && !pairs.is_empty() {
        crate::usage_error(
            "a forced push of a branch is not available on a pyn server; `--force` moves tags",
        );
    }
    // Like git, every refspec is checked before anything is sent, then every branch is tried and each refusal is reported.
    for (local, _) in &pairs {
        if !local.starts_with(TAG_SOURCE) && store.tip(local).ok().flatten().is_none() {
            return Err(Rejected(format!("error: src refspec {local} does not match any")).into());
        }
    }
    let doomed = match sorted.deletes.is_empty() {
        true => Vec::new(),
        false => crate::push_tags::doomed(api, &sorted.deletes)?,
    };
    let (mut sent, mut errors) = (false, Vec::new());
    for (local, remote) in &pairs {
        let pushed = match push_branch(backend, ws, &store, (local, remote)) {
            // A repository made again under its old name lacks what the records say it has.
            Err(e)
                if (is_code(&e, "commit_not_found") || is_code(&e, "push_invalid"))
                    && forget_deleted(&store)? =>
            {
                push_branch(backend, ws, &store, (local, remote))
            }
            pushed => pushed,
        };
        match pushed {
            Ok(()) => {
                sent = true;
                if (req.set_upstream || follow_after) && !local.starts_with(TAG_SOURCE) {
                    store.set_upstream(local, Some(remote))?;
                }
                if req.set_upstream && !local.starts_with(TAG_SOURCE) {
                    println!("branch '{local}' set up to track 'origin/{remote}'.");
                }
            }
            Err(e) if is_code(&e, "push_invalid") => errors.push(explain_push(e, remote)),
            Err(e) => errors.push(e),
        }
    }
    if !sorted.tags.is_empty() {
        match crate::push_tags::publish(api, &store, &sorted.tags) {
            Ok(changed) if !changed && pairs.is_empty() && sorted.deletes.is_empty() => {
                println!("Everything up-to-date");
            }
            Ok(_) => {}
            Err(e) => errors.push(e),
        }
    } else if req.tags && pairs.is_empty() && sorted.deletes.is_empty() {
        println!("Everything up-to-date");
    }
    if let Err(e) = delete_all(api, Some(&store), &doomed) {
        errors.push(e);
    }
    if errors.is_empty() {
        return Ok(!pairs.is_empty());
    }
    if sent {
        crate::standalone::connected(ws)?;
    }
    Err(join_refusals(errors))
}

/// One error as it is; several as one of the first's kind with every text, so each refused branch is reported.
fn join_refusals(mut errors: Vec<anyhow::Error>) -> anyhow::Error {
    if errors.len() == 1 {
        return errors.remove(0);
    }
    let text = errors
        .iter()
        .map(|e| e.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    match errors.first() {
        Some(e) if e.is::<LockRejected>() => LockRejected(text).into(),
        Some(e) if e.is::<Rejected>() => Rejected(text).into(),
        _ => anyhow::anyhow!(text),
    }
}

/// `push --delete <name>` and `push origin :<name>`: removes branches and tags from the server.
pub fn delete_remote(
    backend: &dyn Backend,
    store: Option<&LocalStore>,
    req: &ServerPush,
) -> Result<()> {
    let api = backend.pyn_server("push")?;
    if req.refspecs.is_empty() && req.repository.as_deref().is_none_or(|r| r == "origin") {
        bail!("--delete doesn't make sense without any refs");
    }
    let mut specs = req.refspecs.clone();
    if specs.is_empty()
        && let Some(only) = req.repository.clone().filter(|r| r != "origin")
    {
        specs.push(only);
    }
    delete_all(api, store, &crate::push_tags::doomed(api, &specs)?)
}

/// Removes each ref on its own, as git does.
fn delete_all(api: &Api, store: Option<&LocalStore>, doomed: &[Ref]) -> Result<()> {
    let url = format!("{}/{}", api.base, api.repo.as_deref().unwrap_or_default());
    let (mut header, mut refused) = (false, Vec::new());
    for doomed in doomed {
        let (name, sent) = match doomed {
            Ref::Branch(name) => (name, delete_branch(api, store, name)),
            Ref::Tag(name) => (name, delete_tag(api, name)),
        };
        match sent {
            Ok(()) => {
                if !std::mem::replace(&mut header, true) {
                    println!("To {url}");
                }
                println!(" - [deleted]         {name}");
            }
            Err(e) => {
                refused.push(format!(" ! [remote rejected] {name} ({e:#})"));
                // The server was not reached, so no later ref would be.
                if !e.is::<ApiError>() && !e.is::<HttpError>() {
                    break;
                }
            }
        }
    }
    if refused.is_empty() {
        return Ok(());
    }
    refused.push(format!("error: failed to push some refs to '{url}'"));
    Err(Rejected(refused.join("\n")).into())
}

fn delete_tag(api: &Api, name: &str) -> Result<()> {
    let route = api.repo_route(route("/tags/{*}", &[&name]))?;
    api.send(api.request(Method::DELETE, &route))?;
    Ok(())
}

const TAG_SOURCE: &str = "refs/tags/";

/// The commit a push of `local` sends: a branch's tip, or what a lightweight tag source points at.
fn source_tip(store: &LocalStore, local: &str, branch: &str) -> Result<Option<ObjectId>> {
    let Some(tag) = local.strip_prefix(TAG_SOURCE) else {
        return store.tip(local);
    };
    let Some(id) = store.repo().refs().resolve(local)? else {
        return Ok(None);
    };
    if store.repo().objects().read(&id)?.kind != Kind::Commit {
        return Err(Rejected(format!(
            " ! [remote rejected] {tag} -> {branch} (not a commit)"
        ))
        .into());
    }
    Ok(Some(id))
}

fn delete_branch(api: &Api, store: Option<&LocalStore>, name: &str) -> Result<()> {
    let fetched = match store {
        Some(store) => store.remote_tip(name)?,
        None => None,
    };
    let route = api.repo_route(route("/branches/{*}", &[&name]))?;
    api.send(
        api.request(Method::DELETE, &route)
            .query(&[("force", true)]),
    )?;
    if let (Some(store), Some(at)) = (store, fetched) {
        store.keep_deleted(&at)?;
        store
            .repo()
            .refs()
            .delete(&tracking_ref(name), Expect::Any)?;
    }
    Ok(())
}

/// Drops the records of the tips deleted in this repository; false if there was none.
fn forget_deleted(store: &LocalStore) -> Result<bool> {
    let Some(prefix) = deleted_refs()? else {
        return Ok(false);
    };
    let records = store.repo().refs().list(&prefix)?;
    for (name, _) in &records {
        store.repo().refs().delete(name, Expect::Any)?;
    }
    Ok(!records.is_empty())
}

/// Sends the commits of the local branch `local` that the server's `branch` lacks, or makes `branch` at a commit the
/// server has. A `push_invalid` comes back as the server gave it.
fn push_branch(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    (local, branch): (&str, &str),
) -> Result<()> {
    let Some(tip) = source_tip(store, local, branch)? else {
        bail!("src refspec {local} does not match any");
    };
    let api = backend.pyn_server("push")?;
    let (found, published) = store.base_on_server(api, Some(branch), tip)?;
    let has_branch = found.is_some();
    let on_server = published.filter(|_| has_branch);
    let now = found.and_then(|found| found.commit);
    let stale = has_branch && store.remote_tip(branch)?.map(|at| at.to_hex()) != now;
    let takes_sides = || {
        let api = backend.pyn_server("push").ok();
        api.and_then(packed::capabilities)
            .is_some_and(|c| c.push_side_commits)
    };
    let outgoing = store.outgoing_with(Some(tip), published, takes_sides)?;
    let behind = outgoing.is_none() && has_branch;
    if behind && now == Some(tip.to_hex()) {
        if stale {
            store.pushed(api, branch, &tip)?;
        }
        println!("Everything up-to-date");
        return Ok(());
    }
    let forward = forwarded::standing(store, local).filter(|f| f.destination == branch);
    let current = local == crate::branch::name(Some(ws));
    let builds_on = match published {
        Some(p) => store.reaches(tip, &p)?,
        None => true,
    };
    if behind || !builds_on {
        if let Some(forward) = forward.as_ref().filter(|_| !behind) {
            let noted = forward.to().ok().map(|to| to.to_hex());
            let steps = noted.and_then(|to| {
                merge_again(store, (local, branch), (current, stale), short(&to)).ok()
            });
            if let Some(steps) = steps {
                eprintln!(
                    "hint: Merging them with `pyn pull` makes the push need your lock on the exclusive files the \
                     fast-forward changed; to merge on top of them instead, {steps}."
                );
            }
        }
        return Err(explain_push(
            ApiError {
                code: "not_fast_forward".into(),
                status: 409,
                message: "the local branch does not build on the server's latest commit".into(),
                methods: None,
                lock: None,
                request_id: None,
                operation_id: None,
            }
            .into(),
            branch,
        ));
    }
    // A push that was killed once the server had it, before the branch here recorded that: it released the locks
    // and left the branch behind, so a rerun is refused for either.
    let arrived = |sent: &[Written]| -> Result<bool> {
        let there = backend
            .pyn_server("push")
            .and_then(|api| api.list_branches())
            .is_ok_and(|heads| {
                heads
                    .iter()
                    .any(|b| b.name == branch && b.commit == Some(tip.to_hex()))
            });
        if !there {
            return Ok(false);
        }
        store.pushed(api, branch, &tip)?;
        crate::edit_base::forget_pushed(ws, store, sent)?;
        if current {
            crate::workspace_lock::take_after(
                ws,
                "the commits are on the server, but this workspace does not have their revisions yet; run `pyn update`",
            )?;
            sync::update_pulled(backend, ws, &tip.to_hex())?;
        }
        println!("Everything up-to-date");
        Ok(true)
    };
    let Some(outgoing) = outgoing else {
        // A push needs a new commit; a branch made at one the server has does not.
        if let Err(refused) = branch::create(backend, api, branch, Some(&tip.to_hex())) {
            return if arrived(&[])? { Ok(()) } else { Err(refused) };
        }
        store.pushed(api, branch, &tip)?;
        println!(
            "To {}/{}\n * [new branch]      {} -> {branch}",
            api.base,
            api.repo.as_deref().unwrap_or_default(),
            local.strip_prefix(TAG_SOURCE).unwrap_or(local)
        );
        return Ok(());
    };
    // Walks the server's history, so only where a note stands or a hint is built.
    let held = || -> Result<bool> {
        let stored = store.on_server()?;
        Ok(outgoing.commits.iter().all(|c| stored.contains(c)))
    };
    // Only exactly what fast-forward merges made, from a commit the server's head holds, goes as the server's own
    // merge, with its rules; anything else is pushed and needs the locks.
    if let Some(forward) = &forward
        && let (from, to) = (forward.from()?, forward.to()?)
        && to == tip
        && let Some(head) = on_server
        && held()?
        && store.ancestors(Some(head))?.contains(&from)
    {
        check_resolved(ws, store, &outgoing, branch)?;
        let response = fast_forward_remote(backend, branch, (&head, &to))?;
        store.pushed(api, branch, &to)?;
        if current {
            adopt_pushed(backend, ws, store, (local, &to), pushed_paths(&response))?;
        }
        return print_pushed(backend, (published, to), (local, branch), &response);
    }
    check_resolved(ws, store, &outgoing, branch)?;
    if current {
        crate::edit_base::record_missed(ws, store, &tip)?;
    }
    let sent = check_edit_bases(backend, ws, store, &outgoing, (published, branch))?;
    let upstream = store.upstream(local)?;
    let again = || -> Result<Option<String>> {
        match on_server {
            Some(_) if upstream.as_deref().is_none_or(|up| up == branch) && held()? => {
                Ok(Some(format!(
                    "hint: The server already has these commits, so merging them onto its head can publish them: {}, \
                     then push again.",
                    merge_again(
                        store,
                        (local, branch),
                        (current, stale),
                        short(&tip.to_hex())
                    )?
                )))
            }
            _ => Ok(None),
        }
    };
    let publish = || -> Result<String> {
        let start = published.context("the push builds on no commit of the server")?;
        Ok(format!(
            "This push is judged by the commit where '{local}' starts, but until the server has '{branch}' it grants locks \
             by its default branch. Publish that commit first with {}.",
            publish_start(store, (local, branch), current, &start)?
        ))
    };
    if let Err(refused) = check_locks(
        backend,
        (ws, store),
        &outgoing,
        (local, branch),
        (on_server, stale),
        &again,
        &publish,
    ) {
        return if arrived(&sent)? {
            Ok(())
        } else {
            Err(refused)
        };
    }
    let (blobs, commits, trees) = store.plan(&outgoing)?;
    note_unrecorded_restores(backend, store, &outgoing)?;
    let packed = backend
        .pyn_server("push")
        .ok()
        .filter(|api| packed::offered(api));
    let answer = match packed {
        Some(api) => push_packed(api, store, branch, &blobs, (&commits, &trees)),
        None => {
            for (id, path) in &blobs {
                let bytes = store
                    .repo()
                    .blob(id)
                    .with_context(|| format!("blob {id} is not in the local store"))?;
                let size = bytes.len() as u64;
                let sent = backend
                    .upload_bytes(bytes)
                    .map_err(|e| transfer::naming(e, path, size))?;
                if sent != id.to_hex() {
                    bail!("the server stored a file as {sent}, not {id}");
                }
            }
            backend.push_commits(&api::PushRequest {
                branch: Some(branch.to_string()),
                commits: commits.iter().map(|(id, body)| encode(id, body)).collect(),
                trees: trees.iter().map(|(id, body)| encode(id, body)).collect(),
                edited_from: Default::default(),
            })
        }
    };
    if let Err(e) = &answer
        && is_code(e, "not_fast_forward")
        && arrived(&sent)?
    {
        return Ok(());
    }
    // The listing `check_locks` reads shows no gap where only the start of the branch has a file exclusive.
    let withheld = |e: &ApiError| -> Result<Option<String>> {
        let (None, Some(base), "lock_required") = (on_server, outgoing.base, e.code.as_str())
        else {
            return Ok(None);
        };
        let (begun, paths) = (
            BranchStart::at(backend, &base)?,
            store.outgoing_paths(&outgoing)?,
        );
        let mut exclusive = paths
            .iter()
            .filter(|p| begun.mode(p) == Some(api::Mode::Exclusive));
        if !exclusive.any(|p| begun.withholds(p)) {
            return Ok(None);
        }
        Ok(Some(format!(
            " ! [rejected]        {branch} -> {branch} (lock required)\nerror: failed to push some refs: {}\nhint: {}\n\
             hint: {RUN_LOCK}\nnothing was pushed; the server is unchanged",
            e.message,
            publish()?
        )))
    };
    let response = answer.map_err(|e| {
        if is_code(&e, "push_invalid") {
            return e;
        }
        let refused = e
            .downcast_ref::<ApiError>()
            .and_then(|e| withheld(e).ok().flatten());
        if let Some(refused) = refused {
            return LockRejected(refused).into();
        }
        let mut hints = Vec::new();
        if is_code(&e, "lock_required") {
            hints.extend(stale.then(|| format!("hint: {}", fetch_first(branch))));
            hints.extend(again().ok().flatten());
        }
        match explain_push(e, branch).downcast::<LockRejected>() {
            Ok(refused) if hints.is_empty() => refused.into(),
            Ok(refused) => LockRejected(format!("{refused}\n{}", hints.join("\n"))).into(),
            Err(e) => e,
        }
    })?;
    let mut head = parse_id(&response.head)?;
    let changed = pushed_paths(&response);
    // A policy commit can make the server add conversion commits on top; `fetch` brings them in.
    let policy_pushed = changed.iter().any(|p| p.path == crate::policy::POLICY_PATH);
    let merged = outgoing
        .order
        .iter()
        .any(|c| store.repo().commit(c).is_ok_and(|c| c.parents.len() > 1));
    if head != tip && !policy_pushed && !merged {
        bail!("the server's head {head} is not the pushed commit {tip}");
    }
    head = tip;
    store.pushed(api, branch, &head)?;
    if current {
        crate::workspace_lock::take_after(
            ws,
            "the commits are on the server, but this workspace does not have their revisions yet; run `pyn update`",
        )?;
    }
    crate::edit_base::forget_pushed(ws, store, &sent)?;
    if current {
        adopt_pushed(backend, ws, store, (local, &tip), changed)?;
        // As after a commit that was killed before it cleared what it took.
        crate::staging::Index::drop_committed(ws)?;
    }
    print_pushed(backend, (published, head), (local, branch), &response)
}

/// The commands that make the local branch the server's `branch` again and merge `source` into it; `stale` is whether
/// `origin/<branch>` is not where the server has it.
fn merge_again(
    store: &LocalStore,
    (local, branch): (&str, &str),
    (current, stale): (bool, bool),
    source: &str,
) -> Result<String> {
    let fetch = if stale { "`pyn fetch`, then " } else { "" };
    let first = before_reset(store, (local, branch), current)?;
    Ok(format!(
        "run {fetch}{first}`pyn reset --hard origin/{branch}` (this discards uncommitted changes), then `pyn merge {source}`"
    ))
}

/// The commands before a `pyn reset` of `local` to `origin/<branch>`, each with its "then".
fn before_reset(
    store: &LocalStore,
    (local, branch): (&str, &str),
    current: bool,
) -> Result<String> {
    let mut steps = switch_first(local, current);
    // `pyn reset` reaches the server's head only on a branch that follows it.
    if store.upstream(local)?.as_deref() != Some(branch) {
        steps.push_str(&format!(
            "`pyn branch --set-upstream-to=origin/{branch} {local}` (the branch then follows origin/{branch}), then "
        ));
    }
    Ok(steps)
}

/// The switch to `local` before a command that moves the current branch, with its "then"; nothing when it is `current`.
fn switch_first(local: &str, current: bool) -> String {
    match current {
        true => String::new(),
        false => format!("`pyn switch {local}`, then "),
    }
}

/// Says so when the server is too old to record the restores in the commits it is sent.
fn note_unrecorded_restores(
    backend: &dyn Backend,
    store: &LocalStore,
    outgoing: &Outgoing,
) -> Result<()> {
    let mut restores = false;
    for id in &outgoing.order {
        let headers = store.repo().commit(id)?.extra_headers;
        restores |= headers.iter().any(|(n, _)| n.as_slice() == RESTORED_FROM);
    }
    let recorded = || {
        let api = backend.pyn_server("push").ok();
        api.and_then(packed::capabilities)
            .is_some_and(|c| c.push_restores)
    };
    if restores && !recorded() {
        eprintln!(
            "note: this server is too old to record a restore; the restored files are pushed as ordinary revisions"
        );
    }
    Ok(())
}

/// Moves the server's `branch` from the head `from` to `target`, a commit it holds that descends from it.
fn fast_forward_remote(
    backend: &dyn Backend,
    branch: &str,
    (from, target): (&ObjectId, &ObjectId),
) -> Result<api::PushResponse> {
    let api = backend.pyn_server("push")?;
    let body = api::MergeRequest {
        source: target.to_hex(),
        target: Some(branch.to_string()),
        fast_forward: Some(api::MergeFastForward::Only),
        message: None,
        expect_target: Some(from.to_hex()),
        resolutions: Vec::new(),
    };
    let report: api::MergeReport = api
        .send(
            api.request(Method::POST, &api.repo_route("/merge")?)
                .json(&body),
        )
        .map_err(|e| explain_push(e, branch))?
        .json()?;
    if report.outcome != api::MergeOutcome::FastForward {
        return Err(Rejected(format!(
            " ! [rejected]        {branch} -> {branch} (not a fast-forward)\n\
             hint: Run `pyn pull`, then push again.\nnothing was pushed; the server is unchanged"
        ))
        .into());
    }
    let mut paths: Vec<api::PushedPath> = report
        .changes
        .iter()
        .map(|c| api::PushedPath {
            path: c.path.clone(),
            revision: c.revision,
            mode: c.mode,
            deleted: false,
        })
        .collect();
    paths.extend(
        report
            .removed
            .into_iter()
            .flatten()
            .map(|path| api::PushedPath {
                path,
                revision: Some(0),
                mode: api::Mode::Shared,
                deleted: true,
            }),
    );
    Ok(api::PushResponse {
        branch: branch.to_string(),
        head: target.to_hex(),
        created: false,
        revisions: Vec::new(),
        stranded: report.stranded,
        released_locks: Vec::new(),
        paths,
        counts: Some(api::PushCounts {
            commits: 0,
            revisions: 0,
        }),
    })
}

/// Records in the workspace the revisions, modes and read-only bits the server now has for the branch `local`, pushed at
/// `tip`. What other commands did while the push ran stays.
fn adopt_pushed(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    (local, tip): (&str, &ObjectId),
    changed: Vec<api::PushedPath>,
) -> Result<()> {
    crate::workspace_lock::take_after(
        ws,
        "the commits are on the server, but this workspace does not have their revisions yet; run `pyn update`",
    )?;
    if branch::name(Some(ws)) != local {
        return Ok(());
    }
    let policy_pushed = changed.iter().any(|p| p.path == crate::policy::POLICY_PATH);
    let (gone, kept): (Vec<_>, Vec<_>) = changed.iter().partition(|p| p.deleted);
    let files = store.work_files(store.tree_of(Some(*tip))?.as_ref())?;
    let contents = kept
        .iter()
        .map(|p| {
            let file = files.get(p.path.as_bytes()).with_context(|| {
                format!(
                    "the server made a revision of {}, which the pushed commit lacks",
                    p.path
                )
            })?;
            Ok((p, file.id.to_hex(), api_mode(file.mode)?))
        })
        .collect::<Result<Vec<_>>>()?;
    let made: Vec<_> = contents
        .iter()
        .map(|(p, hash, file_mode)| (p.path.as_str(), p.revision, hash.as_str(), *file_mode))
        .collect();
    if store.tip(local)?.as_ref() == Some(tip) && !merging::in_progress(ws) {
        sync::after_commits(backend, ws, &made)?;
        if !gone.is_empty() {
            let mut state = ws.load_state()?;
            for p in gone {
                state.remove(&p.path);
            }
            ws.save_state(&state)?;
        }
    } else {
        let mut state = ws.load_state()?;
        for &(path, revision, ..) in &made {
            if let Some(known) = state.get_mut(path) {
                known.revision = revision;
            }
        }
        ws.save_state(&state)?;
    }
    if policy_pushed {
        sync::refresh_read_only(backend, ws)?;
    }
    if policy_pushed || kept.iter().any(|p| p.mode == api::Mode::Exclusive) {
        let pushed = kept.iter().map(|p| p.path.as_str()).collect();
        sync::after_push(backend, ws, &pushed)?;
    } else {
        sync::after_shared_push(ws, kept.iter().map(|p| p.path.as_str()))?;
    }
    Ok(())
}

/// Each path the push changed at its last revision: the server's list, or one made from the full revisions of a server
/// that does not send it.
fn pushed_paths(response: &api::PushResponse) -> Vec<api::PushedPath> {
    if response.counts.is_some() {
        return response.paths.clone();
    }
    let mut last = BTreeMap::new();
    for rev in &response.revisions {
        last.insert(
            rev.path.as_str(),
            api::PushedPath {
                path: rev.path.clone(),
                revision: rev.id,
                // Unrecorded is treated as exclusive, which asks the server for the path's mode and lock.
                mode: rev.mode.unwrap_or(api::Mode::Exclusive),
                deleted: rev.deleted,
            },
        );
    }
    last.into_values().collect()
}

/// One packed push, streamed as it is built: small blobs, the assemblies of large ones (their chunks go up first, in
/// parallel), trees and commits. Small blobs past `api.part_size` or `PACK_BLOBS` go up first in packs of their own.
fn push_packed(
    api: &Api,
    store: &LocalStore,
    branch: &str,
    blobs: &[(ObjectId, String)],
    (commits, trees): (&Trees, &Trees),
) -> Result<api::PushResponse> {
    let mut small = Vec::new();
    let mut assemblies = Vec::new();
    let mut held = pyn_pack::MAGIC.len() + 1;
    let framed = |body: usize| body.saturating_add(pyn_pack::FRAME_HEAD);
    let read = |id: &ObjectId| {
        store
            .repo()
            .blob(id)
            .with_context(|| format!("blob {id} is not in the local store"))
    };
    for (id, path) in blobs {
        let bytes = read(id)?;
        if bytes.len() <= pyn_chunk::SMALL_OBJECT {
            small.push((*id, path, bytes.len()));
            continue;
        }
        let size = bytes.len() as u64;
        let (chunks, whole) =
            transfer::upload_chunks(api, &bytes).map_err(|e| transfer::naming(e, path, size))?;
        if whole != id.to_hex() {
            bail!("blob {id} hashed as {whole} while it was cut into chunks");
        }
        let chunks = chunks
            .iter()
            .map(|c| parse_id(c))
            .collect::<Result<Vec<_>>>()?;
        held += framed(chunks.len() * 32);
        assemblies.push((*id, chunks));
    }
    held += trees
        .iter()
        .chain(commits)
        .map(|(_, body)| framed(body.len()))
        .sum::<usize>();
    let mut room = packed::budget(api).saturating_sub(held);
    let (mut packed, mut aside) = (Vec::new(), Vec::new());
    for (id, path, len) in small {
        match room.checked_sub(framed(len)) {
            Some(left) if packed.len() < packed::PACK_BLOBS => {
                room = left;
                packed.push(id);
            }
            _ => aside.push((id, path, len)),
        }
    }
    packed::store_small(api, &aside, read, &|_| ())?;
    packed::push(api, branch, |pack| {
        for (id, chunks) in &assemblies {
            pack.assemble(id, chunks)?;
        }
        for id in &packed {
            pack.object(FrameKind::Blob, &read(id)?)?;
        }
        for (_, body) in trees {
            pack.object(FrameKind::Tree, body)?;
        }
        for (_, body) in commits {
            pack.object(FrameKind::Commit, body)?;
        }
        Ok(())
    })
}

/// Refuses an exclusive path the outgoing commits change whose content was edited on an older revision than the server
/// commit they build on, or has no record of its revision (an older pyn made it), unless it is the server's own content.
fn check_edit_bases(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    outgoing: &Outgoing,
    (published, branch): (Option<ObjectId>, &str),
) -> Result<Vec<Written>> {
    let writes = store.outgoing_writes(outgoing)?;
    let Some(at) = published.or(outgoing.base) else {
        return Ok(writes);
    };
    let behind = crate::edit_base::stale_in_commits(backend, ws, store, &writes, &at)?;
    if behind.is_empty() {
        return Ok(writes);
    }
    Err(LockRejected(format!(
        " ! [rejected]        {branch} -> {branch} (edited on an older revision)\n\
         error: failed to push some refs: a local commit records changes to an exclusive file made on an older revision \
         than the server has{}\n\
         hint: undo every unpushed commit that changes it with `pyn reset HEAD~<n>`, then \
         commit the file again to keep your changes as the next revision, or `pyn checkout -- <path>` to take the server's\nnothing was pushed; the server is unchanged",
        crate::edit_base::lines(&behind, "the server")
    ))
    .into())
}

/// Refuses an exclusive path in the unpublished commits whose local copy was edited on an older revision than the head
/// its lock was taken at, until one side is kept: the server would take it as an edit of the head.
fn check_resolved(
    ws: &Workspace,
    store: &LocalStore,
    outgoing: &Outgoing,
    branch: &str,
) -> Result<()> {
    if crate::stale_edit::pending(ws)?.is_empty() {
        return Ok(());
    }
    let paths = store.outgoing_paths(outgoing)?;
    match crate::stale_edit::lines(ws, paths.iter().map(String::as_str))? {
        None => Ok(()),
        Some(lines) => Err(LockRejected(format!(
            " ! [rejected]        {branch} -> {branch} (needs resolve)\nerror: failed to push some refs: an exclusive file was edited on an older revision{lines}\nnothing was pushed; the server is unchanged"
        ))
        .into()),
    }
}

const RUN_LOCK: &str = "Run `pyn lock <path>` for each path named above, then push again.";

/// What comes before a lock while `origin/<branch>` is stale: a lock is asked for with the version it has.
fn fetch_first(branch: &str) -> String {
    format!("Run `pyn fetch` first: the server's '{branch}' is not where origin/{branch} says.")
}

/// Refuses before sending when an exclusive path in the unpublished commits lacks the pusher's live lock; the server
/// makes the same check, onto its commit `at`; `stale` is whether `origin/<branch>` is elsewhere. A push that changes the
/// policy is left to the server. `publish` is the hint for a lock that the server grants only once it has the branch.
fn check_locks(
    backend: &dyn Backend,
    (ws, store): (&Workspace, &LocalStore),
    outgoing: &Outgoing,
    (local, branch): (&str, &str),
    (at, stale): (Option<ObjectId>, bool),
    again: &dyn Fn() -> Result<Option<String>>,
    publish: &dyn Fn() -> Result<String>,
) -> Result<()> {
    let writes = store.outgoing_writes(outgoing)?;
    let paths: BTreeSet<&str> = writes
        .iter()
        .flat_map(|w| w.paths.iter().map(|(path, _)| path.as_str()))
        .collect();
    if paths.is_empty() || paths.contains(crate::policy::POLICY_PATH) {
        return Ok(());
    }
    let locks = Locks::fetch(backend)?;
    let declared = store.declared_policy_at_tip(local)?;
    let changed = store.changed_files(outgoing, &writes, at)?;
    // A file the server deleted is not listed; without a policy file its mode is the one it had before.
    let deleted = changed.iter().any(|p| !locks.files.contains_key(p));
    let before = match outgoing.base {
        Some(base) if declared.is_none() && deleted => listing(backend, &base)?.1,
        _ => HashMap::new(),
    };
    let known_mode = |p: &str| match &declared {
        Some(d) => Some(d.mode_for(p)),
        None => before.get(p).map(|shared| match shared {
            true => api::Mode::Shared,
            false => api::Mode::Exclusive,
        }),
    };
    let is_new = |p: &str| !changed.contains(p);
    let mut gaps: Vec<Gap> = paths
        .iter()
        .filter_map(|p| locks.gap(p, known_mode(p), is_new(p)))
        .collect();
    let begun = match (at, outgoing.base) {
        (None, Some(base)) if !gaps.is_empty() => Some(BranchStart::at(backend, &base)?),
        _ => None,
    };
    if let Some(begun) = &begun {
        gaps.retain(|g| begun.mode(&g.path) != Some(api::Mode::Shared));
    }
    if gaps.is_empty() {
        return Ok(());
    }
    // A path the commits change and then leave as the server has it: only an earlier commit needs the lock.
    let undone: BTreeSet<&str> = match (at, outgoing.commits.last()) {
        (Some(at), Some(tip)) => {
            let differs = crate::edit_base::changes(store, Some(at), tip)?;
            let same = gaps.iter().map(|g| g.path.as_str());
            same.filter(|p| !differs.contains_key(*p)).collect()
        }
        _ => BTreeSet::new(),
    };
    // Without a way to leave that commit out, the path needs its lock like the others.
    let squashed = !undone.is_empty()
        && at.is_some()
        && store.published(local)? == at
        && !joins_server_history(store, outgoing, at)?;
    let spared = |p: &str| squashed && undone.contains(p);
    let others = gaps.iter().any(|g| g.holder.is_some());
    let why = if others {
        "locked by someone else"
    } else {
        "lock required"
    };
    let lines: String = gaps
        .iter()
        .map(|g| format!("\n  {}", g.describe()))
        .collect();
    // The existing exclusive files these commits change need their locks held all at once.
    let needed = paths
        .iter()
        .filter(|p| !is_new(p) && !spared(p))
        .filter(|p| {
            let mode = locks.files.get(**p).map(|e| e.mode).or(known_mode(p));
            mode == Some(api::Mode::Exclusive)
        })
        .map(|p| pyn_object::fold_key(p))
        .collect::<BTreeSet<_>>()
        .len();
    let mut hints = Vec::new();
    if stale {
        hints.push(fetch_first(branch));
    }
    let withheld = begun.is_some_and(|u| gaps.iter().any(|g| u.withholds(&g.path)));
    if withheld {
        hints.push(publish()?);
    }
    if gaps.iter().any(|g| !spared(&g.path)) {
        hints.push(match lock_limit(backend) {
            Some(limit) if needed > limit as usize => over_limit(needed, limit, outgoing.commits.len(), local),
            _ if others => "Wait for the holder to release the path, or ask them; for any path without your lock run `pyn lock <path>`, then push again.".into(),
            _ => RUN_LOCK.into(),
        });
    }
    let held: BTreeSet<&str> = (gaps.iter())
        .filter(|g| g.holder.is_some() && !spared(&g.path))
        .map(|g| g.path.as_str())
        .collect();
    hints.extend(way_out(
        (ws, store),
        outgoing,
        &writes,
        (local, branch),
        at,
        &held,
    )?);
    if !undone.is_empty() {
        let paths = undone.iter().copied().collect::<Vec<_>>().join(", ");
        let mut hint = format!(
            "An earlier local commit still changes {paths}, although '{local}' now has the server's file."
        );
        if squashed {
            hint.push_str(&format!(
                " To push without that change, and without its lock, make one commit of your local ones: on '{local}', \
                 run `pyn reset --soft origin/{branch}` (your files stay as they are), then `pyn commit` if \
                 `pyn status` lists staged changes, then push again."
            ));
        }
        hints.push(hint);
    }
    let hint = hints.join("\nhint: ");
    // Someone else's lock refuses the merge too.
    let again = if others { None } else { again().ok().flatten() };
    let again = again.map_or_else(String::new, |a| format!("\n{a}"));
    Err(LockRejected(format!(
        " ! [rejected]        {branch} -> {branch} ({why})\nerror: failed to push some refs: an exclusive path in your commits needs your lock{lines}\nhint: {hint}{again}\nnothing was pushed; the server is unchanged"
    ))
    .into())
}

/// How to push the outgoing commits without their changes to `held`, the paths someone else holds; nothing when that would
/// drop a merge of another server branch.
fn way_out(
    (ws, store): (&Workspace, &LocalStore),
    outgoing: &Outgoing,
    writes: &[Written],
    (local, branch): (&str, &str),
    at: Option<ObjectId>,
    held: &BTreeSet<&str>,
) -> Result<Option<String>> {
    if held.is_empty() {
        return Ok(None);
    }
    let changes = |w: &&Written| w.paths.iter().any(|(path, _)| held.contains(path.as_str()));
    let blocked: HashSet<ObjectId> = writes.iter().filter(changes).map(|w| w.commit).collect();
    let before = outgoing
        .commits
        .iter()
        .take_while(|c| !blocked.contains(*c))
        .count();
    let back = outgoing.commits.get(before..).unwrap_or_default();
    let mut straight =
        !back.is_empty() && !writes.iter().any(|w| w.side && blocked.contains(&w.commit));
    for id in back {
        straight &= store.repo().commit(id)?.parents.len() == 1;
    }
    let current = local == crate::branch::name(Some(ws));
    let (commits, first, target) = if straight {
        let commits = match back.len() {
            1 => format!("the last commit of '{local}'"),
            n => format!("the last {n} commits of '{local}', which become one"),
        };
        let first = switch_first(local, current);
        (commits, first, format!("HEAD~{}", back.len()))
    } else if at.is_some()
        && store.published(local)? == at
        && !joins_server_history(store, outgoing, at)?
    {
        (
            format!("the local commits of '{local}', which become one"),
            before_reset(store, (local, branch), current)?,
            format!("origin/{branch}"),
        )
    } else {
        return Ok(None);
    };
    let held = held.iter().copied();
    crate::lockcheck::take_out(ws, held, &commits, (&first, &target)).map(Some)
}

/// Whether the outgoing commits build on or merge server commits that are not in the history of `at`: making one commit of
/// them all would lose that.
fn joins_server_history(
    store: &LocalStore,
    outgoing: &Outgoing,
    at: Option<ObjectId>,
) -> Result<bool> {
    let held = store.on_server()?;
    let known = store.ancestors(at)?;
    for id in &outgoing.order {
        let parents = store.repo().commit(id)?.parents;
        if held.contains(id)
            || parents
                .iter()
                .any(|p| held.contains(p) && !known.contains(p))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// How many locks one user may hold here; `None` when the server cannot say.
fn lock_limit(backend: &dyn Backend) -> Option<u32> {
    let api = backend.pyn_server("push").ok()?;
    let route = api.repo_route("").ok()?;
    let repo: api::RepoInfo = api.send(api.get(&route)).ok()?.json().ok()?;
    Some(repo.max_locks_per_user)
}

fn over_limit(needed: usize, limit: u32, commits: usize, local: &str) -> String {
    format!(
        "These commits change {needed} existing exclusive files and your lock limit here is {limit}, so you cannot \
         lock them all at once.\n\
         hint: On '{local}', take the commits back with `pyn reset HEAD~{commits}` (your changes stay in the files), then \
         lock, commit and push at most {limit} of those files at a time, or ask for a higher limit."
    )
}

fn print_pushed(
    backend: &dyn Backend,
    (published, head): (Option<ObjectId>, ObjectId),
    (local, branch): (&str, &str),
    response: &api::PushResponse,
) -> Result<()> {
    let api = backend.pyn_server("push")?;
    println!(
        "To {}/{}",
        api.base,
        api.repo.as_deref().unwrap_or_default()
    );
    let local = local.strip_prefix(TAG_SOURCE).unwrap_or(local);
    if response.created {
        println!(" * [new branch]      {local} -> {branch}");
    } else {
        println!(
            "   {}..{}  {local} -> {branch}",
            published.map_or_else(
                || "0".repeat(snapshot::ABBREV),
                |p| short(&p.to_hex()).to_string()
            ),
            short(&head.to_hex())
        );
    }
    stranded::print(
        "The policy change left shared versions on other branches that can no longer merge:",
        &response.stranded,
    );
    stranded::print_released(&response.released_locks);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn api_error(code: &str) -> anyhow::Error {
        ApiError {
            code: code.into(),
            status: 409,
            message: "Content/m.umap is locked".into(),
            methods: None,
            lock: None,
            request_id: None,
            operation_id: None,
        }
        .into()
    }

    #[test]
    fn a_non_fast_forward_tells_the_person_to_pull() {
        for code in ["not_fast_forward", "stale_base"] {
            let text = explain_push(api_error(code), "main").to_string();
            assert!(
                text.contains("non-fast-forward") && text.contains("pyn pull"),
                "{text}"
            );
        }
    }

    #[test]
    fn lock_refusals_name_the_path_and_leave_nothing_pushed() {
        let text = explain_push(api_error("lock_required"), "main").to_string();
        assert!(
            text.contains("Content/m.umap") && text.contains("pyn lock"),
            "{text}"
        );
        assert!(text.contains("nothing was pushed"));
        let text = explain_push(api_error("lock_held"), "main").to_string();
        assert!(text.contains("locked by someone else"), "{text}");
        // Which commits to go back over, and on which branch, is not known here.
        assert!(!text.contains("pyn reset"), "{text}");
    }

    #[test]
    fn other_errors_pass_through() {
        let err = explain_push(api_error("something_else"), "main");
        assert!(err.downcast_ref::<Rejected>().is_none());
    }

    #[test]
    fn a_body_that_does_not_hash_to_its_id_is_refused() {
        let id = hash_object(ALGORITHM, Kind::Blob, b"x").unwrap().to_hex();
        let err = verified(Kind::Blob, &id, &STANDARD.encode(b"y")).unwrap_err();
        assert!(err.to_string().contains("does not match"), "{err}");
        assert!(verified(Kind::Blob, &id, &STANDARD.encode(b"x")).is_ok());
    }

    #[test]
    fn modes_map_to_the_api() {
        assert_eq!(
            api_mode(FileMode::Executable).unwrap(),
            api::FileMode::Executable
        );
        assert!(api_mode(FileMode::Gitlink).is_err());
    }
}
