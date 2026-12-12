//! `pyn log --commits` and `pyn show` for the unpublished commits of a `local_store` workspace.

use anyhow::Result;
use chrono::{DateTime, Utc};
use pyn_gitwork::Pathspec;
use pyn_object::{FileMode, ObjectId, Signature};
use pyn_proto as api;

use crate::backend::Backend;
use crate::commit_format::subject_and_body;
use crate::diff::{self, Blob, Source, Tree};
use crate::local_store::{Files, LocalStore, file_mode};
use crate::local_sync::api_mode;
use crate::log_filter::CommitFilter;
use crate::snapshot::{self, Base, short};
use crate::time;

fn person(s: &Signature) -> api::Person {
    api::Person {
        name: String::from_utf8_lossy(&s.name).into_owned(),
        email: String::from_utf8_lossy(&s.email).into_owned(),
        offset_minutes: s.offset_minutes,
    }
}

fn at(t: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(t, 0).unwrap_or_default()
}

fn api_commit(store: &LocalStore, id: &ObjectId) -> Result<api::Commit> {
    let c = store.repo().commit(id)?;
    Ok(api::Commit {
        id: id.to_hex(),
        parents: c.parents.iter().map(ObjectId::to_hex).collect(),
        tree: c.tree.to_hex(),
        author: person(&c.author),
        author_current: None,
        author_public: None,
        committer: person(&c.committer),
        created_at: at(c.committer.time),
        authored_at: Some(at(c.author.time)),
        message: String::from_utf8_lossy(&c.message).into_owned(),
        signature: None,
        verification: None,
        changeset: None,
        revisions: Vec::new(),
    })
}

/// The unpublished commits of `branch`, newest first, along its first parents.
fn unpublished_chain(store: &LocalStore, branch: &str) -> Result<Vec<ObjectId>> {
    let (Some(tip), published) = (store.tip(branch)?, store.published(branch)?) else {
        return Ok(Vec::new());
    };
    let known = store.ancestors(published)?;
    let mut out = Vec::new();
    let mut at = Some(tip);
    while let Some(id) = at.filter(|id| !known.contains(id)) {
        out.push(id);
        at = store.repo().commit(&id)?.parents.first().copied();
    }
    Ok(out)
}

/// The commit `id` (or a unique abbreviation of it) names in the store.
pub fn commit(store: &LocalStore, id: &str) -> Result<api::Commit> {
    api_commit(store, &store.repo().resolve(id)?)
}

/// Whether the store answers `log` for `branch` on its own: no server is connected, or HEAD is detached.
pub fn holds_all(store: Option<&LocalStore>, branch: &str) -> bool {
    store.is_some_and(|s| s.standalone() || branch == crate::local_branches::DETACHED)
}

/// What `log` was asked to list: at most `limit` commits or rows that `narrow` keeps.
#[derive(Clone, Copy)]
pub struct Wanted<'a> {
    pub narrow: &'a CommitFilter,
    pub limit: usize,
}

/// Up to `limit` commits of a repository with no server reachable from the branch that `narrow` keeps, newest first.
fn whole_history(store: &LocalStore, branch: &str, wanted: Wanted<'_>) -> Result<Vec<ObjectId>> {
    let CommitFilter {
        author,
        since,
        until,
        grep,
        path,
        from,
        to,
    } = wanted.narrow;
    let start = match from {
        Some(from) => Some(store.repo().resolve(from)?),
        None => store.tip(branch)?,
    };
    let hidden = match to {
        Some(to) => store.reach(vec![store.repo().resolve(to)?])?,
        None => Default::default(),
    };
    let date = |text: &Option<String>| -> Result<Option<i64>> {
        Ok(match text {
            Some(t) => Some(DateTime::parse_from_rfc3339(t)?.timestamp()),
            None => None,
        })
    };
    let (since, until) = (date(since)?, date(until)?);
    let has = |text: &[u8], part: &Option<String>| {
        part.as_ref().is_none_or(|p| {
            let text = String::from_utf8_lossy(text).to_lowercase();
            text.contains(&p.to_lowercase())
        })
    };
    let spec = Pathspec::new(path.iter().map(String::as_str));
    let mut log = store.repo().log_hiding(start.as_slice(), hidden, spec)?;
    let mut out = Vec::new();
    while out.len() < wanted.limit
        && let Some(entry) = log.next_entry()?
    {
        let who = &entry.commit.author;
        if (has(&who.name, author) || has(&who.email, author))
            && since.is_none_or(|t| who.time >= t)
            && until.is_none_or(|t| who.time <= t)
            && has(&entry.commit.message, grep)
        {
            out.push(entry.id);
        }
    }
    Ok(out)
}

