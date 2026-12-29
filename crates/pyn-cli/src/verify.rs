//! `pyn verify`: the server's report plus an independent recomputation of the revision hashes it served.

use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use anyhow::Result;
use pyn_hash::{
    REVISION_V1, REVISION_V2, REVISION_V3, REVISION_V4, REVISION_V5, RevisionFields,
    RevisionV2Fields, RevisionV4Fields, revision_hash, revision_hash_v2, revision_hash_v3,
    revision_hash_v4, revision_hash_v5,
};
use pyn_object::{
    FileMode, Kind, ObjectId, Signature, TreeEntry, encode_tree, hash_object, parse_tree,
};
use pyn_proto as api;

use crate::client::{Api, ApiError};
use crate::local_store::{
    ALGORITHM, added_trees, commit_headers, file_mode, parse_id, snapshot_files,
};
use crate::paging::Pager;
use crate::route::route;
use crate::table;
use crate::transport::Method;

/// With one path, more commits than this holding unhashed versions make paging every commit the cheaper read.
const FEW_UNHASHED: usize = 20;

/// One break: its kind, the revision or event, and where.
type Finding = (String, String, String);

/// Prints every break found and returns whether history is intact.
pub fn run(api: &Api, path: Option<&str>, verbose: bool) -> Result<bool> {
    let report = served_report(api, path)?;
    let mut found: Vec<Finding> = report.problems.iter().map(finding).collect();

    // A server that refuses to serve a corrupt revision has already reported it above.
    let revs = match served_revisions(api, path) {
        Ok(revs) => revs,
        Err(e) if !found.is_empty() && e.downcast_ref::<ApiError>().is_some() => Vec::new(),
        Err(e) => return Err(e),
    };
    found.extend(check_chains(&revs));
    // The commits also give what each one changed, which spares reading a snapshot per commit.
    let commits = match path.is_none() || many_unhashed(&revs) {
        true => match served_commits(api) {
            Ok(commits) => commits,
            Err(e) if !found.is_empty() && e.downcast_ref::<ApiError>().is_some() => Vec::new(),
            Err(e) => return Err(e),
        },
        false => Vec::new(),
    };
    match check_unhashed(api, &revs, &commits) {
        Ok(more) => found.extend(more),
        Err(e) if !found.is_empty() && e.downcast_ref::<ApiError>().is_some() => {}
        Err(e) => return Err(e),
    }
    if path.is_none() && !commits.is_empty() {
        found.extend(check_commits(&commits));
    }
    found.sort();
    found.dedup();

    if !found.is_empty() {
        let rows: Vec<Vec<String>> = found
            .iter()
            .map(|(k, w, p)| vec![k.clone(), w.clone(), p.clone()])
            .collect();
        table::show(&["PROBLEM", "WHAT", "PATH"], &rows, "");
    }
    if verbose {
        let log = report
            .audit_events
            .map_or(String::new(), |n| format!(" and {n} audit events"));
        eprintln!(
            "checked {} revisions of {} paths and {} commits{log}: {}",
            report.revisions,
            report.paths,
            report.commits,
            if found.is_empty() { "ok" } else { "broken" }
        );
    }
    Ok(found.is_empty())
}

/// The server's steps added together, following its cursor until it is done.
fn served_report(api: &Api, path: Option<&str>) -> Result<api::VerifyReport> {
    let mut total = api::VerifyReport {
        paths: 0,
        revisions: 0,
        commits: 0,
        audit_events: None,
        problems: Vec::new(),
        next_cursor: None,
    };
    let mut pager = Pager::scan("verify");
    loop {
        let mut req = api
            .get(&api.repo_route("/verify")?)
            .query(&[("paged", "true")]);
        if let Some(p) = path {
            req = req.query(&[("path", p)]);
        }
        if let Some(c) = pager.cursor() {
            req = req.query(&[("cursor", c)]);
        }
        let step: api::VerifyReport = api.send(req)?.json()?;
        total.paths = total.paths.saturating_add(step.paths);
        total.revisions = total.revisions.saturating_add(step.revisions);
        total.commits = total.commits.saturating_add(step.commits);
        total.audit_events = match (total.audit_events, step.audit_events) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0))),
        };
        total.problems.extend(step.problems);
        if !pager.advance(0, step.next_cursor)? {
            return Ok(total);
        }
    }
}

