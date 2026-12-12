//! `pyn convert --home pyn`: moves a git home repository to a repository on a pyn server with its history (decision
//! #562). The server is written first; the folder changes only after every branch is on it, and `.git` is never touched.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use pyn_chunk::SMALL_OBJECT;
use pyn_gitwork::Pathspec;
use pyn_object::{
    Algorithm, Commit, FileMode, Kind, ObjectId, TreeEntry, encode_tree, hash_object, parse_tree,
    signed_payload,
};
use pyn_proto as api;

use super::GitHome;
use super::carry_ignore;
use super::convert::warn_lfs_in_commit;
use super::convert_default::{Candidates, Choice, Upstream};
use super::convert_plan::{self, Parents};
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
use crate::{address, branch, credentials, http_transport, localfile, sync, userconfig};

const TARGET: Algorithm = crate::local_store::ALGORITHM;
const POLICY_PATH: &str = ".pyn/pyn.toml";
const IGNORE_PATH: &str = ".pyn/ignore";
const MAX_COMMIT_CHANGES: usize = 10_000;
const MAX_TREE_ENTRIES: usize = 100_000;
const BATCH_COMMITS: usize = 2_000;
const BATCH_CHANGES: usize = 20_000;
const BATCH_BYTES: usize = 16 << 20;
const MAX_REPORTED: usize = 8;
const UNVERIFIED_LIMIT: &str = "https://github.com/avalon-initiative/pyn/issues/1983";

