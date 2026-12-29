//! `pyn log`, and `pyn show` of a remote-tracking branch, while the server cannot be reached: the local store answers
//! alone, as git does.

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, anyhow};
use pyn_object::ObjectId;

use crate::http_transport::Unreachable;
use crate::local_store::LocalStore;
use crate::local_sync::is_code;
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

/// What `online` gives for the name `at`, or `stored` for the commit it names in the store when the server knows no such
/// name, as for a branch never pushed or `main~1`; any other failure stays one, as does a name the store lacks too.
pub fn or_unknown<T>(
    store: Option<&LocalStore>,
    at: &str,
    online: impl FnOnce() -> Result<T>,
    stored: impl FnOnce(&LocalStore, ObjectId) -> Result<T>,
) -> Result<T> {
    match (online(), store) {
        (Err(e), Some(store)) if is_code(&e, "ref_not_found") => match commit(store, at) {
            Ok(id) => stored(store, id),
            Err(_) => Err(e),
        },
        (done, _) => done,
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::ApiError;
    use crate::local_store::parse_id;
    use crate::workspace::Workspace;

    #[test]
    fn only_a_name_the_server_does_not_know_is_looked_up_in_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::create(dir.path()).unwrap();
        let store = LocalStore::open_or_create(&ws, "main").unwrap();
        let tip = parse_id(&"11".repeat(32)).unwrap();
        let refs = store.repo().refs();
        refs.update("refs/remotes/origin/main", &tip).unwrap();
        let read = |code: &str| {
            let refused = ApiError {
                code: code.into(),
                status: 404,
                message: String::new(),
                methods: None,
                lock: None,
                request_id: None,
                operation_id: None,
            };
            or_unknown(Some(&store), "main", || Err(refused.into()), |_, id| Ok(id))
        };
        assert_eq!(read("ref_not_found").unwrap(), tip);
        for code in ["repo_not_found", "forbidden", "ambiguous_commit"] {
            let refused = read(code).unwrap_err();
            assert!(is_code(&refused, code), "{refused}");
        }
    }
}
