//! Server administration: first-run setup, accounts, administrators, organizations, service credentials, webhooks and
//! announcements.

use crate::route::route;
use crate::transport::Method;
use anyhow::{Result, bail};
use clap::Subcommand;
use pyn_proto as api;

use crate::client::Api;
use crate::{credentials, table, time};

#[derive(Subcommand)]
pub enum AdminCommand {
    /// List and review accounts.
    #[command(subcommand)]
    User(AdminUserCommand),
    /// List and end administrator access sessions; they start in the web app only.
    #[command(subcommand)]
    AccessSession(crate::access_session::AccessSessionCommand),
    /// Show who can create an account, or change it.
    Registration {
        /// `open`, `invite` or `closed`.
        mode: Option<String>,
    },
    /// Make an active account a server administrator.
    Grant { user: String },
    /// Take the administrator flag away; the last active administrator cannot be revoked.
    Revoke { user: String },
    /// Create, list and revoke service credentials for automation.
    #[command(subcommand)]
    ServiceCredential(ServiceCredentialCommand),
    /// Create and delete organizations on behalf of an owner.
    #[command(subcommand)]
    Org(AdminOrgCommand),
    /// Freeze a user or organization: it keeps every byte and stays readable, but every write under it is refused.
    Freeze {
        owner: String,
        /// Shown to the owner's members.
        #[arg(long)]
        reason: String,
    },
    /// Lift a freeze.
    Unfreeze { owner: String },
    /// Show whether a user or organization is frozen.
    Frozen { owner: String },
    /// Disable one repository or make it read-only, with a reason its readers see; undo it the same way.
    #[command(subcommand)]
    Repo(AdminRepoCommand),
    /// Optional per-owner limits on repositories, members and stored content.
    #[command(subcommand)]
    Limits(crate::limits::LimitsCommand),
    /// Server webhook subscriptions for account, organization and repository lifecycle events, and their signing secrets.
    #[command(subcommand, alias = "webhooks")]
    Webhook(crate::webhook::WebhookCommand),
    /// Invitations to the server itself: a one-time code, optionally emailed, with an optional role.
    #[command(subcommand)]
    Invite(InviteCommand),
    /// Short announcements every signed-in user sees, newest first.
    #[command(subcommand, alias = "announcements")]
    Announcement(AnnouncementCommand),
}

#[derive(Subcommand)]
pub enum AnnouncementCommand {
    /// Publish an announcement; it expires in 7 days unless told otherwise.
    Add {
        /// 1 to 200 characters.
        title: String,
        /// An http or https address to read more.
        #[arg(long)]
        link: Option<String>,
        /// A Markdown body, shown on the announcement's own page.
        #[arg(short, long, conflicts_with = "body_file")]
        body: Option<String>,
        /// Read the body from a file (`-` for standard input).
        #[arg(short = 'F', long)]
        body_file: Option<String>,
        /// Expire this long from now: hours or days, such as `12h` or `3d`.
        #[arg(long, value_parser = hours, conflicts_with = "no_expiry")]
        expires_in: Option<u32>,
        /// Keep it until it is removed.
        #[arg(long)]
        no_expiry: bool,
    },
    /// Edit an announcement; options left out stay as they are.
    Update {
        id: i64,
        #[arg(long)]
        title: Option<String>,
        /// An http or https address; blank removes it.
        #[arg(long)]
        link: Option<String>,
        /// A Markdown body; blank removes it.
        #[arg(short, long, conflicts_with = "body_file")]
        body: Option<String>,
        /// Read the body from a file (`-` for standard input).
        #[arg(short = 'F', long)]
        body_file: Option<String>,
        /// Expire this long from now, which extends or revives it: hours or days, such as `12h` or `3d`.
        #[arg(long, value_parser = hours, conflicts_with = "no_expiry")]
        expires_in: Option<u32>,
        /// Keep it until it is removed.
        #[arg(long)]
        no_expiry: bool,
    },
    /// Show one announcement with its whole body.
    Show { id: i64 },
    /// List announcements that have not expired, newest first.
    List {
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Include expired announcements (server administrators).
        #[arg(long)]
        all: bool,
    },
    /// Remove an announcement by its id.
    Remove { id: i64 },
}

