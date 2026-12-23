//! `pyn blame` and `pyn annotate` in a pyn workspace: git's blame over the local store, which holds the whole history
//! but the contents of only what was checked out; older contents come from the server in one batch.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result, anyhow};
use pyn_object::ObjectId;
use pyn_proto as api;

use crate::backend::Backend;
use crate::branch;
use crate::git_home::{self, BlameArgs, BlameOver, GitHome};
use crate::local_store::LocalStore;
use crate::workspace::Workspace;

const NO_STORE: &str = "`pyn blame` reads the local store, which this workspace does not have; \
turn it on with `pyn config set local_store true` and run `pyn update`";

struct Numbers<'a> {
    backend: &'a dyn Backend,
    ws: &'a Workspace,
    store: &'a LocalStore,
}

impl Numbers<'_> {
    /// Whether the workspace treats `path` as exclusive: as it recorded the file, else by the policy of the last commit.
    fn exclusive(&self, path: &str) -> Result<bool> {
        if self.store.standalone() {
            return Ok(false);
        }
        if let Some(known) = self.ws.load_state()?.get(path) {
            return Ok(known.mode == "exclusive");
        }
        let policy = self.store.policy_at_tip(&branch::name(Some(self.ws)))?;
        Ok(policy.is_some_and(|p| p.mode_for(path) == api::Mode::Exclusive))
    }
}

impl BlameOver for Numbers<'_> {
    /// The server's revision of each commit of `path`, only for a path that is exclusive and when it answers.
    fn revisions(&self, path: &[u8]) -> HashMap<ObjectId, u64> {
        let name = String::from_utf8_lossy(path).into_owned();
        if !self.exclusive(&name).unwrap_or(false) {
            return HashMap::new();
        }
        let history = self.backend.path_history(&name).unwrap_or_default();
        history
            .iter()
            .filter(|r| r.path == name && !r.deleted)
            .filter_map(|r| Some((ObjectId::parse(&r.commit).ok()?, r.id?)))
            .collect()
    }

    fn fetch(&self, ids: &[ObjectId]) -> Result<()> {
        self.store
            .fetch_blobs(self.backend, ids)
            .with_context(|| {
            format!(
                "blame needs {} older contents that the local store does not hold, and the server did not give them",
                ids.len()
            )
        })
    }
}

pub fn blame(
    backend: &dyn Backend,
    ws: &Workspace,
    cwd: &Path,
    args: BlameArgs,
    annotate: bool,
) -> Result<()> {
    let store = LocalStore::open(ws).ok_or_else(|| anyhow!(NO_STORE))?;
    let config = git_home::effective_store(&store.config_file())?;
    let (home, xdg) = git_home::user_dirs();
    let mut repo = pyn_gitwork::Repo::open_over(
        store.repo().git().git_dir(),
        &ws.root,
        config,
        Some(&crate::approvals::store_filter()),
        (home.as_deref(), xdg.as_deref()),
    )?;
    repo.keep_own_detached_head();
    let git = GitHome::over_store(repo, ws.clone());
    let numbers = Numbers {
        backend,
        ws,
        store: &store,
    };
    git_home::blame_over(&git, cwd, args, annotate, &numbers).map_err(damaged)
}

/// A commit or tree the store lacks means the store is damaged: it holds the whole history.
fn damaged(err: anyhow::Error) -> anyhow::Error {
    let lost = err.chain().find_map(|cause| {
        let git = match cause.downcast_ref::<pyn_gitwork::Error>() {
            Some(pyn_gitwork::Error::Git(g)) => Some(g),
            _ => cause.downcast_ref::<pyn_git::Error>(),
        };
        match git {
            Some(pyn_git::Error::ObjectNotFound(id)) => Some(*id),
            _ => None,
        }
    });
    match lost {
        Some(id) => err.context(format!(
            "the local store is damaged: the history object {id} is missing; keep this folder, as it may hold commits and \
             stashes that were never pushed, and clone the repository again beside it"
        )),
        None => err,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> ObjectId {
        ObjectId::from_bytes(crate::local_store::ALGORITHM, &[7; 32]).unwrap()
    }

    #[test]
    fn a_missing_object_names_a_damaged_store() {
        let err = anyhow::Error::new(pyn_git::Error::ObjectNotFound(id())).context("reading");
        assert!(format!("{:#}", damaged(err)).contains("damaged"));
        assert!(!format!("{:#}", damaged(anyhow!("other"))).contains("damaged"));
    }
}
