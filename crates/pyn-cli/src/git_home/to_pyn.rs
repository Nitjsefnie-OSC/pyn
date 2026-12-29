//! `pyn convert --home pyn`: moves a git home repository to a repository on a pyn server with its history (decision
//! #562). The server is written first; the folder changes only after every branch is on it, and `.git` is never touched.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use pyn_chunk::SMALL_OBJECT;
use pyn_gitwork::Pathspec;
use pyn_object::{
    Algorithm, Commit, FileMode, Kind, ObjectId, RESTORED_FROM, TreeEntry, encode_tree,
    hash_object, link_id, parse_restored, parse_tree, safepath::check_path_as, signed_payload,
};
use pyn_proto as api;

use super::GitHome;
use super::carry_ignore;
use super::convert::warn_lfs_in_commit;
use super::convert_default::{Candidates, Choice, Upstream};
use super::convert_history::{Change, History};
use super::convert_model::Ruled;
use super::convert_plan::{Blocked, Job, Limits, Report, Search, Step, Target};
use super::convert_storage;
use super::convert_tags::Tags;
use super::meter::Meter;
use super::to_git::{ConvertArgs, fatal};
use crate::backend::Backend;
use crate::client::{Api, ApiError};
use crate::init_pyn::{self, Remote};
use crate::policy::Policy;
use crate::pyn_server::PynServer;
use crate::repo_tool::{self, RepoTool};
use crate::route::route;
use crate::transport::Method;
use crate::workspace::{FileState, Settings, Workspace, hash_of, resolve, set_read_only};
use crate::{
    address, branch, credentials, http_transport, localfile, packed, sync, transfer, userconfig,
};

const TARGET: Algorithm = crate::local_store::ALGORITHM;
const POLICY_PATH: &str = ".pyn/pyn.toml";
const IGNORE_PATH: &str = ".pyn/ignore";
const MAX_COMMIT_CHANGES: usize = 10_000;
const MAX_TREE_ENTRIES: usize = 100_000;
const MAX_NAME_BYTES: usize = 255;
const MAX_BRANCH_BYTES: usize = 200;
const MAX_REPORTED: usize = 8;
/// The oldest server whose rules for a push are the ones a move is planned by.
const OLDEST_SERVER: (u32, u32, u32) = (0, 4, 6);
const UNVERIFIED_LIMIT: &str = "https://github.com/avalon-initiative/pyn/issues/1983";

/// Everything about the source history in the server's object format, keyed by the source ids.
struct Rewrite {
    from: Algorithm,
    blobs: HashMap<ObjectId, ObjectId>,
    trees: HashMap<ObjectId, ObjectId>,
    commits: HashMap<ObjectId, ObjectId>,
    tree_bytes: HashMap<ObjectId, usize>,
    unverifiable: usize,
    /// Some commit, not a merge, changes no file.
    empty: bool,
    /// Each submodule of the history, with every commit it names.
    links: BTreeSet<(String, String)>,
}

/// A count of the work done, for whoever waits at a terminal.
fn progress(label: &'static str, total: usize) -> Meter<std::io::Stderr> {
    let shown = std::io::stderr().is_terminal() || test_settings().progress;
    Meter::new(shown.then(std::io::stderr), label, total)
}

struct Problems(Vec<String>);

impl Problems {
    fn add(&mut self, text: String) {
        self.0.push(text);
    }
}

pub(super) fn read_commit(git: &GitHome, id: &ObjectId) -> Result<(Vec<u8>, Commit)> {
    let object = git.repo.objects().read(id)?;
    if object.kind != Kind::Commit {
        bail!("{id} is not a commit");
    }
    let parsed = Commit::parse_lenient(git.repo.algorithm(), &object.data)
        .with_context(|| format!("commit {id} cannot be read"))?
        .object;
    Ok((object.data, parsed))
}

/// The commit body with its `tree` and `parent` header lines pointing at the new ids and a final newline on the
/// message (the server records no other); every other byte is kept.
fn rewrite_commit(body: &[u8], tree: &ObjectId, parents: &[ObjectId]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len());
    let (mut next, mut in_headers) = (0, true);
    for line in body.split_inclusive(|b| *b == b'\n') {
        if in_headers && line == b"\n" {
            in_headers = false;
        }
        if in_headers && line.starts_with(b"tree ") {
            out.extend_from_slice(format!("tree {}\n", tree.to_hex()).as_bytes());
        } else if in_headers
            && line.starts_with(b"parent ")
            && let Some(parent) = parents.get(next)
        {
            out.extend_from_slice(format!("parent {}\n", parent.to_hex()).as_bytes());
            next += 1;
        } else {
            out.extend_from_slice(line);
        }
    }
    if !out.ends_with(b"\n") {
        out.push(b'\n');
    }
    out
}

/// Why the server would refuse `body` as a pushed commit, if it would.
fn unpushable(body: &[u8]) -> Option<String> {
    let commit = match Commit::parse(TARGET, body) {
        Ok(c) => c,
        Err(e) => {
            return Some(format!(
                "it is not in the canonical form the server stores ({e})"
            ));
        }
    };
    let text = |b: &[u8]| std::str::from_utf8(b).is_ok();
    let clean = text(&commit.message)
        && text(&commit.author.name)
        && text(&commit.author.email)
        && text(&commit.committer.name)
        && text(&commit.committer.email);
    if !clean {
        return Some("its message or a name is not UTF-8".to_string());
    }
    let in_range = |t: i64| chrono::DateTime::from_timestamp(t, 0).is_some();
    if !in_range(commit.author.time) || !in_range(commit.committer.time) {
        return Some("its author or commit time is out of range".to_string());
    }
    (!commit.message.ends_with(b"\n")).then(|| "its message is empty".to_string())
}

/// Why the server would not store a file at `path`, if it would not.
fn unwritable(path: &[u8]) -> Option<String> {
    if std::str::from_utf8(path).is_err() {
        return Some("the path is not UTF-8".to_string());
    }
    if path.split(|b| *b == b'/').any(|n| n.len() > MAX_NAME_BYTES) {
        return Some(format!("a name in it is over {MAX_NAME_BYTES} bytes"));
    }
    check_path_as(path, true).err().map(|e| e.to_string())
}

/// Whether the server can still verify the signature of a commit it receives as `new`: SSH, over unchanged bytes.
fn still_verifiable(old: &[u8], new: &[u8]) -> bool {
    old == new
        && signed_payload(TARGET, new)
            .is_some_and(|(_, sig)| sig.starts_with(b"-----BEGIN SSH SIGNATURE-----"))
}

fn unverified_warning(commits: usize) -> String {
    let (noun, pronoun) = if commits == 1 {
        ("signed commit", "it")
    } else {
        ("signed commits", "them")
    };
    format!(
        "Warning: {commits} {noun} will show as unverified on the server, a known limitation ({UNVERIFIED_LIMIT}).\n\
         Keep the original `.git`: it is the only copy that can still verify {pronoun}."
    )
}

/// The new id the conversion gave `id`.
pub(super) fn converted(map: &HashMap<ObjectId, ObjectId>, id: &ObjectId) -> Result<ObjectId> {
    map.get(id)
        .copied()
        .with_context(|| format!("object {id} was not converted"))
}

impl Rewrite {
    fn blob(&mut self, git: &GitHome, id: &ObjectId) -> Result<ObjectId> {
        if let Some(new) = self.blobs.get(id) {
            return Ok(*new);
        }
        let new = if self.from == TARGET {
            *id
        } else {
            hash_object(TARGET, Kind::Blob, &git.repo.blob(id)?)?
        };
        self.blobs.insert(*id, new);
        Ok(new)
    }

    /// The new id of tree `id` and everything under it; oversized trees are recorded as problems.
    fn tree(&mut self, git: &GitHome, id: &ObjectId, problems: &mut Problems) -> Result<ObjectId> {
        if let Some(new) = self.trees.get(id) {
            return Ok(*new);
        }
        let entries = git.repo.tree(id)?;
        if entries.len() > MAX_TREE_ENTRIES {
            problems.add(format!(
                "tree {id} holds {} entries, over the server's {MAX_TREE_ENTRIES} per folder",
                entries.len()
            ));
        }
        let mut mapped = Vec::with_capacity(entries.len());
        for e in entries {
            let new = match e.mode {
                FileMode::Tree => self.tree(git, &e.id, problems)?,
                FileMode::Gitlink => link_id(&e.id)?,
                _ => self.blob(git, &e.id)?,
            };
            mapped.push(TreeEntry { id: new, ..e });
        }
        let body = encode_tree(TARGET, &mapped)?;
        let new = hash_object(TARGET, Kind::Tree, &body)?;
        self.trees.insert(*id, new);
        self.tree_bytes.insert(*id, body.len());
        Ok(new)
    }

    /// The folders of `new` that differ from the one at the same place in `old`, with their sizes as sent.
    fn changed_trees(
        &self,
        git: &GitHome,
        old: Option<ObjectId>,
        new: ObjectId,
    ) -> Result<Vec<(ObjectId, usize)>> {
        let (mut out, mut seen) = (Vec::new(), HashSet::new());
        let mut stack = vec![(old, new)];
        while let Some((old, new)) = stack.pop() {
            if old == Some(new) {
                continue;
            }
            if seen.insert(new) {
                out.push((new, self.tree_bytes.get(&new).copied().unwrap_or(0)));
            }
            let held: HashMap<Vec<u8>, ObjectId> = match old {
                Some(old) => {
                    let folders = git.repo.tree(&old)?.into_iter();
                    folders
                        .filter(|e| e.mode.is_tree())
                        .map(|e| (e.name, e.id))
                        .collect()
                }
                None => HashMap::new(),
            };
            for e in git.repo.tree(&new)? {
                if e.mode.is_tree() {
                    stack.push((held.get(&e.name).copied(), e.id));
                }
            }
        }
        Ok(out)
    }

