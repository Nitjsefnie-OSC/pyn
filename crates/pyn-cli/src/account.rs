//! `pyn account`: your own email addresses, username, preferences and deletion.

use anyhow::{Result, bail};
use clap::Subcommand;
use pyn_proto as api;

use crate::client::Api;
use crate::route::{Route, route};
use crate::transport::{Method, Reply};
use crate::{credentials, table, time};

#[derive(Subcommand)]
pub enum AccountCommand {
    /// Delete your account. It is disabled now and removed for good after the recovery window.
    Delete {
        /// Read the password from standard input instead of prompting.
        #[arg(long)]
        password_stdin: bool,
    },
    /// Cancel a scheduled deletion and use the account again; sign in first with `pyn login`.
    Restore,
    /// Show whether the account is scheduled for deletion and when it is removed.
    Status,
    /// Add, list and choose your email addresses.
    #[command(subcommand)]
    Email(EmailCommand),
    /// Show your preferences, or change the ones given; they follow the account to every device.
    Preferences {
        /// The order of comments on a pull request.
        #[arg(long, value_parser = ["oldest_first", "newest_first"])]
        comment_order: Option<String>,
    },
    /// Change your username. The old name becomes free for anyone to take.
    Rename {
        new_name: String,
        /// Skip the confirmation.
        #[arg(long)]
        yes: bool,
        /// Read the password from standard input instead of prompting.
        #[arg(long)]
        password_stdin: bool,
    },
}

#[derive(Subcommand)]
pub enum EmailCommand {
    /// List your addresses.
    List,
    /// Add an address; a link is mailed to it to verify it.
    Add { address: String },
    /// Make a verified address the one the server uses for your account.
    Primary { address: String },
    /// Remove an address.
    Remove { address: String },
    /// Mail the verification link again.
    Resend { address: String },
}

pub fn run(api: &Api, command: AccountCommand) -> Result<()> {
    match command {
        AccountCommand::Delete { password_stdin } => delete(api, password_stdin),
        AccountCommand::Restore => restore(api),
        AccountCommand::Status => status(api),
        AccountCommand::Email(cmd) => email(api, cmd),
        AccountCommand::Preferences { comment_order } => preferences(api, comment_order),
        AccountCommand::Rename {
            new_name,
            yes,
            password_stdin,
        } => rename(api, &new_name, yes, password_stdin),
    }
}

fn email(api: &Api, cmd: EmailCommand) -> Result<()> {
    match cmd {
        EmailCommand::List => {
            let held: Vec<api::AccountEmail> = api.send(api.get("/v1/me/emails"))?.json()?;
            if held.is_empty() {
                println!("no addresses");
                return Ok(());
            }
            let rows: Vec<Vec<String>> = held
                .iter()
                .map(|e| {
                    vec![
                        if e.primary { "primary" } else { "" }.to_string(),
                        if e.verified { "verified" } else { "pending" }.to_string(),
                        time::local(e.added_at),
                        e.address.clone(),
                    ]
                })
                .collect();
            println!(
                "{}",
                table::shown(&["PRIMARY", "STATUS", "ADDED", "ADDRESS"], &rows)
            );
        }
        EmailCommand::Add { address } => {
            let body = api::AddEmailRequest {
                address: address.clone(),
            };
            let added: api::AccountEmail = api
                .send_sensitive(api.request(Method::POST, "/v1/me/emails").json(&body))?
                .json()?;
            println!(
                "added {}; open the link sent to it to verify it",
                added.address
            );
        }
        EmailCommand::Primary { address } => {
            api.send_sensitive(api.request(Method::PUT, email_route(&address, "/primary")))?;
            println!("{address} is now your primary address");
        }
        EmailCommand::Remove { address } => {
            api.send(api.request(Method::DELETE, email_route(&address, "")))?;
            println!("removed {address}");
        }
        EmailCommand::Resend { address } => {
            api.send(api.request(Method::POST, email_route(&address, "/resend")))?;
            println!("sent a new link to {address}");
        }
    }
    Ok(())
}