fn finding(p: &api::VerifyProblem) -> Finding {
    let what = match (&p.commit, p.revision, p.event) {
        (Some(c), _, _) => format!("commit {}", crate::snapshot::short(c)),
        (None, Some(r), _) => format!("r{r}"),
        (None, None, Some(e)) => format!("event {e}"),
        _ => "-".into(),
    };
    let place = match (&p.commit, &p.path) {
        (Some(_), _) => "(commits)".to_string(),
        (None, path) => path.clone().unwrap_or_else(|| "(audit log)".into()),
    };
    (p.kind.clone(), what, place)
}

fn served_revisions(api: &Api, path: Option<&str>) -> Result<Vec<api::Revision>> {
    let mut all: Vec<api::Revision> = Vec::new();
    let mut pager = Pager::scan("history");
    loop {
        let mut req = api.get(&api.repo_route("/history")?);
        req = req.query(&[("limit", "200")]);
        if let Some(p) = path {
            req = req.query(&[("path", p)]);
        }
        if let Some(b) = pager.cursor() {
            req = req.query(&[("before", b)]);
        }
        let page: api::HistoryPage = api.send(req)?.json()?;
        let more = pager.advance(page.revisions.len(), page.next_cursor)?;
        all.extend(page.revisions);
        if !more {
            return Ok(all);
        }
    }
}

/// Whether the revision's `hash_version` disagrees with its stored fields.
fn version_problem(r: &api::Revision) -> bool {
    !matches!(
        (r.hash_version, &r.author_identity, r.deleted),
        (Some(REVISION_V1 | REVISION_V4), None, false)
            | (Some(REVISION_V2), Some(_), false)
            | (Some(REVISION_V3), Some(_), true)
            | (Some(REVISION_V5), None, true)
    )
}

fn expected(r: &api::Revision) -> String {
    let algorithm = |hex: &str| ObjectId::parse(hex).map_or("unknown", |id| id.algorithm().name());
    if r.hash_version.is_some_and(|v| v >= REVISION_V4) {
        let fields = RevisionV4Fields {
            path: &r.path,
            file_mode: r.file_mode.as_str(),
            blob_algorithm: algorithm(&r.content),
            blob_id: &r.content,
            previous: r.previous.as_deref(),
            user: &r.author,
            restored_from: r.restored_from,
            commit_algorithm: algorithm(&r.commit),
            commit_id: &r.commit,
        };
        return if r.deleted {
            revision_hash_v5(&fields)
        } else {
            revision_hash_v4(&fields)
        };
    }
    let Some(who) = &r.author_identity else {
        return revision_hash(&RevisionFields {
            path: &r.path,
            content: r.legacy_content.as_deref().unwrap_or(&r.content),
            previous: r.previous.as_deref(),
            author: &r.author,
            created_micros: r.created_at.map_or(0, |t| t.timestamp_micros()),
            message: r.message.as_deref().unwrap_or_default(),
            restored_from: r.restored_from,
        });
    };
    let fields = RevisionV2Fields {
        path: &r.path,
        file_mode: r.file_mode.as_str(),
        blob_algorithm: algorithm(&r.content),
        blob_id: &r.content,
        previous: r.previous.as_deref(),
        user: &r.author,
        author_name: &who.name,
        author_email: &who.email,
        created_micros: r.created_at.map_or(0, |t| t.timestamp_micros()),
        author_offset_minutes: who.offset_minutes,
        message: r.message.as_deref().unwrap_or_default(),
        restored_from: r.restored_from,
        commit_algorithm: algorithm(&r.commit),
        commit_id: &r.commit,
    };
    if r.deleted {
        revision_hash_v3(&fields)
    } else {
        revision_hash_v2(&fields)
    }
}

fn served_commits(api: &Api) -> Result<Vec<api::Commit>> {
    let mut all: Vec<api::Commit> = Vec::new();
    let mut pager = Pager::new("commit");
    loop {
        let mut req = api
            .get(&api.repo_route("/commits")?)
            .query(&[("limit", "200")]);
        if let Some(b) = pager.cursor() {
            req = req.query(&[("before", b)]);
        }
        let page: api::CommitPage = api.send(req)?.json()?;
        let more = pager.advance(page.commits.len(), page.next_before)?;
        all.extend(page.commits);
        if !more {
            return Ok(all);
        }
    }
}

fn signature(p: &api::Person, at: chrono::DateTime<chrono::Utc>) -> Signature {
    Signature {
        name: p.name.clone().into_bytes(),
        email: p.email.clone().into_bytes(),
        time: at.timestamp(),
        offset_minutes: p.offset_minutes,
    }
}

