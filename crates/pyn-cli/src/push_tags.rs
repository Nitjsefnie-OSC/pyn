//! Tags between a pyn server and the local store: what `push` publishes and deletes, and what `fetch` brings down.

use anyhow::{Result, bail};
use pyn_git::Expect;
use pyn_object::{Kind, ObjectId};
use pyn_proto as api;

use crate::branch;
use crate::client::{Api, ApiError, HttpError};
use crate::git_home::{self, ServerPush};
use crate::local_store::{ALGORITHM, LocalStore, parse_id};
use crate::local_sync::{Rejected, is_code};
use crate::local_tags::resolve_target;
use crate::snapshot::short;
use crate::transport::Method;

const TAGS: &str = "refs/tags/";

/// One tag to publish.
pub(crate) struct Publish {
    from: String,
    to: String,
    object: ObjectId,
    force: bool,
}

/// The refspecs of a push by what they write on the server.
pub(crate) struct Sorted {
    /// Source and server branch; a tag source is its full ref name.
    pub branches: Vec<(String, String)>,
    pub tags: Vec<Publish>,
    pub deletes: Vec<String>,
}

/// Folds git's `tag <name>` pair into the ref's full name.
fn joined(specs: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut specs = specs.iter();
    while let Some(spec) = specs.next() {
        if spec == "tag" {
            let Some(name) = specs.next() else {
                bail!("tag shorthand without <tag>");
            };
            out.push(format!("{TAGS}{name}"));
        } else {
            out.push(spec.clone());
        }
    }
    Ok(out)
}

/// The local tag `name` leads to, if the store has one.
fn local_tag(store: &LocalStore, name: &str) -> Result<Option<ObjectId>> {
    match git_home::check_name(name) {
        Ok(full) => Ok(store.repo().refs().resolve(&full)?),
        Err(_) => Ok(None),
    }
}

/// A branch or tag of the server or the local store, by its name there.
pub(crate) enum Ref {
    Branch(String),
    Tag(String),
}

/// What a full ref name names; `None` for a short name.
fn full_ref(name: &str) -> Option<Ref> {
    if let Some(tag) = name.strip_prefix(TAGS) {
        return Some(Ref::Tag(tag.to_string()));
    }
    let branch = name.strip_prefix("refs/heads/")?;
    Some(Ref::Branch(branch.to_string()))
}

/// Every ref a short name can mean, as git matches one: as it is, or with its `tags/` or `heads/` read as a prefix.
fn short_refs(
    name: &str,
    mut tag: impl FnMut(&str) -> Result<bool>,
    mut branch: impl FnMut(&str) -> Result<bool>,
) -> Result<Vec<Ref>> {
    let mut found = Vec::new();
    if tag(name)? {
        found.push(Ref::Tag(name.to_string()));
    }
    if branch(name)? {
        found.push(Ref::Branch(name.to_string()));
    }
    if let Some(rest) = name.strip_prefix("tags/")
        && tag(rest)?
    {
        found.push(Ref::Tag(rest.to_string()));
    }
    if let Some(rest) = name.strip_prefix("heads/")
        && branch(rest)?
    {
        found.push(Ref::Branch(rest.to_string()));
    }
    Ok(found)
}

/// pyn has branches and tags only, where git would make any ref.
fn outside(name: &str) -> anyhow::Error {
    Rejected(format!(
        "error: {name}: a pyn server has only refs/heads/ and refs/tags/"
    ))
    .into()
}