/// The commits `log` lists for `branch`, newest first, with whether the server has each: the unpublished ones, or
/// for a detached HEAD the whole first-parent history from its commit.
fn history_chain(
    store: &LocalStore,
    branch: &str,
    wanted: Wanted<'_>,
) -> Result<Vec<(ObjectId, bool)>> {
    if store.standalone() {
        let ids = whole_history(store, branch, wanted)?;
        return Ok(ids.into_iter().map(|id| (id, false)).collect());
    }
    if branch != crate::local_branches::DETACHED {
        return Ok(unpublished_chain(store, branch)?
            .into_iter()
            .map(|id| (id, false))
            .collect());
    }
    let remotes = store
        .remote_heads()?
        .into_iter()
        .map(|(_, id)| id)
        .collect();
    let known = store.reach(remotes)?;
    let mut out = Vec::new();
    let mut at = store.tip(branch)?;
    while let Some(id) = at {
        out.push((id, known.contains(&id)));
        at = store.repo().commit(&id)?.parents.first().copied();
    }
    Ok(out)
}

fn changed_paths(store: &LocalStore, c: &api::Commit) -> Result<Vec<String>> {
    let parent = match c.parents.first() {
        Some(p) => store.tree_of(Some(crate::local_store::parse_id(p)?))?,
        None => None,
    };
    let tree = crate::local_store::parse_id(&c.tree)?;
    Ok(store
        .repo()
        .diff_trees(parent.as_ref(), Some(&tree), &Pathspec::default())?
        .iter()
        .map(|d| String::from_utf8_lossy(&d.path).into_owned())
        .collect())
}

/// The commits `log` lists locally for `branch` (see `history_chain`), newest first, with whether the server has each.
pub fn log_commits(
    store: &LocalStore,
    branch: &str,
    wanted: Wanted<'_>,
) -> Result<Vec<(api::Commit, bool)>> {
    history_chain(store, branch, wanted)?
        .iter()
        .take(wanted.limit)
        .map(|(id, published)| Ok((api_commit(store, id)?, *published)))
        .collect()
}

/// The rows of `log --commits` for the unpublished commits, newest first.
pub fn log_rows(store: &LocalStore, branch: &str, wanted: Wanted<'_>) -> Result<Vec<Vec<String>>> {
    history_chain(store, branch, wanted)?
        .iter()
        .take(wanted.limit)
        .map(|(id, published)| {
            let c = api_commit(store, id)?;
            let marked = !*published && !store.standalone();
            let mark = if marked { " (local)" } else { "" };
            Ok(vec![
                format!("{}{mark}", short(&c.id)),
                c.author.name.clone(),
                time::local(c.created_at),
                changed_paths(store, &c)?.len().to_string(),
                subject_and_body(&c.message).0,
            ])
        })
        .collect()
}

/// The glob `log --filter` takes: without a slash it matches at any depth, a trailing slash a folder.
fn filter_matcher(pattern: &str) -> Result<globset::GlobMatcher> {
    let anchored = if pattern.ends_with('/') {
        format!("{pattern}**")
    } else if pattern.contains('/') {
        pattern.to_string()
    } else {
        format!("**/{pattern}")
    };
    Ok(globset::GlobBuilder::new(&anchored)
        .literal_separator(true)
        .build()?
        .compile_matcher())
}