    /// The new body of tree `id`, rebuilt from the source tree.
    fn tree_body(&self, git: &GitHome, id: &ObjectId) -> Result<Vec<u8>> {
        let object = git.repo.objects().read(id)?;
        let mapped = parse_tree(self.from, &object.data)?
            .into_iter()
            .map(|e| {
                let id = match e.mode {
                    FileMode::Tree => converted(&self.trees, &e.id)?,
                    FileMode::Gitlink => link_id(&e.id)?,
                    _ => converted(&self.blobs, &e.id)?,
                };
                Ok(TreeEntry { id, ..e })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(encode_tree(TARGET, &mapped)?)
    }

    fn commit_body(&self, git: &GitHome, id: &ObjectId) -> Result<Vec<u8>> {
        let (body, parsed) = read_commit(git, id)?;
        let parents = parsed
            .parents
            .iter()
            .map(|p| converted(&self.commits, p))
            .collect::<Result<Vec<_>>>()?;
        Ok(rewrite_commit(
            &body,
            &converted(&self.trees, &parsed.tree)?,
            &parents,
        ))
    }
}

/// The commits reachable from `tips`, parents before children.
fn topological(git: &GitHome, tips: &[ObjectId]) -> Result<Vec<ObjectId>> {
    let (mut order, mut seen) = (Vec::new(), HashSet::new());
    let mut stack: Vec<(ObjectId, bool)> = tips.iter().map(|t| (*t, false)).collect();
    while let Some((id, expanded)) = stack.pop() {
        if expanded {
            order.push(id);
            continue;
        }
        if !seen.insert(id) {
            continue;
        }
        let (_, parsed) = read_commit(git, &id)?;
        stack.push((id, true));
        stack.extend(parsed.parents.iter().map(|p| (*p, false)));
    }
    Ok(order)
}

/// Rewrites every commit and checks what the server's push route would refuse, before anything is sent.
fn analyse(git: &GitHome, tips: &[ObjectId]) -> Result<(Rewrite, History)> {
    let order = topological(git, tips)?;
    let mut history = History::default();
    let mut rw = Rewrite {
        from: git.repo.algorithm(),
        blobs: HashMap::new(),
        trees: HashMap::new(),
        commits: HashMap::new(),
        tree_bytes: HashMap::new(),
        unverifiable: 0,
        empty: false,
        links: BTreeSet::new(),
    };
    let mut problems = Problems(Vec::new());
    let mut roots = 0;
    let mut meter = progress("Reading commits", order.len());
    for id in &order {
        let (_, parsed) = read_commit(git, id)?;
        let shown = id.to_hex();
        roots += usize::from(parsed.parents.is_empty());
        if parsed.parents.len() > 2 || matches!(parsed.parents.as_slice(), [a, b] if a == b) {
            problems.add(format!("commit {shown} is a merge of {} parents; the server stores merges of two different commits", parsed.parents.len()));
        }
        let new_tree = rw.tree(git, &parsed.tree, &mut problems)?;
        let first = parsed.parents.first();
        let before = match first {
            Some(p) => Some(read_commit(git, p)?.1.tree),
            None => None,
        };
        let diff =
            git.repo
                .diff_trees(before.as_ref(), Some(&parsed.tree), &Pathspec::default())?;
        rw.empty |= parsed.parents.len() < 2 && diff.is_empty();
        let changed = diff.len();
        if changed > MAX_COMMIT_CHANGES {
            problems.add(format!("commit {shown} changes {changed} files; the server takes at most {MAX_COMMIT_CHANGES} in one commit"));
        }
        let mut changes = Vec::with_capacity(changed);
        for c in diff {
            let path = String::from_utf8_lossy(&c.path);
            if c.new.is_some()
                && let Some(why) = unwritable(&c.path)
            {
                problems.add(format!("commit {shown} has {path:?}: {why}"));
            }
            if let Some(link) = c.new.filter(|e| e.mode == FileMode::Gitlink) {
                rw.links
                    .insert((path.to_string(), pyn_object::link_hex(&link.id)));
            }
            // A submodule is no file: a change to or from one only moves the file beside it.
            let file = |e: Option<pyn_gitwork::Entry>| {
                e.filter(|e| e.mode.is_file()).map(|e| (e.mode, e.id))
            };
            let (old, new) = (file(c.old), file(c.new));
            if old.is_none() && new.is_none() {
                continue;
            }
            changes.push(Change {
                path: history.path(&path),
                old,
                new,
            });
        }
        let mut restores = Vec::new();
        for (_, value) in parsed
            .extra_headers
            .iter()
            .filter(|(name, _)| name.as_slice() == RESTORED_FROM)
        {
            match parse_restored(value) {
                Ok((path, revision)) => restores.push((history.path(&path), revision)),
                Err(e) => problems.add(format!("commit {shown}: {e}")),
            }
        }
        meter.add(1);
        let Some(mapped) = parsed
            .parents
            .iter()
            .map(|p| rw.commits.get(p).copied())
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let (body, _) = read_commit(git, id)?;
        let new_body = rewrite_commit(&body, &new_tree, &mapped);
        if let Some(why) = unpushable(&new_body) {
            problems.add(format!("commit {shown}: {why}"));
        }
        rw.unverifiable +=
            usize::from(parsed.gpgsig().is_some() && !still_verifiable(&body, &new_body));
        rw.commits
            .insert(*id, hash_object(TARGET, Kind::Commit, &new_body)?);
        let trees = rw.changed_trees(git, before, parsed.tree)?;
        history.add(
            *id,
            &parsed.parents,
            changes,
            trees,
            new_body.len(),
            restores,
        );
    }
    drop(meter);
    history.finish();
    if roots > 1 {
        problems.add(format!(
            "the history has {roots} root commits; the server takes one root, so unrelated histories cannot be pushed together"
        ));
    }
    if !problems.0.is_empty() {
        let mut seen = HashSet::new();
        let unique: Vec<&String> = problems.0.iter().filter(|p| seen.insert(*p)).collect();
        let more = unique.len().saturating_sub(MAX_REPORTED);
        let mut text = String::from("the history has what a pyn server does not store:");
        for p in unique.iter().take(MAX_REPORTED) {
            text.push_str(&format!("\n  {p}"));
        }
        if more > 0 {
            text.push_str(&format!("\n  and {more} more"));
        }
        bail!("{text}\nnothing was changed");
    }
    Ok((rw, history))
}

fn api_for(
    base: &str,
    token: &Option<String>,
    user: &Option<String>,
    repo: &str,
    branch: Option<String>,
) -> Result<Api> {
    Ok(Api {
        transport: Box::new(http_transport::HttpTransport::new(base.to_string())?),
        base: base.to_string(),
        token: token.clone(),
        user: user.clone(),
        repo: Some(repo.to_string()),
        branch,
        follows_upstream: false,
        on_git: false,
        part_size: transfer::DEFAULT_PART_SIZE,
    })
}

fn server_branches(api: &Api) -> Result<Option<Vec<api::Branch>>> {
    match api.list_branches() {
        Ok(branches) => Ok(Some(branches)),
        Err(e)
            if e.downcast_ref::<ApiError>()
                .is_some_and(|a| a.code == "repo_not_found") =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Sends the steps of a plan, collecting the versions its policy commits strand.
struct Sender<'a> {
    api: &'a Api,
    git: &'a GitHome,
    rw: &'a Rewrite,
    history: &'a History,
    stranded: Vec<api::StrandedVersion>,
    /// The branches pushed to or created, noted before the request is made.
    touched: &'a std::cell::RefCell<Vec<String>>,
}

impl Sender<'_> {
    fn id(&self, commit: usize) -> Result<ObjectId> {
        let node = self.history.node(commit).context("a commit is not known")?;
        Ok(node.id)
    }

    /// `send`, holding the locks on the files the step adds back.
    fn send_locked(&mut self, step: &Step, paths: &[usize], default: &str) -> Result<()> {
        if paths.is_empty() {
            return self.send(step);
        }
        let head = server_branches(self.api)?
            .into_iter()
            .flatten()
            .find(|b| b.name == default)
            .and_then(|b| b.commit);
        let paths: Vec<String> = paths
            .iter()
            .map(|p| self.history.text(*p).to_string())
            .collect();
        let sent = (|| {
            for path in &paths {
                let body = api::CheckoutRequest {
                    path: path.clone(),
                    base_commit: head.clone(),
                    base_revision: None,
                    branch: None,
                    take_over: false,
                };
                let call = self
                    .api
                    .request(Method::POST, &self.api.repo_route("/checkout")?);
                self.api
                    .send(call.json(&body))
                    .with_context(|| format!("locking '{path}', which the history adds back"))?;
            }
            self.send(step)
        })();
        // a push that adds the file releases its lock; what is left is given back
        for path in paths {
            let body = api::ReleaseRequest { path };
            let call = self
                .api
                .request(Method::POST, &self.api.repo_route("/release")?);
            let _ = self.api.send(call.json(&body));
        }
        sent
    }

    fn send(&mut self, step: &Step) -> Result<()> {
        let api = self.api;
        match step {
            Step::Push {
                branch,
                commits,
                trees,
                ..
            } => {
                self.touched.borrow_mut().push(branch.clone());
                self.push(branch, commits, trees)?
            }
            Step::Create { branch, at } => {
                self.touched.borrow_mut().push(branch.clone());
                let body = api::CreateBranchRequest {
                    name: branch.clone(),
                    start: Some(converted(&self.rw.commits, &self.id(*at)?)?.to_hex()),
                };
                api.send(
                    api.request(Method::POST, &api.repo_route("/branches")?)
                        .json(&body),
                )?;
            }
            Step::Drop { branch } => {
                api.send(
                    api.request(
                        Method::DELETE,
                        &api.repo_route(route("/branches/{*}", &[&branch]))?,
                    )
                    .query(&[("force", true)]),
                )?;
            }
        }
        Ok(())
    }

    fn push(&mut self, branch: &str, commits: &[usize], trees: &[ObjectId]) -> Result<()> {
        let encode = |(id, body): (ObjectId, Vec<u8>)| api::PushObject {
            id: id.to_hex(),
            data: STANDARD.encode(body),
        };
        let mut request = api::PushRequest {
            branch: Some(branch.to_string()),
            commits: Vec::with_capacity(commits.len()),
            trees: Vec::with_capacity(trees.len()),
            edited_from: Default::default(),
        };
        for commit in commits {
            let id = self.id(*commit)?;
            let body = self.rw.commit_body(self.git, &id)?;
            let new = converted(&self.rw.commits, &id)?;
            request.commits.push(encode((new, body)));
        }
        for tree in trees {
            let body = self.rw.tree_body(self.git, tree)?;
            let new = converted(&self.rw.trees, tree)?;
            request.trees.push(encode((new, body)));
        }
        let reply: api::PushResponse = self
            .api
            .send(
                self.api
                    .request(Method::POST, &self.api.repo_route("/push")?)
                    .json(&request),
            )
            .map_err(|e| explain(e, branch))?
            .json()?;
        self.stranded.extend(reply.stranded);
        Ok(())
    }
}

fn explain(err: anyhow::Error, branch: &str) -> anyhow::Error {
    let locked = err
        .downcast_ref::<ApiError>()
        .is_some_and(|e| matches!(e.code.as_str(), "lock_required" | "lock_held"));
    let hint = if locked {
        "; a path in this history is exclusive and a history move takes no locks. That happens when the repository \
         already existed (convert into a new name) or when the history's own .pyn/pyn.toml makes the path exclusive"
    } else {
        ""
    };
    err.context(format!("pushing '{branch}' failed{hint}"))
}

fn is_empty(api: &Api) -> bool {
    server_branches(api)
        .ok()
        .flatten()
        .is_some_and(|b| b.iter().all(|b| b.commit.is_none()))
}

/// The commit `id` on the server; a failed request is tried again, as it may be a passing error.
fn server_commit(api: &Api, id: &str) -> Result<api::Commit> {
    let mut last = None;
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(300 * attempt));
        }
        let got = api
            .repo_route(route("/commits/{}", &[&id]))
            .and_then(|path| api.send(api.get(&path)))
            .and_then(|r| r.json::<api::Commit>());
        match got {
            Ok(commit) => return Ok(commit),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("no answer")))
}

