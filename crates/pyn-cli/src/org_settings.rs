//! `pyn org settings`: an organization's repository defaults.

use anyhow::Result;
use clap::{Subcommand, ValueEnum};
use pyn_proto as api;
use reqwest::Method;

use crate::client::{Api, ApiError};
use crate::route::route;

#[derive(Clone, Copy, ValueEnum)]
pub enum Switch {
    On,
    Off,
    Unset,
}

#[derive(Subcommand)]
pub enum OrgSettingsCommand {
    /// Show the settings.
    Show { org: String },
    /// Change the settings named; the others keep their value. Reading them first needs `org_administration:read`, unless every setting is named.
    Set {
        org: String,
        /// Whether exclusive files are read-only until their lock is held, for repositories whose `.pyn/pyn.toml` does
        /// not say. `unset` clears it to the built-in default (on).
        #[arg(long, value_enum)]
        exclusive_read_only: Option<Switch>,
        /// The base role new repositories start with: `reader`, `writer`, `maintainer` or `admin`; `none` for none.
        /// Existing repositories keep theirs.
        #[arg(long)]
        base_role: Option<String>,
        /// Whether agent tokens may reach the organization's repositories. `off` also releases the locks agents hold
        /// there. `unset` is the same as `on`.
        #[arg(long, value_enum)]
        agent_tokens: Option<Switch>,
    },
}

fn show(org: &str, settings: &api::OrgSettingsInfo) {
    let word = match settings.exclusive_read_only {
        Some(true) => "on",
        Some(false) => "off",
        None => "unset (on)",
    };
    let role = settings.base_role.as_deref().unwrap_or("none");
    println!(
        "{org}: {:<40}{word}",
        "exclusive files read-only until locked"
    );
    println!("{org}: {:<40}{role}", "base role of new repositories");
    let agents = if settings.agent_tokens { "on" } else { "off" };
    println!("{org}: {:<40}{agents}", "agent tokens");
}

pub fn run(api: &Api, cmd: OrgSettingsCommand) -> Result<()> {
    match cmd {
        OrgSettingsCommand::Show { org } => {
            let settings: api::OrgSettingsInfo = api
                .send(api.get(route("/v1/orgs/{owner}/settings", &[&org])))?
                .json()?;
            show(&org, &settings);
        }
        OrgSettingsCommand::Set {
            org,
            exclusive_read_only,
            base_role,
            agent_tokens,
        } => {
            let all_named =
                exclusive_read_only.is_some() && base_role.is_some() && agent_tokens.is_some();
            let none_named =
                exclusive_read_only.is_none() && base_role.is_none() && agent_tokens.is_none();
            let current = if all_named {
                None
            } else {
                let read = api
                    .send(api.get(route("/v1/orgs/{owner}/settings", &[&org])))
                    .map_err(|e| missing_read(e, &org))?;
                Some(read.json::<serde_json::Value>()?)
            };
            if none_named {
                let current = serde_json::from_value(current.unwrap_or_default())?;
                show(&org, &current);
                return Ok(());
            }
            let body = merged(current, exclusive_read_only, base_role, agent_tokens);
            let set: api::OrgSettingsInfo = api
                .send(
                    api.request(Method::PUT, route("/v1/orgs/{owner}/settings", &[&org]))
                        .json(&body),
                )?
                .json()?;
            show(&org, &set);
        }
    }
    Ok(())
}

/// Names the grant a refused read lacked: `set` reads first unless every setting is named.
fn missing_read(e: anyhow::Error, org: &str) -> anyhow::Error {
    if e.downcast_ref::<ApiError>()
        .is_some_and(|a| a.status == 403)
    {
        return e.context(format!(
            "reading the settings of {org} needs `org_administration:read`; name every setting to change them with `org_administration:write` alone"
        ));
    }
    e
}

/// The request body: the settings as read, unknown ones included, with the named ones put over them. The API replaces
/// every setting at once.
fn merged(
    current: Option<serde_json::Value>,
    exclusive_read_only: Option<Switch>,
    base_role: Option<String>,
    agent_tokens: Option<Switch>,
) -> serde_json::Value {
    use serde_json::{Value, json};
    let mut body = match current {
        Some(Value::Object(fields)) => fields,
        _ => Default::default(),
    };
    match exclusive_read_only {
        Some(Switch::On) => body.insert("exclusive_read_only".into(), json!(true)),
        Some(Switch::Off) => body.insert("exclusive_read_only".into(), json!(false)),
        Some(Switch::Unset) => body.insert("exclusive_read_only".into(), Value::Null),
        None => None,
    };
    if let Some(role) = base_role {
        let role = Some(role).filter(|r| r != "none");
        body.insert("base_role".into(), json!(role));
    }
    match agent_tokens {
        Some(Switch::Off) => body.insert("agent_tokens".into(), json!(false)),
        Some(Switch::On | Switch::Unset) => body.insert("agent_tokens".into(), json!(true)),
        None => None,
    };
    Value::Object(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_setting_the_server_added_is_sent_back() {
        let read = json!({"exclusive_read_only": false, "base_role": "writer", "agent_tokens": true, "quota": 7});
        let body = merged(Some(read), None, Some("none".into()), Some(Switch::Off));
        assert_eq!(
            body,
            json!({"exclusive_read_only": false, "base_role": null, "agent_tokens": false, "quota": 7})
        );
    }

    #[test]
    fn nothing_is_read_when_every_setting_is_named() {
        let body = merged(
            None,
            Some(Switch::Unset),
            Some("admin".into()),
            Some(Switch::On),
        );
        assert_eq!(
            body,
            json!({"exclusive_read_only": null, "base_role": "admin", "agent_tokens": true})
        );
    }

    #[test]
    fn a_refused_read_names_the_grant() {
        let refused = anyhow::Error::new(ApiError {
            code: "forbidden".into(),
            status: 403,
            message: "no".into(),
            methods: None,
            lock: None,
            request_id: None,
            operation_id: None,
        });
        let e = missing_read(refused, "acme");
        assert!(format!("{e:#}").contains("org_administration:read"));
    }
}
