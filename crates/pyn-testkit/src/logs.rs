//! Log capture for tests that share a process.

use std::sync::OnceLock;

use tracing::subscriber::{DefaultGuard, NoSubscriber};
use tracing::{Dispatch, Subscriber};

/// `tracing::subscriber::set_default` that other threads cannot switch off.
pub fn set_default(subscriber: impl Subscriber + Send + Sync + 'static) -> DefaultGuard {
    // With one subscriber registered, tracing caches each event's interest from whichever thread logs it
    // first, which may have none. Two idle ones make it ask every registered subscriber instead.
    static IDLE: OnceLock<[Dispatch; 2]> = OnceLock::new();
    IDLE.get_or_init(|| std::array::from_fn(|_| Dispatch::new(NoSubscriber::default())));
    tracing::subscriber::set_default(subscriber)
}
