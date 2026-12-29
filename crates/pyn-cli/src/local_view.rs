//! `pyn show` for the unpublished commits and the remote-tracking branches of a `local_store` workspace.

use anyhow::Result;
use chrono::{DateTime, Utc};
use pyn_gitwork::Pathspec;
use pyn_object::{FileMode, ObjectId, Signature};
use pyn_proto as api;

use crate::backend::Backend;
use crate::diff::{self, Blob, Source, Tree};
use crate::local_store::{LocalStore, file_mode};
use crate::local_sync::api_mode;
use crate::local_tags;
use crate::log_offline;
use crate::snapshot::{self, Base, short};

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

pub(crate) fn api_commit(store: &LocalStore, id: &ObjectId) -> Result<api::Commit> {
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

pub(crate) fn changed_paths(store: &LocalStore, c: &api::Commit) -> Result<Vec<String>> {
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

pub(crate) fn tree_of(store: &LocalStore, tree: Option<ObjectId>) -> Result<Tree> {
    let mut out = Tree::new();
    for (path, e) in store.repo().flatten(tree.as_ref(), &Pathspec::default())? {
        let blob = match e.mode {
            FileMode::Gitlink => Blob::gitlink(pyn_object::link_hex(&e.id), false),
            mode => Blob {
                hash: e.id.to_hex(),
                mode: file_mode(api_mode(mode)?),
                source: Source::Object { id: e.id.to_hex() },
            },
        };
        out.insert(String::from_utf8_lossy(&path).into_owned(), blob);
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

/// The commit `text` names when it starts at an unpublished commit (`HEAD` while the branch has local commits, or a hash
/// of one on any local branch) or at a remote-tracking branch. `None` leaves it to the server.
pub fn resolve(store: &LocalStore, branch: &str, text: &str) -> Result<Option<ObjectId>> {
    if store.standalone() {
        return local_tags::resolve_target(store, branch, text)
            .map(Some)
            .map_err(|_| anyhow::anyhow!("not a valid object name: '{text}'"));
    }
    let fetched = local_tags::fetched(store, text)?;
    let Some(found) = snapshot::parse_commit(fetched.as_deref().unwrap_or(text)) else {
        return Ok(None);
    };
    let start = match &found.base {
        Base::Hash(tip) if fetched.is_some() => Some(crate::local_store::parse_id(tip)?),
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

/// Prints the commit [`resolve`] finds for `text` (HEAD by default) and returns true; false if it finds none.
pub fn show(
    backend: &dyn Backend,
    store: &LocalStore,
    branch: &str,
    text: Option<&str>,
    opts: &crate::ShowOpts,
) -> Result<bool> {
    let text = text.unwrap_or("HEAD");
    let Some(cur) = resolve(store, branch, text)? else {
        return Ok(false);
    };
    let stored = |store: &LocalStore| -> Result<(api::Commit, bool)> {
        Ok((api_commit(store, &cur)?, false))
    };
    // A fetched commit is the server's to describe: it adds the signature's verification and the authors' current names.
    let (commit, served) = match !store.standalone() && local_tags::fetched(store, text)?.is_some()
    {
        true => log_offline::or_stored(
            Some(store),
            || Ok((backend.commit(&cur.to_hex())?, true)),
            stored,
        )?,
        false => stored(store)?,
    };
    if opts.no_patch {
        print!("{}", opts.head(&commit)?.0);
        return Ok(true);
    }
    let format = &opts.diff;
    let mut body = String::new();
    let mut differs = false;
    for n in 0..commit.parents.len().max(1) {
        let (old, new, only) = match served {
            true => crate::server_trees(backend, Some(store), &commit, n)?,
            false => commit_trees(store, &commit, n)?,
        };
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
