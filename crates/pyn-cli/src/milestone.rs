//! `pyn milestone` on a pyn server (docs/concepts/issues.md).

use anyhow::{Context, Result, bail};
use chrono::NaiveDate;
use clap::Subcommand;
use pyn_proto as api;
use serde_json::json;

use crate::agents::Coded;
use crate::backend::Backend;
use crate::client::{Api, HttpError};
use crate::issue::{confirm_delete, print_indented, state_name};
use crate::paging::Pager;
use crate::route::{Route, route};
use crate::transport::{Call, Method, Reply};
use crate::{json_out, sanitize, table, time};

/// The largest page of the milestone list.
const PAGE: usize = 100;

#[derive(Subcommand)]
pub enum MilestoneCommand {
    /// List milestones by due date, the undated last.
    List {
        /// `open` (the default), `closed` or `all`.
        #[arg(short, long, default_value = "open")]
        state: String,
    },
    /// Show a milestone: its state, due date, issue counts and description.
    #[command(visible_alias = "show")]
    View {
        /// Number or title.
        milestone: String,
    },
    /// Create a milestone.
    Create {
        title: String,
        #[arg(short, long)]
        description: Option<String>,
        /// The day it is due, as `YYYY-MM-DD`.
        #[arg(long, value_name = "DATE")]
        due_on: Option<NaiveDate>,
    },
    /// Change a milestone's title, description or due date.
    Edit {
        /// Number or title.
        milestone: String,
        /// The new title.
        #[arg(short, long)]
        title: Option<String>,
        #[arg(short, long)]
        description: Option<String>,
        /// The day it is due, as `YYYY-MM-DD`.
        #[arg(long, value_name = "DATE", conflicts_with = "remove_due_on")]
        due_on: Option<NaiveDate>,
        /// Take its due date off.
        #[arg(long)]
        remove_due_on: bool,
    },
    /// Close a milestone.
    Close {
        /// Number or title.
        milestone: String,
    },
    /// Reopen a closed milestone.
    Reopen {
        /// Number or title.
        milestone: String,
    },
    /// Delete a milestone; its issues stay, in no milestone.
    Delete {
        /// Number or title.
        milestone: String,
        /// Do not ask first.
        #[arg(long)]
        yes: bool,
    },
}

/// Sends a milestone request; a server without these routes answers a bare 404.
fn send(api: &Api, call: Call) -> Result<Reply> {
    api.send(call).map_err(|e| match e.downcast_ref::<HttpError>() {
        Some(h) if h.status == 404 => Coded {
            code: "milestones_unsupported",
            message: "this server does not have milestones (it is older than the release that added them); upgrade it"
                .into(),
        }
        .into(),
        _ => e,
    })
}

fn one_route(api: &Api, number: u64) -> Result<Route> {
    api.repo_route(route("/milestones/{}", &[&number]))
}

/// One page of the list in `state`.
fn page(api: &Api, state: &str, after: Option<&str>, limit: usize) -> Result<api::MilestonePage> {
    let mut call = api
        .get(&api.repo_route("/milestones")?)
        .query(&[("state", state)])
        .query(&[("limit", limit)]);
    if let Some(after) = after {
        call = call.query(&[("after", after)]);
    }
    send(api, call)?.json()
}

/// Every milestone in `state`, and the total the server counts.
fn every(api: &Api, state: &str) -> Result<(Vec<api::Milestone>, u64)> {
    let mut all = Vec::new();
    let mut pager = Pager::new("milestone");
    loop {
        let found = page(api, state, pager.cursor(), PAGE)?;
        let more = pager.advance(found.milestones.len(), found.next_after)?;
        all.extend(found.milestones);
        if !more {
            return Ok((all, found.total));
        }
    }
}

/// The milestone `name` gives: its number when all digits, else its title in any letter case.
fn find(api: &Api, name: &str) -> Result<api::Milestone> {
    if let Ok(number) = name.parse::<u64>() {
        return send(api, api.get(&one_route(api, number)?))?.json();
    }
    let wanted = name.to_lowercase();
    every(api, "all")?
        .0
        .into_iter()
        .find(|m| m.title.to_lowercase() == wanted)
        .with_context(|| format!("no milestone {name:?}; see `pyn milestone list --state all`"))
}

/// Fails on a server without milestones, for a change that looks none up.
pub fn require(api: &Api) -> Result<()> {
    page(api, "open", None, 1).map(|_| ())
}

/// The number of the milestone `name` gives, looked up before anything changes.
pub fn number_of(api: &Api, name: Option<String>) -> Result<Option<u64>> {
    name.map(|n| find(api, &n).map(|m| m.number)).transpose()
}

