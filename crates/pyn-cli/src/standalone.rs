//! A repository `pyn init` starts with no server: the local store is the whole history, and nothing is sent or asked
//! anywhere until a server is connected.

use anyhow::{Context, Result, bail};
use pyn_git::{Config, ConfigFile};
use pyn_object::ObjectId;

use crate::branch;
use crate::client::Api;
use crate::local_store::{Files, LocalStore};
use crate::local_sync::Rejected;
use crate::snapshot::short;
use crate::transfer::DEFAULT_PART_SIZE;
use crate::transport::{Call, Method, Reply, Transport};
use crate::workspace::{Settings, Workspace};

const SECTION: &str = "pyn";
const KEY: &str = "standalone";

/// A command only a server can answer, in a repository that is not connected to one.
#[derive(Debug)]
pub struct NotConnected {
    command: String,
}

impl NotConnected {
    pub fn new(command: &str) -> Self {
        Self {
            command: command.to_string(),
        }
    }
}

impl std::fmt::Display for NotConnected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "`pyn {}` needs a pyn server, and this repository is not connected to one; connect it with \
             `pyn config set server <url>` and `pyn config set repo <owner/name>`",
            self.command
        )
    }
}

impl std::error::Error for NotConnected {}

/// Makes the new workspace a repository of its own: an empty store on an unborn branch.
pub fn start(ws: &Workspace, branch: &str) -> Result<()> {
    let path = LocalStore::create(ws, branch)?.config_file();
    let mut config = ConfigFile::lock(&path)?;
    config.set(SECTION, None, KEY, "true")?;
    config.save()?;
    branch::record(ws, branch)?;
    Settings {
        local_store: Some("true".into()),
        ..Settings::default()
    }
    .save(&ws.config_path())
}

/// Whether `config` is the store of a repository started with no server. Nothing else writes the mark, so a workspace
/// of a server never reads as one.
pub fn marked(config: &Config) -> bool {
    matches!(config.get_bool(&format!("{SECTION}.{KEY}")), Ok(Some(true)))
}

/// [`marked`] read from the store on disk, whatever the settings say.
pub fn marked_at(ws: &Workspace) -> Result<bool> {
    let store = ws.store_path();
    let path = store.join("config");
    if !path.exists() && !store.join("HEAD").exists() {
        return Ok(false);
    }
    crate::platform::refuse_linked_state(&path)?;
    let config = Config::read(&path).with_context(|| format!("reading {}", path.display()))?;
    Ok(marked(&config))
}

/// What to do about settings that cannot be read.
fn settings_advice(ws: &Workspace, alone: bool) -> String {
    let path = ws.config_path();
    let path = path.display();
    match alone {
        true => format!(
            "the workspace settings cannot be read; correct {path} or delete it, as a repository with no server works \
             without it"
        ),
        false => format!(
            "the workspace settings cannot be read; correct {path}, which holds the server's address, the repository \
             and the local store as `server = \"<url>\"`, `repo = \"<owner/name>\"` and `local_store = \"true\"`"
        ),
    }
}

/// Refuses a workspace whose settings do not parse or were cut short, and one with no server whose store is off or
/// cannot be read, so that it never passes for a workspace of the user's server.
pub fn check(ws: &Workspace) -> Result<()> {
    let path = ws.config_path();
    let alone = marked_at(ws)?;
    let settings = Settings::load(&path).with_context(|| settings_advice(ws, alone))?;
    let cut_short = std::fs::read_to_string(&path).is_ok_and(|text| text.trim().is_empty());
    if cut_short && !alone && ws.store_path().join("HEAD").is_file() {
        bail!("{}: the file is empty", settings_advice(ws, alone));
    }
    if settings.repo.is_some() || !alone {
        return Ok(());
    }
    if settings.local_store.is_some() && !settings.local_store_on() {
        bail!(
            "{} turns `local_store` off, but this repository has no server and the store holds the only copy of its \
             history; remove that line",
            path.display()
        );
    }
    if LocalStore::open(ws).is_none() {
        bail!(
            "the store in {} cannot be opened, and it holds the only copy of this repository's history",
            ws.store_path().display()
        );
    }
    Ok(())
}