/// Whether the commit's fields give its git commit id, with or without its restore headers.
fn id_matches(c: &api::Commit) -> bool {
    let mut headers = commit_headers(c);
    if commit_id(c, headers.clone()).as_deref() == Some(c.id.as_str()) {
        return true;
    }
    // A restore made on the server records `restored_from`, but its commit has no header for it.
    headers.retain(|(name, _)| name.as_slice() != pyn_object::RESTORED_FROM);
    commit_id(c, headers).as_deref() == Some(c.id.as_str())
}

/// The git commit id the commit's fields give, or `None` if they are not valid ids.
fn commit_id(c: &api::Commit, extra_headers: Vec<(Vec<u8>, Vec<u8>)>) -> Option<String> {
    let tree = ObjectId::parse(&c.tree).ok()?;
    let parents = c
        .parents
        .iter()
        .map(|p| ObjectId::parse(p))
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let message = if c.message.ends_with('\n') {
        c.message.clone()
    } else {
        format!("{}\n", c.message)
    };
    let git = pyn_object::Commit {
        tree,
        parents,
        author: signature(&c.author, c.authored_at.unwrap_or(c.created_at)),
        committer: signature(&c.committer, c.created_at),
        extra_headers,
        message: message.into_bytes(),
    };
    let algorithm = ObjectId::parse(&c.tree).ok()?.algorithm();
    git.id(algorithm).ok().map(|id: ObjectId| id.to_hex())
}

/// Recomputes every commit id from its fields and checks that each commit's parents are among the commits listed,
/// whatever order they are served in (git's log order can list a parent before a child with equal times).
fn check_commits(commits: &[api::Commit]) -> Vec<Finding> {
    let mut out = Vec::new();
    let known: std::collections::HashSet<&str> = commits.iter().map(|c| c.id.as_str()).collect();
    for c in commits {
        let at = |kind: &str| {
            (
                kind.to_string(),
                format!("commit {}", crate::snapshot::short(&c.id)),
                "(commits)".to_string(),
            )
        };
        if !id_matches(c) {
            out.push(at("hash_mismatch"));
        }
        if !c.parents.iter().all(|p| known.contains(p.as_str())) {
            out.push(at("broken_link"));
        }
        if c.revisions.iter().any(|r| r.commit != c.id) {
            out.push(at("broken_link"));
        }
    }
    out
}

/// A shared version with neither a number nor a hash.
fn unhashed(r: &api::Revision) -> bool {
    r.id.is_none() && r.hash.is_none() && r.hash_version.is_none()
}

fn many_unhashed(revs: &[api::Revision]) -> bool {
    let commits: HashSet<&str> = revs
        .iter()
        .filter(|r| unhashed(r))
        .map(|r| r.commit.as_str())
        .collect();
    commits.len() > FEW_UNHASHED
}

fn served_snapshot(api: &Api, commit: &str) -> Result<Vec<api::SnapshotEntry>> {
    let mut all = Vec::new();
    let mut pager = Pager::new("snapshot");
    loop {
        let mut req = api
            .get(&api.repo_route("/snapshot")?)
            .query(&[("commit", commit), ("limit", "1000")]);
        if let Some(a) = pager.cursor() {
            req = req.query(&[("after", a)]);
        }
        let page: api::SnapshotPage = api.send(req)?.json()?;
        let more = pager.advance(page.entries.len(), page.next_after)?;
        all.extend(page.entries);
        if !more {
            return Ok(all);
        }
    }
}

/// A folder of a commit's files. Clones share the folders neither has changed, and each id is computed once.
#[derive(Clone, Default)]
struct Folder {
    entries: BTreeMap<Vec<u8>, Node>,
    id: OnceCell<ObjectId>,
}

#[derive(Clone)]
enum Node {
    File(FileMode, ObjectId),
    Folder(Rc<Folder>),
}

impl Folder {
    fn of(entries: Vec<api::SnapshotEntry>) -> Result<Self> {
        let mut root = Self::default();
        for (path, e) in snapshot_files(entries)? {
            root.set(&path, Some(Node::File(e.mode, e.id)), 0);
        }
        Ok(root)
    }

    fn get(&self, path: &[u8]) -> Option<(FileMode, ObjectId)> {
        let (name, rest) = split(path);
        match (self.entries.get(name)?, rest) {
            (Node::File(mode, id), None) => Some((*mode, *id)),
            (Node::Folder(folder), Some(rest)) => folder.get(rest),
            _ => None,
        }
    }

