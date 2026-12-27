//! `pyn log`, and `pyn show` of a remote-tracking branch, while the server cannot be reached: the local store answers
//! alone, as git does.

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, anyhow};
use pyn_object::ObjectId;

use crate::http_transport::Unreachable;
use crate::local_store::LocalStore;
use crate::local_tags;

/// Set by the first request that reaches no server, so that no other waits for one.
static OFFLINE: AtomicBool = AtomicBool::new(false);

/// What `online` gives, or `stored` when no server answers; any other failure stays one.
pub fn or_stored<T>(
    store: Option<&LocalStore>,
    online: impl FnOnce() -> Result<T>,
    stored: impl FnOnce(&LocalStore) -> Result<T>,
) -> Result<T> {
    let Some(store) = store.filter(|s| !s.standalone()) else {
        return online();
    };
    if !OFFLINE.load(Ordering::Relaxed) {
        match online() {
            Err(e) => {
                let Some(cause) = e.downcast_ref::<Unreachable>().and_then(|u| u.offline) else {
                    return Err(e);
                };
                eprintln!("warning: {e}: {cause}; using what the local store has");
                OFFLINE.store(true, Ordering::Relaxed);
            }
            done => return done,
        }
    }
    stored(store)
}

/// The commit `text` names in the store: a branch of the server as last fetched, else what it names in git.
pub fn commit(store: &LocalStore, text: &str) -> Result<ObjectId> {
    if text != "HEAD"
        && let Ok(Some(tip)) = store.remote_tip(text)
    {
        return Ok(tip);
    }
    let named = local_tags::revision(store, text)?;
    store
        .repo()
        .resolve(named.as_deref().unwrap_or(text))
        .map_err(|_| anyhow!("not a valid object name: '{text}'"))
}
