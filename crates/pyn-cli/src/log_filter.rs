//! `log` filters on a pyn server: options and revision arguments mapped to the `/commits` query.

use std::path::Path;

use anyhow::{Result, bail};

use crate::backend::Backend;
use crate::git_home::GitLogArgs;
use crate::local_store::{LocalStore, parse_id};
use crate::local_tags;
use crate::log_offline;
use crate::snapshot;

/// The server-side narrowing of a commit listing; every field is a `/commits` parameter.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CommitFilter {
    pub author: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub grep: Option<String>,
    pub path: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    /// Whether `from` is an unpublished commit, which only the store can list; `None` until someone has looked.
    pub local_from: Option<bool>,
    /// `to` is an unpublished commit reached from HEAD, which only the store can exclude.
    pub local_to: bool,
}

impl CommitFilter {
    pub fn query(&self) -> Vec<(&'static str, &str)> {
        [
            ("author", &self.author),
            ("since", &self.since),
            ("until", &self.until),
            ("grep", &self.grep),
            ("path", &self.path),
            ("from", &self.from),
            ("to", &self.to),
        ]
        .into_iter()
        .filter_map(|(k, v)| v.as_deref().map(|v| (k, v)))
        .collect()
    }
}

/// Whether the store decides what is listed: always with no server, otherwise for HEAD's own history, unpublished
/// commits included, and from an unpublished start. Another named start is the server's to read, as is an exclusion
/// where the upstream is listed too.
pub fn reads_store(
    backend: &dyn Backend,
    store: &LocalStore,
    branch: &str,
    narrow: &CommitFilter,
) -> Result<bool> {
    if store.standalone() || narrow.local_to {
        return Ok(true);
    }
    let Some(from) = &narrow.from else {
        return Ok(narrow.to.is_none() || matches!(store.upstream(branch), Ok(None)));
    };
    if let Some(local) = narrow.local_from {
        return Ok(local);
    }
    let from = parse_id(from)?;
    // A commit the store lacks came from the server.
    Ok(store.has(&from)? && !local_tags::listed(backend, store, &from)?)
}

/// Whether `arg` reads as a revision (a range, `^rev` or a commit reference that is not a file here).
fn is_rev(arg: &str, cwd: &Path, tags: &[String]) -> bool {
    let base = &arg[..arg.find(['~', '^']).unwrap_or(arg.len())];
    arg.starts_with('^')
        || arg.contains("..")
        || ((snapshot::parse_commit(arg).is_some()
            || tags.iter().any(|t| t == base)
            || local_tags::is_marked(cwd, arg)
            || local_tags::is_fetched(cwd, arg))
            && !cwd.join(arg).exists())
}

/// Whether the arguments ask for a filtered commit listing rather than the revision table; a path does when
/// `listing` (a format or diff output) already means commits.
pub fn selects(path: Option<&str>, args: &GitLogArgs, cwd: &Path, listing: bool) -> bool {
    args.has_server_filter()
        || (listing && (path.is_some() || !args.dashed().is_empty()))
        || !args.positionals().is_empty()
        || path
            .is_some_and(|p| !args.dashed().is_empty() || is_rev(p, cwd, &local_tags::names(cwd)))
}

/// More than one path, which the server's single `path` filter cannot take.
pub fn too_many_paths(path: Option<&str>, args: &GitLogArgs, cwd: &Path) -> bool {
    if !args.dashed().is_empty() {
        return false;
    }
    let tags = local_tags::names(cwd);
    let items = path
        .into_iter()
        .chain(args.positionals().iter().map(String::as_str));
    items.skip_while(|a| is_rev(a, cwd, &tags)).count() > 1
}

/// A revision argument as a full commit id and whether it is unpublished; the empty side of `..` is `HEAD`.
/// Only `HEAD` and its ancestors may be unpublished, unless the server cannot be reached.
fn resolve(
    backend: &dyn Backend,
    store: Option<&LocalStore>,
    cwd: &Path,
    text: &str,
) -> Result<(String, bool)> {
    let name = if text.is_empty() { "HEAD" } else { text };
    log_offline::or_stored(
        store,
        || resolve_online(backend, cwd, text),
        |store| Ok((log_offline::commit(store, name)?.to_hex(), false)),
    )
}

fn resolve_online(backend: &dyn Backend, cwd: &Path, text: &str) -> Result<(String, bool)> {
    let rev = match local_tags::revision_at(cwd, text)? {
        Some(rev) => rev,
        None if text.is_empty() => "HEAD".to_string(),
        None => text.to_string(),
    };
    let id = snapshot::resolve(backend, &rev)?;
    let unpublished = !local_tags::listed_at(backend, cwd, &id)?;
    let of_head = text.is_empty() || text.split(['~', '^']).next() == Some("HEAD");
    if unpublished && !of_head {
        bail!(
            "'{text}' names an unpublished local commit; `pyn log` revisions read the server's history, so push first"
        );
    }
    Ok((id, unpublished))
}

/// Builds the `/commits` filter from the options, the revision arguments and the path.
pub fn build(
    backend: &dyn Backend,
    store: Option<&LocalStore>,
    args: &GitLogArgs,
    path: Option<&str>,
    cwd: &Path,
    repo_path: &dyn Fn(&str) -> Result<String>,
) -> Result<CommitFilter> {
    let mut filter = args.commit_filter()?;
    let mut items: Vec<&str> = path
        .into_iter()
        .chain(args.positionals().iter().map(String::as_str))
        .collect();
    let mut paths: Vec<&str> = args.dashed().iter().map(String::as_str).collect();
    if paths.is_empty() {
        let tags = local_tags::names(cwd);
        let revs = items.iter().take_while(|a| is_rev(a, cwd, &tags)).count();
        paths = items.split_off(revs);
    }
    let (mut from, mut to) = (None, None);
    let set =
        |slot: &mut Option<(String, bool)>, found: (String, bool), what: &str| -> Result<()> {
            if slot.replace(found).is_some() {
                bail!("`pyn log` takes one {what} revision on a pyn server");
            }
            Ok(())
        };
    for item in items {
        if item.contains("...") {
            bail!("`pyn log {item}` (symmetric difference) is not available on a pyn server");
        } else if let Some((a, b)) = item.split_once("..") {
            set(&mut to, resolve(backend, store, cwd, a)?, "excluded")?;
            set(&mut from, resolve(backend, store, cwd, b)?, "starting")?;
        } else if let Some(rest) = item.strip_prefix('^') {
            set(&mut to, resolve(backend, store, cwd, rest)?, "excluded")?;
        } else {
            set(&mut from, resolve(backend, store, cwd, item)?, "starting")?;
        }
    }
    (filter.from, filter.local_from) = from.unzip();
    let (to, local_to) = to.unzip();
    filter.to = to;
    filter.local_to = local_to.unwrap_or_default();
    filter.path = paths.first().map(|p| repo_path(p)).transpose()?;
    Ok(filter)
}
