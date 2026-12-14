//! Blob reads of a blame over a workspace's local store, which fetches a content it lacks when blame reads it.

use anyhow::Result;
use pyn_object::ObjectId;

use super::GitHome;
use super::blame::Over;

fn lacks(err: &pyn_gitwork::Error, id: &ObjectId) -> bool {
    matches!(
        err,
        pyn_gitwork::Error::Git(pyn_git::Error::ObjectNotFound(m)) if m == id
    )
}

/// A blob's content; with `over`, a blob the store lacks is fetched together with the ones `ahead` names.
pub(super) fn read_blob(
    git: &GitHome,
    over: Option<&dyn Over>,
    id: &ObjectId,
    ahead: impl FnOnce() -> Result<Vec<ObjectId>>,
) -> Result<Vec<u8>> {
    match (git.repo.blob(id), over) {
        (Err(e), Some(over)) if lacks(&e, id) => {
            let mut batch = vec![*id];
            batch.extend(ahead()?);
            over.fetch(&batch)?;
            Ok(git.repo.blob(id)?)
        }
        (read, _) => Ok(read?),
    }
}
