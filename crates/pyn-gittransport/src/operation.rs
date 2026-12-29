//! The operation id: one UUID per user action, sent to a pyn server and never to a git or LFS remote.

use std::sync::{Mutex, MutexGuard, PoisonError};

use reqwest::header::HeaderMap;

pub const OPERATION_ID_HEADER: &str = "x-operation-id";
const REQUEST_ID_HEADER: &str = "x-request-id";

static CURRENT: Mutex<String> = Mutex::new(String::new());

fn slot() -> MutexGuard<'static, String> {
    CURRENT.lock().unwrap_or_else(PoisonError::into_inner)
}

fn uuid() -> String {
    let mut b = [0u8; 16];
    // Without randomness the id is only less useful for tracing.
    let _ = getrandom::fill(&mut b);
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    let mut out = String::with_capacity(36);
    for (i, byte) in b.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// The id of the action in progress.
pub fn current() -> String {
    let mut id = slot();
    if id.is_empty() {
        *id = uuid();
    }
    id.clone()
}

/// Starts the next action of a long-running command.
pub fn renew() {
    *slot() = uuid();
}

/// ` (request id: .., operation id: ..)` for a server error from a server that echoes both, else nothing.
pub fn ids_note(status: u16, headers: &HeaderMap) -> String {
    let id = |name| headers.get(name).and_then(|v| v.to_str().ok());
    match (id(REQUEST_ID_HEADER), id(OPERATION_ID_HEADER)) {
        (Some(request), Some(operation)) if status >= 500 => {
            format!(" (request id: {request}, operation id: {operation})")
        }
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_action_keeps_one_uuid_until_renewed() {
        let first = current();
        let parts: Vec<usize> = first.split('-').map(str::len).collect();
        assert_eq!(parts, [8, 4, 4, 4, 12]);
        assert_eq!(current(), first);
        renew();
        assert_ne!(current(), first);
    }

    #[test]
    fn ids_are_named_only_for_a_server_error_that_echoes_both() {
        let mut headers = HeaderMap::new();
        headers.insert(REQUEST_ID_HEADER, "r1".parse().unwrap());
        assert_eq!(ids_note(500, &headers), "");
        headers.insert(OPERATION_ID_HEADER, "o1".parse().unwrap());
        assert_eq!(
            ids_note(502, &headers),
            " (request id: r1, operation id: o1)"
        );
        assert_eq!(ids_note(409, &headers), "");
    }
}
