//! The request and operation ids of the work in flight, for audit events, webhooks and outbound calls.

use std::future::Future;

pub const REQUEST_ID_HEADER: &str = "x-request-id";
pub const OPERATION_ID_HEADER: &str = "x-operation-id";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Correlation {
    /// Absent for work no request caused.
    pub request_id: Option<String>,
    pub operation_id: String,
    /// Whether the ids may leave the server in webhooks and outbound calls.
    pub outbound: bool,
}

tokio::task_local! {
    static CURRENT: Correlation;
}

/// Runs `work` under `correlation`. It does not follow into tasks `work` spawns; see `carry`.
pub async fn scope<F: Future>(correlation: Correlation, work: F) -> F::Output {
    CURRENT.scope(correlation, work).await
}

pub fn current() -> Option<Correlation> {
    CURRENT.try_with(Clone::clone).ok()
}

/// `work` under the caller's ids, for handing to a spawned task.
pub fn carry<F: Future>(work: F) -> impl Future<Output = F::Output> {
    let correlation = current();
    async move {
        match correlation {
            Some(c) => scope(c, work).await,
            None => work.await,
        }
    }
}

/// A UUID or 32 hex digits: the only shapes that leave the server, as free text could name a person.
pub fn is_opaque(id: &str) -> bool {
    let hex = |s: &str| s.bytes().all(|b| b.is_ascii_hexdigit());
    match id.len() {
        32 => hex(id),
        36 => id
            .split('-')
            .map(|part| hex(part).then_some(part.len()))
            .eq([8, 4, 4, 4, 12].map(Some)),
        _ => false,
    }
}

/// The request and operation ids that may be sent to another system; both absent when sending is off.
pub fn outbound_ids() -> (Option<String>, Option<String>) {
    match current() {
        Some(c) if c.outbound => (
            c.request_id.filter(|id| is_opaque(id)),
            Some(c.operation_id).filter(|id| is_opaque(id)),
        ),
        _ => (None, None),
    }
}

/// `outbound_ids` as HTTP headers.
pub fn outbound_headers() -> impl Iterator<Item = (&'static str, String)> {
    let (request, operation) = outbound_ids();
    [
        (REQUEST_ID_HEADER, request),
        (OPERATION_ID_HEADER, operation),
    ]
    .into_iter()
    .filter_map(|(name, id)| Some((name, id?)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(operation: &str, outbound: bool) -> Correlation {
        Correlation {
            request_id: Some("0123456789abcdef0123456789abcdef".into()),
            operation_id: operation.into(),
            outbound,
        }
    }

    #[test]
    fn only_opaque_shapes_leave() {
        assert!(is_opaque("0123456789ABCDEF0123456789abcdef"));
        assert!(is_opaque("123e4567-e89b-42d3-a456-426614174000"));
        for free in [
            "alice@example.com",
            "op-1",
            "123e4567-e89b-42d3-a456-42661417400g",
            "123e4567e89b-42d3-a456-4266-14174000",
            "",
        ] {
            assert!(!is_opaque(free), "{free}");
        }
    }

    #[tokio::test]
    async fn outbound_ids_follow_the_scope_and_the_switch() {
        assert_eq!(outbound_ids(), (None, None));
        let operation = "123e4567-e89b-42d3-a456-426614174000";
        let (request, sent) = scope(ids(operation, true), async { outbound_ids() }).await;
        assert!(request.is_some());
        assert_eq!(sent.as_deref(), Some(operation));
        let off = scope(ids(operation, false), async { outbound_ids() }).await;
        assert_eq!(off, (None, None));
        let free = scope(ids("alice", true), async { outbound_ids() }).await;
        assert_eq!(free.1, None);
    }

    #[tokio::test]
    async fn a_spawned_task_keeps_the_ids_only_when_carried() {
        scope(ids("op", true), async {
            assert!(tokio::spawn(async { current() }).await.unwrap().is_none());
            let carried = tokio::spawn(carry(async { current() })).await.unwrap();
            assert_eq!(carried.unwrap().operation_id, "op");
        })
        .await;
    }
}
