//! `pyn doctor`: checks the setup and says what to fix. It changes nothing, and its output never holds a secret.

use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};
use pyn_proto as api;
use reqwest::Url;
use serde::Serialize;
use serde_json::json;

use crate::approvals::NotApproved;
use crate::client::{Api, ApiError, HttpError};
use crate::http_transport::{HttpTransport, Unreachable};
use crate::local_store::LocalStore;
use crate::sanitize;
use crate::transport::{Method, within};
use crate::userconfig::{self, DEFAULT_SERVER};
use crate::workspace::{self, Settings, Workspace};
use crate::{
    account, address, approvals, credentials, git_home, json_out, plaintext, standalone, time,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The longest one request may take, so a silent server does not hang the check.
const REQUEST_LIMIT: Duration = Duration::from_secs(30);
/// A sign-in that ends within this is warned about.
const EXPIRY_WARNING_HOURS: i64 = 24;
/// The server's own default lead for an expiring lease, for one that does not report it.
const LOCK_LEAD_MINUTES: u32 = 30;

/// What the command line and environment gave.
pub struct Given {
    pub server: Option<String>,
    pub server_typed: bool,
    pub repo: Option<String>,
    pub repo_typed: bool,
    pub token: Option<String>,
    pub user: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Ok,
    Warning,
    Problem,
    Skipped,
}

#[derive(Debug, Serialize)]
struct Check {
    id: &'static str,
    status: Status,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fix: Option<String>,
}

#[derive(Debug, Serialize)]
struct Server {
    url: String,
    source: &'static str,
    version: Option<String>,
}

#[derive(Debug, Serialize)]
struct Account {
    user: Option<String>,
    source: &'static str,
    expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize)]
struct Repository {
    name: String,
    source: &'static str,
}

#[derive(Debug, Serialize)]
struct Report {
    ok: bool,
    pyn_version: &'static str,
    platform: String,
    server: Option<Server>,
    account: Option<Account>,
    repo: Option<Repository>,
    checks: Vec<Check>,
    #[serde(skip)]
    address: Address,
}

/// The server address as given and its path, kept out of text from the server or an error.
#[derive(Debug, Default)]
struct Address {
    raw: String,
    shown: String,
    path: Option<String>,
}

impl Address {
    fn of(base: &str) -> Self {
        let url = target(base);
        // The path before the API route, which a server or proxy may echo.
        let path = url.as_ref().and_then(|u| {
            let path = u.path().strip_suffix("/v1/capabilities")?;
            (path.len() >= 4).then(|| path.to_string())
        });
        Self {
            raw: base.to_string(),
            shown: url.map_or_else(|| NOT_SHOWN.to_string(), |u| shown(&u)),
            path,
        }
    }
}

/// Newlines go too: a server's text could forge a line, or split a secret past the search for it.
fn flat(text: &str) -> String {
    sanitize::text(text).replace(['\n', '\r', '\t'], "")
}

impl Report {
    fn add(&mut self, id: &'static str, status: Status, message: impl Into<String>) {
        self.checks.push(Check {
            id,
            status,
            message: message.into(),
            fix: None,
        });
    }

    fn fix(
        &mut self,
        id: &'static str,
        status: Status,
        message: impl Into<String>,
        fix: impl Into<String>,
    ) {
        self.add(id, status, message);
        if let Some(last) = self.checks.last_mut() {
            last.fix = Some(fix.into());
        }
    }