pub(crate) fn sort(
    api: &Api,
    store: &LocalStore,
    current: &str,
    req: &ServerPush,
) -> Result<Sorted> {
    let mut sorted = Sorted {
        branches: Vec::new(),
        tags: Vec::new(),
        deletes: Vec::new(),
    };
    let missing = |name: &str| Rejected(format!("error: src refspec {name} does not match any"));
    let mut listed: Option<Vec<api::Tag>> = None;
    for spec in joined(&req.refspecs)? {
        if spec.starts_with(':') {
            sorted.deletes.push(spec);
            continue;
        }
        let (forced, plain) = match spec.strip_prefix('+') {
            Some(plain) => (true, plain),
            None => (false, spec.as_str()),
        };
        let (src, dst) = match plain.split_once(':') {
            Some((src, dst)) => (src, Some(dst)),
            None => (plain, None),
        };
        let source = match full_ref(src) {
            Some(found) => Some(found),
            None => {
                let mut found = short_refs(
                    src,
                    |name| Ok(local_tag(store, name)?.is_some()),
                    |name| Ok(store.tip(name).ok().flatten().is_some()),
                )?;
                if found.len() > 1 {
                    return Err(Rejected(format!(
                        "error: src refspec {src} matches more than one"
                    ))
                    .into());
                }
                found.pop()
            }
        };
        let (named, head) = match &source {
            Some(Ref::Tag(name)) => {
                let id = local_tag(store, name)?.ok_or_else(|| missing(src))?;
                (Some((name.as_str(), id)), None)
            }
            Some(Ref::Branch(name)) => (None, Some(name.as_str())),
            None => (None, None),
        };
        // As git: a bare destination is what the server has under that name, else the source's kind.
        let (to, to_tag) = match dst {
            None => (
                named.map_or(head.unwrap_or(src), |n| n.0).to_string(),
                named.is_some(),
            ),
            Some(dst) => match full_ref(dst) {
                Some(Ref::Tag(name)) => (name, true),
                Some(Ref::Branch(name)) => (name, false),
                None if dst.starts_with("refs/") => return Err(outside(dst)),
                None => {
                    if listed.is_none() {
                        listed = Some(server_tags(api)?);
                    }
                    let mut found = short_refs(
                        dst,
                        |name| Ok(listed.iter().flatten().any(|t| t.name == name)),
                        |name| Ok(branch::find(api, name)?.is_some()),
                    )?;
                    if found.len() > 1 {
                        return Err(Rejected(format!(
                            "error: dst refspec {dst} matches more than one"
                        ))
                        .into());
                    }
                    match found.pop() {
                        Some(Ref::Tag(name)) => (name, true),
                        Some(Ref::Branch(name)) => (name, false),
                        None => (dst.to_string(), named.is_some()),
                    }
                }
            },
        };
        if !to_tag {
            if forced {
                bail!("a forced push is not available on a pyn server");
            }
            let from = match named {
                Some((name, _)) => format!("{TAGS}{name}"),
                None => head.unwrap_or(src).to_string(),
            };
            sorted.branches.push((from, to));
            continue;
        }
        let (from, object) = match named {
            Some((name, id)) => (name, id),
            // Not every source is a branch name, such as `HEAD~1`.
            None => match store.tip(head.unwrap_or(src)).ok().flatten() {
                Some(tip) => (src, tip),
                None => (
                    src,
                    resolve_target(store, current, src).map_err(|_| missing(src))?,
                ),
            },
        };
        sorted.tags.push(Publish {
            from: from.to_string(),
            to,
            object,
            force: forced || req.force,
        });
    }
    if req.tags {
        for (full, object) in store.repo().refs().list(TAGS)? {
            let Some(name) = full.strip_prefix(TAGS) else {
                continue;
            };
            if !sorted.tags.iter().any(|t| t.to == name) {
                sorted.tags.push(Publish {
                    from: name.to_string(),
                    to: name.to_string(),
                    object,
                    force: req.force,
                });
            }
        }
    }
    Ok(sorted)
}

fn server_tags(api: &Api) -> Result<Vec<api::Tag>> {
    api.send(api.get(&api.repo_route("/tags")?))?.json()
}

