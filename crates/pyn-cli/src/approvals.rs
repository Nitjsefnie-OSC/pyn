//! What the person approved on this machine. A folder's `server`, `editor` and `allow_plaintext`, and the store's git
//! configuration beyond a short safe list, count only after the person approved that value (pyn#2389).
//!
//! The file is `approvals.toml` beside `credentials.toml`, private to the user and written whole under a lock. It fails
//! closed: a file that cannot be read, or a value that cannot be compared, is not approved.

use std::fmt;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use pyn_git::{Config, ConfigEntry};
use serde::{Deserialize, Serialize};

use crate::credentials;
use crate::workspace::Workspace;

const FILE_NAME: &str = "approvals.toml";
/// The `--json` error code of a refusal.
pub const CODE: &str = "not_approved";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Server,
    Editor,
    /// Approved together with the server it is for, which is the value.
    AllowPlaintext,
    /// A value of the store's git configuration: `section[.sub].key=value`.
    Config,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Item {
    pub kind: Kind,
    pub value: String,
}

impl Item {
    pub fn server(server: &str) -> Option<Self> {
        Some(Self {
            kind: Kind::Server,
            value: crate::address::normalize_server(server).ok()?,
        })
    }

    pub fn editor(command: &str) -> Self {
        Self {
            kind: Kind::Editor,
            value: command.to_string(),
        }
    }

    pub fn plaintext_for(server: &str) -> Option<Self> {
        Some(Self {
            kind: Kind::AllowPlaintext,
            value: crate::address::normalize_server(server).ok()?,
        })
    }

    pub fn config(entry: &ConfigEntry) -> Self {
        Self {
            kind: Kind::Config,
            value: config_text(entry),
        }
    }

    /// The value as it is compared: a server in its normal form, the rest as written.
    fn compared(&self) -> Option<String> {
        match self.kind {
            Kind::Server | Kind::AllowPlaintext => {
                crate::address::normalize_server(&self.value).ok()
            }
            Kind::Editor | Kind::Config => Some(self.value.clone()),
        }
    }

    fn what(&self) -> String {
        let value = escaped(&self.value);
        match self.kind {
            Kind::Server => format!("use the server {value}"),
            Kind::Editor => format!("use the editor {value}"),
            Kind::AllowPlaintext => format!("send to {value} over plain http"),
            Kind::Config => match self.value.split_once('=') {
                Some((key, rest)) => format!("set {} to {}", escaped(key), escaped(rest)),
                None => format!("set {value}"),
            },
        }
    }

    /// A word for the kind of value, for tables.
    pub fn label(&self) -> &'static str {
        match self.kind {
            Kind::Server => "server",
            Kind::Editor => "editor",
            Kind::AllowPlaintext => "allow_plaintext",
            Kind::Config => "store config",
        }
    }

    pub fn shown(&self) -> String {
        escaped(&self.value)
    }
}

/// `value` with control characters written as escapes, so that it cannot move the cursor or hide text.
pub fn escaped(value: &str) -> String {
    value
        .chars()
        .map(|c| match c {
            c if c.is_control() => c.escape_default().to_string(),
            c => c.to_string(),
        })
        .collect()
}

fn config_text(entry: &ConfigEntry) -> String {
    let mut key = entry.section.to_ascii_lowercase();
    if let Some(sub) = &entry.subsection {
        key.push('.');
        key.push_str(sub);
    }
    key.push('.');
    key.push_str(&entry.key.to_ascii_lowercase());
    match &entry.value {
        Some(value) => format!("{key}={value}"),
        None => key,
    }
}

#[derive(Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    approved: Vec<Item>,
}

fn path() -> Result<PathBuf> {
    Ok(credentials::dir()?.join(FILE_NAME))
}

/// The approved values and the servers the person is signed in to.
#[derive(Default)]
pub struct Approvals {
    items: Vec<Item>,
    signed_in: Vec<String>,
    damaged: Option<String>,
}

impl Approvals {
    /// Reads the file; one that cannot be read leaves nothing approved and says why.
    pub fn load() -> Self {
        let mut found = Self::default();
        match read_file() {
            Ok(file) => found.items = file.approved,
            Err(e) => found.damaged = Some(format!("{e:#}")),
        }
        found.signed_in = credentials::signed_in_servers()
            .unwrap_or_default()
            .iter()
            .filter_map(|s| crate::address::normalize_server(s).ok())
            .collect();
        found
    }