/// Which paths of the unpublished commits `log` lists.
pub enum LogScope<'a> {
    Path(&'a str),
    Repo(Option<&'a str>),
}

/// One changed path of an unpublished commit, for the revisions view.
pub struct LocalRevision {
    pub commit: api::Commit,
    pub path: String,
    pub deleted: bool,
    pub published: bool,
}

/// The changed paths of the listed commits that `scope` selects, newest commit first and at most `limit`. In a
/// repository with no server a merge lists only what differs from each of its parents.
pub fn revisions(
    store: &LocalStore,
    branch: &str,
    scope: &LogScope,
    (from, limit): (Option<&str>, usize),
) -> Result<Vec<LocalRevision>> {
    let matcher = match scope {
        LogScope::Repo(Some(f)) => Some(filter_matcher(f)?),
        _ => None,
    };
    let mut out = Vec::new();
    let narrow = CommitFilter {
        from: from.map(str::to_string),
        ..CommitFilter::default()
    };
    let wanted = Wanted {
        narrow: &narrow,
        limit: usize::MAX,
    };
    for (id, published) in history_chain(store, branch, wanted)? {
        if out.len() >= limit {
            break;
        }
        let c = api_commit(store, &id)?;
        let parent = match c.parents.first() {
            Some(p) => store.tree_of(Some(crate::local_store::parse_id(p)?))?,
            None => None,
        };
        let tree = crate::local_store::parse_id(&c.tree)?;
        let changes =
            store
                .repo()
                .diff_trees(parent.as_ref(), Some(&tree), &Pathspec::default())?;
        let others = match c.parents.get(1..) {
            Some(rest) if store.standalone() => rest
                .iter()
                .map(|p| files_at(store, p))
                .collect::<Result<_>>()?,
            _ => Vec::new(),
        };
        for d in changes {
            if others.iter().any(|f| f.get(&d.path).copied() == d.new) {
                continue;
            }
            let path = String::from_utf8_lossy(&d.path).into_owned();
            let wanted = match scope {
                LogScope::Path(p) => {
                    path == *p || (store.standalone() && is_under(&path, p.trim_end_matches('/')))
                }
                LogScope::Repo(_) => matcher.as_ref().is_none_or(|m| m.is_match(&path)),
            };
            if wanted {
                out.push(LocalRevision {
                    commit: c.clone(),
                    path,
                    deleted: d.new.is_none(),
                    published,
                });
            }
        }
    }
    Ok(out)
}

fn is_under(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn files_at(store: &LocalStore, commit: &str) -> Result<Files> {
    let tree = store.tree_of(Some(crate::local_store::parse_id(commit)?))?;
    Ok(store.repo().flatten(tree.as_ref(), &Pathspec::default())?)
}

/// The rows of the revisions view for the unpublished commits, one per changed path, newest first.
/// Each row carries the message body. Rows start with the short commit id and `local` in the `REV` column; the
/// repository view adds the path last.
pub fn revision_rows(
    store: &LocalStore,
    branch: &str,
    scope: &LogScope,
    view: (Option<&str>, usize),
) -> Result<Vec<(Vec<String>, String)>> {
    Ok(revisions(store, branch, scope, view)?
        .into_iter()
        .take(view.1)
        .map(|r| {
            let (first, body) = subject_and_body(&r.commit.message);
            let deleted = if r.deleted { " (deleted)" } else { "" };
            let mut row = vec![
                short(&r.commit.id).to_string(),
                if r.published || store.standalone() {
                    "-"
                } else {
                    "local"
                }
                .to_string(),
                r.commit.author.name.clone(),
                time::local(r.commit.created_at),
                format!("{first}{deleted}"),
            ];
            if matches!(scope, LogScope::Repo(_)) {
                row.push(r.path);
            }
            (row, body.to_string())
        })
        .collect())
}

pub(crate) fn tree_of(store: &LocalStore, tree: Option<ObjectId>) -> Result<Tree> {
    let mut out = Tree::new();
    for (path, e) in store.repo().flatten(tree.as_ref(), &Pathspec::default())? {
        out.insert(
            String::from_utf8_lossy(&path).into_owned(),
            Blob {
                hash: e.id.to_hex(),
                mode: file_mode(api_mode(e.mode)?),
                source: Source::Object { id: e.id.to_hex() },
            },
        );
    }
    Ok(out)
}

/// The trees before and after an unpublished commit (against its `parent`th parent) and the paths it changed against the first.
pub fn commit_trees(
    store: &LocalStore,
    commit: &api::Commit,
    parent: usize,
) -> Result<(Tree, Tree, Vec<String>)> {
    let old = match commit.parents.get(parent) {
        Some(p) => tree_of(
            store,
            store.tree_of(Some(crate::local_store::parse_id(p)?))?,
        )?,
        None => Tree::new(),
    };
    let new = tree_of(store, Some(crate::local_store::parse_id(&commit.tree)?))?;
    Ok((old, new, changed_paths(store, commit)?))
}

/// The commit of the store that `hash` starts and the server does not have, such as one a reset dropped.
fn on_no_branch(store: &LocalStore, hash: &str) -> Result<Option<ObjectId>> {
    Ok(match store.repo().resolve(hash) {
        Ok(id) if !store.on_server()?.contains(&id) => Some(id),
        _ => None,
    })
}

/// The commit `text` names when it starts at an unpublished commit: `HEAD` while the branch has local commits, or a
/// hash of one on any local branch. `None` leaves it to the server.
pub fn resolve(store: &LocalStore, branch: &str, text: &str) -> Result<Option<ObjectId>> {
    if store.standalone() {
        return crate::local_tags::resolve_target(store, branch, text)
            .map(Some)
            .map_err(|_| anyhow::anyhow!("not a valid object name: '{text}'"));
    }
    let Some(found) = snapshot::parse_commit(text) else {
        return Ok(None);
    };
    let start = match &found.base {
        Base::Head => unpublished_chain(store, branch)?.first().copied(),
        Base::Hash(h) => {
            let mut names = vec![branch.to_string()];
            names.extend(
                store
                    .heads()?
                    .into_iter()
                    .map(|(n, _)| n)
                    .filter(|n| n != branch),
            );
            let mut hit = None;
            for name in names {
                hit = unpublished_chain(store, &name)?
                    .into_iter()
                    .find(|c| c.to_hex().starts_with(h.as_str()));
                if hit.is_some() {
                    break;
                }
            }
            match hit {
                Some(hit) => Some(hit),
                None => on_no_branch(store, h)?,
            }
        }
    };
    let Some(start) = start else {
        return Ok(None);
    };
    found
        .follow(text, start, |id| Ok(store.repo().commit(id)?.parents))
        .map(Some)
}

/// The bytes of `path` at the store's commit `id`; a blob the store lacks is read from the server by id.
pub fn read_file(
    backend: &dyn Backend,
    store: &LocalStore,
    id: &ObjectId,
    path: &str,
) -> Result<Vec<u8>> {
    let short_id = short(&id.to_hex()).to_string();
    let missing = || anyhow::anyhow!("{path} does not exist at commit {short_id}");
    let mut tree = store.repo().commit(id)?.tree;
    let mut parts = path.trim_matches('/').split('/').peekable();
    while let Some(part) = parts.next() {
        let entry = store
            .repo()
            .tree(&tree)?
            .into_iter()
            .find(|e| e.name == part.as_bytes())
            .ok_or_else(missing)?;
        match (parts.peek(), entry.mode) {
            (Some(_), FileMode::Tree) => tree = entry.id,
            (None, FileMode::Regular | FileMode::Executable | FileMode::Symlink) => {
                return store.blob(backend, &entry.id.to_hex());
            }
            (None, FileMode::Tree) => anyhow::bail!("{path} is a folder at commit {short_id}"),
            _ => return Err(missing()),
        }
    }
    Err(missing())
}

/// Prints the unpublished commit `text` names (HEAD by default) and returns true; false if it names none.
pub fn show(
    backend: &dyn Backend,
    store: &LocalStore,
    branch: &str,
    text: Option<&str>,
    opts: &crate::ShowOpts,
) -> Result<bool> {
    let Some(cur) = resolve(store, branch, text.unwrap_or("HEAD"))? else {
        return Ok(false);
    };
    let commit = api_commit(store, &cur)?;
    if opts.no_patch {
        print!("{}", opts.head(&commit)?.0);
        return Ok(true);
    }
    let format = &opts.diff;
    let mut body = String::new();
    let mut differs = false;
    for n in 0..commit.parents.len().max(1) {
        let (old, new, only) = commit_trees(store, &commit, n)?;
        let only = if commit.parents.len() > 1 {
            vec![]
        } else {
            only
        };
        let mut part = String::new();
        differs |= diff::compare(backend, &old, &new, &only, format, &mut part)?;
        diff::parent_heading(&commit, n, &part, &mut body);
        body.push_str(&part);
    }
    let (head, blank) = opts.head(&commit)?;
    print!("{head}");
    if diff::has_body(format, differs, &body) {
        if blank {
            println!();
        }
        print!("{body}");
    }
    diff::exit_if_check_failed(format, &body);
    Ok(true)
}