/// Whether the server's `tip` is `want` or commits of its own (the mode changes) on top of it, along first parents.
fn builds_on(api: &Api, tip: &str, want: &str) -> Result<bool> {
    let mut at = tip.to_string();
    while at != want {
        match server_commit(api, &at)?.parents.into_iter().next() {
            Some(parent) => at = parent,
            None => return Ok(false),
        }
    }
    Ok(true)
}

/// The branches `touched` that the move made up itself.
fn temporary_branches(touched: &[String], named: &HashSet<&str>) -> Vec<String> {
    let mut temps: Vec<String> = Vec::new();
    for branch in touched {
        if !named.contains(branch.as_str()) && !temps.contains(branch) {
            temps.push(branch.clone());
        }
    }
    temps
}

/// Deletes the temporary branches that are on the server; returns those deleted and those that could not be.
fn remove_temporaries(api: &Api, temps: &[String]) -> (Vec<String>, Vec<String>) {
    let on_server: HashSet<String> = server_branches(api)
        .ok()
        .flatten()
        .map(|b| b.into_iter().map(|b| b.name).collect())
        .unwrap_or_default();
    let (mut gone, mut left) = (Vec::new(), Vec::new());
    for branch in temps.iter().filter(|b| on_server.contains(*b)) {
        let sent = api
            .repo_route(route("/branches/{*}", &[&branch]))
            .and_then(|path| {
                api.send(api.request(Method::DELETE, &path).query(&[("force", true)]))
            });
        match sent {
            Ok(_) => gone.push(branch.clone()),
            Err(_) => left.push(branch.clone()),
        }
    }
    (gone, left)
}

/// What the person does to begin again.
#[derive(Clone, Copy, PartialEq)]
enum Restart {
    /// The repository was made by this run: it can be deleted.
    Delete,
    /// It existed before: only another name is offered.
    Rename,
    /// Already said.
    Said,
}

/// Says what a stopped move left on the server and how to begin again; nothing is deleted here.
fn report_leftovers(
    api: &Api,
    base: &str,
    repo: &str,
    created: bool,
    (gone, left): &(Vec<String>, Vec<String>),
) -> Restart {
    let mut text = String::new();
    if !gone.is_empty() {
        text.push_str(&format!(
            "Deleted the temporary branches {} from {repo}.\n",
            gone.join(", ")
        ));
    }
    let kept = match server_branches(api) {
        Err(e) => {
            eprintln!(
                "{text}could not ask {base} what {repo} holds now ({e:#}); look at it before converting again."
            );
            return Restart::Said;
        }
        Ok(found) => found.unwrap_or_default(),
    };
    let names: Vec<String> = kept
        .into_iter()
        .filter(|b| b.commit.is_some())
        .map(|b| b.name)
        .collect();
    if names.is_empty() {
        eprintln!("{text}nothing was sent to {repo} on {base}.");
        return Restart::Said;
    }
    text.push_str(&format!(
        "{repo} on {base} was left with part of the history; branches on it: {}.",
        names.join(", ")
    ));
    if !left.is_empty() {
        text.push_str(&format!(
            " The temporary branches {} could not be deleted.",
            left.join(", ")
        ));
    }
    if created {
        text.push_str(&format!(
            "\nTo start again, delete the repository (`pyn --server {base} repo delete {repo}`) and run the conversion again, \
             or convert into another name."
        ));
    } else {
        text.push_str(
            "\nIt existed before this run and was left as it is; to start again, convert into another name.",
        );
    }
    text.push_str(" The git repository was not changed.");
    eprintln!("{text}");
    Restart::Said
}

/// Warns that a move stopped partway left a repository in which nothing needs a lock; `unsure` is the answer when
/// the server cannot be asked.
fn warn_if_unlocked(api: &Api, base: &str, repo: &str, unsure: bool, restart: Restart) {
    let policy = (|| -> Result<api::ActivePolicy> {
        api.send(api.request(Method::GET, &api.repo_route("/policy")?))?
            .json()
    })();
    let unlocked = policy.map_or(unsure, |p| {
        p.source == api::PolicySource::Initial
            && p.default_mode == api::PolicyMode::Shared
            && p.rules.iter().all(|r| r.mode == api::PolicyMode::Shared)
    });
    if unlocked {
        eprintln!(
            "warning: no path in {repo} is locked yet, and anyone who can write to it can push without locks.\n{} or clone it \
             (`pyn clone {base}/{repo}`), commit a {POLICY_PATH} and push.",
            match restart {
                Restart::Delete => format!(
                    "Delete it (`pyn --server {base} repo delete {repo}`) and convert again,"
                ),
                Restart::Rename => "Convert into another name,".to_string(),
                Restart::Said => "Start again as said above,".to_string(),
            }
        );
    }
}

/// The policy an existing empty repository judges a history by until the history brings its own.
fn existing_policy(api: &Api) -> Result<Policy> {
    let active: api::ActivePolicy = api.send(api.get(&api.repo_route("/policy")?))?.json()?;
    Policy::of_active(&active)
        .context("the repository's policy could not be read; nothing was changed")
}

/// How many locks the pusher may hold: what the history's policy sets, else the repository's setting.
fn lock_limit(
    api: &Api,
    (owner, name): (&str, &str),
    exists: bool,
    policy: Option<Vec<u8>>,
) -> Result<usize> {
    /// What a repository is created with.
    const USUAL: usize = 5;
    let set = policy
        .and_then(|bytes| String::from_utf8(bytes).ok()?.parse::<toml::Table>().ok())
        .and_then(|t| t.get("meta")?.get("max_locks_per_user")?.as_integer())
        .and_then(|n| usize::try_from(n).ok());
    if let Some(set) = set {
        return Ok(set);
    }
    if !exists {
        return Ok(USUAL);
    }
    let route = route("/v1/repos/{owner}/{name}", &[&owner, &name]);
    let info: api::RepoInfo = api.send(api.get(route))?.json()?;
    Ok(info.max_locks_per_user as usize)
}

