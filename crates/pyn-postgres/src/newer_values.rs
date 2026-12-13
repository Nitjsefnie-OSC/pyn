//! Stored values a newer release wrote and this one does not know, where they must not stop the server from starting.

use std::collections::BTreeSet;
use std::str::FromStr;
use std::sync::{Mutex, PoisonError};

static WARNED: Mutex<BTreeSet<(&str, String)>> = Mutex::new(BTreeSet::new());

/// `text` as a value this release knows; otherwise `None`, with one warning naming what is used `instead`.
pub(crate) fn known<T: FromStr>(what: &'static str, text: &str, instead: &str) -> Option<T> {
    let found = text.parse().ok();
    let mut warned = WARNED.lock().unwrap_or_else(PoisonError::into_inner);
    if found.is_none() && warned.insert((what, text.to_string())) {
        tracing::warn!(
            what,
            value = text,
            instead,
            "the database holds a value this server does not know, written by a newer release"
        );
    }
    found
}