fn preferences(api: &Api, comment_order: Option<String>) -> Result<()> {
    let prefs: api::Preferences = match comment_order {
        None => api.send(api.get("/v1/me/preferences"))?.json()?,
        Some(order) => {
            let body = api::UpdatePreferencesRequest {
                comment_order: Some(serde_json::from_value(serde_json::Value::String(order))?),
            };
            api.send(api.request(Method::PATCH, "/v1/me/preferences").json(&body))?
                .json()?
        }
    };
    let comment_order = serde_json::to_value(prefs.comment_order)?;
    let rows = vec![vec![
        "comment_order".to_string(),
        comment_order.as_str().unwrap_or_default().to_string(),
    ]];
    println!("{}", table::shown(&["PREFERENCE", "VALUE"], &rows));
    Ok(())
}

fn email_route(address: &str, tail: &'static str) -> Route {
    route("/v1/me/emails/{}", &[&address]).join(tail)
}

fn rename(api: &Api, new_name: &str, yes: bool, password_stdin: bool) -> Result<()> {
    let old = api.send(api.get("/v1/me"))?.json::<api::Account>()?.user;
    if !yes {
        eprintln!("Renaming {old} to {new_name}:");
        eprintln!("  - {old} becomes free: anyone may take that name.");
        eprintln!(
            "  - Your repositories move to {new_name}, and their {old}/... addresses keep redirecting to them."
        );
        eprintln!(
            "  - A redirect stops, one repository at a time, when someone creates a repository with the same name under {old}."
        );
        eprintln!(
            "  - Links and remotes that use {old} can then reach the new holder's repositories instead: update them after renaming."
        );
        eprint!("Type the new name to confirm: ");
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if answer.trim() != new_name {
            bail!("not confirmed; nothing was changed");
        }
    }
    let password = credentials::read_password("Password: ", password_stdin)?;
    let body = api::RenameRequest {
        username: new_name.to_string(),
        password: Some(password),
    };
    let done: api::Renamed = api
        .send(api.request(Method::PUT, "/v1/me/username").json(&body))?
        .json()?;
    println!("renamed {} to {}", done.old_name, done.new_name);
    if let (Some(token), Some(saved)) = (&api.token, credentials::load(&api.base)?)
        && &saved.token == token
    {
        credentials::save(
            &api.base,
            credentials::Entry {
                user: done.new_name.clone(),
                token: saved.token,
            },
        )?;
    }
    if !done.repositories.is_empty() {
        println!(
            "update your remotes: {}/... is now {}/...",
            done.old_name, done.new_name
        );
    }
    Ok(())
}

static MOVED_SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Keeps [`note_moved`] quiet for the rest of the run.
pub fn hush_moved() {
    MOVED_SAID.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Says once when the server answered for an address that has moved, so the remote can be updated.
pub fn note_moved(api: &Api, reply: &Reply) {
    let Some(now) = reply.header(api::MOVED_TO_HEADER) else {
        return;
    };
    if MOVED_SAID.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let now = crate::sanitize::text(now);
    match &api.repo {
        Some(old) => {
            eprintln!("note: {old} has moved to {now}; update your remote and links to use {now}")
        }
        None => eprintln!(
            "note: that repository has moved to {now}; update your remote and links to use {now}"
        ),
    }
}

fn delete(api: &Api, password_stdin: bool) -> Result<()> {
    let password = credentials::read_password("Password: ", password_stdin)?;
    let body = api::DeleteOwnAccountRequest { password };
    let done: api::AccountDeletionStatus = api
        .send_sensitive(
            api.request(Method::POST, "/v1/account/deletion")
                .json(&body),
        )?
        .json()?;
    println!("{}", scheduled_line(&done));
    println!("to keep the account, sign in and run `pyn account restore` before then");
    Ok(())
}

fn restore(api: &Api) -> Result<()> {
    let done: api::AccountDeletionStatus = api
        .send(api.request(Method::POST, "/v1/account/deletion/restore"))?
        .json()?;
    println!("restored {}", done.user);
    Ok(())
}

fn status(api: &Api) -> Result<()> {
    let status: api::AccountDeletionStatus = api.send(api.get("/v1/account/deletion"))?.json()?;
    if status.pending {
        println!("{}", scheduled_line(&status));
        println!("run `pyn account restore` to keep it");
    } else {
        println!("{} is not scheduled for deletion", status.user);
    }
    Ok(())
}

fn scheduled_line(status: &api::AccountDeletionStatus) -> String {
    match status.purge_at {
        Some(at) => format!(
            "{} is scheduled for deletion on {}",
            status.user,
            time::local(at)
        ),
        None => format!("{} is not scheduled for deletion", status.user),
    }
}
