//! Owner freeze: a user or organization that keeps every byte and stays readable but cannot be written to. Repository
//! restriction: one repository disabled or made read-only by an administrator.

use crate::route::route;
use crate::transport::Method;
use anyhow::Result;
use pyn_proto as api;

use crate::address;
use crate::admin::AdminRepoCommand;
use crate::client::Api;
use crate::time;

pub fn freeze(api: &Api, owner: &str, reason: String) -> Result<()> {
    let body = api::FreezeRequest { reason };
    let state: api::OwnerFreeze = api
        .send(
            api.request(
                Method::PUT,
                route("/v1/admin/owners/{owner}/freeze", &[&owner]),
            )
            .json(&body),
        )?
        .json()?;
    println!("{}", describe(&state));
    Ok(())
}

pub fn unfreeze(api: &Api, owner: &str) -> Result<()> {
    let state: api::OwnerFreeze = api
        .send(api.request(
            Method::DELETE,
            route("/v1/admin/owners/{owner}/freeze", &[&owner]),
        ))?
        .json()?;
    println!("{}", describe(&state));
    Ok(())
}

pub fn show(api: &Api, owner: &str) -> Result<()> {
    let state: api::OwnerFreeze = api
        .send(api.get(route("/v1/owners/{owner}/freeze", &[&owner])))?
        .json()?;
    println!("{}", describe(&state));
    Ok(())
}

/// Prints the freeze line under an owner's summary; stays silent when the caller may not look or nothing is frozen.
pub fn note(api: &Api, owner: &str) {
    let Ok(response) = api.send(api.get(route("/v1/owners/{owner}/freeze", &[&owner]))) else {
        return;
    };
    if let Ok(state) = response.json::<api::OwnerFreeze>()
        && state.frozen
    {
        println!("{}", describe(&state));
    }
}

fn describe(state: &api::OwnerFreeze) -> String {
    match (state.frozen_at, &state.reason) {
        (Some(at), reason) => format!(
            "{} is frozen since {}: {}; reads continue, every write is refused",
            state.owner,
            time::local(at),
            reason.as_deref().unwrap_or("no reason given")
        ),
        _ => format!("{} is not frozen", state.owner),
    }
}

pub fn repo(api: &Api, cmd: AdminRepoCommand) -> Result<()> {
    let (repo, change) = match cmd {
        AdminRepoCommand::Disable { repo, reason } => {
            (repo, Some((api::RepoRestrictionMode::Disabled, reason)))
        }
        AdminRepoCommand::ReadOnly { repo, reason } => {
            (repo, Some((api::RepoRestrictionMode::ReadOnly, reason)))
        }
        AdminRepoCommand::Enable { repo } => (repo, None),
        AdminRepoCommand::Restriction { repo } => {
            let (owner, name) = address::split_repo(&repo)?;
            let route = route(
                "/v1/admin/repos/{owner}/{name}/restriction",
                &[&owner, &name],
            );
            let state: api::RepoRestrictionState = api.send(api.get(&route))?.json()?;
            println!("{}", describe_restriction(&state));
            return Ok(());
        }
    };
    let (owner, name) = address::split_repo(&repo)?;
    let route = route(
        "/v1/admin/repos/{owner}/{name}/restriction",
        &[&owner, &name],
    );
    let request = match change {
        Some((mode, reason)) => api
            .request(Method::PUT, &route)
            .json(&api::RestrictRepoRequest { mode, reason }),
        None => api.request(Method::DELETE, &route),
    };
    let state: api::RepoRestrictionState = api.send(request)?.json()?;
    println!("{}", describe_restriction(&state));
    Ok(())
}

/// One line for a restriction in force, as `pyn repo show` and the admin commands print it.
pub fn restriction_line(r: &api::RepoRestriction) -> String {
    let effect = match r.mode {
        api::RepoRestrictionMode::Disabled => "disabled since",
        api::RepoRestrictionMode::ReadOnly => "read-only since",
    };
    format!("{effect} {}: {}", time::local(r.restricted_at), r.reason)
}

fn describe_restriction(state: &api::RepoRestrictionState) -> String {
    match &state.restriction {
        Some(r) => format!("{} is {}", state.repository, restriction_line(r)),
        None => format!("{} is not restricted", state.repository),
    }
}