/// Refuses a history that passes a storage limit, or says plainly that the limits could not be read.
fn check_storage(
    git: &GitHome,
    rw: &Rewrite,
    api: &Api,
    (owner, name): (&str, &str),
    exists: bool,
) {
    let found = match convert_storage::ceilings(api, owner, name, exists) {
        Ok(found) => found,
        Err(e) => {
            eprintln!(
                "warning: could not check the storage limits ({e:#}); the server may still refuse the history part way"
            );
            return;
        }
    };
    if found.is_empty() {
        return;
    }
    // A larger file is kept in pieces that versions share, so of those only the largest says what is new at least.
    let (mut needed, mut largest) = (0u64, Vec::new());
    let mut meter = progress("Checking file sizes", rw.blobs.len());
    for old in rw.blobs.keys() {
        match git.repo.blob(old) {
            Ok(bytes) if bytes.len() > SMALL_OBJECT => {
                if bytes.len() > largest.len() {
                    largest = bytes;
                }
            }
            Ok(bytes) => needed += bytes.len() as u64,
            Err(e) => {
                drop(meter);
                eprintln!("warning: could not size the files to check the storage limits ({e:#})");
                return;
            }
        }
        meter.add(1);
    }
    drop(meter);
    needed += convert_storage::distinct_bytes(&largest);
    if let Some(why) = convert_storage::over(needed, &found) {
        fatal(&format!("{why}. Nothing was changed"));
    }
}

/// Deletes the repository this run created when nothing reached it, so a refused move leaves nothing behind.
fn discard_if_empty(api: &Api, owner: &str, name: &str) {
    if is_empty(api) {
        let _ = api.send(api.request(
            Method::DELETE,
            route("/v1/repos/{owner}/{name}", &[&owner, &name]),
        ));
    }
}

fn confirm(text: &str, yes: bool) {
    eprintln!("{text}");
    if yes {
        return;
    }
    if !std::io::stdin().is_terminal() {
        fatal(
            "`pyn convert --home pyn` needs confirmation but there is no terminal to ask on; pass --yes",
        );
    }
    eprint!("Continue? [y/N] ");
    let mut answer = String::new();
    let _ = std::io::stdin().read_line(&mut answer);
    if !matches!(answer.trim(), "y" | "Y" | "yes" | "Yes") {
        eprintln!("aborted; nothing was changed");
        std::process::exit(1);
    }
}

/// What the server judges the history by while it is moved: every path shared, as a move takes no locks.
const IMPORT_POLICY: &str = "[meta]\ndefault = \"shared\"\n";

/// The starter policy with `globs` added to its exclusive list.
fn policy_text(globs: &[String]) -> String {
    let added: String = globs
        .iter()
        .map(|g| format!("  {},\n", toml::Value::String(g.clone())))
        .collect();
    let list = "[exclusive]\npaths = [\n";
    let mut text = init_pyn::POLICY.replacen(list, &format!("{list}{added}"), 1);
    // the server refuses an entry in both lists
    for glob in globs {
        text = text.replace(
            &format!("[shared]\npaths = [\n  \"{glob}\",\n"),
            "[shared]\npaths = [\n",
        );
    }
    text
}

/// Branch names as the server will have them: only a branch renamed into the default changes its name.
fn name_branches(heads: &BTreeMap<String, ObjectId>, choice: &Choice) -> BTreeMap<String, String> {
    heads
        .keys()
        .map(|name| {
            let server = if choice.from.as_ref() == Some(name) {
                &choice.name
            } else {
                name
            };
            (name.clone(), server.clone())
        })
        .collect()
}

/// Whether the server refuses a branch or tag name git takes.
pub(super) fn unnameable(name: &str) -> bool {
    name.len() > MAX_BRANCH_BYTES
        || name.starts_with('-')
        || matches!(name, "HEAD" | "@")
        || name.chars().any(char::is_whitespace)
}

/// Whether a server that calls itself `version` predates `OLDEST_SERVER`; one that is no release number does not.
fn too_old(version: &str) -> bool {
    let mut parts = version
        .split(['.', '-', '+'])
        .map(|p| p.parse::<u32>().ok());
    let mut next = || parts.next().flatten();
    matches!((next(), next(), next()), (Some(a), Some(b), Some(c)) if (a, b, c) < OLDEST_SERVER)
}

pub(super) fn status_of(e: &anyhow::Error) -> Option<u16> {
    let api = e.downcast_ref::<ApiError>().map(|a| a.status);
    api.or_else(|| {
        e.downcast_ref::<crate::client::HttpError>()
            .map(|h| h.status)
    })
}

/// The server's version; only a 404 for the route means a server that predates it, which has none to report.
fn server_version(api: &Api) -> Result<String> {
    match api.send(api.anonymous(Method::GET, "/v1/capabilities")) {
        Ok(reply) => reply
            .json::<api::ServerCapabilities>()
            .map(|c| c.version)
            .map_err(|e| {
                e.context(format!(
                    "could not read what {} says about itself; nothing was changed",
                    api.base
                ))
            }),
        Err(e) if status_of(&e) == Some(404) => Ok(String::new()),
        Err(e) => Err(e.context(format!(
            "could not ask {} which version it is; nothing was changed",
            api.base
        ))),
    }
}

/// Stops when the history has commits that change no file and the server does not take them.
fn refuse_empty_commits(api: &Api, rw: &Rewrite) -> Result<()> {
    if rw.empty && !packed::capabilities(api).is_some_and(|c| c.push_empty_commits) {
        fatal(&format!(
            "the history has commits that change no file, which the server at {} does not take; upgrade it first. \
             Nothing was changed",
            api.base
        ));
    }
    Ok(())
}

/// Stops when the history holds a submodule and the server does not keep them.
fn refuse_submodules(api: &Api, rw: &Rewrite) -> Result<()> {
    if !rw.links.is_empty() && !packed::capabilities(api).is_some_and(|c| c.submodules) {
        fatal(&format!(
            "the history holds submodules, which the server at {} does not keep; upgrade it first. Nothing was changed",
            api.base
        ));
    }
    Ok(())
}

fn submodule_warning(links: &BTreeSet<(String, String)>) -> String {
    let mut text = String::from(
        "\nWarning: the submodules are kept as entries only, which PYN does not work with yet. Note their commits, \
         as a later conversion back to git writes a SHA-256 repository:",
    );
    for (path, id) in links {
        text.push_str(&format!("\n  {path} {id}"));
    }
    text
}

/// Stops when the server judges a push by older rules than the ones a move is planned by.
fn refuse_old_server(api: &Api) -> Result<()> {
    let version = server_version(api)?;
    if version.is_empty() || too_old(&version) {
        let (major, minor, patch) = OLDEST_SERVER;
        let its = match version.as_str() {
            "" => "does not say its version".to_string(),
            version => format!("is {version}"),
        };
        fatal(&format!(
            "moving a history needs a server of {major}.{minor}.{patch} or newer, and the one at {} {its}; upgrade it first. \
             Nothing was changed",
            api.base
        ));
    }
    Ok(())
}

/// What the tests ask of a debug build.
#[derive(Default)]
struct TestSettings {
    /// The commits a push may hold.
    commits: Option<usize>,
    /// The seconds a search may take.
    seconds: Option<u64>,
    /// Whether to send a plan that is refused.
    force: bool,
    /// Whether to show the progress without a terminal.
    progress: bool,
}

fn test_settings() -> TestSettings {
    if !cfg!(debug_assertions) {
        return TestSettings::default();
    }
    let asked = std::env::var("PYN_TEST_CONVERT").unwrap_or_default();
    let value = |key: &str| asked.split(' ').find_map(|w| w.strip_prefix(key));
    TestSettings {
        commits: value("commits=").and_then(|n| n.parse().ok()),
        seconds: value("seconds=").and_then(|n| n.parse().ok()),
        force: value("force").is_some(),
        progress: value("progress").is_some(),
    }
}

/// The default branch from the flags, or asked on a terminal; without either the command stops here.
fn choose_default(args: &ConvertArgs, candidates: &Candidates) -> Result<Choice> {
    if let Some(name) = &args.default_branch {
        return Ok(candidates
            .resolve(name, args.default_from.as_deref())
            .unwrap_or_else(|why| fatal(&format!("{why}. Nothing was changed"))));
    }
    if !std::io::stdin().is_terminal() {
        fatal(
            "`pyn convert --home pyn` does not choose the default branch itself and there is no terminal to ask on; \
             pass --default-branch <branch>, adding --default-from <branch> to rename one to a new name. Nothing was changed",
        );
    }
    match candidates.ask(&mut std::io::stdin().lock(), &mut std::io::stderr())? {
        Some(choice) => Ok(choice),
        None => {
            eprintln!("\naborted; nothing was changed");
            std::process::exit(1);
        }
    }
}