    /// Puts `file` at `path`, or removes the file there; a folder left empty goes too.
    fn set(&mut self, path: &[u8], file: Option<Node>, depth: usize) {
        if depth > pyn_gitwork::MAX_DEPTH {
            return;
        }
        self.id = OnceCell::new();
        let (name, rest) = split(path);
        let Some(rest) = rest else {
            match file {
                Some(file) => {
                    self.entries.insert(name.to_vec(), file);
                }
                None if matches!(self.entries.get(name), Some(Node::File(..))) => {
                    self.entries.remove(name);
                }
                None => {}
            }
            return;
        };
        if !matches!(self.entries.get(name), Some(Node::Folder(_))) {
            if file.is_none() {
                return;
            }
            self.entries
                .insert(name.to_vec(), Node::Folder(Rc::default()));
        }
        if let Some(Node::Folder(folder)) = self.entries.get_mut(name) {
            let folder = Rc::make_mut(folder);
            folder.set(rest, file, depth + 1);
            if folder.entries.is_empty() {
                self.entries.remove(name);
            }
        }
    }

    fn id(&self) -> Result<ObjectId> {
        if let Some(id) = self.id.get() {
            return Ok(*id);
        }
        let mut entries = Vec::with_capacity(self.entries.len());
        for (name, node) in &self.entries {
            let (mode, id) = match node {
                Node::File(mode, id) => (*mode, *id),
                Node::Folder(folder) => (FileMode::Tree, folder.id()?),
            };
            let name = name.clone();
            entries.push(TreeEntry { mode, name, id });
        }
        let body = encode_tree(ALGORITHM, &entries)?;
        let id = hash_object(ALGORITHM, Kind::Tree, &body)?;
        Ok(*self.id.get_or_init(|| id))
    }

    /// The files after `c`, whose first parent holds these: removals first, so that a file can replace a folder.
    fn after(&self, c: &api::Commit) -> Result<Self> {
        let mut next = self.clone();
        for r in c.revisions.iter().filter(|r| r.deleted) {
            next.set(r.path.as_bytes(), None, 0);
        }
        for r in c.revisions.iter().filter(|r| !r.deleted) {
            let file = Node::File(file_mode(r.file_mode), parse_id(&r.content)?);
            next.set(r.path.as_bytes(), Some(file), 0);
        }
        Ok(next)
    }
}

fn split(path: &[u8]) -> (&[u8], Option<&[u8]>) {
    let mut parts = path.splitn(2, |b| *b == b'/');
    (parts.next().unwrap_or_default(), parts.next())
}

/// `commits` with every parent before its children.
fn parents_first(commits: &[api::Commit]) -> Vec<&api::Commit> {
    let by_id: HashMap<&str, &api::Commit> = commits.iter().map(|c| (c.id.as_str(), c)).collect();
    let (mut out, mut seen) = (Vec::with_capacity(commits.len()), HashSet::new());
    let mut left: Vec<(&api::Commit, bool)> = commits.iter().rev().map(|c| (c, false)).collect();
    while let Some((c, ready)) = left.pop() {
        if ready {
            out.push(c);
        } else if seen.insert(c.id.as_str()) {
            left.push((c, true));
            let parents = c.parents.iter().filter_map(|p| by_id.get(p.as_str()));
            left.extend(parents.map(|p| (*p, false)));
        }
    }
    out
}

/// Checks one commit's versions with no hash, and returns its files when they give its tree. They are worked out from
/// its parent's, and the snapshot is read only when that does not give the tree.
fn check_commit_files(
    api: &Api,
    c: &api::Commit,
    versions: &[&api::Revision],
    parent: Option<&Folder>,
    out: &mut Vec<Finding>,
) -> Result<Option<Folder>> {
    let tree = parse_id(&c.tree)?;
    let derived = match parent {
        Some(parent) => Some(parent.after(c)?),
        None => None,
    };
    let derived = match derived {
        Some(files) if files.id()? == tree => Some(files),
        _ => None,
    };
    if versions.is_empty() {
        return Ok(derived);
    }
    let what = format!("commit {}", crate::snapshot::short(&c.id));
    if !id_matches(c) {
        out.push(("hash_mismatch".into(), what, "(commits)".into()));
        return Ok(derived);
    }
    let files = match derived {
        Some(files) => files,
        None => Folder::of(served_snapshot(api, &c.id)?)?,
    };
    // Snapshots hold no submodules, so a tree with one is read as the server sends it.
    let trees = match files.id()? == tree {
        true => None,
        false => Some(served_trees(api, c)?),
    };
    if trees.as_ref().is_some_and(|t| !t.contains_key(&tree)) {
        out.push(("tree_mismatch".into(), what, "(commits)".into()));
        return Ok(None);
    }
    for r in versions {
        let held = match &trees {
            Some(trees) => entry_in(trees, tree, r.path.as_bytes())?,
            None => files.get(r.path.as_bytes()),
        };
        let same = match held {
            None => r.deleted,
            Some((mode, id)) => {
                !r.deleted && id.to_hex() == r.content && mode == file_mode(r.file_mode)
            }
        };
        if !same {
            out.push(("tree_mismatch".into(), what.clone(), r.path.clone()));
        }
    }
    Ok(trees.is_none().then_some(files))
}