/// How to get what only the server that was connected has.
pub const ASK_AGAIN: &str = "it was never downloaded from the server; connect it again with `pyn config set repo <owner/name>`";

/// Refuses files whose content a disconnected store never got from its server, before any of them is written.
pub fn require_content(store: &LocalStore, files: &Files) -> Result<()> {
    if !store.standalone() || store.remote_heads()?.is_empty() {
        return Ok(());
    }
    for (path, entry) in files {
        if !store.has(&entry.id)? {
            bail!(
                "the content of {} is not in the local store; {ASK_AGAIN}; nothing was changed",
                String::from_utf8_lossy(path)
            );
        }
    }
    Ok(())
}

/// Refuses to take the server away from a workspace that cannot do without it: a clone, or a repository that has
/// exchanged commits with the server and so holds only a part of their content.
pub fn check_removable(ws: &Workspace) -> Result<()> {
    if !marked_at(ws)? {
        bail!(
            "this is a workspace of a server repository, so `repo` cannot be removed; name another one with \
             `pyn config set repo <owner/name>`"
        );
    }
    match LocalStore::open(ws) {
        Some(store) if !store.remote_heads()?.is_empty() => bail!(
            "this repository has commits from its server and may not hold the content of all of them, so it cannot \
             go back to working without one; nothing was changed"
        ),
        _ => Ok(()),
    }
}

/// Adds the way back to a push the server refused while it has nothing of this repository yet.
pub fn name_way_back(ws: &Workspace, err: anyhow::Error) -> anyhow::Error {
    let refused = match err.downcast::<Rejected>() {
        Ok(refused) => refused,
        Err(other) => return other,
    };
    match check_removable(ws) {
        Ok(()) => Rejected(format!(
            "{refused}\nhint: To go on without a server, run `pyn config unset repo`."
        ))
        .into(),
        Err(_) => refused.into(),
    }
}

/// Refuses to name a server repository for a history it cannot take: a first push with a merge in it.
pub fn check_publishable(ws: &Workspace) -> Result<()> {
    let Some(store) = LocalStore::open(ws).filter(|_| marked_at(ws).unwrap_or(false)) else {
        return Ok(());
    };
    if !store.on_server()?.is_empty() {
        return Ok(());
    }
    let here = branch::name(Some(ws));
    if let Some(id) = first_merge(&store, store.tip(&here)?)? {
        bail!(
            "commit {} on '{here}' is a merge, and a server does not take a first push that holds one yet, so this \
             history cannot be published; nothing was changed",
            short(&id.to_hex())
        );
    }
    for (name, tip) in store.heads()? {
        if first_merge(&store, Some(tip))?.is_some() {
            eprintln!(
                "warning: branch '{name}' holds a merge, so it cannot be the first one pushed; push '{here}' first"
            );
        }
    }
    Ok(())
}

fn first_merge(store: &LocalStore, tip: Option<ObjectId>) -> Result<Option<ObjectId>> {
    for id in store.ancestors(tip)? {
        if store.repo().commit(&id)?.parents.len() > 1 {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

/// Whether the workspace has no server: started without one, and no repository named since.
pub fn is(ws: &Workspace) -> bool {
    LocalStore::open(ws).is_some_and(|s| s.standalone())
}

/// The connection of a repository with no server: no lock exists and no branch is on a server; anything else fails.
pub fn api() -> Api {
    Api {
        transport: Box::new(NoServer),
        base: String::new(),
        token: None,
        user: None,
        repo: Some("local/repository".into()),
        branch: None,
        follows_upstream: false,
        on_git: false,
        part_size: DEFAULT_PART_SIZE,
    }
}

struct NoServer;

impl Transport for NoServer {
    fn send(&self, call: Call) -> Result<Reply> {
        let reading = call.method == Method::GET;
        let (status, body) = if reading && call.path().ends_with("/locks") {
            (200, r#"{"locks":[],"next_after":null}"#)
        } else if reading && call.path().contains("/branches/") {
            (404, r#"{"code":"branch_not_found","message":"no server"}"#)
        } else {
            let command = crate::first_subcommand().unwrap_or_default();
            return Err(NotConnected::new(&command).into());
        };
        Ok(Reply::new(
            status,
            vec![("content-type".into(), "application/json".into())],
            Box::new(body.as_bytes()),
        ))
    }
}