/// `issue list`'s filter; a server without milestones would ignore it, so it is asked first.
pub fn filter(api: &Api, name: String) -> Result<String> {
    if name == "none" || name == "*" {
        page(api, "open", None, 1)?;
        return Ok(name);
    }
    Ok(find(api, &name)?.number.to_string())
}

fn due(m: &api::Milestone) -> String {
    m.due_on.map_or(String::new(), |d| d.to_string())
}

fn view(m: &api::Milestone) {
    println!("milestone {}: {}", m.number, sanitize::line(&m.title));
    println!("{}", state_name(m.state));
    if m.due_on.is_some() {
        println!("due {}", due(m));
    }
    if let Some(at) = m.closed_at {
        println!("closed {}", time::local(at));
    }
    println!("issues: {} open, {} closed", m.open_issues, m.closed_issues);
    if !m.description.trim().is_empty() {
        println!();
        print_indented(&m.description);
    }
}

/// Prints the milestone with `--json`, what was done without.
fn done(m: &api::Milestone, verb: &str) {
    if json_out::on() {
        json_out::print_as("milestone", m);
    } else {
        println!(
            "{verb} milestone {}: {}",
            m.number,
            sanitize::line(&m.title)
        );
    }
}

fn update(api: &Api, name: &str, req: api::UpdateMilestone, verb: &str) -> Result<()> {
    let number = find(api, name)?.number;
    let call = api.request(Method::PATCH, &one_route(api, number)?);
    done(&send(api, call.json(&req))?.json()?, verb);
    Ok(())
}

pub fn milestone_command(backend: &dyn Backend, cmd: MilestoneCommand) -> Result<()> {
    let api = backend.pyn_server("milestone")?;
    match cmd {
        MilestoneCommand::List { state } => {
            if !matches!(state.as_str(), "open" | "closed" | "all") {
                bail!("unknown state {state:?}: use open, closed or all");
            }
            let (all, total) = every(api, &state)?;
            if json_out::on() {
                json_out::print(json!({ "milestones": all, "total": total }));
                return Ok(());
            }
            let rows: Vec<Vec<String>> = all
                .iter()
                .map(|m| {
                    vec![
                        m.number.to_string(),
                        state_name(m.state).to_string(),
                        due(m),
                        m.open_issues.to_string(),
                        m.closed_issues.to_string(),
                        sanitize::line(&m.title),
                    ]
                })
                .collect();
            table::show(
                &["NUMBER", "STATE", "DUE", "OPEN", "CLOSED", "TITLE"],
                &rows,
                "no milestones",
            );
        }
        MilestoneCommand::View { milestone } => {
            let found = find(api, &milestone)?;
            if json_out::on() {
                json_out::print_as("milestone", &found);
            } else {
                view(&found);
            }
        }
        MilestoneCommand::Create {
            title,
            description,
            due_on,
        } => {
            let req = api::CreateMilestone {
                title,
                description,
                due_on,
            };
            let call = api.request(Method::POST, &api.repo_route("/milestones")?);
            done(&send(api, call.json(&req))?.json()?, "created");
        }
        MilestoneCommand::Edit {
            milestone,
            title,
            description,
            due_on,
            remove_due_on,
        } => {
            let req = api::UpdateMilestone {
                title,
                description,
                due_on: match due_on {
                    Some(day) => Some(Some(day)),
                    None => remove_due_on.then_some(None),
                },
                state: None,
            };
            if req == api::UpdateMilestone::default() {
                bail!("nothing to edit: give --title, --description, --due-on or --remove-due-on");
            }
            update(api, &milestone, req, "edited")?;
        }
        MilestoneCommand::Close { milestone } => {
            let req = api::UpdateMilestone {
                state: Some(api::IssueState::Closed),
                ..Default::default()
            };
            update(api, &milestone, req, "closed")?;
        }
        MilestoneCommand::Reopen { milestone } => {
            let req = api::UpdateMilestone {
                state: Some(api::IssueState::Open),
                ..Default::default()
            };
            update(api, &milestone, req, "reopened")?;
        }
        MilestoneCommand::Delete { milestone, yes } => {
            let found = find(api, &milestone)?;
            let question = format!(
                "Delete the milestone {:?} and take its issues out of it?",
                found.title
            );
            if !yes && !confirm_delete("milestone", &question)? {
                bail!("the milestone was not deleted");
            }
            let call = api.request(Method::DELETE, &one_route(api, found.number)?);
            send(api, call)?;
            if json_out::on() {
                json_out::print(json!({ "deleted": found.title }));
            } else {
                println!("deleted milestone {}", sanitize::line(&found.title));
            }
        }
    }
    Ok(())
}