/// `12h` or `3d` as hours.
fn hours(text: &str) -> Result<u32, String> {
    let bad = || format!("{text:?} is not a number of hours or days, such as 12h or 3d");
    let t = text.trim();
    let (n, per) = if let Some(n) = t.strip_suffix('h') {
        (n, 1)
    } else if let Some(n) = t.strip_suffix('d') {
        (n, 24)
    } else {
        return Err(bad());
    };
    n.parse::<u32>()
        .ok()
        .and_then(|n| n.checked_mul(per))
        .filter(|h| *h > 0)
        .ok_or_else(bad)
}

/// The wire expiry: none when neither option was given.
fn expiry(expires_in: Option<u32>, no_expiry: bool) -> Option<Option<u32>> {
    if no_expiry {
        Some(None)
    } else {
        expires_in.map(Some)
    }
}

#[derive(Subcommand)]
pub enum InviteCommand {
    /// Create an invitation; its code is shown once.
    Create {
        /// Send the code to this address when the server has a mailer.
        #[arg(long)]
        email: Option<String>,
        /// Days the code works, 1 to 90; the server's default is 7.
        #[arg(long)]
        days: Option<u32>,
        /// Also give a role in this personal repository, written owner/name (with --role).
        #[arg(long, requires = "role", conflicts_with = "org")]
        repo: Option<String>,
        /// Also make the person a member of this organization with --role (owner or member).
        #[arg(long, requires = "role")]
        org: Option<String>,
        /// The role in the repository or organization.
        #[arg(long)]
        role: Option<String>,
    },
    /// List invitations, newest first; never their codes.
    List,
    /// Revoke an unused invitation by its id.
    Revoke { id: String },
}