/// What the confirmation says about where the default branch comes from, and how it stands against the remote.
fn describe_default(
    choice: &Choice,
    heads: &BTreeMap<String, ObjectId>,
    upstream: Option<&Upstream>,
) -> String {
    let name = &choice.name;
    if let Some(from) = &choice.from {
        return format!("The default branch is '{name}': your branch '{from}', renamed.");
    }
    let mut text = format!("The default branch is '{name}'.");
    let Some(u) = upstream else {
        return text;
    };
    let remote = &u.name;
    match (heads.get(name), u.fetched.get(name), u.at(name)) {
        (Some(here), _, Some(there)) if *here != there => text.push_str(&format!(
            " Your local '{name}' differs from {remote}'s, and the local one is what moves."
        )),
        (None, Some(fetched), there) => {
            text.push_str(&format!(" It is taken from {remote} as last fetched."));
            if there.is_some_and(|t| t != *fetched) {
                text.push_str(&format!(
                    " {remote} has moved it since: run `pyn fetch {remote}` first to move the newer commits."
                ));
            }
        }
        _ => {}
    }
    text
}

/// Sends a default branch choice to a repository that exists; a server too old for the setting ignores it.
fn set_default(api: &Api, owner: &str, name: &str, branch: &str) -> Result<()> {
    let body = api::UpdateRepoRequest {
        default_branch: Some(branch.to_string()),
        ..Default::default()
    };
    let info: api::RepoInfo = api
        .send(
            api.request(
                Method::PATCH,
                route("/v1/repos/{owner}/{name}", &[&owner, &name]),
            )
            .json(&body),
        )?
        .json()?;
    honoured(&info, branch)
}

/// A server that predates the setting reports no default branch, and has `main`.
fn honoured(info: &api::RepoInfo, wanted: &str) -> Result<()> {
    if info.default_branch.is_empty() && wanted == branch::DEFAULT_BRANCH {
        return Ok(());
    }
    crate::require_default_branch(info, Some(wanted))
}

fn refuse_unfit(git: &GitHome, root: &Path) -> Result<()> {
    let dir = git.repo.git().git_dir();
    for marker in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-merge",
        "rebase-apply",
        "BISECT_LOG",
    ] {
        if dir.join(marker).exists() {
            fatal(&format!(
                "an operation is in progress in {} ({marker}); finish or abort it first. Nothing was changed",
                root.display()
            ));
        }
    }
    if git.repo.git().common_dir().join("shallow").exists() {
        fatal(
            "this repository is shallow, so its history is incomplete; run `pyn fetch --unshallow` first. Nothing was changed",
        );
    }
    Ok(())
}

/// What a conversion reads, writes or removes under `.pyn`, and whether it is a folder.
const OWN_PATHS: [(&str, bool); 9] = [
    ("", true),
    ("pyn.toml", false),
    ("ignore", false),
    ("local_only", true),
    ("local_only/ignore", false),
    ("local_only/config.toml", false),
    ("local_only/repo.toml", false),
    ("local_only/state", true),
    ("local_only/cache", true),
];

fn refuse_entry(path: &Path) -> ! {
    fatal(&format!(
        "{} is not a regular file or folder as expected there; move it away first. Nothing was changed",
        path.display()
    ))
}

