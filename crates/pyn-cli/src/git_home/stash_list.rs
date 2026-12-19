//! The list of stashes both homes keep as git does: a stash is a commit on `refs/stash`, and the reflog of that ref is
//! the list. What a home saves from its work tree and puts back there is its own.

use anyhow::{Context, Result, bail};
use pyn_git::{Expect, ReflogEntry};
use pyn_gitwork::Repo;
use pyn_object::{Commit, Kind as ObjectKind, ObjectId, Signature};

use super::reflog::Logs;
use super::{Exits, Refused};

pub(crate) const STASH: &str = "refs/stash";
pub(crate) const INDEX_CONFLICT: &str = "conflicts in index. Try without --index.";
pub(crate) const KEPT: &str = "The stash entry is kept in case you need it again.";

/// The stashes, newest first, with the commit each names.
fn entries(repo: &Repo) -> Result<Vec<ReflogEntry>> {
    let mut log = repo.refs().read_reflog(STASH)?;
    log.reverse();
    Ok(log)
}

pub(crate) fn is_empty(repo: &Repo) -> Result<bool> {
    Ok(entries(repo)?.is_empty())
}

pub(crate) fn list(repo: &Repo) -> Result<()> {
    for (n, e) in entries(repo)?.iter().enumerate() {
        println!("stash@{{{n}}}: {}", e.message);
    }
    Ok(())
}

/// A stash a command line names: its position when it is on the list, and the typed name.
pub(crate) struct Located {
    pub n: Option<usize>,
    pub id: ObjectId,
    pub name: String,
}

/// Resolves `stash@{N}`, `N`, the newest (none given) or any stash-like commit.
pub(crate) fn locate(repo: &Repo, name: Option<&str>) -> Result<Located> {
    let mut all: Vec<ObjectId> = entries(repo)?.iter().map(|e| e.new).collect();
    // As in git a ref whose log has been expired still names the newest stash.
    if all.is_empty() {
        all.extend(repo.refs().resolve(STASH)?);
    }
    let (n, label, bare) = match name {
        None if all.is_empty() => {
            eprintln!("No stash entries found.");
            crate::workspace_lock::exit(1);
        }
        None => (0, "refs/stash@{0}".to_string(), false),
        Some(s) => {
            let braced = s
                .strip_prefix("stash@{")
                .and_then(|r| r.strip_suffix('}'))
                .and_then(|n| n.parse::<usize>().ok());
            match (braced, s.parse::<usize>()) {
                (Some(n), _) => (n, s.to_string(), false),
                (None, Ok(n)) => (n, format!("refs/stash@{{{n}}}"), true),
                _ => return stash_like(repo, s),
            }
        }
    };
    match all.get(n) {
        Some(id) => Ok(Located {
            n: Some(n),
            id: *id,
            name: label,
        }),
        None if all.is_empty() => Err(Refused(format!("{label} is not a valid reference")).into()),
        None => bail!(
            "log for '{}' only has {} entries",
            if bare { "refs/stash" } else { "stash" },
            all.len()
        ),
    }
}

/// A stash commit's parent: 0 is the base, 1 the saved index.
pub(crate) fn stash_parent(stash: &Commit, n: usize) -> Result<ObjectId> {
    stash
        .parents
        .get(n)
        .copied()
        .context("the stash entry is not a stash-like commit")
}

fn stash_like(repo: &Repo, spec: &str) -> Result<Located> {
    let Ok(id) = repo.resolve(spec) else {
        return Err(Refused(format!("{spec} is not a valid reference")).into());
    };
    match repo.commit(&id) {
        Ok(c) if c.parents.len() >= 2 => Ok(Located {
            n: None,
            id,
            name: spec.to_string(),
        }),
        _ => bail!("'{spec}' is not a stash-like commit"),
    }
}

/// The position and commit a stash argument names, which must be on the list.
pub(crate) fn find(repo: &Repo, name: Option<&str>) -> Result<Located> {
    let found = locate(repo, name)?;
    match found.n {
        Some(_) => Ok(found),
        None => Err(Refused(format!("'{}' is not a stash reference", found.name)).into()),
    }
}