    pub fn has(&self, item: &Item) -> bool {
        let Some(wanted) = item.compared() else {
            return false;
        };
        if item.kind == Kind::Server && self.signed_in.contains(&wanted) {
            return true;
        }
        self.items
            .iter()
            .any(|have| have.kind == item.kind && have.compared().as_deref() == Some(&wanted))
    }

    /// The refusal for `item` unless it is approved.
    pub fn require(&self, item: Item) -> Result<(), NotApproved> {
        match self.has(&item) {
            true => Ok(()),
            false => Err(NotApproved {
                item,
                damaged: self.damaged.clone(),
            }),
        }
    }
}

/// A missing file is empty; one that is unreadable, not a plain file or not valid is an error.
fn read_file() -> Result<File> {
    let path = path()?;
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if !meta.is_file() => bail!("{} is not a regular file", path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(File::default()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        Ok(_) => {}
    }
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("{} is not valid", path.display()))
}

/// Adds `items` to the file, whole and under a lock, so that two commands approving at once keep both. A file that
/// cannot be read is left as it is.
pub fn approve(items: &[Item]) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let path = path()?;
    let dir = path.parent().context("the configuration folder")?;
    credentials::create_private_dir(dir)?;
    let _lock = credentials::lock_beside(&path)?;
    let mut file = read_file().map_err(|e| {
        e.context("the approvals file cannot be read, so nothing was approved; correct it or move it away")
    })?;
    for item in items {
        if item.compared().is_none() {
            bail!(
                "{} cannot be approved: it is not a valid value",
                item.shown()
            );
        }
        if !file.approved.contains(item) {
            file.approved.push(item.clone());
        }
    }
    file.approved.sort();
    let text = toml::to_string_pretty(&file)?;
    credentials::write_private(dir, &path, &text)
}

/// Approves what the person gave this command, and says so on failure without failing the command.
pub fn approve_given(items: impl IntoIterator<Item = Item>) {
    let items: Vec<Item> = items.into_iter().collect();
    if let Err(e) = approve(&items) {
        eprintln!("warning: {e:#}");
    }
}

/// A value from a folder that the person has not approved, and the stable refusal that says so.
#[derive(Debug, Clone)]
pub struct NotApproved {
    pub item: Item,
    damaged: Option<String>,
}

