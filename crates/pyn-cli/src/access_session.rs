//! `pyn admin access-session`: list and end administrator access sessions. They start in the web app only.

use anyhow::Result;
use clap::Subcommand;
use pyn_proto as api;

use crate::client::Api;
use crate::route::route;
use crate::transport::Method;
use crate::{json_out, table, time};

#[derive(Subcommand)]
pub enum AccessSessionCommand {
    /// End a session now.
    End { id: String },
    /// List sessions, newest first, with the routes each called.
    List {
        /// Only sessions on this account.
        #[arg(long)]
        user: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
}

pub fn run(api: &Api, cmd: AccessSessionCommand) -> Result<()> {
    match cmd {
        AccessSessionCommand::End { id } => {
            let ended: api::AccessSessionInfo = api
                .send(api.request(
                    Method::POST,
                    route("/v1/admin/access-sessions/{}/end", &[&id]),
                ))?
                .json()?;
            if json_out::on() {
                json_out::print_as("session", &ended);
                return Ok(());
            }
            println!(
                "access session {} on {}: {}",
                ended.id, ended.user, ended.state
            );
        }
        AccessSessionCommand::List { user, limit } => {
            let mut req = api
                .get("/v1/admin/access-sessions")
                .query(&[("limit", limit)]);
            if let Some(u) = &user {
                req = req.query(&[("user", u)]);
            }
            let sessions: Vec<api::AccessSessionInfo> = api.send(req)?.json()?;
            if json_out::on() {
                json_out::print_as("sessions", &sessions);
                return Ok(());
            }
            let rows: Vec<Vec<String>> = sessions
                .into_iter()
                .map(|s| {
                    vec![
                        s.state,
                        s.id,
                        time::local(s.started_at),
                        time::local(s.expires_at),
                        s.admin,
                        s.reason,
                        s.reached.iter().map(|r| r.count).sum::<u64>().to_string(),
                        s.user,
                    ]
                })
                .collect();
            table::show(
                &[
                    "STATE", "ID", "STARTED", "ENDS", "BY", "REASON", "REQUESTS", "USER",
                ],
                &rows,
                "no access sessions",
            );
        }
    }
    Ok(())
}