fn served_trees(api: &Api, c: &api::Commit) -> Result<HashMap<ObjectId, Vec<u8>>> {
    let trees = added_trees(&c.id, &c.parents, |request| {
        let path = api.repo_route("/fetch")?;
        api.send(api.request(Method::POST, &path).json(request))?
            .json()
    });
    // A server without the route leaves the mismatch to be reported.
    Ok(trees.unwrap_or_default().into_iter().collect())
}

/// The entry at `path` below the tree `id`, as far as `trees` reaches.
fn entry_in(
    trees: &HashMap<ObjectId, Vec<u8>>,
    id: ObjectId,
    path: &[u8],
) -> Result<Option<(FileMode, ObjectId)>> {
    let (name, rest) = split(path);
    let Some(body) = trees.get(&id) else {
        return Ok(None);
    };
    let found = parse_tree(ALGORITHM, body)?
        .into_iter()
        .find(|e| e.name == name);
    Ok(match (found, rest) {
        (Some(e), None) if e.mode.is_file() => Some((e.mode, e.id)),
        (Some(e), Some(rest)) if e.mode.is_tree() => entry_in(trees, e.id, rest)?,
        _ => None,
    })
}

/// Checks each version with no hash against its commit's tree, recomputing the commit id and the tree id. `listed`
/// are the commits already read; one that is missing is fetched.
fn check_unhashed(
    api: &Api,
    revs: &[api::Revision],
    listed: &[api::Commit],
) -> Result<Vec<Finding>> {
    let mut by_commit: BTreeMap<&str, Vec<&api::Revision>> = BTreeMap::new();
    for r in revs.iter().filter(|r| unhashed(r)) {
        by_commit.entry(&r.commit).or_default().push(r);
    }
    let mut out = Vec::new();
    if by_commit.is_empty() {
        return Ok(out);
    }
    // A commit's files are kept until its last child has used them.
    let mut children: HashMap<&str, usize> = HashMap::new();
    for parent in listed.iter().filter_map(|c| c.parents.first()) {
        *children.entry(parent).or_default() += 1;
    }
    let mut files: HashMap<&str, Folder> = HashMap::new();
    for c in parents_first(listed) {
        let versions = by_commit.remove(c.id.as_str()).unwrap_or_default();
        let first = c.parents.first().map(String::as_str);
        let empty = Folder::default();
        let parent = match first {
            Some(p) => files.get(p),
            None => Some(&empty),
        };
        let held = check_commit_files(api, c, &versions, parent, &mut out)?;
        if let Some(p) = first
            && let Some(left) = children.get_mut(p)
        {
            *left -= 1;
            if *left == 0 {
                files.remove(p);
            }
        }
        if let Some(held) = held
            && children.contains_key(c.id.as_str())
        {
            files.insert(&c.id, held);
        }
    }
    for (id, versions) in by_commit {
        let c: api::Commit = api
            .send(api.get(&api.repo_route(route("/commits/{}", &[&id]))?))?
            .json()?;
        if c.id != id {
            let what = format!("commit {}", crate::snapshot::short(id));
            out.push(("hash_mismatch".into(), what, "(commits)".into()));
            continue;
        }
        check_commit_files(api, &c, &versions, None, &mut out)?;
    }
    Ok(out)
}