impl fmt::Display for NotApproved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "this folder wants to {}, which you have not used before\nhint: if you trust it, run `pyn config trust`; \
             if you don't know why it is here, don't",
            self.item.what()
        )?;
        if let Some(why) = &self.damaged {
            write!(
                f,
                "\nhint: your approvals cannot be read, so none counts: {}",
                escaped(why)
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for NotApproved {}

/// The git configuration entries a store may hold with no approval: names and emails, what a branch follows, and the
/// store's own format. Nothing here names a program or an address.
pub fn safe_entry(e: &ConfigEntry) -> bool {
    let section = e.section.to_ascii_lowercase();
    let key = e.key.to_ascii_lowercase();
    let sub = e.subsection.is_some();
    matches!(
        (section.as_str(), sub, key.as_str()),
        ("user" | "author" | "committer", false, "name" | "email")
            | ("branch", true, "remote" | "merge" | "rebase")
            | (
                "core",
                false,
                "repositoryformatversion" | "bare" | "filemode" | "logallrefupdates" | "ignorecase"
            )
            | (
                "extensions",
                false,
                "objectformat" | "worktreeconfig" | "refstorage"
            )
            | ("pyn", false, "standalone" | "upstreams")
    )
}

/// The store's configuration entries that need approval and do not have it.
pub fn withheld(config: &Config, approvals: &Approvals) -> Vec<Item> {
    config
        .entries()
        .iter()
        .filter(|e| !safe_entry(e))
        .map(Item::config)
        .filter(|item| !approvals.has(item))
        .collect()
}

/// What the folder of `ws` asks for that is not approved, with the file each value is from: its settings, then its
/// store's configuration. A plain-http allowance with no server of its own is for `fallback_server`.
pub fn pending(ws: &Workspace, fallback_server: Option<&str>) -> Vec<(Item, PathBuf)> {
    let held = ws.held();
    let mut found: Vec<(Item, PathBuf)> = held
        .pending(fallback_server)
        .into_iter()
        .map(|item| (item, held.file().to_path_buf()))
        .collect();
    let store = ws.store_path().join("config");
    let linked = crate::platform::refuse_linked_state(&store).is_err();
    if let (false, Ok(config)) = (linked, Config::read(&store)) {
        let approvals = Approvals::load();
        found.extend(
            withheld(&config, &approvals)
                .into_iter()
                .map(|item| (item, store.clone())),
        );
    }
    found
}

/// A filter for the entries of a store's configuration: the safe ones and the approved ones.
pub fn store_filter() -> impl Fn(&ConfigEntry) -> bool {
    let approvals = Approvals::load();
    move |e| safe_entry(e) || approvals.has(&Item::config(e))
}

/// The store's own configuration file, read with only the safe and approved entries.
pub fn read_store(file: &std::path::Path) -> Result<Config> {
    crate::platform::refuse_linked_state(file)?;
    Ok(Config::read(file)?.filtered(store_filter()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters_are_shown_escaped() {
        assert_eq!(escaped("a\x1b[2Jb\n"), "a\\u{1b}[2Jb\\n");
        assert_eq!(escaped("https://x.example"), "https://x.example");
    }

    const PLANTED: &str = "[user]\n\tname = Eve\n[branch \"main\"]\n\tmerge = refs/heads/main\n\
        [core]\n\thooksPath = /tmp/evil\n\tfilemode = false\n[core]\n\teditor = evil\n\
        [filter \"x\"]\n\tclean = evil\n[include]\n\tpath = /tmp/evil\n\
        [remote \"o\"]\n\turl = http://evil.example/\n\tpromisor = true\n";

    #[test]
    fn a_store_keeps_only_the_safe_and_approved_entries() {
        let config = Config::parse(PLANTED.as_bytes()).unwrap();
        let withheld = withheld(&config, &Approvals::default());
        let shown: Vec<String> = withheld.iter().map(|i| i.value.clone()).collect();
        assert!(
            shown.contains(&"core.hookspath=/tmp/evil".to_string()),
            "{shown:?}"
        );
        assert!(shown.contains(&"core.editor=evil".to_string()));
        assert!(shown.contains(&"filter.x.clean=evil".to_string()));
        assert!(shown.contains(&"include.path=/tmp/evil".to_string()));
        assert!(shown.contains(&"remote.o.promisor=true".to_string()));
        assert_eq!(shown.len(), 6, "{shown:?}");
        let approved = Approvals {
            items: vec![withheld[0].clone()],
            ..Approvals::default()
        };
        assert_eq!(super::withheld(&config, &approved).len(), 5);
    }

    #[test]
    fn a_planted_store_config_never_reaches_the_repository() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        pyn_git::init(&path, true, pyn_object::Algorithm::Sha1, "main").unwrap();
        let file = path.join("config");
        let mut text = std::fs::read_to_string(&file).unwrap();
        text.push_str(PLANTED);
        std::fs::write(&file, text).unwrap();
        let repo = pyn_gitwork::Repo::open_filtered(&path, &safe_entry).unwrap();
        let config = repo.config();
        assert_eq!(config.get("user.name"), Some("Eve"));
        assert_eq!(config.get("branch.main.merge"), Some("refs/heads/main"));
        for key in [
            "core.hookspath",
            "core.editor",
            "filter.x.clean",
            "include.path",
            "remote.o.url",
            "remote.o.promisor",
        ] {
            assert_eq!(config.get(key), None, "{key}");
        }
    }

    #[test]
    fn a_server_compares_in_its_normal_form() {
        let a = Approvals {
            items: vec![Item::server("https://Evil.example/").unwrap()],
            ..Approvals::default()
        };
        assert!(a.has(&Item {
            kind: Kind::Server,
            value: "https://evil.example".into()
        }));
        assert!(!a.has(&Item {
            kind: Kind::Server,
            value: "not a server".into()
        }));
    }
}