fn kind(path: &Path) -> Result<Option<std::fs::FileType>> {
    match std::fs::symlink_metadata(path) {
        Ok(m) => Ok(Some(m.file_type())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Stops unless each of `expected` under `dir` is absent, or the folder or regular file it should be.
pub(super) fn refuse_unexpected(dir: &Path, expected: &[(&str, bool)]) -> Result<()> {
    // parents come first, so nothing is looked up through a link
    for (name, folder) in expected {
        let path = if name.is_empty() {
            dir.to_path_buf()
        } else {
            dir.join(name)
        };
        if let Some(found) = kind(&path)?
            && !(if *folder {
                found.is_dir()
            } else {
                found.is_file()
            })
        {
            refuse_entry(&path);
        }
    }
    Ok(())
}

/// Stops unless what the conversion uses in `.pyn` and all of `local_only` is folders and regular files, so no read or
/// write there can leave it.
fn refuse_irregular(dir: &Path) -> Result<()> {
    refuse_unexpected(dir, &OWN_PATHS)?;
    let mut folders = vec![dir.join("local_only")];
    while let Some(folder) = folders.pop() {
        if kind(&folder)?.is_none() {
            continue;
        }
        for entry in
            std::fs::read_dir(&folder).with_context(|| format!("reading {}", folder.display()))?
        {
            let entry = entry?;
            let found = entry.file_type()?;
            if found.is_dir() {
                folders.push(entry.path());
            } else if !found.is_file() {
                refuse_entry(&entry.path());
            }
        }
    }
    Ok(())
}

/// Uploads the files the server lacks, the small ones in packs, and returns how many those are.
fn upload_blobs(api: &Api, git: &GitHome, rw: &Rewrite) -> Result<usize> {
    let ids: Vec<String> = rw.blobs.values().map(ObjectId::to_hex).collect();
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let lacking = transfer::missing(api, &ids)?;
    let olds: HashMap<ObjectId, ObjectId> = rw
        .blobs
        .iter()
        .filter(|(_, new)| lacking.contains(&new.to_hex()))
        .map(|(old, new)| (*new, *old))
        .collect();
    let meter = Mutex::new(progress("Uploading files", olds.len()));
    let reached = |done| meter.lock().unwrap_or_else(|e| e.into_inner()).reach(done);
    let (mut small, mut large) = (Vec::new(), 0);
    for (new, old) in &olds {
        let bytes = git.repo.blob(old)?;
        let (name, len) = (format!("file {old}"), bytes.len());
        if len <= SMALL_OBJECT {
            small.push((*new, name, len));
            continue;
        }
        let stored = transfer::upload_bytes(api, bytes)
            .map_err(|e| transfer::naming(e, &name, len as u64))?;
        if stored != new.to_hex() {
            bail!("the server stored {name} as {stored}, not {new}");
        }
        large += 1;
        reached(large);
    }
    let read = |new: &ObjectId| -> Result<Vec<u8>> {
        let old = converted(&olds, new)?;
        Ok(git.repo.blob(&old)?)
    };
    packed::store_small(api, &small, read, &|done| reached(large + done))
        .map_err(packed::explain)?;
    Ok(olds.len())
}

pub fn to_pyn(args: &ConvertArgs, cwd: &Path, remote: Remote) -> Result<()> {
    let Some(git) = super::detect(cwd)? else {
        fatal(
            "`pyn convert --home pyn` moves a git repository to a pyn server, and this is not one (or any of the parent directories): .git",
        );
    };
    let root = git.repo.root()?.to_path_buf();
    refuse_unfit(&git, &root)?;
    // the folder the workspace is written to, which `PYN_DIR` can move
    let own =
        std::env::var("PYN_DIR").map_or_else(|_| root.join(crate::workspace::DIR), PathBuf::from);
    refuse_irregular(&root.join(crate::workspace::DIR))?;
    refuse_irregular(&own)?;

    let yours = Settings::load(&userconfig::path()?).unwrap_or_default();
    let Some(server) = resolve(remote.server, None, yours.server.as_ref(), None) else {
        crate::usage_error(
            "`pyn convert --home pyn` needs a server: pass --server, set PYN_SERVER or set `server` in the user config",
        );
    };
    let Some(repo) = remote.repo else {
        crate::usage_error(
            "`pyn convert --home pyn` needs the repository to create or fill: pass --repo owner/name",
        );
    };
    let (owner, name) = address::split_repo(&repo)?;
    let base = server.trim_end_matches('/').to_string();
    let token = credentials::token_for(remote.token, &base)?;
    let user = remote.user.or(yours.user);
    let api = api_for(&base, &token, &user, &repo, None)?;
    let part_size = super::lfs_net::part_size(&git)?;

    let current = match git.repo.head()? {
        pyn_gitwork::Head::Branch { name, id: Some(_) } => name,
        pyn_gitwork::Head::Branch { .. } => {
            fatal("the repository has no commit yet; commit something first. Nothing was changed")
        }
        pyn_gitwork::Head::Detached(_) => {
            fatal("HEAD is detached; switch to a branch first. Nothing was changed")
        }
    };
    let mut heads: BTreeMap<String, ObjectId> = git
        .repo
        .refs()
        .list("refs/heads/")?
        .into_iter()
        .map(|(n, id)| (n.trim_start_matches("refs/heads/").to_string(), id))
        .collect();
    let unlisted = git.repo.refs().unlisted("refs/heads/")?;
    if !unlisted.is_empty() {
        fatal(&format!(
            "the server cannot take these branch names (not UTF-8, or with a control character): {}; rename or delete them. Nothing was changed",
            unlisted.join(", ")
        ));
    }
    let current_tip = *heads
        .get(&current)
        .with_context(|| format!("branch '{current}' is not under refs/heads"))?;

    let existing = server_branches(&api)?;
    refuse_old_server(&api)?;
    if existing
        .as_ref()
        .is_some_and(|b| b.iter().any(|b| b.commit.is_some()))
    {
        fatal(&format!(
            "{repo} on {base} already has history; convert into a repository that is empty or does not exist yet. Nothing was changed"
        ));
    }
    let repo_default = existing
        .iter()
        .flatten()
        .find(|b| b.default)
        .map(|b| b.name.clone());
    let ask = args.default_branch.is_none() && std::io::stdin().is_terminal();
    let upstream = Upstream::read(&git, &current, ask, &mut std::io::stderr())?;
    let choice = choose_default(
        args,
        &Candidates {
            heads: &heads,
            current: &current,
            upstream: upstream.as_ref(),
            repo: &repo,
            repo_default: repo_default.as_deref(),
        },
    )?;
    let default = choice.name.clone();
    let about_default = describe_default(&choice, &heads, upstream.as_ref());
    if choice.from.is_none()
        && !heads.contains_key(&default)
        && let Some(id) = upstream.as_ref().and_then(|u| u.fetched.get(&default))
    {
        heads.insert(default.clone(), *id);
    }
    let names = name_branches(&heads, &choice);
    if let Some(name) = names.values().find(|n| unnameable(n)) {
        fatal(&format!(
            "the server takes no branch named '{name}'; rename it (`pyn branch -m`) or leave it out. Nothing was changed"
        ));
    }
    let taken: HashSet<&str> = names.values().map(String::as_str).collect();
    let folder = |n: &str| {
        n.match_indices('/')
            .filter_map(|(at, _)| n.get(..at))
            .find(|f| taken.contains(f))
            .map(str::to_string)
    };
    if let Some((name, folder)) = names.values().find_map(|n| Some((n, folder(n)?))) {
        fatal(&format!(
            "the server takes no branch '{name}' beside one named '{folder}'; rename one (`pyn branch -m`) or leave it out. \
             Nothing was changed"
        ));
    }
    let tips: Vec<ObjectId> = heads.values().copied().collect();
    let (rw, history) = analyse(&git, &tips)?;
    refuse_empty_commits(&api, &rw)?;
    refuse_submodules(&api, &rw)?;
    let tip_tree = read_commit(&git, &current_tip)?.1.tree;
    let tracked = git.repo.flatten(Some(&tip_tree), &Pathspec::default())?;
    let links: BTreeSet<String> = tracked
        .iter()
        .filter(|(_, e)| e.mode == FileMode::Gitlink)
        .map(|(path, _)| String::from_utf8_lossy(path).into_owned())
        .collect();
    warn_lfs_in_commit(&git, &current_tip)?;

    // the policy is the default branch's, whichever branch is checked out
    let default_tip = names
        .iter()
        .find(|(_, server)| **server == default)
        .and_then(|(local, _)| heads.get(local))
        .with_context(|| format!("branch '{default}' has no commit to move"))?;
    let default_tree = read_commit(&git, default_tip)?.1.tree;
    let on_default = git
        .repo
        .flatten(Some(&default_tree), &Pathspec::default())?;
    let tracked_policy = on_default.contains_key(POLICY_PATH.as_bytes());
    let local_policy = std::fs::read(root.join(POLICY_PATH)).ok();
    // refused before planning, which would only tell of the pushes it spoils
    let in_force = match on_default.get(POLICY_PATH.as_bytes()) {
        Some(entry) => Some(git.repo.blob(&entry.id)?),
        None => local_policy.clone(),
    };
    if let Some(why) = in_force
        .and_then(|b| Policy::accepted(&b).ok())
        .and_then(|p| p.sharing_refusal())
    {
        fatal(&format!(
            "the server would refuse the {POLICY_PATH} of this repository: {why}\n\
             Change it and run again; nothing was changed"
        ));
    }
    let mut ordered = names
        .iter()
        .map(|(local, server)| {
            let tip = heads
                .get(local)
                .with_context(|| format!("branch '{local}' is not under refs/heads"))?;
            Ok((server.clone(), *tip))
        })
        .collect::<Result<Vec<_>>>()?;
    ordered.sort_by_key(|(server, _)| (*server != default, server.clone()));
    let heads_at =
        |tips: &mut dyn Iterator<Item = (&String, &ObjectId)>| -> Result<Vec<(String, usize)>> {
            tips.map(|(name, tip)| {
                let at = history.number(tip).context("a branch was not read")?;
                Ok((name.clone(), at))
            })
            .collect()
        };
    let read = std::cell::RefCell::new(HashMap::new());
    let read_policy = |id: &ObjectId| -> Result<std::rc::Rc<Ruled>, String> {
        let parse = || {
            let text = git.repo.blob(id).map_err(|e| e.to_string())?;
            Policy::accepted(&text).map(Ruled::new)
        };
        read.borrow_mut().entry(*id).or_insert_with(parse).clone()
    };
    let lock_limit = lock_limit(
        &api,
        (&owner, &name),
        existing.is_some(),
        tracked
            .contains_key(POLICY_PATH.as_bytes())
            .then(|| history.find(POLICY_PATH))
            .flatten()
            .and_then(|path| {
                let tip = history.number(default_tip)?;
                let set = |c| history.changes(c).iter().find(|c| c.path == path);
                history.line(tip).find_map(set)?.new
            })
            .map(|(_, id)| id)
            .and_then(|id| git.repo.blob(&id).ok()),
    )?;
    let settings = test_settings();
    let forced = settings.force;
    let seconds = settings.seconds.map(std::time::Duration::from_secs);
    let search = Search::new(seconds.unwrap_or(Search::USUAL_LIMIT));
    let mut job = Job {
        history: &history,
        branches: &heads_at(&mut ordered.iter().map(|(name, tip)| (name, tip)))?,
        target: match &existing {
            Some(_) => Some(Ruled::new(existing_policy(&api)?)),
            None => None,
        },
        read_policy: &read_policy,
        limits: Limits {
            commits: settings.commits.unwrap_or(Limits::USUAL.commits),
            ..Limits::USUAL
        },
        lock_limit,
        search: &search,
    };
    let plan = job.choose();
    if !plan.refused.is_empty() && !forced {
        search.restart();
        let here = job.blocked();
        search.restart();
        let existing = job.target.take().is_some();
        let new_takes_all = existing && job.choose().refused.is_empty();
        // the advice is what the plans say will do, the least of it first
        let (blocked, existing, target) = if new_takes_all {
            (here, true, Target::New)
        } else if existing && matches!(here, Blocked::Default(_)) {
            search.restart();
            (job.blocked(), false, Target::NewWithout)
        } else {
            (here, existing, Target::Same)
        };
        let report = Report {
            history: &history,
            existing,
            target,
        };
        bail!(
            "{}\nnothing was changed",
            report.refusal(&blocked, &default)
        );
    }
    let tracked_ignore = on_default.contains_key(IGNORE_PATH.as_bytes());
    let carried = carry_ignore::carried(&git)?;
    let local_ignore = std::fs::read(root.join(IGNORE_PATH)).ok();
    let kept_ignore = tracked_ignore || local_ignore.is_some();
    let shared_ignore = match local_ignore {
        _ if tracked_ignore => None,
        Some(bytes) => Some(bytes),
        None => (!carried.shared.is_empty()).then(|| carried.shared.clone()),
    };
    let mut about_ignore = String::new();
    if !carried.shared.is_empty() {
        about_ignore.push_str(&if kept_ignore {
            "\nThe existing .pyn/ignore is kept; the `.gitignore` rules are not added to it."
                .to_string()
        } else {
            format!(
                "\nThe `.gitignore` rules are written to .pyn/ignore and committed to '{default}'."
            )
        });
    }
    if !carried.personal.is_empty() {
        about_ignore.push_str(
            "\nThe exclude rules only this machine has are written to .pyn/local_only/ignore.",
        );
    }
    if let Some(bytes) = local_policy.as_ref().filter(|_| !tracked_policy)
        && let Err(why) = Policy::accepted(bytes)
    {
        fatal(&format!(
            "the server would refuse the {POLICY_PATH} in the folder, which is sent after the history: {why}\n\
             Fix it, or move it away to start with the usual policy. Nothing was changed"
        ));
    }
    if let Err(why) = Policy::accepted(policy_text(&args.exclusive).as_bytes()) {
        crate::usage_error(&format!(
            "`--exclusive` makes no policy the server takes: {why}"
        ));
    }
    if !args.exclusive.is_empty() && (tracked_policy || local_policy.is_some()) {
        crate::usage_error(
            "`--exclusive` writes the starter policy, and this repository already has a .pyn/pyn.toml",
        );
    }
    check_storage(&git, &rw, &api, (&owner, &name), existing.is_some());
    let mut tags = Tags::read(&git.repo, |id| rw.commits.contains_key(id))?;
    let ids = if rw.from == TARGET {
        "Object ids stay as they are (SHA-256)".to_string()
    } else {
        "Every commit, tree and file gets a new SHA-256 id because the server stores SHA-256 and this repository is SHA-1; \
         authors, committers, times, messages and file contents stay"
            .to_string()
    };
    if !rw.links.is_empty() {
        about_ignore.push_str(&submodule_warning(&rw.links));
    }
    let signed = rw.unverifiable > 0;
    let (old_git, warning) = if signed {
        ("", format!("\n{}", unverified_warning(rw.unverifiable)))
    } else {
        (
            ": remove or move it when you no longer need it",
            String::new(),
        )
    };
    confirm(
        &format!(
            "This moves the git repository at {} to {repo} on {base}{}.\n\
             It pushes {} branches with {} commits and makes {} tags. {about_default}\n\
             {ids}.\n\
             The folder keeps its `.git`, unchanged and unused{old_git}.\n\
             What is not carried over: stashes, the index (staged changes), hooks, remotes and any other git configuration. \
             Files on disk are left as they are.{about_ignore}{}{warning}",
            root.display(),
            if existing.is_some() {
                " (it exists and is empty)"
            } else {
                " (created first)"
            },
            heads.len(),
            history.len(),
            tags.len(),
            tags.describe()
        ),
        args.yes,
    );

    if existing.is_none() {
        let body = api::CreateRepoRequest {
            owner: Some(owner.to_string()),
            name: name.to_string(),
            visibility: None,
            lease_hours: None,
            max_locks_per_user: None,
            starter_policy: Some(false),
            starter_default: None,
            description: None,
            links: None,
            topics: None,
            allow_private_forks: None,
            default_branch: Some(default.clone()),
            import_policy: Some(IMPORT_POLICY.to_string()),
        };
        let made: api::RepoInfo = api
            .send(api.request(Method::POST, "/v1/repos").json(&body))
            .map_err(|e| crate::explain_create_refusal(e, &owner))?
            .json()?;
        if let Err(e) = honoured(&made, &default) {
            discard_if_empty(&api, &owner, &name);
            return Err(e.context("nothing was converted"));
        }
    }
    let change = existing.is_some() && repo_default.as_ref() != Some(&default);
    let previous = repo_default.filter(|_| change);
    if change && let Err(e) = set_default(&api, &owner, &name, &default) {
        if let Some(previous) = &previous {
            let _ = set_default(&api, &owner, &name, previous);
        }
        return Err(e.context("nothing was converted"));
    }

    let backend = PynServer::new(Api {
        part_size,
        ..api_for(&base, &token, &user, &repo, None)?
    });
    let api = backend.pyn_server("convert")?;
    let ws = Workspace {
        root: root.clone(),
        dir: own,
    };
    // what a repository this run created is judged by until a policy file reaches it
    let unsure = existing.is_none() && !tracked_policy;
    let touched = std::cell::RefCell::new(Vec::new());
    let sent = (|| -> Result<(usize, Vec<api::StrandedVersion>)> {
        let uploaded = upload_blobs(api, &git, &rw)?;

        let mut sender = Sender {
            api,
            git: &git,
            rw: &rw,
            history: &history,
            stranded: Vec::new(),
            touched: &touched,
        };
        let pushed = |step: &Step| match step {
            Step::Push { commits, .. } => commits.len(),
            Step::Create { .. } | Step::Drop { .. } => 0,
        };
        let mut meter = progress("Pushing commits", plan.steps.iter().map(pushed).sum());
        for (at, step) in plan.steps.iter().enumerate() {
            let locked = plan.locks.get(&at).map_or(&[][..], Vec::as_slice);
            let sent = sender.send_locked(step, locked, &default);
            if forced && sent.is_err() {
                let first = plan.refused.keys().next();
                let early = if plan.unsure { " or before" } else { "" };
                eprintln!("forced: stopped at step {at}, planned {first:?}{early}");
            }
            sent?;
            meter.add(pushed(step));
        }
        drop(meter);
        let on_server: BTreeMap<String, Option<String>> = server_branches(api)?
            .unwrap_or_default()
            .into_iter()
            .map(|b| (b.name, b.commit))
            .collect();
        for (local, server) in &names {
            let tip = heads
                .get(local)
                .with_context(|| format!("branch '{local}' is not under refs/heads"))?;
            let want = converted(&rw.commits, tip)?.to_hex();
            let got = on_server.get(server).cloned().flatten();
            let moved_on = plan.converts && *server == default;
            if got.as_deref() == Some(want.as_str()) {
                continue;
            }
            let on_top = match got.as_deref().filter(|_| moved_on) {
                Some(at) => builds_on(api, at, &want).with_context(|| {
                    format!(
                        "the end of '{server}' could not be checked; its history may be complete, look at it before converting again. \
                         The folder was not changed"
                    )
                })?,
                None => false,
            };
            if !on_top {
                bail!(
                    "the server's '{server}' is at {got:?}, not at {want}; the folder was not changed"
                );
            }
        }
        let mut meter = progress("Creating tags", tags.len());
        tags.send(api, &rw.commits, || meter.add(1))?;
        Ok((uploaded, sender.stranded))
    })();
    let (uploaded, mut stranded) = match sent {
        Ok(n) => n,
        Err(e) => {
            let temps = temporary_branches(&touched.borrow(), &taken);
            let removed = remove_temporaries(api, &temps);
            if existing.is_none() {
                discard_if_empty(api, &owner, &name);
            } else if let Some(previous) = &previous
                && is_empty(api)
            {
                let _ = set_default(api, &owner, &name, previous);
            }
            let created = existing.is_none();
            let restart = report_leftovers(api, &base, &repo, created, &removed);
            if !matches!(server_branches(api), Ok(None)) && !is_empty(api) {
                warn_if_unlocked(api, &base, &repo, unsure, restart);
            }
            return Err(e);
        }
    };

    let restart = if existing.is_none() {
        Restart::Delete
    } else {
        Restart::Rename
    };
    let stopped = |_: &anyhow::Error| warn_if_unlocked(api, &base, &repo, unsure, restart);

    // before the policy, while the import policy still has every path shared
    let ignore_committed = match &shared_ignore {
        Some(bytes) => commit_ignore(api, &repo, bytes).inspect_err(stopped)?,
        None => false,
    };

    let policy = match (&local_policy, tracked_policy) {
        (_, true) => None,
        (Some(bytes), false) => Some(bytes.clone()),
        (None, false) => Some(policy_text(&args.exclusive).into_bytes()),
    };
    if let Some(bytes) = &policy {
        stranded.extend(
            crate::submit_policy(api, &route("/v1/repos/{repo}", &[&repo]), bytes.clone())
                .context("the history is on the server, but its policy was not accepted; the folder was not changed")
                .inspect_err(stopped)?,
        );
    }

    let workspace_branch = names.get(&current).unwrap_or(&current).clone();
    let new_ignore = shared_ignore
        .as_ref()
        .filter(|_| ignore_committed && workspace_branch == default);
    let blob_of = |path: &str| -> Option<String> {
        if path == POLICY_PATH {
            return policy.as_ref().map(|b| hash_of(b));
        }
        if path == IGNORE_PATH
            && let Some(bytes) = new_ignore
        {
            return Some(hash_of(bytes));
        }
        tracked
            .get(path.as_bytes())
            .and_then(|e| rw.blobs.get(&e.id))
            .map(ObjectId::to_hex)
    };
    let files = Written {
        policy: policy.as_deref(),
        ignore: shared_ignore.as_deref(),
        personal: &carried.personal,
        links: &links,
    };
    finish(
        &backend,
        &base,
        &repo,
        &workspace_branch,
        &ws,
        &files,
        blob_of,
    )
    .inspect_err(stopped)?;

    // the store does not hold the moved history yet, so `pyn tag` would list nothing
    if tags.len() > 0 && !crate::migrate::opted_out(&ws) {
        let fetched = Workspace::create(&ws.root).and_then(|ws| {
            let on_branch = PynServer::new(api_for_branch(&backend, &workspace_branch)?);
            crate::local_sync::fetch(&on_branch, &ws)
        });
        if let Err(e) = fetched {
            eprintln!("warning: the tags are on the server; `pyn fetch` brings them here: {e:#}");
        }
    }

    println!(
        "converted {} to {repo} on {base}: {} branches, {} commits, {} tags, {uploaded} files uploaded, workspace on '{workspace_branch}'",
        root.display(),
        heads.len(),
        history.len(),
        tags.len()
    );
    crate::stranded::print(
        "Branches keeping their own shared version of a file that is now exclusive:",
        &stranded,
    );
    if let Some(left) = tags.left.list("Tags that are in .git only:") {
        println!("{left}");
    }
    if signed {
        println!(
            "the old .git is kept and ignored; keep it, as the signed commits verify only there"
        );
    } else {
        println!("the old .git is kept and ignored; remove or move it when you no longer need it");
    }
    Ok(())
}

/// Commits the shared ignore file to the default branch; false when the repository's policy wants a lock for it.
fn commit_ignore(api: &Api, repo: &str, bytes: &[u8]) -> Result<bool> {
    let sent = crate::submit_file(
        api,
        &route("/v1/repos/{repo}", &[&repo]),
        IGNORE_PATH,
        bytes.to_vec(),
        "Add the ignore file",
    );
    match sent {
        Ok(_) => Ok(true),
        Err(e)
            if e.downcast_ref::<ApiError>()
                .is_some_and(|a| matches!(a.code.as_str(), "lock_required" | "lock_held")) =>
        {
            eprintln!(
                "warning: {IGNORE_PATH} was not committed, as it is exclusive here; \
                 it is in the folder: `pyn lock {IGNORE_PATH}`, then commit it"
            );
            Ok(false)
        }
        Err(e) => Err(e.context(
            "the history is on the server, but .pyn/ignore was not accepted; the folder was not changed",
        )),
    }
}

/// The files conversion adds to the folder.
struct Written<'a> {
    policy: Option<&'a [u8]>,
    ignore: Option<&'a [u8]>,
    personal: &'a [u8],
    /// The submodules of the branch the workspace is on.
    links: &'a BTreeSet<String>,
}

/// The personal ignore file: the carried rules below any already there, and the line hiding `.git`.
fn personal_ignore(carried: &[u8], existing: &[u8]) -> Vec<u8> {
    let held = carried.is_empty() || existing.windows(carried.len()).any(|w| w == carried);
    let mut text = if held { Vec::new() } else { carried.to_vec() };
    text.extend_from_slice(existing);
    if !text.split(|b| *b == b'\n').any(|l| l == b".git/") {
        if !text.is_empty() && !text.ends_with(b"\n") {
            text.push(b'\n');
        }
        text.extend_from_slice(b".git/\n");
    }
    text
}

/// Writes the workspace: its config, the revision each file is at, the policy file, and last the marker that makes
/// the folder a pyn home.
fn finish(
    backend: &PynServer,
    base: &str,
    repo: &str,
    workspace_branch: &str,
    ws: &Workspace,
    files: &Written<'_>,
    blob_of: impl Fn(&str) -> Option<String>,
) -> Result<()> {
    let ignore_file = ws.dir.join("ignore");
    let new_ignore = files.ignore.filter(|_| !ignore_file.exists());
    let result = (|| -> Result<usize> {
        let ws = Workspace::create(&ws.root)?;
        Settings {
            server: Some(base.to_string()),
            user: None,
            repo: Some(repo.to_string()),
            local_store: None,
            editor: None,
            email: None,
            upload_part_size: None,
            allow_plaintext: None,
        }
        .save(&ws.config_path())?;
        crate::approvals::approve_given(crate::approvals::Item::server(base));
        branch::record(&ws, workspace_branch)?;
        if let Some(bytes) = files.policy {
            std::fs::create_dir_all(ws.dir.as_path())?;
            std::fs::write(ws.dir.join("pyn.toml"), bytes)?;
        }
        if let Some(bytes) = new_ignore {
            std::fs::write(&ignore_file, bytes)?;
        }
        let on_branch = PynServer::new(api_for_branch(backend, workspace_branch)?);
        let me = on_branch.whoami()?;
        let mut state = BTreeMap::new();
        let mut differ = 0;
        for entry in sync::entries_at(&on_branch, None)? {
            let Some(hash) = blob_of(&entry.path).filter(|_| sync::live(&entry)) else {
                continue;
            };
            // a tracked link is read as its target text, and nothing is reached through a linked folder
            let found = ws
                .dest(&entry.path)
                .and_then(|file| Ok((localfile::read(&file)?.1, file)));
            match found {
                Ok((bytes, file)) if hash_of(&bytes) == hash => {
                    set_read_only(&file, sync::wants_read_only(&ws, &entry, &me))?;
                }
                _ => differ += 1,
            }
            state.insert(
                entry.path.clone(),
                FileState {
                    revision: entry.revision,
                    hash,
                    legacy: false,
                    mode: sync::mode_name(entry.mode).to_string(),
                    file_mode: entry.file_mode,
                    base: None,
                    exclusive_hash: None,
                },
            );
        }
        ws.save_state(&state)?;
        let personal = ws.dir.join("local_only/ignore");
        let existing = std::fs::read(&personal).unwrap_or_default();
        std::fs::write(&personal, personal_ignore(files.personal, &existing))?;
        repo_tool::set(&ws, RepoTool::Pyn)?;
        crate::links::record(&ws, files.links)?;
        Ok(differ)
    })();
    match result {
        Ok(0) => Ok(()),
        Ok(n) => {
            eprintln!(
                "{n} files on disk differ from the committed content (line-ending or filter conversions); `pyn status` shows them"
            );
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(ws.dir.join("local_only/state/files.toml"));
            let _ = std::fs::remove_file(ws.config_path());
            if new_ignore.is_some() {
                let _ = std::fs::remove_file(&ignore_file);
            }
            Err(e.context(
                "the history is on the server, but the folder could not be set up; it is as it was",
            ))
        }
    }
}

fn api_for_branch(backend: &PynServer, branch: &str) -> Result<Api> {
    let api = backend.pyn_server("convert")?;
    Ok(Api {
        transport: Box::new(http_transport::HttpTransport::new(api.base.clone())?),
        base: api.base.clone(),
        token: api.token.clone(),
        user: api.user.clone(),
        repo: api.repo.clone(),
        branch: Some(branch.to_string()),
        follows_upstream: false,
        on_git: false,
        part_size: api.part_size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(hex: char) -> ObjectId {
        ObjectId::from_hex(TARGET, &hex.to_string().repeat(64)).unwrap()
    }

    #[test]
    fn exclusive_globs_join_the_starter_without_being_listed_twice() {
        assert_eq!(policy_text(&[]), init_pyn::POLICY);
        let globs = ["assets/".to_string(), "**/*.toml".to_string()];
        let rules = pyn_core::Rules::from_toml(&policy_text(&globs)).unwrap();
        for path in ["assets/m.bin", "a/x.toml", "x.png", POLICY_PATH] {
            let path = pyn_core::RepoPath::new(path).unwrap();
            assert_eq!(rules.mode_for(&path), pyn_core::Mode::Exclusive, "{path}");
        }
    }

    #[test]
    fn only_the_tree_and_parent_lines_change() {
        let old = b"tree 1111\nparent 2222\nparent 3333\nauthor A <a@x> 1 +0000\ncommitter A <a@x> 1 +0000\ngpgsig -----BEGIN\n parent 9999\n -----END\n\nmessage\nparent 4444\n";
        let new = rewrite_commit(old, &id('a'), &[id('b'), id('c')]);
        let text = String::from_utf8(new).unwrap();
        assert!(text.starts_with(&format!(
            "tree {}\nparent {}\nparent {}\nauthor",
            id('a'),
            id('b'),
            id('c')
        )));
        assert!(
            text.contains("gpgsig -----BEGIN\n parent 9999\n -----END\n\nmessage\nparent 4444\n")
        );
    }

    #[test]
    fn more_parent_lines_than_parsed_parents_are_kept() {
        let old = b"tree 1111\nparent 2222\nparent 3333\nauthor A <a@x> 1 +0000\n\nm\n";
        let text = String::from_utf8(rewrite_commit(old, &id('a'), &[id('b')])).unwrap();
        assert!(text.contains(&format!("parent {}\nparent 3333\n", id('b'))));
    }

    #[test]
    fn a_message_without_a_final_newline_gets_one() {
        let old = b"tree 1111\nauthor A <a@x> 1 +0000\ncommitter A <a@x> 1 +0000\n\nsquashed (#1)";
        let new = rewrite_commit(old, &id('a'), &[]);
        assert!(new.ends_with(b"\n\nsquashed (#1)\n"));
        assert_eq!(rewrite_commit(&new, &id('a'), &[]), new);
    }

    #[test]
    fn only_a_branch_renamed_into_the_default_changes_its_name() {
        let heads: BTreeMap<String, ObjectId> = [("master", 'a'), ("topic", 'b')]
            .into_iter()
            .map(|(n, c)| (n.to_string(), id(c)))
            .collect();
        let choice = |from: Option<&str>| Choice {
            name: "main".into(),
            from: from.map(str::to_string),
        };
        let names = name_branches(&heads, &choice(Some("master")));
        assert_eq!(names["master"], "main");
        assert_eq!(names["topic"], "topic");
        assert_eq!(name_branches(&heads, &choice(None))["master"], "master");
    }

    #[test]
    fn a_server_that_ignores_the_default_branch_is_caught() {
        let info = |default: &str| -> api::RepoInfo {
            serde_json::from_value(serde_json::json!({
                "id": "1", "owner_id": "2", "owner": "alice", "name": "moved", "visibility": "private",
                "lease_hours": 24, "max_locks_per_user": 5, "max_locks_set_by_policy": false,
                "default_branch": default, "created_at": "2026-01-01T00:00:00Z",
            }))
            .unwrap()
        };
        assert!(honoured(&info("trunk"), "trunk").is_ok());
        assert!(honoured(&info(""), "main").is_ok());
        assert!(honoured(&info(""), "trunk").is_err());
        assert!(honoured(&info("main"), "trunk").is_err());
    }
    #[test]
    fn only_the_branches_a_plan_makes_up_are_temporary() {
        let steps: Vec<String> = ["main", "pyn-convert-1", "topic", "pyn-convert-1"]
            .map(String::from)
            .into();
        let named = HashSet::from(["main", "topic"]);
        assert_eq!(temporary_branches(&steps, &named), ["pyn-convert-1"]);
    }

    struct Says(u16, &'static str);

    impl crate::transport::Transport for Says {
        fn send(&self, _: crate::transport::Call) -> Result<crate::transport::Reply> {
            let body = std::io::Cursor::new(self.1.as_bytes().to_vec());
            Ok(crate::transport::Reply::new(
                self.0,
                Vec::new(),
                Box::new(body),
            ))
        }
    }

    fn asking(status: u16, body: &'static str) -> Result<String> {
        let mut api = api_for("http://s", &None, &None, "a/b", None)?;
        api.transport = Box::new(Says(status, body));
        server_version(&api)
    }

    #[test]
    fn only_a_missing_route_means_a_server_too_old() {
        let found = r#"{"local_commits":true,"version":"0.4.6"}"#;
        assert_eq!(asking(200, found).unwrap(), "0.4.6");
        assert_eq!(asking(404, "{}").unwrap(), "");
        for status in [500, 503, 429] {
            let err = asking(status, "{}").unwrap_err();
            assert!(format!("{err:#}").contains("could not ask"), "{status}");
        }
    }

    #[test]
    fn only_a_release_before_the_oldest_server_is_too_old() {
        for old in ["0.4.5", "0.3.99", "0.1.5-alpha"] {
            assert!(too_old(old), "{old}");
        }
        for new in [
            "0.4.6",
            "0.4.6-rc1",
            "0.10.0",
            "1.0.0",
            "dev",
            "main-3f2a",
            "0.4",
        ] {
            assert!(!too_old(new), "{new}");
        }
    }
}
