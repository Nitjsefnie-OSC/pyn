//! Agent tokens on the command line: who is calling, the early read-only refusal, and the wording of lock refusals.

use std::sync::OnceLock;

use anyhow::Result;
use pyn_proto as api;

use crate::client::{Api, ApiError};

/// A refusal the command line makes itself, with a stable `--json` code.
#[derive(Debug)]
pub struct Coded {
    pub code: &'static str,
    pub message: String,
}

impl std::fmt::Display for Coded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Coded {}

pub const READ_ONLY: &str = "agent_read_only";
pub const NOT_SUPPORTED: &str = "agent_tokens_unsupported";

static CALLER: OnceLock<Option<api::AgentCredential>> = OnceLock::new();

/// The agent token this run signs in with, asked of the server once; `None` for any other credential.
pub fn caller(api: &Api) -> Option<&'static api::AgentCredential> {
    CALLER
        .get_or_init(|| {
            api.token.as_ref()?;
            let me: api::Account = api.send(api.get("/v1/me")).ok()?.json().ok()?;
            me.credential?.agent
        })
        .as_ref()
}

/// Whether the run is an agent token, as far as `caller` has found out.
pub fn is_agent() -> bool {
    CALLER.get().is_some_and(Option::is_some)
}

/// An agent with no permission at `write`: it changes nothing anywhere.
pub fn read_only(agent: &api::AgentCredential) -> bool {
    !agent.full_access && agent.permissions.iter().all(|p| p.level == "read")
}

/// Refuses before anything is sent when the run is a read-only agent.
pub fn refuse_read_only(api: &Api, what: &str) -> Result<()> {
    match caller(api) {
        Some(agent) if read_only(agent) => Err(Coded {
            code: READ_ONLY,
            message: format!(
                "agent {} is read only and cannot {what}; create an agent with `--read-write` for that",
                agent.name
            ),
        }
        .into()),
        _ => Ok(()),
    }
}

/// Fails unless the server makes agent tokens: an older one would make an ordinary token of it.
pub fn require_support(api: &Api) -> Result<()> {
    let reply = api.send(api.anonymous(crate::transport::Method::GET, "/v1/capabilities"))?;
    let caps: api::ServerCapabilities = reply.json()?;
    if caps.agent_tokens {
        return Ok(());
    }
    Err(Coded {
        code: NOT_SUPPORTED,
        message: "this server does not make agent tokens; upgrade it first".into(),
    }
    .into())
}

/// What the holder of `lock` is called to the caller: `your agent agent-1`, or the account.
pub fn holder(lock: &api::BlockingLock) -> String {
    match &lock.agent {
        Some(a) => format!("your agent {}", a.name),
        None => lock.owner.clone(),
    }
}

/// The refusal of a taken path, with what the caller can do about it; the person may release or take over their agent's lock.
pub fn lock_refusal(lock: &api::BlockingLock) -> String {
    let until = crate::time::local(lock.expires_at);
    let path = &lock.path;
    match (&lock.agent, is_agent()) {
        (Some(a), true) => format!("{path} is locked by {} until {until}", a.name),
        (Some(a), false) => format!(
            "{path} is locked by your agent {} until {until}\n\
             hint: run `pyn unlock {path}` to release it, or `pyn lock --take-over {path}` to take it",
            a.name
        ),
        (None, _) => format!("{path} is locked by {} until {until}", lock.owner),
    }
}

/// A `lock_held` refusal worded for the caller; any other error unchanged.
pub fn reword(err: anyhow::Error) -> anyhow::Error {
    let Some(e) = err.downcast_ref::<ApiError>() else {
        return err;
    };
    let (true, Some(lock)) = (e.code == "lock_held", &e.lock) else {
        return err;
    };
    if lock.agent.is_none() && !is_agent() {
        return err;
    }
    ApiError {
        code: e.code.clone(),
        status: e.status,
        message: lock_refusal(lock),
        methods: None,
        lock: e.lock.clone(),
        request_id: e.request_id.clone(),
        operation_id: e.operation_id.clone(),
    }
    .into()
}

/// `read only`, `read and write`, `full access` or the grants.
pub fn access(agent: &api::AgentCredential) -> String {
    describe(agent.full_access, &agent.permissions)
}

pub fn describe(full_access: bool, permissions: &[api::TokenPermission]) -> String {
    if full_access {
        return "full access".into();
    }
    let levels = |l: &str| {
        permissions
            .iter()
            .any(|p| p.level == l && matches!(p.resource.as_str(), "contents" | "locks"))
    };
    let only = |p: &api::TokenPermission| {
        matches!(p.resource.as_str(), "contents" | "locks" | "metadata")
            && (p.level == "read" || p.level == "write")
    };
    if permissions.iter().all(|p| p.level == "read") {
        "read only".into()
    } else if permissions.iter().all(only) && levels("write") {
        "read and write".into()
    } else {
        permissions
            .iter()
            .map(|p| format!("{}:{}", p.resource, p.level))
            .collect::<Vec<_>>()
            .join(",")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn perm(resource: &str, level: &str) -> api::TokenPermission {
        api::TokenPermission {
            resource: resource.into(),
            level: level.into(),
        }
    }

    #[test]
    fn access_reads_as_the_choice_that_made_it() {
        assert_eq!(describe(true, &[]), "full access");
        let ro = [perm("contents", "read"), perm("locks", "read")];
        assert_eq!(describe(false, &ro), "read only");
        let rw = [perm("contents", "write"), perm("locks", "write")];
        assert_eq!(describe(false, &rw), "read and write");
        let custom = [perm("contents", "write"), perm("locks", "admin")];
        assert_eq!(describe(false, &custom), "contents:write,locks:admin");
    }
}