/// What a stash commit holds, as trees, and where it was made.
pub(crate) struct Saved<'a> {
    pub head: ObjectId,
    pub index: ObjectId,
    pub work: ObjectId,
    pub untracked: Option<ObjectId>,
    /// The branch, `(no branch)` on a detached `HEAD`.
    pub branch: &'a str,
    /// The abbreviated id and subject of `head`.
    pub at: &'a str,
    pub message: Option<&'a str>,
    /// Headers of the stash commit itself.
    pub headers: Vec<(Vec<u8>, Vec<u8>)>,
}

/// Writes the commits git makes of a stash: the work tree on top of `HEAD`, the index and any untracked files. Returns
/// the stash and the message the list shows.
pub(crate) fn write_commits(
    repo: &Repo,
    saved: &Saved<'_>,
    (author, committer): (Signature, Signature),
) -> Result<(ObjectId, String)> {
    let commit = |tree, parents, message: String, extra_headers| -> Result<ObjectId> {
        let record = Commit {
            tree,
            parents,
            author: author.clone(),
            committer: committer.clone(),
            extra_headers,
            message: message.into_bytes(),
        };
        let body = record.encode(repo.algorithm())?;
        Ok(repo.objects().write(ObjectKind::Commit, &body)?)
    };
    let base = format!("{}: {}", saved.branch, saved.at);
    let index = format!("index on {base}\n");
    let index = commit(saved.index, vec![saved.head], index, Vec::new())?;
    let mut parents = vec![saved.head, index];
    if let Some(tree) = saved.untracked {
        let message = format!("untracked files on {base}\n");
        parents.push(commit(tree, Vec::new(), message, Vec::new())?);
    }
    let message = match saved.message {
        Some(m) => format!("On {}: {m}", saved.branch),
        None => format!("WIP on {base}"),
    };
    let headers = saved.headers.clone();
    Ok((
        commit(saved.work, parents, message.clone(), headers)?,
        message,
    ))
}

/// Takes the stash `found` off the list, unless another command has changed the list since it was found.
pub(crate) fn drop_found(logs: &Logs<'_>, found: &Located, quiet: bool) -> Result<()> {
    let n = found
        .n
        .with_context(|| format!("'{}' is not a stash reference", found.name))?;
    let refs = logs.repo.refs();
    if n == 0 && entries(logs.repo)?.is_empty() {
        moved(refs.delete(STASH, Expect::Id(found.id)).map_err(Into::into))?;
        if !quiet {
            println!("Dropped {} ({})", found.name, found.id);
        }
        return Ok(());
    }
    let (mut at, mut top) = (None, None);
    refs.edit_reflog(STASH, |mut log| -> Result<_> {
        let place = log.len().checked_sub(n + 1);
        let Some(place) = place.filter(|p| log.get(*p).is_some_and(|e| e.new == found.id)) else {
            return Err(Exits(
                1,
                format!(
                    "the list of stashes changed; {} was not dropped",
                    found.name
                ),
            )
            .into());
        };
        log.remove(place);
        let mut previous = ObjectId::zero(logs.repo.algorithm());
        for e in &mut log {
            e.old = previous;
            previous = e.new;
        }
        at = refs.resolve(STASH)?;
        top = log.last().map(|e| e.new);
        Ok(Some(log))
    })?;
    match (at, top) {
        (Some(at), Some(top)) if at != top => moved((logs.set)(STASH, Expect::Id(at), &top))?,
        (Some(at), None) => {
            moved(refs.delete(STASH, Expect::Id(at)).map_err(Into::into))?;
            if entries(logs.repo)?.is_empty() {
                refs.write_reflog(STASH, &[])?;
            }
        }
        _ => {}
    }
    if !quiet {
        println!("Dropped {} ({})", found.name, found.id);
    }
    Ok(())
}

/// A ref that another stash moved meanwhile is where it should be.
fn moved(set: Result<()>) -> Result<()> {
    match set {
        Err(e) if matches!(e.downcast_ref(), Some(pyn_git::Error::RefChanged(_))) => Ok(()),
        done => done,
    }
}

pub(crate) fn drop_named(logs: &Logs<'_>, name: Option<&str>, quiet: bool) -> Result<()> {
    drop_found(logs, &find(logs.repo, name)?, quiet)
}

pub(crate) fn clear(repo: &Repo) -> Result<()> {
    if repo.refs().resolve(STASH)?.is_some() {
        repo.refs().delete(STASH, Expect::Any)?;
    }
    repo.refs().write_reflog(STASH, &[])?;
    Ok(())
}
