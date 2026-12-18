//! `pyn log --json` on a pyn server: the branch's commits, or one path's revisions, newest first (docs/cli-json.md).

use anyhow::{Result, bail};
use pyn_proto as api;
use serde_json::{Value, json};

use crate::backend::Backend;
use crate::branch;
use crate::commit_format::subject_and_body;
use crate::local_store::LocalStore;
use crate::local_view::{self, LogScope, Wanted};
use crate::log_filter::{CommitFilter, reads_store};
use crate::paging::Pager;
use crate::pyn_server;
use crate::workspace::Workspace;

fn author(written: &str, current: Option<&str>) -> String {
    current.unwrap_or(written).to_string()
}

fn commit_entry(c: &api::Commit, published: bool) -> Value {
    json!({
        "commit": c.id,
        "author": author(&c.author.name, c.author_current.as_deref()),
        "at": c.created_at,
        "summary": subject_and_body(&c.message).0,
        "body": subject_and_body(&c.message).1,
        "published": published,
    })
}

/// Prints the log document; `path` is repository-relative and `at` a branch, tag or commit to read instead.
pub fn print(
    backend: &dyn Backend,
    ws: Option<&Workspace>,
    path: Option<&str>,
    limit: Option<usize>,
    at: Option<&str>,
) -> Result<()> {
    let store = ws
        .and_then(LocalStore::open)
        .filter(|s| at.is_none() || s.standalone());
    let here = branch::name(ws);
    let entries = match path {
        Some(path) => path_entries(backend, store.as_ref(), &here, path, limit, at)?,
        None => commit_entries(backend, store.as_ref(), &here, limit.unwrap_or(50), at)?,
    };
    crate::json_out::print(json!({ "entries": entries }));
    Ok(())
}

/// The full id of the commit `at` (a branch, tag or commit) names, for `--ref`.
pub fn commit_at(backend: &dyn Backend, store: Option<&LocalStore>, at: &str) -> Result<String> {
    if let Some(store) = store.filter(|s| s.standalone()) {
        return Ok(store
            .repo()
            .resolve(at)
            .map_err(|_| anyhow::anyhow!("not a valid object name: '{at}'"))?
            .to_hex());
    }
    let target = pyn_server::resolve_ref(backend.pyn_server("log --ref")?, at)?;
    match target.commit {
        Some(commit) => Ok(commit),
        None => bail!("{at} has no commits yet"),
    }
}

fn commit_entries(
    backend: &dyn Backend,
    store: Option<&LocalStore>,
    here: &str,
    limit: usize,
    at: Option<&str>,
) -> Result<Vec<Value>> {
    let mut narrow = CommitFilter::default();
    if let Some(at) = at {
        narrow.from = Some(commit_at(backend, store, at)?);
    }
    let local = reads_store(store, &narrow);
    let wanted = Wanted {
        narrow: &narrow,
        limit,
    };
    let mut out: Vec<Value> = match store {
        Some(store) if local => local_view::log_commits(store, here, wanted)?
            .iter()
            .map(|(c, published)| commit_entry(c, *published))
            .collect(),
        _ => Vec::new(),
    };
    if local && local_view::holds_all(store, here) {
        return Ok(out);
    }
    let mut pager = Pager::new("commit");
    while out.len() < limit {
        let page =
            backend.commit_page_filtered(pager.cursor(), (limit - out.len()).min(200), &narrow)?;
        out.extend(page.commits.iter().map(|c| commit_entry(c, true)));
        if !pager.advance(page.commits.len(), page.next_before)? {
            break;
        }
    }
    Ok(out)
}

fn path_entries(
    backend: &dyn Backend,
    store: Option<&LocalStore>,
    here: &str,
    path: &str,
    limit: Option<usize>,
    at: Option<&str>,
) -> Result<Vec<Value>> {
    let max = limit.unwrap_or(usize::MAX);
    let from = match (store, at) {
        (Some(_), Some(at)) => Some(commit_at(backend, store, at)?),
        _ => None,
    };
    let view = (from.as_deref(), max);
    let mut out: Vec<Value> = match store {
        Some(store) => local_view::revisions(store, here, &LogScope::Path(path), view)?
            .iter()
            .map(|r| {
                json!({
                    "revision": null,
                    "commit": r.commit.id,
                    "author": r.commit.author.name,
                    "at": r.commit.created_at,
                    "summary": subject_and_body(&r.commit.message).0,
                    "body": subject_and_body(&r.commit.message).1,
                    "published": r.published,
                    "deleted": r.deleted,
                    "restored_from": null,
                    "mode": null,
                })
            })
            .collect(),
        None => Vec::new(),
    };
    out.truncate(max);
    if out.len() < max && !local_view::holds_all(store, here) {
        let revs = match at {
            Some(at) => {
                pyn_server::path_history_at(backend.pyn_server("log --ref")?, path, Some(at))?
            }
            None => backend.path_history(path)?,
        };
        let rest = max - out.len();
        out.extend(revs.iter().rev().take(rest).map(|r| {
            json!({
                "revision": r.id,
                "commit": r.commit,
                "author": author(&r.author, r.author_current.as_deref()),
                "at": r.created_at,
                "summary": subject_and_body(r.message.as_deref().unwrap_or_default()).0,
                "body": subject_and_body(r.message.as_deref().unwrap_or_default()).1,
                "published": true,
                "deleted": r.deleted,
                "restored_from": r.restored_from,
                "mode": r.mode,
            })
        }));
    }
    Ok(out)
}