/// Everything about the source history in the server's object format, keyed by the source ids.
struct Rewrite {
    from: Algorithm,
    blobs: HashMap<ObjectId, ObjectId>,
    trees: HashMap<ObjectId, ObjectId>,
    commits: HashMap<ObjectId, ObjectId>,
    parents: Parents,
    changes: HashMap<ObjectId, usize>,
    unverifiable: usize,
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
    (!commit.message.ends_with(b"\n")).then(|| "its message is empty".to_string())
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
fn converted(map: &HashMap<ObjectId, ObjectId>, id: &ObjectId) -> Result<ObjectId> {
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

    /// The new id of tree `id` and everything under it; gitlinks and oversized trees are recorded as problems.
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
                FileMode::Gitlink => {
                    problems.add(format!(
                        "a submodule entry '{}' (the server does not store submodules)",
                        String::from_utf8_lossy(&e.name)
                    ));
                    continue;
                }
                _ => self.blob(git, &e.id)?,
            };
            mapped.push(TreeEntry { id: new, ..e });
        }
        let new = hash_object(TARGET, Kind::Tree, &encode_tree(TARGET, &mapped)?)?;
        self.trees.insert(*id, new);
        Ok(new)
    }

    /// The new body of tree `id`, rebuilt from the source tree.
    fn tree_body(&self, git: &GitHome, id: &ObjectId) -> Result<Vec<u8>> {
        let object = git.repo.objects().read(id)?;
        let mapped = parse_tree(self.from, &object.data)?
            .into_iter()
            .map(|e| {
                let map = if e.mode.is_tree() {
                    &self.trees
                } else {
                    &self.blobs
                };
                Ok(TreeEntry {
                    id: converted(map, &e.id)?,
                    ..e
                })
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
fn topological(git: &GitHome, tips: &[ObjectId]) -> Result<(Vec<ObjectId>, Parents)> {
    let (mut order, mut parents) = (Vec::new(), HashMap::new());
    let mut stack: Vec<(ObjectId, bool)> = tips.iter().map(|t| (*t, false)).collect();
    while let Some((id, expanded)) = stack.pop() {
        if expanded {
            order.push(id);
            continue;
        }
        if parents.contains_key(&id) {
            continue;
        }
        let (_, parsed) = read_commit(git, &id)?;
        stack.push((id, true));
        stack.extend(parsed.parents.iter().map(|p| (*p, false)));
        parents.insert(id, parsed.parents);
    }
    Ok((order, parents))
}

/// Rewrites every commit and checks what the server's push route would refuse, before anything is sent.
fn analyse(git: &GitHome, tips: &[ObjectId]) -> Result<(Rewrite, Vec<ObjectId>)> {
    let (order, parents) = topological(git, tips)?;
    let mut rw = Rewrite {
        from: git.repo.algorithm(),
        blobs: HashMap::new(),
        trees: HashMap::new(),
        commits: HashMap::new(),
        parents,
        changes: HashMap::new(),
        unverifiable: 0,
    };
    let mut problems = Problems(Vec::new());
    let mut roots = 0;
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
        let changed = git
            .repo
            .diff_trees(before.as_ref(), Some(&parsed.tree), &Pathspec::default())?
            .len();
        if changed > MAX_COMMIT_CHANGES {
            problems.add(format!("commit {shown} changes {changed} files; the server takes at most {MAX_COMMIT_CHANGES} in one commit"));
        }
        if parsed.parents.len() < 2 && changed == 0 {
            problems.add(format!(
                "commit {shown} changes no file; the server does not store empty commits"
            ));
        }
        rw.changes.insert(*id, changed);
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
    }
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
    Ok((rw, order))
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
        part_size: crate::transfer::DEFAULT_PART_SIZE,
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

type Objects = Vec<(ObjectId, Vec<u8>)>;

/// Cuts chains into pushes the server's limits allow, remembering the trees sent so far.
struct Batches<'a> {
    git: &'a GitHome,
    rw: &'a Rewrite,
    sent_trees: HashSet<ObjectId>,
}

impl<'a> Batches<'a> {
    fn new(git: &'a GitHome, rw: &'a Rewrite) -> Self {
        Self {
            git,
            rw,
            sent_trees: HashSet::new(),
        }
    }

    fn parents(&self, id: &ObjectId) -> &[ObjectId] {
        self.rw.parents.get(id).map_or(&[], Vec::as_slice)
    }

    fn new_trees(
        &self,
        tree: &ObjectId,
        seen: &mut HashSet<ObjectId>,
        out: &mut Vec<(ObjectId, Vec<u8>)>,
    ) -> Result<()> {
        let new = converted(&self.rw.trees, tree)?;
        if self.sent_trees.contains(&new) || !seen.insert(new) {
            return Ok(());
        }
        for e in self.git.repo.tree(tree)? {
            if e.mode.is_tree() {
                self.new_trees(&e.id, seen, out)?;
            }
        }
        out.push((new, self.rw.tree_body(self.git, tree)?));
        Ok(())
    }

    /// The commits and trees of the next push of `chain`, which it then counts as sent.
    fn next(&mut self, chain: &[ObjectId]) -> Result<(Objects, Objects)> {
        let (mut commits, mut trees, mut seen) = (Vec::new(), Vec::new(), HashSet::new());
        let (mut changes, mut bytes) = (0, 0);
        let rooted_push = chain.first().is_some_and(|c| self.parents(c).is_empty());
        for id in chain.iter().take(BATCH_COMMITS) {
            // the server accounts a merge against the commit before the push, so a push holding the root has none
            if rooted_push && !commits.is_empty() && self.parents(id).len() > 1 {
                break;
            }
            let before = trees.len();
            let tree = read_commit(self.git, id)?.1.tree;
            self.new_trees(&tree, &mut seen, &mut trees)?;
            let body = self.rw.commit_body(self.git, id)?;
            let size: usize = body.len()
                + trees
                    .iter()
                    .skip(before)
                    .map(|(_, b)| b.len())
                    .sum::<usize>();
            let step = self.rw.changes.get(id).copied().unwrap_or(0);
            if !commits.is_empty() && (changes + step > BATCH_CHANGES || bytes + size > BATCH_BYTES)
            {
                trees.truncate(before);
                break;
            }
            commits.push((converted(&self.rw.commits, id)?, body));
            changes += step;
            bytes += size;
        }
        self.sent_trees.extend(trees.iter().map(|(id, _)| *id));
        Ok((commits, trees))
    }
}

/// The source commits of each push of `plan` to `default`, in order.
fn default_pushes(
    git: &GitHome,
    rw: &Rewrite,
    plan: &convert_plan::Plan,
    default: &str,
) -> Result<Vec<Vec<ObjectId>>> {
    let mut batches = Batches::new(git, rw);
    let mut out = Vec::new();
    for step in &plan.steps {
        let mut rest = step.chain.as_slice();
        while !rest.is_empty() {
            let len = batches.next(rest)?.0.len();
            let (sent, left) = rest.split_at(len);
            if step.branch == default {
                out.push(sent.to_vec());
            }
            rest = left;
        }
    }
    Ok(out)
}

/// Sends commits to the server in batches, collecting the versions its policy commits strand.
struct Pusher<'a> {
    api: &'a Api,
    batches: Batches<'a>,
    stranded: Vec<api::StrandedVersion>,
}

impl Pusher<'_> {
    fn push_chain(&mut self, branch: &str, chain: &[ObjectId]) -> Result<()> {
        let mut rest = chain;
        while !rest.is_empty() {
            let (commits, trees) = self.batches.next(rest)?;
            let encode = |(id, body): &(ObjectId, Vec<u8>)| api::PushObject {
                id: id.to_hex(),
                data: STANDARD.encode(body),
            };
            let request = api::PushRequest {
                branch: Some(branch.to_string()),
                commits: commits.iter().map(encode).collect(),
                trees: trees.iter().map(encode).collect(),
            };
            let reply: api::PushResponse = self
                .api
                .send(
                    self.api
                        .request(Method::POST, &self.api.repo_route("/push")?)
                        .json(&request),
                )
                .map_err(|e| explain(e, branch))?
                .json()?;
            let last = commits.last().map(|(id, _)| id.to_hex());
            let policy = reply.revisions.iter().any(|r| r.path == POLICY_PATH);
            if last.as_deref() != Some(reply.head.as_str()) && !policy {
                bail!(
                    "the server's head {} of '{branch}' is not the pushed commit",
                    reply.head
                );
            }
            self.stranded.extend(reply.stranded);
            rest = rest.get(commits.len()..).unwrap_or_default();
        }
        Ok(())
    }
}