/// Recomputes every hash and checks each path's links, whatever order the revisions arrive in. A number is skipped
/// by another branch's record or by a restore, so a skip links to some record; the server's verify reads every branch and checks that link. A shared version has no number and is in no chain;
/// one with no hash either is left to `check_unhashed`, and is reported here if it claims to be exclusive.
fn check_chains(revs: &[api::Revision]) -> Vec<Finding> {
    let mut by_path: BTreeMap<&str, Vec<&api::Revision>> = BTreeMap::new();
    for r in revs {
        by_path.entry(&r.path).or_default().push(r);
    }
    let mut out = Vec::new();
    for (path, mut chain) in by_path {
        for r in chain.iter().filter(|r| r.id.is_none()) {
            let commit = format!("commit {}", crate::snapshot::short(&r.commit));
            let bare = unhashed(r);
            if bare && r.mode != Some(api::Mode::Exclusive) {
                continue;
            }
            // An exclusive revision always has a number and a hash.
            if bare || version_problem(r) {
                out.push(("version_mismatch".into(), commit, path.to_string()));
            } else if r.hash.as_ref() != Some(&expected(r)) {
                out.push(("hash_mismatch".into(), commit, path.to_string()));
            }
        }
        // A revision may be based on one whose number is hidden.
        let hidden = chain.iter().any(|r| r.id.is_none());
        chain.retain(|r| r.id.is_some());
        chain.sort_by_key(|r| r.id);
        let ids: std::collections::HashSet<u64> = chain.iter().filter_map(|r| r.id).collect();
        let mut prior: Option<&api::Revision> = None;
        for r in chain {
            let at = |kind: &str| {
                (
                    kind.to_string(),
                    format!("r{}", r.id.unwrap_or_default()),
                    path.to_string(),
                )
            };
            if version_problem(r) {
                out.push(at("version_mismatch"));
            } else if r.hash.as_ref() != Some(&expected(r)) {
                out.push(at("hash_mismatch"));
            }
            let linked = match prior {
                None => r.id != Some(1) || r.previous.is_none(),
                Some(p) if p.id.and_then(|i| i.checked_add(1)) == r.id => {
                    r.previous.is_some() && r.previous == p.hash
                }
                Some(p) => r.id > p.id && r.previous.is_some(),
            };
            if !linked {
                out.push(at("broken_link"));
            }
            if r.base
                .is_some_and(|b| Some(b) >= r.id || (!hidden && !ids.contains(&b)))
            {
                out.push(at("base_mismatch"));
            }
            prior = Some(r);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_store::build_trees;
    use crate::transport::canned::api_with;

    fn step(revisions: u64, audit: Option<u64>, problem: bool, next: Option<&str>) -> String {
        let problems = if problem {
            r#"[{"kind":"hash_mismatch","path":"a","revision":2,"event":null}]"#
        } else {
            "[]"
        };
        serde_json::json!({
            "paths": 1, "revisions": revisions, "commits": 2, "audit_events": audit,
            "problems": serde_json::from_str::<serde_json::Value>(problems).unwrap(),
            "next_cursor": next,
        })
        .to_string()
    }

    #[test]
    fn steps_are_followed_to_the_end_and_added_into_one_report() {
        let (api, canned) = api_with(vec![
            step(10, None, false, Some("c:")),
            step(5, Some(3), true, Some("a:7")),
            step(0, Some(4), false, None),
        ]);
        let report = served_report(&api, None).unwrap();
        assert_eq!(
            (
                report.paths,
                report.revisions,
                report.commits,
                report.audit_events
            ),
            (3, 15, 6, Some(7))
        );
        assert_eq!(report.problems.len(), 1);
        let seen = canned.seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
        assert!(seen.iter().all(|q| q.contains(&pair("paged", "true"))));
        assert!(!seen[0].iter().any(|(k, _)| k == "cursor"));
        assert!(seen[1].contains(&pair("cursor", "c:")));
        assert!(seen[2].contains(&pair("cursor", "a:7")));
    }

    #[test]
    fn one_path_with_few_unhashed_versions_reads_their_commits_only() {
        let content = hash_object(ALGORITHM, Kind::Blob, b"one").unwrap().to_hex();
        let entry = serde_json::json!({
            "path": "a", "mode": "shared", "revision": null, "content": content, "file_mode": "100644",
        });
        let entries = vec![serde_json::from_value(entry.clone()).unwrap()];
        let tree = Folder::of(entries).unwrap().id().unwrap().to_hex();
        let person =
            serde_json::json!({"name": "x", "email": "x@example.test", "offset_minutes": 0});
        let mut commit: api::Commit = serde_json::from_value(serde_json::json!({
            "id": "", "parents": [], "tree": tree, "author": person, "committer": person,
            "created_at": "2026-01-01T00:00:00Z", "message": "m\n", "signature": null,
            "changeset": null, "revisions": [],
        }))
        .unwrap();
        commit.id = commit_id(&commit, commit_headers(&commit)).unwrap();
        let mut version = serde_json::to_value(rev(1, None)).unwrap();
        for field in ["id", "hash", "hash_version"] {
            version[field] = serde_json::Value::Null;
        }
        version["content"] = content.into();
        version["commit"] = commit.id.clone().into();
        let at = serde_json::json!({"kind": "branch", "name": "main", "commit": commit.id});
        let (api, canned) = api_with(vec![
            step(1, None, false, None),
            serde_json::json!({"revisions": [version], "next_cursor": null, "ref": at}).to_string(),
            serde_json::to_string(&commit).unwrap(),
            serde_json::json!({"commit": commit.id, "entries": [entry], "next_after": null})
                .to_string(),
        ]);
        assert!(run(&api, Some("a"), false).unwrap());
        assert_eq!(canned.seen.lock().unwrap().len(), 4);
    }

    #[test]
    fn a_single_step_and_a_cursor_that_does_not_advance() {
        let (api, _) = api_with(vec![step(2, Some(1), false, None)]);
        let report = served_report(&api, Some("a")).unwrap();
        assert_eq!((report.revisions, report.audit_events), (2, Some(1)));

        let (api, _) = api_with(vec![
            step(1, None, false, Some("c:")),
            step(1, None, false, Some("c:")),
        ]);
        let err = served_report(&api, None).unwrap_err().to_string();
        assert!(err.contains("without progress"), "{err}");
    }

    #[test]
    fn server_totals_near_the_limit_saturate() {
        let (api, _) = api_with(vec![
            step(u64::MAX, Some(u64::MAX), false, Some("c:")),
            step(1, Some(1), false, None),
        ]);
        let report = served_report(&api, None).unwrap();
        assert_eq!(
            (report.revisions, report.audit_events),
            (u64::MAX, Some(u64::MAX))
        );
    }

    fn rev(id: u64, previous: Option<&str>) -> api::Revision {
        serde_json::from_value(serde_json::json!({
            "id": id, "path": "a", "content": "c", "author": "x", "hash_version": 1,
            "message": "m", "created_at": "2026-01-01T00:00:00Z", "restored_from": null,
            "mode": null, "changeset": null, "file_mode": "100644", "commit": "k",
            "hash": format!("h{id}"), "previous": previous,
        }))
        .unwrap()
    }

    fn links(revs: &[api::Revision]) -> usize {
        check_chains(revs)
            .iter()
            .filter(|(kind, _, _)| kind == "broken_link")
            .count()
    }

    #[test]
    fn a_number_skipped_on_the_default_branch_is_not_a_broken_link() {
        // r2 is on a branch: main serves r1 and r3, and r3 links to r2.
        assert_eq!(links(&[rev(1, None), rev(3, Some("h2"))]), 0);
        // a path first made on a branch and then on main starts at r2
        assert_eq!(links(&[rev(2, Some("h1")), rev(3, Some("h2"))]), 0);
    }

    #[test]
    fn a_tampered_or_missing_link_is_still_found() {
        assert_eq!(links(&[rev(1, None), rev(2, Some("x"))]), 1);
        assert_eq!(links(&[rev(1, None), rev(2, None)]), 1);
        assert_eq!(links(&[rev(1, Some("x"))]), 1);
        assert_eq!(links(&[rev(1, None), rev(3, None)]), 1);
    }

    #[test]
    fn numbers_skipped_by_a_restore_are_not_a_broken_link() {
        assert_eq!(links(&[rev(1, None), rev(1000, Some("h1"))]), 0);
        // a path first made after the restore
        assert_eq!(links(&[rev(1000, None), rev(1001, Some("h1000"))]), 0);
    }

    #[test]
    fn a_version_without_a_number_is_hashed_and_left_out_of_the_chain() {
        let mut shared = rev(2, Some("h1"));
        shared.id = None;
        let mut next = rev(3, Some("h2"));
        next.base = Some(2);
        let found = check_chains(&[rev(1, None), shared, next]);
        let kinds: Vec<_> = found
            .iter()
            .map(|(k, w, _)| (k.as_str(), w.as_str()))
            .collect();
        assert!(kinds.contains(&("hash_mismatch", "commit k")), "{kinds:?}");
        assert!(
            !kinds
                .iter()
                .any(|(k, _)| matches!(*k, "broken_link" | "base_mismatch")),
            "{kinds:?}"
        );
    }

    #[test]
    fn a_version_without_a_hash_is_left_out_of_the_chain() {
        let mut shared = rev(2, Some("h1"));
        (shared.id, shared.hash, shared.hash_version) = (None, None, None);
        let found = check_chains(&[shared.clone()]);
        assert!(found.is_empty(), "{found:?}");

        // the numbered revisions around it are still checked
        let found = check_chains(&[rev(1, None), shared, rev(2, Some("x"))]);
        assert!(
            found
                .iter()
                .any(|(k, w, _)| k == "broken_link" && w == "r2")
        );
    }

    #[test]
    fn an_exclusive_version_without_a_hash_is_reported() {
        let mut bare = rev(2, Some("h1"));
        (bare.id, bare.hash, bare.hash_version) = (None, None, None);
        bare.mode = Some(api::Mode::Exclusive);
        let found = check_chains(&[bare]);
        assert_eq!(
            found,
            [("version_mismatch".into(), "commit k".into(), "a".into())]
        );
    }

    /// A commit of one file `a` holding `content`, restoring revision 1 when `header` is set.
    fn committed(content: &str, header: bool) -> api::Commit {
        let entry = serde_json::from_value(serde_json::json!({
            "path": "a", "mode": "shared", "revision": null, "content": content, "file_mode": "100644",
        }))
        .unwrap();
        let tree = build_trees(&snapshot_files(vec![entry]).unwrap())
            .unwrap()
            .0;
        let mut c: api::Commit = serde_json::from_value(serde_json::json!({
            "id": "", "parents": [], "tree": tree.to_hex(), "message": "m",
            "author": {"name": "n", "email": "e", "offset_minutes": 0},
            "committer": {"name": "n", "email": "e", "offset_minutes": 0},
            "created_at": "2026-01-01T00:00:00Z", "revisions": [],
        }))
        .unwrap();
        let headers = if header {
            vec![pyn_object::restored_header("a", 1)]
        } else {
            Vec::new()
        };
        c.id = commit_id(&c, headers).unwrap();
        c
    }

    #[test]
    fn a_version_without_a_hash_must_be_what_its_commits_tree_holds() {
        let (held, other) = ("1".repeat(64), "2".repeat(64));
        let c = committed(&held, false);
        let bodies = || {
            vec![
                serde_json::to_string(&c).unwrap(),
                serde_json::json!({"commit": c.id, "next_after": null, "entries": [{
                    "path": "a", "mode": "shared", "revision": null, "content": held, "file_mode": "100644",
                }]})
                .to_string(),
            ]
        };
        let mut shared = rev(1, None);
        (shared.id, shared.hash, shared.hash_version) = (None, None, None);
        (shared.commit, shared.content) = (c.id.clone(), held.clone());

        let (api, _) = api_with(bodies());
        assert!(
            check_unhashed(&api, &[shared.clone()], &[])
                .unwrap()
                .is_empty()
        );

        shared.content = other;
        let (api, _) = api_with(bodies());
        let found = check_unhashed(&api, &[shared], &[]).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(
            (found[0].0.as_str(), found[0].2.as_str()),
            ("tree_mismatch", "a")
        );
    }

    #[test]
    fn listed_commits_are_checked_without_reading_a_snapshot() {
        let (held, other) = ("1".repeat(64), "2".repeat(64));
        let version = |content: &str| {
            let mut r = rev(1, None);
            (r.id, r.hash, r.hash_version) = (None, None, None);
            (r.path, r.content) = ("a".into(), content.into());
            r
        };
        let mut first = committed(&held, false);
        first.revisions = vec![version(&held)];
        let mut second = committed(&other, false);
        second.parents = vec![first.id.clone()];
        second.id = commit_id(&second, Vec::new()).unwrap();
        second.revisions = vec![version(&other)];
        for (r, c) in [&mut first, &mut second]
            .into_iter()
            .map(|c| (c.id.clone(), c))
        {
            c.revisions[0].commit = r;
        }
        let revs = [second.revisions[0].clone(), first.revisions[0].clone()];
        let listed = [second.clone(), first.clone()];

        let (api, canned) = api_with(Vec::new());
        assert!(check_unhashed(&api, &revs, &listed).unwrap().is_empty());
        assert!(canned.seen.lock().unwrap().is_empty());

        // A served version its commit's tree does not hold.
        let mut wrong = revs.clone();
        wrong[0].content.clone_from(&held);
        let found = check_unhashed(&api, &wrong, &listed).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(
            (found[0].0.as_str(), found[0].2.as_str()),
            ("tree_mismatch", "a")
        );
    }

    #[test]
    fn a_restore_commit_has_its_id_with_or_without_the_header() {
        for header in [false, true] {
            let mut c = committed(&"1".repeat(64), header);
            let mut restored = rev(2, None);
            restored.restored_from = Some(1);
            c.revisions = vec![restored];
            assert!(id_matches(&c), "header {header}");
        }
    }

    #[test]
    fn a_numbered_revision_without_a_hash_is_reported() {
        let mut bare = rev(1, None);
        (bare.hash, bare.hash_version) = (None, None);
        let found = check_chains(&[bare]);
        assert!(
            found.iter().any(|(k, _, _)| k == "version_mismatch"),
            "{found:?}"
        );
    }

    #[test]
    fn a_revision_id_at_the_limit_is_a_broken_link() {
        let found = check_chains(&[rev(u64::MAX, None), rev(u64::MAX, Some("h"))]);
        assert!(found.iter().any(|(kind, _, _)| kind == "broken_link"));
    }
}