#[derive(Subcommand)]
pub enum AdminUserCommand {
    /// List accounts, oldest first.
    List {
        /// Only this state: pending_verification, pending_approval, active or disabled.
        #[arg(long)]
        status: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// Add an account with a one-time password the person must change at first sign-in.
    Add {
        name: String,
        /// Read the password from one line of standard input instead of prompting.
        #[arg(long)]
        password_stdin: bool,
    },
    /// Send a fresh confirmation link to an account still waiting on its email address.
    ResendConfirmation { user: String },
    /// Approve an account that waits for approval.
    Approve { user: String },
    /// Disable an account: it cannot sign in and its tokens and keys stop working.
    Disable {
        user: String,
        /// Shown to administrators, not to the account holder.
        #[arg(long)]
        reason: Option<String>,
    },
    /// Enable a disabled account.
    Enable { user: String },
    /// Delete a disabled account after the recovery window, or with --now at once. The reason goes in the audit log.
    Delete {
        user: String,
        /// Delete at once instead of after the recovery window.
        #[arg(long)]
        now: bool,
        #[arg(long)]
        reason: String,
    },
}

#[derive(Subcommand)]
pub enum ServiceCredentialCommand {
    /// Create a credential. Its secret is shown once.
    Create {
        name: String,
        /// Comma-separated scopes: manage_accounts, manage_organizations, manage_limits, manage_webhooks, manage_freeze, delete_accounts.
        #[arg(long, value_delimiter = ',', required = true)]
        scopes: Vec<String>,
        /// Refuse the credential from this instant on (RFC 3339, for example 2027-01-01T00:00:00Z).
        #[arg(long)]
        expires_at: Option<chrono::DateTime<chrono::Utc>>,
        /// Comma-separated addresses or CIDR blocks the credential may be used from; default any.
        #[arg(long, value_delimiter = ',')]
        allow_from: Vec<String>,
        /// Requests per minute this credential may make; default the server's limit.
        #[arg(long)]
        rate_limit: Option<u32>,
    },
    /// List credentials, revoked ones included.
    List,
    /// Revoke a credential by name; its name is never reused.
    Revoke { name: String },
}

#[derive(Subcommand)]
pub enum AdminRepoCommand {
    /// Refuse every read and write of the repository; it keeps every byte.
    Disable {
        /// owner/name
        repo: String,
        /// Shown to everyone who can see the repository.
        #[arg(long)]
        reason: String,
    },
    /// Refuse every write of the repository; reads and releasing locks continue.
    ReadOnly {
        /// owner/name
        repo: String,
        /// Shown to everyone who can see the repository.
        #[arg(long)]
        reason: String,
    },
    /// Lift a restriction.
    Enable {
        /// owner/name
        repo: String,
    },
    /// Show whether the repository is restricted.
    Restriction {
        /// owner/name
        repo: String,
    },
}

#[derive(Subcommand)]
pub enum AdminOrgCommand {
    /// Create an organization whose first owner is an existing active user.
    Create {
        name: String,
        #[arg(long)]
        owner: String,
    },
    /// Delete an organization that owns no repositories. Its audit log is kept.
    Delete {
        name: String,
        /// Skip the typed confirmation.
        #[arg(long)]
        yes: bool,
    },
}

pub struct SetupArgs {
    pub username: String,
    pub setup_token: Option<String>,
    pub email: Option<String>,
    pub server_name: Option<String>,
    pub public_url: Option<String>,
    pub registration: Option<String>,
    pub password_stdin: bool,
}

/// Runs first-run setup; it needs no sign-in and does not sign the new administrator in.
pub fn setup(api: &Api, args: SetupArgs, interactive: bool) -> Result<()> {
    let status: api::SetupStatus = api.send(api.anonymous(Method::GET, "/v1/setup"))?.json()?;
    if status.initialised {
        bail!("{} is already set up", api.base);
    }
    let token = match args.setup_token {
        Some(t) => t,
        None if interactive && !args.password_stdin => {
            credentials::read_password("Setup token: ", false)?
        }
        None => bail!("pass the setup token with --setup-token or PYN_SETUP_TOKEN"),
    };
    let password = credentials::read_new_password(args.password_stdin)?;
    let body = api::SetupRequest {
        token,
        username: args.username,
        password,
        email: args.email,
        server_name: args.server_name,
        public_url: args.public_url,
        registration: args.registration.unwrap_or(status.registration),
        access_mode: None,
    };
    let done: api::SetupCompleted = api
        .send(api.anonymous(Method::POST, "/v1/setup").json(&body))?
        .json()?;
    println!(
        "{} is set up with {} as its first administrator; sign in with `pyn login {}`",
        api.base, done.user, done.user
    );
    eprintln!(
        "next: sign in and make a second administrator with `pyn admin grant <user>`, so one lost account does not need host recovery"
    );
    Ok(())
}

fn registration(api: &Api, mode: Option<String>) -> Result<()> {
    let info: api::RegistrationInfo = match mode {
        Some(registration) => api.send_sensitive(
            api.request(Method::PUT, "/v1/admin/registration")
                .json(&api::ServerRegistration { registration }),
        )?,
        None => api.send(api.request(Method::GET, "/v1/admin/registration"))?,
    }
    .json()?;
    println!("registration: {}", info.registration);
    let on = |set| if set { "on" } else { "off" };
    println!("email verification: {}", on(info.email_verification));
    println!("administrator approval: {}", on(info.approval));
    if info.registration != "open" {
        println!("the two protections apply once registration is open");
    } else if !info.email_verification && !info.approval {
        eprintln!(
            "warning: anyone who can reach this server can create an account that works at once"
        );
    }
    Ok(())
}

pub fn run(api: &Api, cmd: AdminCommand) -> Result<()> {
    match cmd {
        AdminCommand::User(cmd) => user(api, cmd),
        AdminCommand::Registration { mode } => registration(api, mode),
        AdminCommand::Grant { user } => {
            let who: api::AccountInfo = api
                .send_sensitive(
                    api.request(Method::PUT, route("/v1/admin/users/{}/admin", &[&user])),
                )?
                .json()?;
            println!("{} is a server administrator", who.user);
            Ok(())
        }
        AdminCommand::Revoke { user } => {
            let who: api::AccountInfo = api
                .send_sensitive(
                    api.request(Method::DELETE, route("/v1/admin/users/{}/admin", &[&user])),
                )?
                .json()?;
            println!("{} is not a server administrator", who.user);
            Ok(())
        }
        AdminCommand::AccessSession(cmd) => crate::access_session::run(api, cmd),
        AdminCommand::ServiceCredential(cmd) => service_credential(api, cmd),
        AdminCommand::Org(cmd) => org(api, cmd),
        AdminCommand::Freeze { owner, reason } => crate::freeze::freeze(api, &owner, reason),
        AdminCommand::Unfreeze { owner } => crate::freeze::unfreeze(api, &owner),
        AdminCommand::Frozen { owner } => crate::freeze::show(api, &owner),
        AdminCommand::Repo(cmd) => crate::freeze::repo(api, cmd),
        AdminCommand::Limits(cmd) => crate::limits::run(api, cmd),
        AdminCommand::Webhook(cmd) => crate::webhook::run(api, cmd, crate::webhook::Scope::Server),
        AdminCommand::Invite(cmd) => invite(api, cmd),
        AdminCommand::Announcement(cmd) => announcement(api, cmd),
    }
}

fn announcement(api: &Api, cmd: AnnouncementCommand) -> Result<()> {
    match cmd {
        AnnouncementCommand::Add {
            title,
            link,
            body,
            body_file,
            expires_in,
            no_expiry,
        } => {
            let req = api::CreateAnnouncementRequest {
                title,
                body: crate::pr::text(body, body_file)?,
                link,
                expires_in_hours: expiry(expires_in, no_expiry),
            };
            let made: api::Announcement = api
                .send(
                    api.request(Method::POST, "/v1/admin/announcements")
                        .json(&req),
                )?
                .json()?;
            println!("announcement {} published, {}", made.id, expires(&made));
        }
        AnnouncementCommand::Update {
            id,
            title,
            link,
            body,
            body_file,
            expires_in,
            no_expiry,
        } => {
            let req = api::UpdateAnnouncementRequest {
                title,
                body: crate::pr::text(body, body_file)?.map(Some),
                link: link.map(Some),
                expires_in_hours: expiry(expires_in, no_expiry),
            };
            let updated: api::Announcement = api
                .send(
                    api.request(Method::PATCH, route("/v1/admin/announcements/{}", &[&id]))
                        .json(&req),
                )?
                .json()?;
            println!("announcement {id} updated, {}", expires(&updated));
        }
        AnnouncementCommand::Show { id } => {
            let a: api::Announcement = api
                .send(api.get(route("/v1/announcements/{}", &[&id])))?
                .json()?;
            println!("{}", a.title);
            println!(
                "posted {} by {}, {}",
                time::local(a.created_at),
                a.created_by,
                expires(&a)
            );
            if let Some(link) = &a.link {
                println!("{link}");
            }
            if let Some(body) = &a.body {
                println!("\n{body}");
            }
        }
        AnnouncementCommand::List { limit, all } => {
            let route = if all {
                "/v1/admin/announcements"
            } else {
                "/v1/announcements"
            };
            let page: api::AnnouncementPage = api
                .send(api.get(route).query(&[("limit", limit)]))?
                .json()?;
            let rows: Vec<Vec<String>> = page
                .announcements
                .into_iter()
                .map(|a| {
                    vec![
                        a.id.to_string(),
                        time::local(a.created_at),
                        expiry_cell(&a),
                        a.created_by,
                        a.link.unwrap_or_else(|| "-".into()),
                        a.title,
                    ]
                })
                .collect();
            table::show(
                &["ID", "POSTED", "EXPIRES", "BY", "LINK", "TITLE"],
                &rows,
                "no announcements",
            );
        }
        AnnouncementCommand::Remove { id } => {
            api.send(api.request(Method::DELETE, route("/v1/admin/announcements/{}", &[&id])))?;
            println!("removed announcement {id}");
        }
    }
    Ok(())
}

fn expiry_cell(a: &api::Announcement) -> String {
    match a.expires_at {
        _ if a.expired => "expired".into(),
        Some(at) => time::local(at),
        None => "never".into(),
    }
}

fn expires(a: &api::Announcement) -> String {
    match a.expires_at {
        _ if a.expired => "expired".into(),
        Some(at) => format!("expires {}", time::local(at)),
        None => "never expires".into(),
    }
}

fn invite(api: &Api, cmd: InviteCommand) -> Result<()> {
    match cmd {
        InviteCommand::Create {
            email,
            days,
            repo,
            org,
            role,
        } => {
            let grant = role.map(|role| api::ServerInvitationGrant {
                repository: repo,
                organization: org,
                role,
            });
            let body = api::CreateServerInvitationRequest {
                email,
                expires_in_days: days,
                grant,
            };
            let made: api::CreatedServerInvitation = api
                .send_sensitive(
                    api.request(Method::POST, "/v1/admin/invitations")
                        .json(&body),
                )?
                .json()?;
            println!("{}", made.code);
            let sent = if made.emailed {
                "emailed"
            } else {
                "not emailed"
            };
            eprintln!(
                "invitation {} created, expires {}, {sent}; this is the only time the code is shown",
                made.invitation.id,
                time::local(made.invitation.expires_at)
            );
        }
        InviteCommand::List => {
            let all: Vec<api::ServerInvitationInfo> =
                api.send(api.get("/v1/admin/invitations"))?.json()?;
            let rows: Vec<Vec<String>> = all
                .into_iter()
                .map(|i| {
                    let grant = i.grant.map_or("-".to_string(), |g| {
                        let target = g.repository.or(g.organization).unwrap_or_default();
                        format!("{}@{target}", g.role)
                    });
                    vec![
                        format!("{:?}", i.status).to_lowercase(),
                        time::local(i.expires_at),
                        i.created_by,
                        i.email.unwrap_or_else(|| "-".into()),
                        grant,
                        i.id,
                    ]
                })
                .collect();
            table::show(
                &["STATE", "EXPIRES", "BY", "EMAIL", "GRANT", "ID"],
                &rows,
                "no invitations",
            );
        }
        InviteCommand::Revoke { id } => {
            api.send(api.request(Method::DELETE, route("/v1/admin/invitations/{}", &[&id])))?;
            println!("revoked {id}");
        }
    }
    Ok(())
}

fn user(api: &Api, cmd: AdminUserCommand) -> Result<()> {
    match cmd {
        AdminUserCommand::List { status, limit } => {
            let mut req = api.get("/v1/admin/users").query(&[("limit", limit)]);
            if let Some(s) = &status {
                req = req.query(&[("status", s)]);
            }
            let accounts: Vec<api::AccountInfo> = api.send(req)?.json()?;
            let rows: Vec<Vec<String>> = accounts
                .into_iter()
                .map(|a| {
                    vec![
                        a.status,
                        if a.admin { "admin" } else { "-" }.to_string(),
                        time::local(a.created_at),
                        a.email.unwrap_or_else(|| "-".into()),
                        a.user,
                    ]
                })
                .collect();
            table::show(
                &["STATUS", "ROLE", "CREATED", "EMAIL", "USER"],
                &rows,
                "no accounts",
            );
        }
        AdminUserCommand::Add {
            name,
            password_stdin,
        } => {
            let password = credentials::read_new_password(password_stdin)?;
            let body = api::AddAccountRequest {
                username: name,
                password,
            };
            let added: api::AccountInfo = api
                .send(api.request(Method::POST, "/v1/admin/users").json(&body))?
                .json()?;
            println!(
                "added {}; the password is one-time and must be changed at first sign-in",
                added.user
            );
        }
        AdminUserCommand::ResendConfirmation { user } => {
            api.send(api.request(
                Method::POST,
                route("/v1/admin/users/{}/resend-confirmation", &[&user]),
            ))?;
            println!("confirmation sent to {user}");
        }
        AdminUserCommand::Approve { user } => {
            let who = account_action(api, &user, "approve", None)?;
            println!("approved {}", who.user);
        }
        AdminUserCommand::Disable { user, reason } => {
            let body = api::DisableAccountRequest { reason };
            let who = account_action(api, &user, "disable", Some(&body))?;
            println!("disabled {}", who.user);
        }
        AdminUserCommand::Enable { user } => {
            let who = account_action(api, &user, "enable", None)?;
            println!("enabled {}", who.user);
        }
        AdminUserCommand::Delete { user, now, reason } => {
            let body = api::AdminDeleteAccountRequest {
                reason,
                immediately: now,
            };
            let done: api::AdminDeleteAccountResult = api
                .send(
                    api.request(Method::POST, route("/v1/admin/users/{}/delete", &[&user]))
                        .json(&body),
                )?
                .json()?;
            match done.purge_at {
                Some(at) if !done.deleted => println!(
                    "{} is scheduled for deletion on {}; `pyn admin user enable {}` cancels it",
                    done.user,
                    time::local(at),
                    done.user
                ),
                _ => println!("deleted {}", done.user),
            }
        }
    }
    Ok(())
}

fn account_action(
    api: &Api,
    user: &str,
    action: &str,
    body: Option<&api::DisableAccountRequest>,
) -> Result<api::AccountInfo> {
    let mut req = api.request(
        Method::POST,
        route("/v1/admin/users/{}/{}", &[&user, &action]),
    );
    if let Some(b) = body {
        req = req.json(b);
    }
    api.send(req)?.json()
}

fn service_credential(api: &Api, cmd: ServiceCredentialCommand) -> Result<()> {
    match cmd {
        ServiceCredentialCommand::Create {
            name,
            scopes,
            expires_at,
            allow_from,
            rate_limit,
        } => {
            let body = api::CreateServiceCredentialRequest {
                name,
                scopes,
                expires_at,
                allowed_sources: allow_from,
                rate_limit_per_minute: rate_limit,
            };
            let made: api::CreatedServiceCredential = api
                .send_sensitive(
                    api.request(Method::POST, "/v1/admin/service-credentials")
                        .json(&body),
                )?
                .json()?;
            println!("{}", made.secret);
            eprintln!(
                "service credential {} created; this is the only time the secret is shown",
                made.info.name
            );
        }
        ServiceCredentialCommand::List => {
            let all: Vec<api::ServiceCredentialInfo> =
                api.send(api.get("/v1/admin/service-credentials"))?.json()?;
            let rows: Vec<Vec<String>> = all
                .into_iter()
                .map(|c| {
                    let state = if c.revoked_at.is_some() {
                        "revoked"
                    } else if c.expires_at.is_some_and(|t| t <= chrono::Utc::now()) {
                        "expired"
                    } else {
                        "active"
                    };
                    vec![
                        state.to_string(),
                        time::local(c.created_at),
                        c.last_used_at.map_or("never".to_string(), time::local),
                        c.last_used_from.unwrap_or_else(|| "-".to_string()),
                        c.created_by,
                        c.scopes.join(","),
                        c.name,
                    ]
                })
                .collect();
            table::show(
                &[
                    "STATE",
                    "CREATED",
                    "LAST USED",
                    "FROM",
                    "BY",
                    "SCOPES",
                    "NAME",
                ],
                &rows,
                "no service credentials",
            );
        }
        ServiceCredentialCommand::Revoke { name } => {
            api.send_sensitive(api.request(
                Method::DELETE,
                route("/v1/admin/service-credentials/{}", &[&name]),
            ))?;
            println!("revoked {name}");
        }
    }
    Ok(())
}

fn org(api: &Api, cmd: AdminOrgCommand) -> Result<()> {
    match cmd {
        AdminOrgCommand::Create { name, owner } => {
            let body = api::AdminCreateOrgRequest { name, owner };
            let made: api::OrgInfo = api
                .send(api.request(Method::POST, "/v1/admin/orgs").json(&body))?
                .json()?;
            println!(
                "created organization {} with {} as its owner",
                made.name, body.owner
            );
        }
        AdminOrgCommand::Delete { name, yes } => {
            if !yes {
                eprintln!(
                    "This removes the organization {name} and its memberships. It must own no repositories. Its audit log is kept."
                );
                eprint!("Type the organization name to confirm: ");
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                if answer.trim() != name {
                    bail!("not confirmed");
                }
            }
            api.send(api.request(Method::DELETE, route("/v1/admin/orgs/{owner}", &[&name])))?;
            println!("deleted organization {name}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_expiry_is_hours_or_days() {
        assert_eq!(hours("12h"), Ok(12));
        assert_eq!(hours("3d"), Ok(72));
        for bad in ["", "3", "0h", "-1d", "1w", "h", "4294967295d"] {
            assert!(hours(bad).is_err(), "{bad}");
        }
        assert_eq!(expiry(None, false), None);
        assert_eq!(expiry(Some(5), false), Some(Some(5)));
        assert_eq!(expiry(None, true), Some(None));
    }
}