    fn skip(&mut self, ids: &[&'static str], why: &str) {
        for id in ids {
            self.add(id, Status::Skipped, why);
        }
    }

    /// Text from the server or an error, without the address and its path.
    fn foreign(&self, text: &str) -> String {
        let Address { raw, shown, path } = &self.address;
        let mut out = flat(text);
        if !raw.is_empty() && raw != shown {
            out = out.replace(raw, shown);
        }
        if let Some(path) = path {
            out = out.replace(path, "[redacted]");
        }
        out
    }

    /// Takes every control character, token and address credential out of every text.
    fn scrub(&mut self, secrets: &[String]) {
        let clean = |text: &mut String| {
            let mut out = pyn_gittransport::redact_text(&flat(text));
            for secret in secrets {
                out = out.replace(secret.as_str(), "[redacted]");
            }
            *text = out;
        };
        let maybe = |text: &mut Option<String>| {
            if let Some(t) = text {
                clean(t);
            }
        };
        for check in &mut self.checks {
            clean(&mut check.message);
            maybe(&mut check.fix);
        }
        if let Some(server) = &mut self.server {
            clean(&mut server.url);
            maybe(&mut server.version);
        }
        if let Some(account) = &mut self.account {
            maybe(&mut account.user);
        }
        if let Some(repo) = &mut self.repo {
            clean(&mut repo.name);
        }
    }

    fn print(&self) {
        if json_out::on() {
            json_out::print(json!(self));
            return;
        }
        println!("pyn {} ({})", self.pyn_version, self.platform);
        if let Some(s) = &self.server {
            let version = s.version.as_deref().filter(|v| !v.is_empty());
            let version = version.map_or(String::new(), |v| format!(", version {v}"));
            println!("server:     {} (from {}){version}", s.url, s.source);
        }
        if let Some(a) = &self.account {
            let user = a.user.as_deref().unwrap_or("unknown");
            println!("account:    {user} ({})", a.source);
        }
        if let Some(r) = &self.repo {
            println!("repository: {} (from {})", r.name, r.source);
        }
        println!();
        for c in &self.checks {
            let status = match c.status {
                Status::Ok => "ok",
                Status::Warning => "warning",
                Status::Problem => "problem",
                Status::Skipped => "skipped",
            };
            println!("{status:<8} {:<11} {}", c.id, c.message);
            if let Some(fix) = &c.fix {
                println!("{:<21}fix: {fix}", "");
            }
        }
        let count = |s| self.checks.iter().filter(|c| c.status == s).count();
        println!(
            "\n{} problem(s), {} warning(s)",
            count(Status::Problem),
            count(Status::Warning)
        );
    }
}

/// The home directory written as `~`, so a pasted report does not name the person.
fn tidy(path: &Path) -> String {
    let home = crate::platform::home_dir().filter(|h| h.parent().is_some());
    match home.and_then(|h| path.strip_prefix(h).ok().map(Path::to_path_buf)) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

const NOT_SHOWN: &str = "(not shown)";

/// The URL requests to `base` go to; `None` when nothing may be sent there.
fn target(base: &str) -> Option<Url> {
    // A backslash is read as `/`, so what follows it could be a password sent on to the host before it.
    if base.contains('\\') || address::normalize_server(base).is_err() {
        return None;
    }
    let url = Url::parse(&format!("{base}/v1/capabilities")).ok()?;
    let plain = url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    plain.then_some(url)
}

/// Scheme, host and port: all of an address that is ever printed.
fn shown(url: &Url) -> String {
    url.origin().ascii_serialization()
}

/// Whether `name` is `owner/name` with nothing of an address in it.
fn usable_repo(name: &str) -> bool {
    !name.contains(['@', ':', '?', '#']) && address::split_repo(name).is_ok()
}

/// Every part of the credentials that must not be printed.
fn secrets(given: &Given, token: Option<&str>) -> Vec<String> {
    let mut all: Vec<String> = [token, given.token.as_deref()]
        .into_iter()
        .flatten()
        .map(String::from)
        .chain(std::env::var("PYN_TOKEN").ok())
        .collect();
    let parts: Vec<String> = all
        .iter()
        .filter_map(|t| t.strip_prefix("pyn_")?.split_once('_'))
        .map(|(_, secret)| secret.to_string())
        .collect();
    all.extend(parts);
    all.retain(|s| s.len() >= 4);
    all.sort_by_key(|s| std::cmp::Reverse(s.len()));
    all
}

struct Folder {
    ws: Option<Workspace>,
    local: Settings,
    /// A repository `pyn init` made that has no server.
    alone: bool,
    /// Other commands refuse to run here, so which server the folder means cannot be told.
    refused: bool,
}

fn folder(report: &mut Report, cwd: &Path) -> Folder {
    let mut found = Folder {
        ws: None,
        local: Settings::default(),
        alone: false,
        refused: false,
    };
    match git_home::detect(cwd) {
        Ok(None) => {}
        Ok(Some(_)) => {
            report.add(
                "workspace",
                Status::Ok,
                "a git repository, not a pyn workspace",
            );
            return found;
        }
        Err(_) => {
            found.refused = true;
            report.fix(
                "workspace",
                Status::Problem,
                "the git repository here cannot be opened",
                "run `pyn status` to see why",
            );
            return found;
        }
    }
    let Some(ws) = Workspace::discover(cwd) else {
        report.add("workspace", Status::Ok, "not inside a pyn workspace");
        return found;
    };
    let root = tidy(&ws.root);
    if let Some(why) = ws.link_problem() {
        // The settings and store found from here are not the repository's.
        found.refused = true;
        report.fix(
            "workspace",
            Status::Problem,
            format!("{root}: {}", one_line(&why)),
            "run `pyn worktree repair`",
        );
        return found;
    }
    found.refused = standalone::check_opening(&ws, LocalStore::opens).is_err();
    let mut problems = Vec::new();
    match Settings::load(&ws.config_path()) {
        Ok(settings) => found.local = settings,
        Err(_) => {
            problems.push((
                "the workspace settings cannot be read".into(),
                format!("correct {}", tidy(&ws.config_path())),
            ));
        }
    }
    let marked = standalone::marked_at(&ws).unwrap_or(false);
    found.alone = marked && found.local.repo.is_none();
    if let Err(e) = ws.load_state() {
        // The first message only: the causes can quote the file.
        problems.push((one_line(&e.to_string()), "follow the message above".into()));
    }
    let store_on = found.local.local_store_on() || (found.local.local_store.is_none() && marked);
    if store_on && ws.store_path().join("HEAD").is_file() && !LocalStore::opens(&ws) {
        let store = tidy(&ws.store_path());
        problems.push((
            format!("the local store in {store} cannot be opened"),
            "run `pyn status` to see why; keep the folder, it may hold unpublished commits".into(),
        ));
    }
    if found.refused && problems.is_empty() {
        problems.push((
            "other commands refuse to run in this workspace".into(),
            "run `pyn status` to see why".into(),
        ));
    }
    if problems.is_empty() {
        let kind = match found.alone {
            true => "a local repository with no server",
            false => "a workspace of a server repository",
        };
        report.add("workspace", Status::Ok, format!("{root} is {kind}"));
    }
    for (message, fix) in problems {
        report.fix(
            "workspace",
            Status::Problem,
            format!("{root}: {message}"),
            fix,
        );
    }
    found.ws = Some(ws);
    found
}

fn check_approvals(report: &mut Report, folder: &Folder, fallback: Option<&str>) {
    if folder.refused {
        report.skip(
            &["approvals"],
            "cannot be told until the workspace is fixed",
        );
        return;
    }
    let Some(ws) = folder.ws.as_ref() else {
        report.skip(&["approvals"], "no workspace");
        return;
    };
    let pending = approvals::pending(ws, fallback);
    if pending.is_empty() {
        report.add(
            "approvals",
            Status::Ok,
            "nothing in this folder waits for approval",
        );
        return;
    }
    report.fix(
        "approvals",
        Status::Warning,
        format!(
            "{} setting(s) of this folder are not approved and are not used",
            pending.len()
        ),
        "if you trust this folder, run `pyn config trust`",
    );
}

/// Runs every check and prints the report; the result is whether no problem was found.
pub fn run(given: Given, cwd: &Path) -> Result<bool> {
    let mut report = Report {
        ok: false,
        pyn_version: VERSION,
        platform: format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
        server: None,
        account: None,
        repo: None,
        checks: Vec::new(),
        address: Address::default(),
    };
    let mut no_file = false;
    // Unreadable user settings may name another server than the default, so no token may go to that.
    let mut settings_unknown = false;
    let yours = match userconfig::path() {
        Ok(path) => match Settings::load(&path) {
            Ok(settings) => {
                no_file = !path.exists();
                report.add(
                    "settings",
                    Status::Ok,
                    "your user settings are read correctly",
                );
                settings
            }
            Err(_) => {
                settings_unknown = true;
                report.fix(
                    "settings",
                    Status::Problem,
                    "your user settings cannot be read",
                    format!("correct {} or move it away", tidy(&path)),
                );
                Settings::default()
            }
        },
        Err(e) => {
            settings_unknown = true;
            report.fix(
                "settings",
                Status::Problem,
                e.to_string(),
                "set HOME or PYN_CONFIG_DIR",
            );
            Settings::default()
        }
    };
    let mut folder = folder(&mut report, cwd);
    // As other commands: a repository named in one with no server leaves the folder's settings out.
    let apart = folder.alone && given.repo_typed;
    if apart {
        folder.local = Settings::default();
    }
    let ws = folder.ws.as_ref().filter(|_| !apart);
    let held = ws.map(Workspace::held).unwrap_or_default();

    // As every other command: the folder's server counts only when nothing else names one.
    let (folder_server, unapproved) = match held.server() {
        _ if given.server.is_some() => (None, false),
        Ok(server) => (server, false),
        Err(not) => (Some(not.item.value), true),
    };
    let source = match &given.server {
        Some(_) if given.server_typed => "--server",
        Some(_) => "PYN_SERVER",
        None if folder_server.is_some() => "the workspace settings",
        None if yours.server.is_some() => "your user settings",
        None => "the default",
    };
    let server = workspace::resolve(
        given.server.clone(),
        folder_server.as_ref(),
        yours.server.as_ref(),
        Some(DEFAULT_SERVER),
    )
    .unwrap_or_default();
    let base = server.trim_end_matches('/').to_string();
    // As the first run of every other command, which asks for one instead of taking the default.
    let unset =
        no_file && given.server.is_none() && folder_server.is_none() && yours.server.is_none();
    report.address = Address::of(&base);
    let fallback = (!settings_unknown && !unset).then_some(base.as_str());
    check_approvals(&mut report, &folder, fallback);

    let repo = if let Some(r) = &given.repo {
        let source = if given.repo_typed {
            "--repo"
        } else {
            "PYN_REPO"
        };
        Some((r.clone(), source))
    } else if folder.alone {
        None
    } else if let Some(r) = &folder.local.repo {
        Some((r.clone(), "the workspace settings"))
    } else {
        yours.repo.clone().map(|r| (r, "your user settings"))
    };
    let repo = repo.map(|(r, source)| (address::stored_repo(&r), source));
    let bad_repo = repo.as_ref().is_some_and(|(r, _)| !usable_repo(r));
    let repo = repo.map(|(r, source)| match bad_repo {
        true => ("(not shown: not owner/name)".to_string(), source),
        false => (r, source),
    });

    const ONLINE: [&str; 6] = [
        "server",
        "version",
        "sign_in",
        "repository",
        "policy",
        "locks",
    ];
    let mut token = None;
    if settings_unknown {
        report.skip(
            &ONLINE,
            "the server cannot be told until your user settings are read",
        );
    } else if folder.refused {
        report.skip(
            &ONLINE,
            "nothing is sent until the workspace problem is fixed",
        );
    } else if folder.alone && given.server.is_none() && !given.repo_typed {
        report.skip(&ONLINE, "this repository has no server");
    } else if unset {
        report.fix(
            "server",
            Status::Problem,
            "no server is set",
            "pass --server, set PYN_SERVER, run `pyn config set --global server <url>`, or run `pyn config init` in a terminal",
        );
        report.skip(ONLINE.get(1..).unwrap_or_default(), "no server is set");
    } else {
        let target = target(&base);
        report.server = Some(Server {
            url: target.as_ref().map_or_else(|| NOT_SHOWN.to_string(), shown),
            source,
            version: None,
        });
        report.repo = repo.as_ref().map(|(name, source)| Repository {
            name: name.clone(),
            source,
        });
        if unapproved {
            report.fix(
                "server",
                Status::Problem,
                "this folder names a server you have not approved, so nothing was sent to it",
                "if you trust it, run `pyn config trust`",
            );
            report.skip(
                ONLINE.get(1..).unwrap_or_default(),
                "the server is not used",
            );
        } else if target.is_none() {
            report.fix(
                "server",
                Status::Problem,
                "the server address is not an http:// or https:// address pyn can use, so nothing was sent to it",
                "give it as http://host[:port] or https://host[:port], with no user name, password, query or fragment",
            );
            report.skip(
                ONLINE.get(1..).unwrap_or_default(),
                "the server is not used",
            );
        } else {
            let token_source = match &given.token {
                Some(_) => "--token or PYN_TOKEN",
                None => "saved sign-in",
            };
            let saved_user = match credentials::token_for(given.token.clone(), &base) {
                Ok(found) => {
                    token = found;
                    credentials::load(&base).ok().flatten().map(|e| e.user)
                }
                Err(e) => {
                    report.fix(
                        "sign_in",
                        Status::Problem,
                        report.foreign(&e.to_string()),
                        "fix the file named above, or sign in again",
                    );
                    None
                }
            };
            let dev_user = given
                .user
                .clone()
                .or_else(|| folder.local.user.clone())
                .or_else(|| yours.user.clone());
            report.account = match (&token, &dev_user) {
                (Some(_), _) => Some(Account {
                    user: saved_user.filter(|_| given.token.is_none()),
                    source: token_source,
                    expires_at: None,
                }),
                (None, Some(user)) => Some(Account {
                    user: Some(user.clone()),
                    source: "development identity",
                    expires_at: None,
                }),
                (None, None) => None,
            };
            let api = HttpTransport::new(base.clone()).map(|transport| Api {
                transport: Box::new(transport),
                base: base.clone(),
                token: token.clone(),
                user: dev_user,
                repo: repo.map(|(r, _)| r).filter(|_| !bad_repo),
                branch: None,
                follows_upstream: false,
                on_git: false,
                part_size: crate::transfer::DEFAULT_PART_SIZE,
            });
            match api {
                Ok(api) => {
                    // The server's own words, printed as they come.
                    account::hush_moved();
                    online(&mut report, &api, folder.local.local_store_on(), bad_repo);
                }
                Err(e) => {
                    report.fix(
                        "server",
                        Status::Problem,
                        report.foreign(&e.to_string()),
                        "correct the setting named above",
                    );
                    report.skip(ONLINE.get(1..).unwrap_or_default(), "no connection");
                }
            }
        }
    }
    report.ok = report.checks.iter().all(|c| c.status != Status::Problem);
    report.scrub(&secrets(&given, token.as_deref()));
    report.print();
    Ok(report.ok)
}

/// One line for a failed request, never an error's own text where that can carry the address.
fn why(e: &anyhow::Error) -> String {
    if let Some(u) = e.downcast_ref::<Unreachable>() {
        let old_tls = e.chain().any(pyn_tls::version_refused);
        return match u.offline {
            Some(cause) => format!("cannot connect to the server: {cause}"),
            None if old_tls => "the server offers no TLS 1.3, which pyn requires".into(),
            None => "cannot connect to the server".into(),
        };
    }
    if let Some(a) = e.downcast_ref::<ApiError>() {
        return a.to_string();
    }
    if let Some(h) = e.downcast_ref::<HttpError>() {
        return format!("the server returned status {}", h.status);
    }
    if e.downcast_ref::<plaintext::Refused>().is_some() {
        return "plain http to another machine is not allowed, as it is unencrypted".into();
    }
    if e.downcast_ref::<NotApproved>().is_some() {
        return "this folder's setting for the server is not approved; see `pyn config trust`"
            .into();
    }
    "the request failed or its answer could not be read".into()
}

/// A local message of several lines as one, before control characters are dropped.
fn one_line(message: &str) -> String {
    message.replace('\n', "; ")
}

fn status_of(e: &anyhow::Error) -> Option<u16> {
    let api = e.downcast_ref::<ApiError>().map(|a| a.status);
    api.or_else(|| e.downcast_ref::<HttpError>().map(|h| h.status))
}

fn get<T: serde::de::DeserializeOwned>(api: &Api, call: crate::transport::Call) -> Result<T> {
    within(REQUEST_LIMIT, || api.send(call)?.json())
}

fn online(report: &mut Report, api: &Api, local_store: bool, bad_repo: bool) {
    let call = api.anonymous(Method::GET, "/v1/capabilities");
    let caps: Option<api::ServerCapabilities> = match get(api, call) {
        Ok(caps) => Some(caps),
        Err(e) if status_of(&e) == Some(404) => None,
        Err(e) => {
            report.fix(
                "server",
                Status::Problem,
                report.foreign(&why(&e)),
                "check the address and that the server is running",
            );
            let failed = report.checks.iter().any(|c| c.id == "sign_in");
            for id in ["version", "sign_in", "repository", "policy", "locks"] {
                if !(failed && id == "sign_in") {
                    report.skip(&[id], "the server did not answer");
                }
            }
            return;
        }
    };
    if credentials::is_cleartext_remote(&api.base) && plaintext::allowed(&api.base).unwrap_or(false)
    {
        report.fix(
            "server",
            Status::Warning,
            "reachable, but without TLS: tokens and content travel unencrypted",
            "use an https:// address",
        );
    } else {
        report.add("server", Status::Ok, "reachable");
    }
    version(report, caps.as_ref(), local_store);
    let signed_in = sign_in(report, api);
    if !signed_in {
        report.skip(&["repository", "policy", "locks"], "not signed in");
        return;
    }
    if bad_repo {
        report.fix(
            "repository",
            Status::Problem,
            "the repository named here is not owner/name",
            "correct --repo, PYN_REPO or the `repo` setting",
        );
        report.skip(&["policy"], "the repository cannot be read");
    } else {
        repository(report, api);
    }
    locks(report, api);
}

fn number(version: &str) -> Option<(u32, u32, u32)> {
    let mut parts = version
        .split(['.', '-', '+'])
        .map(|p| p.parse::<u32>().ok());
    let mut next = || parts.next().flatten();
    Some((next()?, next()?, next()?))
}

fn version(report: &mut Report, caps: Option<&api::ServerCapabilities>, local_store: bool) {
    let theirs = caps.map_or("", |c| c.version.as_str());
    let said = report.foreign(theirs);
    if let Some(server) = &mut report.server {
        server.version = Some(said.clone()).filter(|v| !v.is_empty());
    }
    if local_store && !caps.is_some_and(|c| c.local_commits) {
        report.fix(
            "version",
            Status::Problem,
            "the server is too old for the local commits this workspace keeps",
            "upgrade the server",
        );
        return;
    }
    let (Some(server), Some(mine)) = (number(theirs), number(VERSION)) else {
        report.fix(
            "version",
            Status::Warning,
            format!("pyn {VERSION}; the server does not say its version"),
            "upgrade the server",
        );
        return;
    };
    let message = format!("pyn {VERSION}, server {said}");
    match mine.cmp(&server) {
        std::cmp::Ordering::Equal => report.add("version", Status::Ok, message),
        std::cmp::Ordering::Less => report.fix(
            "version",
            Status::Warning,
            format!("{message}: pyn is older than the server, and some commands may fail"),
            format!("upgrade pyn to {said}"),
        ),
        std::cmp::Ordering::Greater => report.fix(
            "version",
            Status::Warning,
            format!("{message}: the server is older than pyn, and some commands may be refused"),
            "upgrade the server",
        ),
    }
}

/// Whether the server accepted the credential.
fn sign_in(report: &mut Report, api: &Api) -> bool {
    let failed = report.checks.iter().any(|c| c.id == "sign_in");
    let user = report.account.as_ref().and_then(|a| a.user.clone());
    let login = format!("`pyn login {}`", user.as_deref().unwrap_or("<user>"));
    if api.token.is_none() && api.user.is_none() {
        if !failed {
            report.fix("sign_in", Status::Problem, "not signed in", login);
        }
        return false;
    }
    let given = report
        .account
        .as_ref()
        .is_some_and(|a| a.source == "--token or PYN_TOKEN");
    let me: api::Account = match get(api, api.get("/v1/me")) {
        Ok(me) => me,
        Err(e) => {
            let fix = match given {
                true => "replace the token given by --token or PYN_TOKEN".to_string(),
                false => format!("sign in again with {login}"),
            };
            let message = match status_of(&e) {
                Some(401) => format!(
                    "the server does not accept the sign-in or token (expired or revoked): {}",
                    report.foreign(&why(&e))
                ),
                _ => report.foreign(&why(&e)),
            };
            report.fix("sign_in", Status::Problem, message, fix);
            return false;
        }
    };
    let expires = expiry(api, &me);
    let name = report.foreign(&me.user);
    if let Some(account) = &mut report.account {
        account.user = Some(name.clone());
        account.expires_at = expires.flatten();
    }
    let who = format!("signed in as {name}");
    if me.password_change_required {
        report.fix(
            "sign_in",
            Status::Problem,
            format!("{who}, but the password must be changed"),
            "run `pyn password`",
        );
        return false;
    }
    let renew = match given {
        true => "make a new token and replace it".to_string(),
        false => format!("sign in again with `pyn login {name}`"),
    };
    match expires {
        Some(Some(at)) if at - Utc::now() < chrono::Duration::hours(EXPIRY_WARNING_HOURS) => {
            report.fix(
                "sign_in",
                Status::Warning,
                format!("{who}; it expires {}", time::local(at)),
                renew,
            );
        }
        Some(Some(at)) => report.add(
            "sign_in",
            Status::Ok,
            format!("{who}; it expires {}", time::local(at)),
        ),
        Some(None) => report.add("sign_in", Status::Ok, format!("{who}; it does not expire")),
        None => report.add("sign_in", Status::Ok, who),
    }
    if me.two_factor_required.is_some() {
        report.fix(
            "sign_in",
            Status::Warning,
            "the account must still set up a second factor",
            "set one up in the web app",
        );
    }
    true
}

/// When the credential ends: `Some(None)` for never, `None` when the server does not tell this kind of credential.
fn expiry(api: &Api, me: &api::Account) -> Option<Option<DateTime<Utc>>> {
    let credential = me.credential.as_ref()?;
    if let Some(agent) = &credential.agent {
        return Some(agent.expires_at);
    }
    if !credential.full_scope || credential.kind != api::CredentialKind::Token {
        return None;
    }
    let id = credentials::token_id(api.token.as_deref()?)?;
    let tokens: Vec<api::TokenInfo> = get(api, api.get("/v1/tokens")).ok()?;
    tokens
        .into_iter()
        .find(|t| t.id == id)
        .map(|t| t.expires_at)
}

/// The repository and the policy in force in it.
fn repository(report: &mut Report, api: &Api) {
    let Some(name) = api.repo.clone() else {
        report.skip(&["repository", "policy"], "no repository is named here");
        return;
    };
    let fix = "check the name (`pyn repo list`) and that your account has access";
    let me = api
        .repo_route("/me")
        .and_then(|route| get::<api::Me>(api, api.get(route)));
    match me {
        Ok(me) => report.add(
            "repository",
            Status::Ok,
            format!(
                "{name}: you may {}",
                report.foreign(&me.permissions.join(", "))
            ),
        ),
        Err(e) => {
            report.fix(
                "repository",
                Status::Problem,
                format!("{name}: {}", report.foreign(&why(&e))),
                fix,
            );
            report.skip(&["policy"], "the repository cannot be read");
            return;
        }
    }
    let policy = api
        .repo_route("/policy")
        .and_then(|route| get::<api::ActivePolicy>(api, api.get(route)));
    match policy {
        Ok(policy) => match policy.warning {
            Some(warning) => report.fix(
                "policy",
                Status::Problem,
                report.foreign(&warning),
                "commit a valid .pyn/pyn.toml to the default branch",
            ),
            None => report.add(
                "policy",
                Status::Ok,
                format!("readable, {} rule(s)", policy.rules.len()),
            ),
        },
        Err(e) => report.fix("policy", Status::Problem, report.foreign(&why(&e)), fix),
    }
}

/// Leases of the account that end within the server's lead, in any repository.
fn locks(report: &mut Report, api: &Api) {
    let lead = get::<api::MyLockSummary>(api, api.get("/v1/me/locks/summary"))
        .map_or(LOCK_LEAD_MINUTES, |s| s.expiring_lead_minutes);
    let held = within(REQUEST_LIMIT, || {
        api.all_pages(&api.get("/v1/me/locks"), "after", |p: api::MyLockPage| {
            (p.locks, p.next_after)
        })
    });
    let held: Vec<api::MyLock> = match held {
        Ok(held) => held,
        Err(e) => {
            report.fix(
                "locks",
                Status::Problem,
                report.foreign(&why(&e)),
                "run `pyn locks --mine` to see why",
            );
            return;
        }
    };
    let soon = Utc::now() + chrono::Duration::minutes(i64::from(lead));
    let ending: Vec<&api::MyLock> = held.iter().filter(|l| l.expires_at <= soon).collect();
    if ending.is_empty() {
        let message = format!(
            "{} lock(s) held, none ending within {lead} minutes",
            held.len()
        );
        report.add("locks", Status::Ok, message);
        return;
    }
    let listed: Vec<String> = ending
        .iter()
        .map(|l| {
            let at = time::local(l.expires_at);
            let [path, owner, name] = [&l.path, &l.owner, &l.name].map(|t| report.foreign(t));
            format!("{path} in {owner}/{name} ({at})")
        })
        .collect();
    report.fix(
        "locks",
        Status::Warning,
        format!("ending soon: {}", listed.join("; ")),
        "commit and push, or run `pyn lock --renew <path>` in that repository",
    );
}
