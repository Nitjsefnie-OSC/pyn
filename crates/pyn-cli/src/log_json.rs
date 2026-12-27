//! `pyn log --json` on a pyn server: the branch's commits, or one path's revisions, newest first (docs/cli-json.md).

use anyhow::{Result, bail};
use pyn_proto as api;
use serde_json::{Value, json};

use crate::backend::Backend;
use crate::branch;
use crate::commit_format::subject_and_body;
use crate::local_store::LocalStore;
use crate::log_filter::CommitFilter;
use crate::log_list::{self, LogScope, Row};
use crate::log_offline;
use crate::pyn_server;
use crate::workspace::Workspace;

fn author(written: &str, current: Option<&str>) -> String {
    current.unwrap_or(written).to_string()
}

fn commit_entry(c: &api::Commit, published: bool, in_head: bool) -> Value {
    json!({
        "commit": c.id,
        "author": author(&c.author.name, c.author_current.as_deref()),
        "at": c.created_at,
        "summary": subject_and_body(&c.message).0,
        "body": subject_and_body(&c.message).1,
        "published": published,
        "in_head": in_head,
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
    let store = ws.and_then(LocalStore::open);
    let here = branch::name(ws);
    let entries = match path {
        Some(path) => path_entries(backend, store.as_ref(), &here, path, limit, at)?,
        None => commit_entries(backend, store.as_ref(), &here, limit.unwrap_or(50), at)?,
    };
    // Without local commits, or reading another ref, there is no HEAD to judge by.
    let mut entries = entries;
    if store.is_none() || at.is_some() {
        for entry in &mut entries {
            if let Value::Object(fields) = entry {
                fields.remove("in_head");
            }
        }
    }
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
    let named = || {
        let target = pyn_server::resolve_ref(backend.pyn_server("log --ref")?, at)?;
        match target.commit {
            Some(commit) => Ok(commit),
            None => bail!("{at} has no commits yet"),
        }
    };
    let online = || log_offline::or_unknown(store, at, named, |_, id| Ok(id.to_hex()));
    log_offline::or_stored(store, online, |store| {
        Ok(log_offline::commit(store, at)?.to_hex())
    })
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
    Ok(log_list::commits(backend, store, here, &narrow, limit)?
        .iter()
        .map(|l| commit_entry(&l.commit, l.published, l.in_head))
        .collect())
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
    let from = match (store.filter(|s| s.standalone()), at) {
        (Some(_), Some(at)) => Some(commit_at(backend, store, at)?),
        _ => None,
    };
    let rows = log_list::revisions(
        backend,
        store,
        here,
        &LogScope::Path(path),
        (from.as_deref().or(at), max),
    )?;
    Ok(rows.iter().map(path_entry).collect())
}

fn path_entry(row: &Row) -> Value {
    match row {
        Row::Local(r) => {
            let (summary, body) = subject_and_body(&r.commit.message);
            json!({
                "revision": null,
                "commit": r.commit.id,
                "author": r.commit.author.name,
                "at": r.commit.created_at,
                "summary": summary,
                "body": body,
                "published": r.published,
                "in_head": true,
                "deleted": r.deleted,
                "restored_from": null,
                "mode": null,
            })
        }
        Row::Server(r, in_head) => {
            let (summary, body) = subject_and_body(r.message.as_deref().unwrap_or_default());
            json!({
                "revision": r.id,
                "commit": r.commit,
                "author": author(&r.author, r.author_current.as_deref()),
                "at": r.created_at,
                "summary": summary,
                "body": body,
                "published": true,
                "in_head": in_head,
                "deleted": r.deleted,
                "restored_from": r.restored_from,
                "mode": r.mode,
            })
        }
    }
}
