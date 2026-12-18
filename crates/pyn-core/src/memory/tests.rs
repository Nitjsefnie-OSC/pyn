use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use super::*;

/// Runs a store call on its own thread; the receiver hears when it has returned.
fn spawn<F, R>(call: F) -> Receiver<()>
where
    F: Future<Output = R> + Send + 'static,
{
    let (done, finished) = channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().build();
        runtime.unwrap().block_on(call);
        let _ = done.send(());
    });
    finished
}

/// While `watches` is held elsewhere, a call that takes both locks must already hold `state` when it waits for it.
#[test]
fn the_access_state_is_locked_before_the_watches() {
    let (repo, alice) = (RepoId::new("game"), UserId::new("alice"));
    for call in ["set", "clear", "delete"] {
        let store = Arc::new(MemoryAccessStore::new());
        let held = store.watches.locked();
        let (s, r, a) = (store.clone(), repo.clone(), alice.clone());
        let finished = spawn(async move {
            match call {
                "set" => s.set_watch(&r, &a, WatchLevel::All, Utc::now()).await,
                "clear" => s.clear_watch(&r, &a).await.map(|_| ()),
                _ => s.delete_repo_access(&r).await,
            }
            .unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while store.state.try_lock().is_ok() {
            assert!(Instant::now() < deadline, "{call} waits without the state");
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(held);
        finished.recv_timeout(Duration::from_secs(5)).unwrap();
    }
}