/// Publishes each tag on its own, as git does; true if the server changed.
pub(crate) fn publish(api: &Api, store: &LocalStore, tags: &[Publish]) -> Result<bool> {
    let server = server_tags(api)?;
    let url = format!("{}/{}", api.base, api.repo.as_deref().unwrap_or_default());
    let (mut changed, mut refused, mut hints) = (false, Vec::new(), Vec::new());
    let mut header = false;
    let mut say = |line: String| {
        if !std::mem::replace(&mut header, true) {
            println!("To {url}");
        }
        println!("{line}");
    };
    for tag in tags {
        let (from, to) = (&tag.from, &tag.to);
        let mut reject = |why: &str, hint: &str| {
            refused.push(format!(" ! [rejected]        {from} -> {to} ({why})"));
            if !hint.is_empty() && !hints.iter().any(|h| h == hint) {
                hints.push(hint.to_string());
            }
        };
        let (commit, message) = match git_home::read_tag(store.repo(), tag.object) {
            Ok((commit, message, _)) => (commit, message),
            Err(e) => {
                reject(
                    &format!("{e:#}"),
                    "A tag on a pyn server points at a commit.",
                );
                continue;
            }
        };
        let commit = commit.to_hex();
        let old = server.iter().find(|t| &t.name == to);
        if let Some(old) = old {
            let same_message = message.as_deref().is_none_or(|m| {
                old.message
                    .as_deref()
                    .is_some_and(|held| held.trim_end_matches('\n') == m.trim_end_matches('\n'))
            });
            if old.commit == commit && same_message {
                continue;
            }
            if !tag.force {
                reject(
                    "already exists",
                    "Updates were rejected because the tag already exists in the remote.",
                );
                continue;
            }
        }
        let body = api::CreateTagRequest {
            name: to.clone(),
            target: Some(commit.clone()),
            message,
            force: old.is_some(),
        };
        let sent = api.send(
            api.request(Method::POST, &api.repo_route("/tags")?)
                .json(&body),
        );
        match sent {
            Ok(_) => {
                changed = true;
                say(match old {
                    Some(old) => format!(
                        " + {}...{} {from} -> {to} (forced update)",
                        short(&old.commit),
                        short(&commit)
                    ),
                    None => format!(" * [new tag]         {from} -> {to}"),
                });
            }
            Err(e) if is_code(&e, "commit_not_found") => reject(
                "the server does not have its commit",
                "A tag carries no commits to a pyn server; push a branch that holds the commit first, \
                 with `pyn push origin <branch>`.",
            ),
            Err(e) if is_code(&e, "tag_exists") => reject("already exists", &e.to_string()),
            Err(e) if e.is::<ApiError>() || e.is::<HttpError>() => reject(&e.to_string(), ""),
            // The server was not reached, so no later tag would be.
            Err(e) => {
                reject(&format!("{e:#}"), "");
                break;
            }
        }
    }
    if refused.is_empty() {
        return Ok(changed);
    }
    let mut out = refused;
    out.push(format!("error: failed to push some refs to '{url}'"));
    out.extend(hints.into_iter().map(|h| format!("hint: {h}")));
    Err(Rejected(out.join("\n")).into())
}

/// What each `--delete` or `:<name>` refspec removes; every one is matched before anything goes, as git does.
pub(crate) fn doomed(api: &Api, specs: &[String]) -> Result<Vec<Ref>> {
    let tags = server_tags(api)?;
    let has_tag = |name: &str| Ok(tags.iter().any(|t| t.name == name));
    // Asked live: a branch made since the last fetch still makes the name ambiguous.
    let has_branch = |name: &str| Ok(branch::find(api, name)?.is_some());
    let mut out = Vec::new();
    for spec in joined(specs)? {
        let typed = spec.strip_prefix(':').unwrap_or(&spec);
        let found = match full_ref(typed) {
            Some(Ref::Tag(name)) => has_tag(&name)?
                .then_some(Ref::Tag(name))
                .into_iter()
                .collect(),
            Some(Ref::Branch(name)) => has_branch(&name)?
                .then_some(Ref::Branch(name))
                .into_iter()
                .collect(),
            None if typed.starts_with("refs/") => return Err(outside(typed)),
            None => short_refs(typed, has_tag, has_branch)?,
        };
        match <[Ref; 1]>::try_from(found) {
            Ok([one]) => out.push(one),
            Err(found) if found.is_empty() => {
                bail!("error: unable to delete '{typed}': remote ref does not exist")
            }
            Err(_) => bail!("dst refspec {typed} matches more than one"),
        }
    }
    Ok(out)
}

/// Makes a local tag for each server tag that is missing here and whose commit is, as `git fetch` follows tags.
/// A tag that exists here is left alone. Returns the new names.
pub(crate) fn follow(api: &Api, store: &LocalStore) -> Result<Vec<String>> {
    let (repo, mut made) = (store.repo(), Vec::new());
    for tag in server_tags(api)? {
        let Ok(full) = git_home::check_name(&tag.name) else {
            continue;
        };
        let commit = parse_id(&tag.commit)?;
        if matches!(repo.refs().resolve(&full), Ok(Some(_))) || !store.has(&commit)? {
            continue;
        }
        let id = match &tag.message {
            None => commit,
            Some(message) => {
                let annotated = git_home::tag_object(&tag, commit, message);
                repo.objects()
                    .write(Kind::Tag, &annotated.encode(ALGORITHM)?)?
            }
        };
        match repo.refs().update_checked(&full, Expect::Absent, &id) {
            Ok(()) => made.push(tag.name),
            Err(e) => eprintln!("warning: tag '{}' was not made: {e}", tag.name),
        }
    }
    Ok(made)
}