fn explain(err: anyhow::Error, branch: &str) -> anyhow::Error {
    let locked = err
        .downcast_ref::<ApiError>()
        .is_some_and(|e| matches!(e.code.as_str(), "lock_required" | "lock_held"));
    let hint = if locked {
        "; a path in this history is exclusive and a history move takes no locks. That happens when the repository \
         already existed (convert into a new name), when the history's own .pyn/pyn.toml makes the path exclusive, or \
         when the server is too old to import (upgrade it)"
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

/// Warns that a move stopped partway left a repository in which nothing needs a lock; `unsure` is the answer when
/// the server cannot be asked.
fn warn_if_unlocked(api: &Api, base: &str, repo: &str, unsure: bool) {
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
            "warning: no path in {repo} is locked yet, and anyone who can write to it can push without locks.\n\
             Delete it (`pyn --server {base} repo delete {repo}`) and convert again, or clone it \
             (`pyn clone {base}/{repo}`), commit a {POLICY_PATH} and push."
        );
    }
}

/// The policy an existing empty repository judges a history by until the history brings its own.
fn existing_policy(api: &Api) -> Result<Policy> {
    let active: api::ActivePolicy = api.send(api.get(&api.repo_route("/policy")?))?.json()?;
    Policy::of_active(&active)
        .context("the repository's policy could not be read; nothing was changed")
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

/// Stops unless the `.pyn` folder holds only folders and regular files, so no read or write there can leave it.
fn refuse_irregular(dir: &Path) -> Result<()> {
    refuse_unexpected(dir, &OWN_PATHS)?;
    let mut folders = vec![dir.to_path_buf()];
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

fn upload_blobs(backend: &PynServer, git: &GitHome, rw: &Rewrite, scratch: &Path) -> Result<usize> {
    let mut sent = 0;
    for (old, new) in &rw.blobs {
        let bytes = git.repo.blob(old)?;
        let stored = if bytes.len() > SMALL_OBJECT {
            std::fs::create_dir_all(scratch)?;
            let file = scratch.join("upload");
            std::fs::write(&file, &bytes)?;
            let stored = backend.upload(&file);
            let _ = std::fs::remove_file(&file);
            stored?
        } else {
            backend.upload_bytes(bytes)?
        };
        if stored != new.to_hex() {
            bail!("the server stored a file as {stored}, not {new}");
        }
        sent += 1;
    }
    Ok(sent)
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
    let current_tip = *heads
        .get(&current)
        .with_context(|| format!("branch '{current}' is not under refs/heads"))?;

    let existing = server_branches(&api)?;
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
    let tips: Vec<ObjectId> = heads.values().copied().collect();
    let (rw, order) = analyse(&git, &tips)?;
    let tip_tree = read_commit(&git, &current_tip)?.1.tree;
    let tracked = git.repo.flatten(Some(&tip_tree), &Pathspec::default())?;
    warn_lfs_in_commit(&git, &current_tip)?;

    // the policy is the default branch's, whichever branch is checked out
    let (local_default, default_tip) = names
        .iter()
        .find(|(_, server)| **server == default)
        .and_then(|(local, _)| Some((local, heads.get(local)?)))
        .with_context(|| format!("branch '{default}' has no commit to move"))?;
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
    let policy_commits = convert_plan::policy_commits(&git, &rw.parents, default_tip)?;
    let plan = convert_plan::plan(&rw.parents, &ordered, &policy_commits);
    convert_plan::check_policy_changes(&git, &rw.parents, &plan, &heads, local_default, &default)?;
    let target = match &existing {
        Some(_) => Some(existing_policy(&api)?),
        None => None,
    };
    convert_plan::check_locked_changes(
        &git,
        &order,
        &rw.parents,
        &heads,
        local_default,
        &default,
        target.as_ref(),
    )?;
    if !policy_commits.is_empty() {
        let pushes = default_pushes(&git, &rw, &plan, &default)?;
        convert_plan::check_conversion_commits(&git, &rw.parents, &pushes, &policy_commits)?;
    }
    let default_tree = read_commit(&git, default_tip)?.1.tree;
    let on_default = git
        .repo
        .flatten(Some(&default_tree), &Pathspec::default())?;
    let tracked_policy = on_default.contains_key(POLICY_PATH.as_bytes());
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
    let local_policy = std::fs::read(root.join(POLICY_PATH)).ok();
    if !args.exclusive.is_empty() && (tracked_policy || local_policy.is_some()) {
        crate::usage_error(
            "`--exclusive` writes the starter policy, and this repository already has a .pyn/pyn.toml",
        );
    }
    let tags = git.repo.refs().list("refs/tags/")?.len();
    let ids = if rw.from == TARGET {
        "Object ids stay as they are (SHA-256)".to_string()
    } else {
        "Every commit, tree and file gets a new SHA-256 id because the server stores SHA-256 and this repository is SHA-1; \
         authors, committers, times, messages and file contents stay"
            .to_string()
    };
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
             It pushes {} branches with {} commits. {about_default}\n\
             {ids}.\n\
             The folder keeps its `.git`, unchanged and unused{old_git}.\n\
             What is not carried over: tags ({tags} here; `pyn tag --server` makes them on the server), stashes, the index (staged changes), \
             hooks, remotes and any other git configuration. Files on disk are left as they are.{about_ignore}{warning}",
            root.display(),
            if existing.is_some() {
                " (it exists and is empty)"
            } else {
                " (created first)"
            },
            heads.len(),
            order.len()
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
            .map_err(|e| crate::explain_create_refusal(e, owner))?
            .json()?;
        if let Err(e) = honoured(&made, &default) {
            discard_if_empty(&api, owner, name);
            return Err(e.context("nothing was converted"));
        }
    }
    let change = existing.is_some() && repo_default.as_ref() != Some(&default);
    let previous = repo_default.filter(|_| change);
    if change && let Err(e) = set_default(&api, owner, name, &default) {
        if let Some(previous) = &previous {
            let _ = set_default(&api, owner, name, previous);
        }
        return Err(e.context("nothing was converted"));
    }

    let backend = PynServer::new(api_for(&base, &token, &user, &repo, None)?);
    let api = backend.pyn_server("convert")?;
    let ws = Workspace {
        root: root.clone(),
        dir: own,
    };
    // what a repository this run created is judged by until a policy file reaches it
    let unsure = existing.is_none() && !tracked_policy;
    let sent = (|| -> Result<(usize, Vec<api::StrandedVersion>)> {
        let uploaded = upload_blobs(&backend, &git, &rw, &ws.dir.join("local_only/cache"))?;

        let mut pusher = Pusher {
            api,
            batches: Batches::new(&git, &rw),
            stranded: Vec::new(),
        };
        for step in &plan.steps {
            if step.chain.is_empty() {
                let body = api::CreateBranchRequest {
                    name: step.branch.clone(),
                    start: Some(converted(&rw.commits, &step.tip)?.to_hex()),
                };
                api.send(
                    api.request(Method::POST, &api.repo_route("/branches")?)
                        .json(&body),
                )?;
            } else {
                pusher.push_chain(&step.branch, &step.chain)?;
            }
        }
        for name in &plan.temps {
            api.send(
                api.request(
                    Method::DELETE,
                    &api.repo_route(route("/branches/{*}", &[&name]))?,
                )
                .query(&[("force", true)]),
            )?;
        }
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
            if got.as_deref() != Some(want.as_str()) && !tracked_policy {
                bail!(
                    "the server's '{server}' is at {got:?}, not at {want}; the folder was not changed"
                );
            }
        }
        Ok((uploaded, pusher.stranded))
    })();
    let (uploaded, mut stranded) = match sent {
        Ok(n) => n,
        Err(e) => {
            if existing.is_none() {
                discard_if_empty(api, owner, name);
            } else if let Some(previous) = &previous
                && is_empty(api)
            {
                let _ = set_default(api, owner, name, previous);
            }
            if !matches!(server_branches(api), Ok(None)) && !is_empty(api) {
                warn_if_unlocked(api, &base, &repo, unsure);
            }
            return Err(e);
        }
    };

    let stopped = |_: &anyhow::Error| warn_if_unlocked(api, &base, &repo, unsure);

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

    println!(
        "converted {} to {repo} on {base}: {} branches, {} commits, {uploaded} files uploaded, workspace on '{workspace_branch}'",
        root.display(),
        heads.len(),
        order.len()
    );
    crate::stranded::print(
        "Branches keeping their own shared version of a file that is now exclusive:",
        &stranded,
    );
    if tags > 0 {
        println!("{tags} tags stay in .git; convert does not copy them to the server");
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
            let (Some(revision), Some(hash)) = (entry.revision, blob_of(&entry.path)) else {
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
                    revision,
                    hash,
                    legacy: false,
                    mode: sync::mode_name(entry.mode).to_string(),
                    file_mode: entry.file_mode,
                },
            );
        }
        ws.save_state(&state)?;
        let personal = ws.dir.join("local_only/ignore");
        let existing = std::fs::read(&personal).unwrap_or_default();
        std::fs::write(&personal, personal_ignore(files.personal, &existing))?;
        repo_tool::set(&ws, RepoTool::Pyn)?;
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
}
