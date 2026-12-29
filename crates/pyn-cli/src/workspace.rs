//! A workspace is a directory with a `.pyn/` folder: shared files directly in it, and everything local to this
//! machine (settings, which revision each file is at, caches) in `.pyn/local_only/`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use pyn_gitwork::{Ignore, Level, parse_rules};
use pyn_object::Kind;
use pyn_proto as api;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::approvals::{self, Approvals, Item, NotApproved};

pub const DIR: &str = ".pyn";
pub const LOCAL_ONLY: &str = "local_only";
/// The file in a linked work tree's `local_only` that names its folder in the registry, as git's `.git` file does.
pub const LINK: &str = "worktree";
const STATE_VERSION: u32 = 3;
/// The first version whose hashes are blob ids.
const BLOB_ID_VERSION: u32 = 2;
const STATE_END: &str = "# end\n";

/// The server and repository a first push to a pending remote goes to, for that run only: nothing is written (#2275).
static CONNECTING: std::sync::OnceLock<Connecting> = std::sync::OnceLock::new();

struct Connecting {
    config: PathBuf,
    server: String,
    repo: String,
}

/// Settings that can be set per workspace or per user.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub server: Option<String>,
    pub user: Option<String>,
    /// The repository as `owner/name`.
    pub repo: Option<String>,
    /// `true` keeps a partial local store of the history (provisional).
    pub local_store: Option<String>,
    /// The editor command for messages and todo lists, such as `code --wait`.
    pub editor: Option<String>,
    /// The author and committer email of local-store commits, instead of the account's commit email.
    pub email: Option<String>,
    /// The most bytes one upload request carries, such as `32MiB`.
    pub upload_part_size: Option<String>,
    /// `true` allows a server on another machine to be reached over plain `http`.
    pub allow_plaintext: Option<String>,
}

pub const SETTING_KEYS: [&str; 8] = [
    "server",
    "user",
    "repo",
    "local_store",
    "editor",
    "email",
    "upload_part_size",
    "allow_plaintext",
];

impl Settings {
    pub fn load(path: &Path) -> Result<Self> {
        crate::platform::refuse_linked_state(path)?;
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let mut settings: Self =
                    toml::from_str(&text).with_context(|| format!("reading {}", path.display()))?;
                settings.repo = settings.repo.filter(|r| !r.trim().is_empty());
                Ok(settings)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        crate::platform::write_whole(path, toml::to_string_pretty(self)?.as_bytes())
            .with_context(|| format!("writing {}", path.display()))
    }

    pub fn local_store_on(&self) -> bool {
        self.local_store.as_deref() == Some("true")
    }

    pub fn get(&self, key: &str) -> Result<Option<&String>> {
        match key {
            "server" => Ok(self.server.as_ref()),
            "user" => Ok(self.user.as_ref()),
            "repo" => Ok(self.repo.as_ref()),
            "local_store" => Ok(self.local_store.as_ref()),
            "editor" => Ok(self.editor.as_ref()),
            "email" => Ok(self.email.as_ref()),
            "upload_part_size" => Ok(self.upload_part_size.as_ref()),
            "allow_plaintext" => Ok(self.allow_plaintext.as_ref()),
            other => bail!(
                "unknown setting {other:?}; the settings are {}",
                SETTING_KEYS.join(", ")
            ),
        }
    }

    /// Removes a setting; whether it had a value.
    pub fn unset(&mut self, key: &str) -> Result<bool> {
        let had = self.get(key)?.is_some();
        match key {
            "server" => self.server = None,
            "user" => self.user = None,
            "repo" => self.repo = None,
            "local_store" => self.local_store = None,
            "editor" => self.editor = None,
            "email" => self.email = None,
            "upload_part_size" => self.upload_part_size = None,
            _ => self.allow_plaintext = None,
        }
        Ok(had)
    }

    pub fn set(&mut self, key: &str, value: String) -> Result<()> {
        match key {
            "server" => self.server = Some(crate::address::normalize_server(&value)?),
            "user" => self.user = Some(value),
            "repo" => {
                crate::address::split_repo(&value)?;
                self.repo = Some(crate::address::stored_repo(&value));
            }
            "local_store" => {
                if value != "true" && value != "false" {
                    bail!("local_store is true or false, not {value:?}");
                }
                self.local_store = Some(value);
            }
            "editor" => self.editor = Some(value),
            "email" => {
                if value.contains(['<', '>', '\n', '\0']) || !value.contains('@') {
                    bail!("email is an address such as you@example.org, not {value:?}");
                }
                self.email = Some(value.trim().to_string());
            }
            "upload_part_size" => {
                crate::transfer::parse_part_size(&value)?;
                self.upload_part_size = Some(value);
            }
            "allow_plaintext" => {
                if value != "true" && value != "false" {
                    bail!("allow_plaintext is true or false, not {value:?}");
                }
                self.allow_plaintext = Some(value);
            }
            other => bail!(
                "unknown setting {other:?}; the settings are {}",
                SETTING_KEYS.join(", ")
            ),
        }
        Ok(())
    }
}

/// The settings of a folder that act without approval.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Local {
    pub user: Option<String>,
    pub repo: Option<String>,
    pub local_store: Option<String>,
    pub email: Option<String>,
    pub upload_part_size: Option<String>,
}

impl Local {
    pub fn local_store_on(&self) -> bool {
        self.local_store.as_deref() == Some("true")
    }
}

/// What a folder's `config.toml` asks for that counts only after the person approved it: each value can be had only
/// through the check, or listed as not yet approved.
#[derive(Debug, Clone, Default)]
pub struct Held {
    server: Option<String>,
    typed_server: bool,
    editor: Option<String>,
    allow_plaintext: Option<String>,
    file: PathBuf,
}

impl Held {
    /// The file the values are from.
    pub fn file(&self) -> &Path {
        &self.file
    }

    /// The folder's server, or the refusal when it is not approved.
    pub fn server(&self) -> Result<Option<String>, NotApproved> {
        let Some(value) = &self.server else {
            return Ok(None);
        };
        if self.typed_server {
            return Ok(Some(value.clone()));
        }
        let item = Item {
            kind: approvals::Kind::Server,
            value: value.clone(),
        };
        Approvals::load()
            .require(item)
            .map(|()| Some(value.clone()))
    }

    /// The folder's server when it is approved, else none.
    pub fn approved_server(&self) -> Option<String> {
        self.server().ok().flatten()
    }

    /// The folder's editor, or the refusal when it is not approved.
    pub fn editor(&self) -> Result<Option<String>, NotApproved> {
        let Some(value) = self.editor.as_ref().filter(|e| !e.is_empty()) else {
            return Ok(None);
        };
        Approvals::load()
            .require(Item::editor(value))
            .map(|()| Some(value.clone()))
    }

    /// What the folder says about plain `http` to `server`: `Some(true)` only when that is approved for it.
    pub fn plaintext(&self, server: &str) -> Result<Option<bool>, NotApproved> {
        let Some(value) = &self.allow_plaintext else {
            return Ok(None);
        };
        if value != "true" {
            return Ok(Some(false));
        }
        let item = Item {
            kind: approvals::Kind::AllowPlaintext,
            value: server.to_string(),
        };
        Approvals::load().require(item).map(|()| Some(true))
    }

    /// The values not approved, as `trust` approves them. A plain-http allowance is for the folder's server, else for
    /// `fallback_server`.
    pub fn pending(&self, fallback_server: Option<&str>) -> Vec<Item> {
        let approvals = Approvals::load();
        let mut items = Vec::new();
        if let Some(server) = &self.server {
            items.push(Item {
                kind: approvals::Kind::Server,
                value: server.clone(),
            });
        }
        if let Some(editor) = self.editor.as_ref().filter(|e| !e.is_empty()) {
            items.push(Item::editor(editor));
        }
        if self.allow_plaintext.as_deref() == Some("true")
            && let Some(server) = self.server.as_deref().or(fallback_server)
        {
            items.push(Item {
                kind: approvals::Kind::AllowPlaintext,
                value: server.to_string(),
            });
        }
        items.retain(|item| !approvals.has(item));
        items
    }
}

/// What the workspace knows about a file it has downloaded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileState {
    /// None for a version of a shared path, which has no number; 0 for one the server has not given a revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    /// Git blob id of the content at that revision, to tell whether the local copy changed.
    pub hash: String,
    /// Set for a state recorded before blob ids, whose `hash` is the SHA-256 of the bare content, until it is next updated.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub legacy: bool,
    /// `shared` or `exclusive`, as the server last said.
    pub mode: String,
    /// Git's file mode of the content at that revision.
    #[serde(default)]
    pub file_mode: api::FileMode,
    /// Absent until a commit records it, and in state files written before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<BaseCommit>,
    /// The `hash` of a copy taken while the path was exclusive, kept when the path turns shared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusive_hash: Option<String>,
}

/// A commit that holds the content `hash` at this path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseCommit {
    pub commit: String,
    pub hash: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StateFile {
    /// 2 once hashes are blob ids, 3 once `exclusive_hash` is kept; absent in older files.
    #[serde(default)]
    version: u32,
    #[serde(default)]
    files: BTreeMap<String, FileState>,
}

/// An empty file is one that was cut short, as even a record of no files says its version.
fn parse_state(text: &str) -> Result<StateFile> {
    if text.trim().is_empty() {
        bail!("the file is empty");
    }
    Ok(toml::from_str(text)?)
}

#[derive(Debug, Clone)]
pub struct Workspace {
    pub root: PathBuf,
    pub dir: PathBuf,
}

/// The folder a pointer file (`gitdir: <path>`) names. Pyn writes it in full; any other was not written by it.
fn link_of(pointer: &Path) -> Option<PathBuf> {
    crate::git_home::worktrees::pointer_target(pointer).filter(|p| p.is_absolute())
}

/// The store a registry folder belongs to, by its `commondir` file.
fn common_of(admin: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(admin.join("commondir")).ok()?;
    let joined = admin.join(text.trim());
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    Some(out)
}

/// The git blob id of `bytes` as the server computes it.
pub fn hash_of(bytes: &[u8]) -> String {
    hex::encode(pyn_object::hash_object_sha256(Kind::Blob, bytes))
}

impl FileState {
    /// Records the server's mode without re-taking the content.
    pub fn set_mode(&mut self, mode: &str) {
        if self.mode == "exclusive" && mode != "exclusive" {
            self.exclusive_hash = Some(self.hash.clone());
        }
        self.mode = mode.to_string();
    }

    /// Whether the recorded content was taken while the path was exclusive.
    pub fn taken_exclusive(&self) -> bool {
        self.mode == "exclusive" || self.exclusive_hash.as_ref() == Some(&self.hash)
    }

    /// Whether the file on disk, with this mode and content, differs from what this state recorded.
    pub fn changed(&self, file_mode: api::FileMode, bytes: &[u8]) -> bool {
        !self.matches(bytes) || crate::localfile::mode_differs(self.file_mode, file_mode)
    }

    /// Whether a write of this copy names its base by commit: it is shared or has no number (decision #2646).
    pub fn based_on_commit(&self) -> bool {
        !self.legacy && (self.mode == "shared" || self.revision.is_none())
    }

    /// The commit such a write names as its base, while it matches the content.
    pub fn write_base(&self) -> Option<String> {
        self.base_commit().filter(|_| self.based_on_commit())
    }

    /// The recorded commit that holds the content, whatever the mode.
    pub fn base_commit(&self) -> Option<String> {
        let base = self.base.as_ref().filter(|b| b.hash == self.hash)?;
        Some(base.commit.clone())
    }

    /// Whether `bytes` are the content this state recorded.
    pub fn matches(&self, bytes: &[u8]) -> bool {
        if self.legacy {
            hex::encode(Sha256::digest(bytes)) == self.hash
        } else {
            hash_of(bytes) == self.hash
        }
    }
}

impl Workspace {
    /// `PYN_DIR` names the `.pyn` folder directly; otherwise the nearest one above `start`.
    pub fn discover(start: &Path) -> Option<Self> {
        if let Ok(dir) = std::env::var("PYN_DIR") {
            let dir = PathBuf::from(dir);
            let root = dir.parent()?.to_path_buf();
            return dir.is_dir().then_some(Self { root, dir });
        }
        start.ancestors().find_map(|p| {
            let dir = p.join(DIR);
            (dir.is_dir() && dir.join(LOCAL_ONLY).is_dir()).then(|| Self {
                root: p.to_path_buf(),
                dir,
            })
        })
    }

    pub fn create(root: &Path) -> Result<Self> {
        let dir = std::env::var("PYN_DIR").map_or_else(|_| root.join(DIR), PathBuf::from);
        for sub in ["state", "cache"] {
            let path = dir.join(LOCAL_ONLY).join(sub);
            std::fs::create_dir_all(&path)
                .with_context(|| format!("creating {}", path.display()))?;
        }
        Ok(Self {
            root: root.to_path_buf(),
            dir,
        })
    }

    /// The registry folder of a linked work tree (`store/worktrees/<name>/`), read from its pointer file.
    pub fn link(&self) -> Option<PathBuf> {
        link_of(&self.dir.join(LOCAL_ONLY).join(LINK))
    }

    /// The `local_only` folder the work trees of one repository share: the main workspace's.
    pub fn shared_local(&self) -> PathBuf {
        match self.link().and_then(|admin| common_of(&admin)) {
            Some(store) => store.parent().map_or(store.clone(), Path::to_path_buf),
            None => self.dir.join(LOCAL_ONLY),
        }
    }

    /// The folder that holds this work tree's `HEAD`: the store itself, or its registry folder for a linked one.
    pub fn head_dir(&self) -> PathBuf {
        self.link().unwrap_or_else(|| self.store_path())
    }

    /// Why a linked work tree cannot reach its repository, if it cannot.
    pub fn link_problem(&self) -> Option<String> {
        let pointer = self.dir.join(LOCAL_ONLY).join(LINK);
        let admin = match link_of(&pointer) {
            Some(admin) => admin,
            None if std::fs::symlink_metadata(&pointer).is_err() => return None,
            None => {
                return Some(format!(
                    "{} does not name the repository of this linked work tree; run `pyn worktree repair` from the main \
                     workspace",
                    pointer.display()
                ));
            }
        };
        if !common_of(&admin).is_some_and(|store| {
            store.join("HEAD").is_file() && admin.parent() == Some(&store.join("worktrees"))
        }) {
            return Some(format!(
                "this is a linked work tree whose repository is not at {}; if the main workspace was moved, run \
                 `pyn worktree repair {}` from it, and if it is gone, this folder only holds files",
                admin.display(),
                self.root.display()
            ));
        }
        let home = crate::work_trees::home_of(&admin)?;
        (!crate::work_trees::same_folder(&home.root, &self.root)).then(|| {
            format!(
                "this folder is a copy of the work tree at {}, and both would share one `HEAD`; make a work tree of its \
                 own with `pyn worktree add`",
                home.root.display()
            )
        })
    }

    /// Whether `folder`, below the root, is a linked work tree of this repository, which is not part of this one. The
    /// registry has to name it too: a commit can hold a file that looks like a pointer.
    fn holds_linked_tree(&self, folder: &Path) -> bool {
        let pointer = folder.join(DIR).join(LOCAL_ONLY).join(LINK);
        if !std::fs::symlink_metadata(&pointer).is_ok_and(|m| m.is_file()) {
            return false;
        }
        let Some(admin) = link_of(&pointer) else {
            return false;
        };
        let registry = self.store_path().join("worktrees");
        (admin.parent()).is_some_and(|p| crate::work_trees::same_folder(p, &registry))
            && crate::work_trees::home_of(&admin)
                .is_some_and(|home| crate::work_trees::same_folder(&home.root, folder))
    }

    pub fn config_path(&self) -> PathBuf {
        self.shared_local().join("config.toml")
    }

    pub fn repo_tool_path(&self) -> PathBuf {
        self.shared_local().join("repo.toml")
    }

    pub fn store_path(&self) -> PathBuf {
        self.shared_local().join("store")
    }

    pub fn state_dir(&self) -> PathBuf {
        self.dir.join(LOCAL_ONLY).join("state")
    }

    pub(crate) fn state_path(&self) -> PathBuf {
        self.state_dir().join("files.toml")
    }

    /// Whether the path, or a folder above it, is ignored.
    pub fn is_ignored(&self, repo_path: &str) -> Result<bool> {
        let is_dir = std::fs::symlink_metadata(self.abs(repo_path)).is_ok_and(|m| m.is_dir());
        Ok(self.ignore_rules()?.hides(repo_path, is_dir))
    }

    fn ignore_path(&self) -> PathBuf {
        self.dir.join("ignore")
    }

    fn personal_ignore_path(&self) -> PathBuf {
        self.shared_local().join("ignore")
    }

    /// The workspace's settings that need no approval; a repository started with no server keeps its store unless they
    /// say otherwise. What does need it is in [`Self::held`].
    pub fn settings(&self) -> Local {
        let mut settings = self.raw_settings();
        if let Some(c) = self.connecting() {
            settings.repo = Some(c.repo.clone());
        }
        if settings.local_store.is_none() && crate::standalone::marked_at(self).unwrap_or(false) {
            settings.local_store = Some("true".into());
        }
        Local {
            user: settings.user,
            repo: settings.repo,
            local_store: settings.local_store,
            email: settings.email,
            upload_part_size: settings.upload_part_size,
        }
    }

    /// Points this run at `server` and `repo` without writing them; the person typed them in `pyn remote add`.
    pub fn connect_for_run(&self, server: String, repo: String) {
        let _ = CONNECTING.set(Connecting {
            config: self.config_path(),
            server,
            repo,
        });
    }

    /// The server and repository this run was pointed at by [`Self::connect_for_run`].
    pub fn connecting_to(&self) -> Option<(&'static str, &'static str)> {
        self.connecting()
            .map(|c| (c.server.as_str(), c.repo.as_str()))
    }

    fn connecting(&self) -> Option<&'static Connecting> {
        CONNECTING.get().filter(|c| c.config == self.config_path())
    }

    /// Every setting of the folder as written, approved or not: for listing and for writing the file back, never for
    /// acting on a value.
    pub fn raw_settings(&self) -> Settings {
        Settings::load(&self.config_path()).unwrap_or_default()
    }

    /// The values the folder holds that count only once the person approved them.
    pub fn held(&self) -> Held {
        let settings = self.raw_settings();
        let connecting = self.connecting();
        Held {
            server: connecting.map(|c| c.server.clone()).or(settings.server),
            typed_server: connecting.is_some(),
            editor: settings.editor,
            allow_plaintext: settings.allow_plaintext,
            file: self.config_path(),
        }
    }

    /// Whether the record of the files does not parse or was cut short. One that this pyn wrote whole ends in
    /// [`STATE_END`], which saves reading it twice.
    pub fn state_damaged(&self) -> bool {
        match std::fs::read_to_string(self.state_path()) {
            Ok(text) => !text.ends_with(STATE_END) && parse_state(&text).is_err(),
            Err(e) => e.kind() == std::io::ErrorKind::InvalidData,
        }
    }

    /// What to do about a record of the files that cannot be read.
    fn state_advice(&self) -> String {
        let file = self.state_path();
        let file = file.display();
        match self.store_path().join("HEAD").is_file() {
            true => format!(
                "{file} is damaged; delete it, and the next command rebuilds it from the last commit"
            ),
            false => format!(
                "{file} is damaged, and this workspace keeps no local commits to rebuild it from; clone the repository \
                 again and copy your changed files into the new folder"
            ),
        }
    }

    pub fn load_state(&self) -> Result<BTreeMap<String, FileState>> {
        match std::fs::read_to_string(self.state_path()) {
            Ok(text) => {
                let state = match parse_state(&text) {
                    Ok(state) => state,
                    Err(e) => {
                        return crate::state_repair::in_memory()
                            .ok_or_else(|| e.context(self.state_advice()));
                    }
                };
                let mut files = state.files;
                if state.version < BLOB_ID_VERSION {
                    self.rekey_state(&mut files);
                }
                if state.version < STATE_VERSION {
                    // It may have turned shared unrecorded, so any copy may be one taken while exclusive.
                    for known in files.values_mut().filter(|k| k.mode != "exclusive") {
                        known.exclusive_hash = Some(known.hash.clone());
                    }
                }
                self.drop_revisions(&mut files);
                Ok(files)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok(crate::state_repair::in_memory().unwrap_or_default())
            }
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                let rebuilt = crate::state_repair::in_memory();
                rebuilt.map_or_else(|| Err(e).with_context(|| self.state_advice()), Ok)
            }
            Err(e) => Err(e).with_context(|| format!("reading {}", self.state_path().display())),
        }
    }

    /// With no server a file has no revision to ask for and no exclusive mode, whatever an earlier connection recorded.
    fn drop_revisions(&self, files: &mut BTreeMap<String, FileState>) {
        let served = |k: &FileState| k.revision != Some(0) || k.mode == "exclusive";
        if !files.values().any(served)
            || self.settings().repo.is_some()
            || !crate::standalone::marked_at(self).unwrap_or(false)
        {
            return;
        }
        for known in files.values_mut() {
            known.revision = Some(0);
            known.mode = "shared".into();
        }
    }

    /// Moves state recorded with SHA-256 content hashes to blob ids where the file on disk is still that content.
    fn rekey_state(&self, files: &mut BTreeMap<String, FileState>) {
        for (path, known) in files.iter_mut() {
            known.legacy = true;
            if let Ok(bytes) = std::fs::read(self.abs(path))
                && known.matches(&bytes)
            {
                known.hash = hash_of(&bytes);
                known.legacy = false;
            }
        }
    }

    pub fn save_state(&self, files: &BTreeMap<String, FileState>) -> Result<()> {
        let path = self.state_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut text = toml::to_string_pretty(&StateFile {
            version: STATE_VERSION,
            files: files.clone(),
        })?;
        text.push_str(STATE_END);
        crate::platform::write_whole(&path, text.as_bytes())
            .with_context(|| format!("writing {}", path.display()))
    }

    fn read_only_cache_path(&self) -> PathBuf {
        self.dir
            .join(LOCAL_ONLY)
            .join("state")
            .join("exclusive_read_only")
    }

    /// What the server last reported for the read-only default.
    pub fn cached_read_only(&self) -> Option<bool> {
        match std::fs::read_to_string(self.read_only_cache_path()).as_deref() {
            Ok("true") => Some(true),
            Ok("false") => Some(false),
            _ => None,
        }
    }

    /// Whether exclusive files are read-only without their lock: what the server last reported, else the work tree's
    /// `.pyn/pyn.toml`, else on.
    pub fn exclusive_read_only(&self) -> bool {
        if let Some(on) = self.cached_read_only() {
            return on;
        }
        self.policy()
            .and_then(|p| p.exclusive_read_only())
            .unwrap_or(true)
    }

    /// The policy of the work tree's `.pyn/pyn.toml`; none when that is a link, which is not followed.
    pub fn policy(&self) -> Option<crate::policy::Policy> {
        let path = self.dir.join("pyn.toml");
        let regular = std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file());
        let text = regular.then(|| std::fs::read_to_string(&path))?.ok()?;
        crate::policy::Policy::parse(&text)
    }

    pub fn remember_exclusive_read_only(&self, on: bool) -> Result<()> {
        if self.cached_read_only() == Some(on) {
            return Ok(());
        }
        let path = self.read_only_cache_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        crate::platform::write_whole(&path, on.to_string().as_bytes())
            .with_context(|| format!("writing {}", path.display()))
    }

    /// Makes an exclusive file without its lock read-only, or writable when the repository turns that default off.
    pub fn lock_down(&self, target: &Path) -> Result<()> {
        set_read_only(target, self.exclusive_read_only())
    }

    pub fn abs(&self, repo_path: &str) -> PathBuf {
        pyn_gitwork::fs_path(&self.root, repo_path.as_bytes())
    }

    /// Refuses the whole set when any path is not safe to change; call before the first change.
    pub fn check_paths(&self, paths: impl IntoIterator<Item = impl AsRef<str>>) -> Result<()> {
        paths
            .into_iter()
            .try_for_each(|p| self.dest(p.as_ref()).map(drop))
    }

    /// Whether the work tree's disk ignores case: probed once, then kept in `.pyn/local_only/`.
    pub fn case_insensitive(&self) -> Result<bool> {
        let kept = self
            .dir
            .join(LOCAL_ONLY)
            .join("state")
            .join("case_insensitive");
        match std::fs::read_to_string(&kept).as_deref() {
            Ok("true") => Ok(true),
            Ok("false") => Ok(false),
            _ => self.probe_case_insensitive(),
        }
    }

    /// Probes the disk again and keeps the answer, for a work tree that was moved to another disk.
    pub fn probe_case_insensitive(&self) -> Result<bool> {
        let local = self.dir.join(LOCAL_ONLY);
        let kept = local.join("state").join("case_insensitive");
        std::fs::create_dir_all(local.join("state"))?;
        let probe = local.join("state").join("case-probe");
        std::fs::write(&probe, "").with_context(|| format!("writing {}", probe.display()))?;
        let found = local.join("state").join("CASE-PROBE").exists();
        std::fs::remove_file(&probe)?;
        crate::platform::write_whole(&kept, found.to_string().as_bytes())?;
        Ok(found)
    }

    /// Refuses files holding two paths that would be one on this disk; call before the first change.
    pub fn check_collisions<'a, P: AsRef<[u8]> + 'a + ?Sized>(
        &self,
        paths: impl IntoIterator<Item = &'a P>,
    ) -> Result<()> {
        let paths = paths.into_iter().map(AsRef::as_ref);
        pyn_gitwork::check_collisions(paths, self.case_insensitive()?)
            .map_err(|e| anyhow::anyhow!("{e}; nothing was changed"))
    }

    /// Writes `bytes` as the file at `repo_path` through a temporary file renamed into place, so a link already
    /// there is replaced and never followed.
    pub fn write_file(&self, repo_path: &str, bytes: &[u8]) -> Result<PathBuf> {
        let file = self.dest_with_parents(repo_path)?;
        write_replacing_link(&file, bytes)?;
        Ok(file)
    }

    /// As [`Self::write_file`], streaming the content of `source`.
    pub fn write_file_from(&self, repo_path: &str, source: &Path) -> Result<PathBuf> {
        let file = self.dest_with_parents(repo_path)?;
        let (tmp, mut out) =
            new_beside(&file).with_context(|| format!("writing {}", file.display()))?;
        let written = (|| -> std::io::Result<()> {
            use std::io::Write;
            std::io::copy(&mut std::fs::File::open(source)?, &mut out)?;
            out.flush()?;
            drop(out);
            crate::platform::replace_file(&tmp, &file)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written.with_context(|| format!("writing {}", file.display()))?;
        Ok(file)
    }

    /// [`Self::check_paths`] for a change that first removes `removed`, whose files may stand where folders will be,
    /// and then writes `written`, which may stand where only those files are.
    pub fn check_replacing<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a str>,
        written: impl IntoIterator<Item = &'a str>,
        removed: &BTreeSet<&str>,
    ) -> Result<()> {
        for path in paths {
            self.walk(path, removed)
                .map_err(|e| match e.downcast::<NotAFolder>() {
                    Ok(e) => crate::local_sync::Declined(e.0).into(),
                    Err(e) => e,
                })?;
        }
        for path in written {
            if let Some(kept) = self.file_in_folder(path, removed)? {
                return Err(crate::local_sync::Declined(format!(
                    "{path} would replace the folder holding {kept}; move it away; nothing was changed"
                ))
                .into());
            }
        }
        Ok(())
    }

    /// A file below the folder at `repo_path` that is not in `removed`, if there is one.
    fn file_in_folder(&self, repo_path: &str, removed: &BTreeSet<&str>) -> Result<Option<String>> {
        if !std::fs::symlink_metadata(self.abs(repo_path)).is_ok_and(|m| m.is_dir()) {
            return Ok(None);
        }
        let mut folders = vec![repo_path.to_string()];
        while let Some(folder) = folders.pop() {
            let dir = self.abs(&folder);
            let entries =
                std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))?;
            for entry in entries {
                let entry = entry?;
                let path = format!("{folder}/{}", entry.file_name().to_string_lossy());
                if entry.file_type()?.is_dir() {
                    folders.push(path);
                } else if !removed.contains(path.as_str()) {
                    return Ok(Some(path));
                }
            }
        }
        Ok(None)
    }

    /// Where the local-state folder really is when `.pyn` or `.pyn/local_only` is a symbolic link, even if it does not
    /// exist yet.
    pub fn linked_local_only(&self) -> Option<PathBuf> {
        let link =
            |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
        let local = self.dir.join(LOCAL_ONLY);
        if !(link(&self.dir) || link(&local)) {
            return None;
        }
        std::fs::canonicalize(&local)
            .or_else(|_| std::fs::canonicalize(&self.dir).map(|d| d.join(LOCAL_ONLY)))
            .ok()
    }

    /// Whether `path` is the local-state folder of this workspace or in it, the folder's name and `local_only` each
    /// folded as [`pyn_gitwork::is_local_state`] does.
    fn in_local_state(&self, path: &Path) -> bool {
        let Some((dir, rest)) = self
            .dir
            .strip_prefix(&self.root)
            .ok()
            .zip(path.strip_prefix(&self.root).ok())
        else {
            return path.starts_with(self.dir.join(LOCAL_ONLY));
        };
        let fold = |c: std::path::Component| {
            pyn_object::fold_name(c.as_os_str().to_string_lossy().as_bytes())
        };
        let mut parts = rest.components();
        for d in dir.components() {
            if parts.next().is_none_or(|p| fold(p) != fold(d)) {
                return false;
            }
        }
        let below: Vec<_> = parts
            .map(|p| p.as_os_str().to_string_lossy().into_owned())
            .collect();
        pyn_gitwork::is_local_state(format!(".pyn/{}", below.join("/")).as_bytes())
    }

    /// Whether `path`, or what its deepest existing part resolves to, is inside the linked local-state folder `real`.
    pub(crate) fn within(real: &Path, path: &Path) -> bool {
        path.ancestors()
            .skip(1)
            .find_map(|a| Some((std::fs::canonicalize(a).ok()?, a)))
            .is_some_and(|(c, a)| {
                path.strip_prefix(a)
                    .is_ok_and(|rest| c.join(rest).starts_with(real))
            })
    }

    /// The root of the linked work tree that `repo_path` is, or is in, if it is in one.
    pub fn other_tree_at(&self, repo_path: &str) -> Option<PathBuf> {
        let mut folder = self.root.clone();
        for part in repo_path.split('/').filter(|p| !p.is_empty()) {
            folder.push(part);
            if self.holds_linked_tree(&folder) {
                return Some(folder);
            }
        }
        None
    }

    /// Whether a folder above `repo_path` is a symbolic link; what is behind it is not part of the workspace.
    pub fn beyond_link(&self, repo_path: &str) -> bool {
        pyn_gitwork::beyond_link(&self.root, repo_path.as_bytes())
    }

    /// Whether the workspace has a file or a link at `repo_path`, reached through no link.
    pub fn has(&self, repo_path: &str) -> bool {
        crate::localfile::exists(&self.abs(repo_path)) && !self.beyond_link(repo_path)
    }

    /// The absolute path to change for `repo_path`, once it passes the path check and no existing ancestor below the
    /// root is a symbolic link or a file.
    pub fn dest(&self, repo_path: &str) -> Result<PathBuf> {
        self.walk(repo_path, &BTreeSet::new())
    }

    fn walk(&self, repo_path: &str, removed: &BTreeSet<&str>) -> Result<PathBuf> {
        pyn_gitwork::check_path(repo_path.as_bytes())?;
        // `PYN_DIR` can give the folder another name, which the path check does not know
        if self.in_local_state(&self.abs(repo_path)) {
            bail!("refusing path {repo_path:?}: pyn keeps its own state there");
        }
        if let Some(real) = self.linked_local_only()
            && Self::within(&real, &self.abs(repo_path))
        {
            bail!("refusing path {repo_path:?}: pyn keeps its own state there");
        }
        let mut dir = self.root.clone();
        let mut parts = repo_path.split('/').peekable();
        let mut above = Vec::new();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                break;
            }
            dir.push(part);
            above.push(part);
            match std::fs::symlink_metadata(&dir) {
                Ok(m) if m.is_dir() && self.holds_linked_tree(&dir) => {
                    bail!(
                        "refusing path {repo_path:?}: {} is another work tree",
                        dir.display()
                    )
                }
                Ok(m) if m.is_dir() => {}
                Ok(_) if removed.contains(above.join("/").as_str()) => break,
                Ok(m) if m.file_type().is_symlink() => {
                    bail!(
                        "refusing to write through {}: it is a symbolic link",
                        dir.display()
                    )
                }
                Ok(_) => {
                    return Err(NotAFolder(format!("{} is not a folder", dir.display())).into());
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
            }
        }
        Ok(self.abs(repo_path))
    }

    /// Like [`Self::dest`], creates the missing folders above it one level at a time and removes a folder at the path
    /// that holds no files.
    pub fn dest_with_parents(&self, repo_path: &str) -> Result<PathBuf> {
        self.dest(repo_path)?;
        let mut dir = self.root.clone();
        let mut parts = repo_path.split('/').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                break;
            }
            dir.push(part);
            match std::fs::create_dir(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e).with_context(|| format!("creating {}", dir.display())),
            }
        }
        let file = self.dest(repo_path)?;
        if std::fs::symlink_metadata(&file).is_ok_and(|m| m.is_dir()) {
            remove_empty_folders(&file)
                .with_context(|| format!("removing the folder {}", file.display()))?;
        }
        Ok(file)
    }

    /// Turns a path typed relative to `cwd` into the repository path (`/`-separated, from the workspace root).
    pub fn repo_path(&self, cwd: &Path, arg: &str) -> Result<String> {
        let repo = self.repo_prefix(cwd, arg)?;
        if repo.is_empty() {
            bail!("{arg} is the workspace root, not a file");
        }
        Ok(repo)
    }

    /// Like [`Self::repo_path`], but the workspace root itself is the empty path, which every path is under.
    pub fn repo_prefix(&self, cwd: &Path, arg: &str) -> Result<String> {
        let joined = if Path::new(arg).is_absolute() {
            PathBuf::from(arg)
        } else {
            cwd.join(arg)
        };
        let mut parts: Vec<String> = Vec::new();
        for component in joined.components() {
            match component {
                Component::ParentDir => {
                    parts.pop();
                }
                Component::CurDir => {}
                other => parts.push(other.as_os_str().to_string_lossy().into_owned()),
            }
        }
        let normalized: PathBuf = parts.iter().collect::<PathBuf>();
        let normalized = if joined.has_root() {
            PathBuf::from("/").join(normalized)
        } else {
            normalized
        };
        let rel = normalized.strip_prefix(&self.root).map_err(|_| {
            anyhow::anyhow!("{arg} is outside the workspace at {}", self.root.display())
        })?;
        let repo: Vec<_> = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        let repo = repo.join("/");
        if let Some(tree) = self.other_tree_at(&repo) {
            bail!("{arg} is in {}, another work tree", tree.display());
        }
        Ok(repo)
    }

    /// `.pyn/ignore` over the personal `.pyn/local_only/ignore`, with git's matching.
    pub fn ignore_rules(&self) -> Result<IgnoreRules> {
        let read = |path: PathBuf| match std::fs::read(&path) {
            Ok(bytes) => Ok(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        };
        // as git with a `.gitignore`, a shared file that is a link or anything but a file holds no rules
        let shared = self.ignore_path();
        let shared = match std::fs::symlink_metadata(&shared) {
            Ok(m) if m.is_file() => read(shared)?,
            Ok(_) => {
                static WARNED: std::sync::Once = std::sync::Once::new();
                WARNED.call_once(|| {
                    eprintln!(
                        "warning: {} is not a regular file; its rules are not read",
                        shared.display()
                    );
                });
                Vec::new()
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", shared.display())),
        };
        Ok(IgnoreRules::new(
            &shared,
            &read(self.personal_ignore_path())?,
            self.case_insensitive()?,
        ))
    }

    /// Every file in the workspace that is not ignored and not local-only, as repository paths.
    pub fn scan(&self) -> Result<Vec<String>> {
        self.scan_with(true)
    }

    /// Like [`Self::scan`]; without `respect_ignore` the ignored files are listed too.
    pub fn scan_with(&self, respect_ignore: bool) -> Result<Vec<String>> {
        self.scan_telling(respect_ignore, |_| ())
    }

    /// Whether the workspace holds a git repository, in a folder that is not ignored, which no scan lists.
    pub fn holds_git_repository(&self) -> Result<bool> {
        let mut found = false;
        self.scan_telling(true, |_| found = true)?;
        Ok(found)
    }

    /// [`Self::scan_with`], telling `git` of every `.git` it passes over.
    fn scan_telling(
        &self,
        respect_ignore: bool,
        mut git: impl FnMut(&Path),
    ) -> Result<Vec<String>> {
        let rules = if respect_ignore {
            Some(self.ignore_rules()?)
        } else {
            None
        };
        let linked = self.linked_local_only();
        let links = crate::links::paths(self);
        let mut found = Vec::new();
        let mut stack = vec![self.root.clone()];
        while let Some(dir) = stack.pop() {
            for entry in
                std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))?
            {
                let entry = entry?;
                let path = entry.path();
                if entry.file_name().eq_ignore_ascii_case(".git") {
                    git(&path);
                    continue;
                }
                if self.in_local_state(&path) {
                    continue;
                }
                let kind = entry.file_type()?;
                if kind.is_dir()
                    && linked
                        .as_ref()
                        .is_some_and(|real| std::fs::canonicalize(&path).is_ok_and(|p| p == *real))
                {
                    continue;
                }
                let rel = path.strip_prefix(&self.root)?;
                let repo = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                if pyn_gitwork::is_local_state(repo.as_bytes())
                    || (kind.is_symlink() && pyn_gitwork::ends_in_pyn_folder(repo.as_bytes()))
                {
                    continue;
                }
                // an ignored folder is not entered, so nothing in it can be re-included
                if rules
                    .as_ref()
                    .is_some_and(|r| r.matches(&repo, kind.is_dir()))
                {
                    continue;
                }
                if kind.is_dir() {
                    if links.contains(&repo) || self.holds_linked_tree(&path) {
                        continue;
                    }
                    stack.push(path);
                } else if kind.is_file() || kind.is_symlink() {
                    found.push(repo);
                }
            }
        }
        found.sort();
        Ok(found)
    }
}

pub struct IgnoreRules {
    ignore: Ignore,
    shared: [Level; 1],
}

impl IgnoreRules {
    pub fn new(shared: &[u8], personal: &[u8], fold_case: bool) -> Self {
        Self {
            ignore: Ignore::new(parse_rules(personal), Vec::new(), fold_case),
            shared: [Level::new(b"", parse_rules(shared))],
        }
    }

    /// Whether a rule ignores this entry itself; the folders above it are not checked.
    fn matches(&self, path: &str, is_dir: bool) -> bool {
        self.ignore
            .is_ignored(&self.shared, path.as_bytes(), is_dir)
    }

    pub fn hides(&self, path: &str, is_dir: bool) -> bool {
        path.match_indices('/')
            .any(|(at, _)| path.get(..at).is_some_and(|dir| self.matches(dir, true)))
            || self.matches(path, is_dir)
    }
}

/// A file stands where a folder is needed, or a folder where a file is.
#[derive(Debug)]
pub(crate) struct NotAFolder(pub(crate) String);

impl std::fmt::Display for NotAFolder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotAFolder {}

/// Writes `bytes` to `file` through a temporary file renamed into place, so a link there is replaced, not followed.
pub(crate) fn write_replacing_link(file: &Path, bytes: &[u8]) -> Result<()> {
    let (tmp, mut out) = new_beside(file).with_context(|| format!("writing {}", file.display()))?;
    let written = (|| -> std::io::Result<()> {
        use std::io::Write;
        out.write_all(bytes)?;
        out.flush()?;
        drop(out);
        crate::platform::replace_file(&tmp, file)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written.with_context(|| format!("writing {}", file.display()))
}

/// As `write_replacing_link`, and an existing regular file keeps its permission bits.
pub(crate) fn write_keeping_mode(file: &Path, bytes: &[u8]) -> Result<()> {
    let perms = std::fs::symlink_metadata(file)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.permissions());
    write_replacing_link(file, bytes)?;
    if let Some(perms) = perms {
        std::fs::set_permissions(file, perms)
            .with_context(|| format!("writing {}", file.display()))?;
    }
    Ok(())
}

/// A new file in the folder of `file`. The name is short and never one that exists: a name of the greatest length still
/// fits, and no file of the person is taken for a leftover.
pub(crate) fn new_beside(file: &Path) -> std::io::Result<(PathBuf, std::fs::File)> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    new_beside_numbered(file, || NEXT.fetch_add(1, Ordering::Relaxed))
}

#[cfg(test)]
pub(crate) fn new_beside_for_test(
    file: &Path,
    next: impl FnMut() -> u64,
) -> std::io::Result<(PathBuf, std::fs::File)> {
    new_beside_numbered(file, next)
}

/// Noted before it is made, so a kill leaves no file without a trace, and only under a free name, so a file that was
/// there before is never taken for a leftover.
fn new_beside_numbered(
    file: &Path,
    mut next: impl FnMut() -> u64,
) -> std::io::Result<(PathBuf, std::fs::File)> {
    loop {
        let tmp = file.with_file_name(format!(".pyn-new-{}-{}", std::process::id(), next()));
        if std::fs::symlink_metadata(&tmp).is_ok() {
            continue;
        }
        crate::new_files::note(&tmp);
        let mut options = std::fs::OpenOptions::new();
        match options.write(true).create_new(true).open(&tmp) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Ok(out) => return Ok((tmp, out)),
            Err(e) => return Err(e),
        }
    }
}

/// Exclusive files are read-only unless the person holds the lock; shared files are always writable.
pub fn set_read_only(path: &Path, read_only: bool) -> Result<()> {
    if crate::localfile::is_symlink(path) {
        return Ok(());
    }
    let Ok(meta) = std::fs::metadata(path) else {
        return Ok(());
    };
    let mut perms = meta.permissions();
    set_write_bits(&mut perms, read_only);
    if perms == meta.permissions() {
        return Ok(());
    }
    std::fs::set_permissions(path, perms)
        .with_context(|| format!("setting permissions on {}", path.display()))
}

/// Clears every write bit, or sets only the owner's: `set_readonly(false)` would make the file world-writable.
fn set_write_bits(perms: &mut std::fs::Permissions, read_only: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = perms.mode();
        perms.set_mode(if read_only {
            mode & !0o222
        } else {
            mode | 0o200
        });
    }
    #[cfg(not(unix))]
    perms.set_readonly(read_only);
}

/// The first of: the flag or environment, the workspace's own setting, the user's, then the default.
pub fn resolve(
    flag: Option<String>,
    workspace: Option<&String>,
    user: Option<&String>,
    default: Option<&str>,
) -> Option<String> {
    flag.or_else(|| workspace.cloned())
        .or_else(|| user.cloned())
        .or_else(|| default.map(str::to_string))
}

/// Removes `dir` and the folders below it, failing on the first one that holds a file.
fn remove_empty_folders(dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            remove_empty_folders(&entry.path())?;
        }
    }
    std::fs::remove_dir(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws(root: &str) -> Workspace {
        Workspace {
            root: PathBuf::from(root),
            dir: PathBuf::from(root).join(DIR),
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn probing_again_replaces_a_case_value_kept_from_another_disk() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::create(dir.path()).unwrap();
        let kept = ws
            .dir
            .join(LOCAL_ONLY)
            .join("state")
            .join("case_insensitive");
        std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
        std::fs::write(&kept, "true").unwrap();
        assert!(ws.case_insensitive().unwrap());
        assert!(!ws.probe_case_insensitive().unwrap());
        assert!(!ws.case_insensitive().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn making_a_file_writable_does_not_open_it_to_group_and_others() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        std::fs::write(&file, "x").unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        set_read_only(&file, true).unwrap();
        assert_eq!(mode(&file), 0o444);
        set_read_only(&file, false).unwrap();
        assert_eq!(mode(&file), 0o644);
    }

    #[test]
    fn the_read_only_default_is_the_servers_report_then_the_policy_file_then_on() {
        let dir = tempfile::tempdir().unwrap();
        let w = Workspace::create(dir.path()).unwrap();
        assert!(w.exclusive_read_only());
        std::fs::write(
            w.dir.join("pyn.toml"),
            "[meta]\nexclusive_read_only = false\n",
        )
        .unwrap();
        assert!(!w.exclusive_read_only(), "the policy file");
        w.remember_exclusive_read_only(true).unwrap();
        assert!(w.exclusive_read_only(), "what the server reported wins");
        w.remember_exclusive_read_only(false).unwrap();
        assert_eq!(w.cached_read_only(), Some(false));
    }

    #[test]
    fn paths_are_taken_relative_to_where_you_stand() {
        let w = ws("/work/game");
        let at = |cwd: &str, arg: &str| w.repo_path(Path::new(cwd), arg).unwrap();
        assert_eq!(at("/work/game", "Source/a.cpp"), "Source/a.cpp");
        assert_eq!(
            at("/work/game/Content", "World/Main.umap"),
            "Content/World/Main.umap"
        );
        assert_eq!(
            at("/work/game/Content/World", "../Chars/k.uasset"),
            "Content/Chars/k.uasset"
        );
        assert_eq!(at("/work/game/Source", "./a.cpp"), "Source/a.cpp");
        assert_eq!(at("/elsewhere", "/work/game/Source/a.cpp"), "Source/a.cpp");
    }

    #[test]
    fn paths_outside_the_workspace_or_the_root_itself_are_refused() {
        let w = ws("/work/game");
        assert!(
            w.repo_path(Path::new("/work/game"), "../other/a.cpp")
                .is_err()
        );
        assert!(
            w.repo_path(Path::new("/work/game/Source"), "../..")
                .is_err()
        );
        assert!(w.repo_path(Path::new("/work/game"), ".").is_err());
    }

    #[test]
    fn ignore_patterns_follow_the_documented_rules() {
        let rules = IgnoreRules::new(
            b"# build output\n*.log\n!keep.log\nnode_modules/\n/Saved/cache.bin\nIntermediate/Build/\nout\n!out/x\n",
            b"mine.txt\n!a.log\n",
            false,
        );
        for ignored in [
            "a.log",
            "dir/deep/b.log",
            "node_modules/x/y.js",
            "pkg/node_modules/z.js",
            "Saved/cache.bin",
            "Intermediate/Build/o.obj",
            "out/x",
            "mine.txt",
        ] {
            assert!(rules.hides(ignored, false), "{ignored} should be ignored");
        }
        for kept in [
            "a.cpp",
            "keep.log",
            "Source/log.cpp",
            "other/Saved/cache.bin",
            "Intermediate/keep.txt",
            "x/Intermediate/Build/o.obj",
            "node_modules",
        ] {
            assert!(!rules.hides(kept, false), "{kept} should be kept");
        }
    }

    #[test]
    fn settings_layers_apply_in_order() {
        let (ws_v, user_v) = ("ws".to_string(), "user".to_string());
        assert_eq!(
            resolve(Some("flag".into()), Some(&ws_v), Some(&user_v), Some("d")).as_deref(),
            Some("flag")
        );
        assert_eq!(
            resolve(None, Some(&ws_v), Some(&user_v), Some("d")).as_deref(),
            Some("ws")
        );
        assert_eq!(
            resolve(None, None, Some(&user_v), Some("d")).as_deref(),
            Some("user")
        );
        assert_eq!(resolve(None, None, None, Some("d")).as_deref(), Some("d"));
        assert_eq!(resolve(None, None, None, None), None);
    }

    #[test]
    fn a_pyn_folder_is_a_workspace_only_with_local_only_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".pyn/local_only")).unwrap();
        std::fs::create_dir_all(root.join("sub/.pyn")).unwrap();
        std::fs::write(root.join("sub/.pyn/ignore"), "x").unwrap();
        let found = Workspace::discover(&root.join("sub")).unwrap();
        assert_eq!(found.root, root);
        std::fs::create_dir_all(root.join("sub/.pyn/local_only")).unwrap();
        let found = Workspace::discover(&root.join("sub")).unwrap();
        assert_eq!(found.root, root.join("sub"));
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_pyn_folder_keeps_its_local_state_out_of_scans_and_writes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("shared/local_only")).unwrap();
        std::fs::write(root.join("shared/local_only/config.toml"), "x").unwrap();
        std::fs::write(root.join("shared/CODEOWNERS"), "x").unwrap();
        std::os::unix::fs::symlink("shared", root.join(".pyn")).unwrap();
        let ws = Workspace {
            root: root.clone(),
            dir: root.join(".pyn"),
        };
        assert_eq!(ws.scan().unwrap(), vec!["shared/CODEOWNERS".to_string()]);
        for path in ["shared/local_only/config.toml", "shared/local_only/new"] {
            assert!(ws.dest(path).is_err(), "{path}");
        }
        assert!(ws.dest("shared/CODEOWNERS").is_ok());
    }

    #[test]
    fn a_renamed_pyn_folder_guards_its_local_state_in_any_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace {
            root: root.clone(),
            dir: root.join(".hub"),
        };
        for path in [".hub/local_only/config.toml", ".HUB/Local_Only/config.toml"] {
            assert!(ws.dest(path).is_err(), "{path}");
        }
        assert!(ws.dest(".hub/ignore").is_ok());
        assert!(ws.dest("local_only/x").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_pyn_folder_refuses_local_state_that_does_not_exist_yet() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("shared")).unwrap();
        std::os::unix::fs::symlink("shared", root.join(".pyn")).unwrap();
        let ws = Workspace {
            root: root.clone(),
            dir: root.join(".pyn"),
        };
        assert_eq!(ws.linked_local_only(), Some(root.join("shared/local_only")));
        assert!(ws.dest("shared/local_only/config.toml").is_err());
        assert!(ws.dest("shared/other").is_ok());
    }

    #[test]
    fn local_store_is_off_unless_set_to_true() {
        let mut s = Settings::default();
        assert!(!s.local_store_on());
        assert!(s.set("local_store", "yes".into()).is_err());
        s.set("local_store", "true".into()).unwrap();
        assert!(s.local_store_on());
        assert_eq!(s.get("local_store").unwrap().unwrap(), "true");
        s.set("local_store", "false".into()).unwrap();
        assert!(!s.local_store_on());
    }

    #[test]
    fn settings_reject_unknown_keys_and_round_trip() {
        let mut s = Settings::default();
        s.set("server", "http://x".into()).unwrap();
        s.set("editor", "code --wait".into()).unwrap();
        assert_eq!(s.get("editor").unwrap().unwrap(), "code --wait");
        assert!(s.set("colour", "red".into()).is_err());
        assert!(s.get("colour").is_err());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        s.save(&path).unwrap();
        assert_eq!(Settings::load(&path).unwrap(), s);
        std::fs::write(&path, "colour = \"red\"\n").unwrap();
        assert!(
            Settings::load(&path).is_err(),
            "a typo in the file is an error"
        );
    }

    #[test]
    fn scan_skips_local_only_and_ignored_files() {
        let dir = tempfile::tempdir().unwrap();
        let w = Workspace::create(dir.path()).unwrap();
        for f in [
            "a.cpp",
            "Source/b.cpp",
            "debug.log",
            "build/out.o",
            ".pyn/ignore",
            ".pyn/local_only/cache/x",
        ] {
            let p = dir.path().join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "x").unwrap();
        }
        std::fs::write(dir.path().join(".pyn/ignore"), "*.log\nbuild/\n").unwrap();
        assert_eq!(w.scan().unwrap(), [".pyn/ignore", "Source/b.cpp", "a.cpp"]);
    }

    #[test]
    fn personal_ignore_adds_to_the_shared_file_without_listing_local_only() {
        let dir = tempfile::tempdir().unwrap();
        let w = Workspace::create(dir.path()).unwrap();
        for f in ["a.cpp", "notes.txt", "debug.log", "scratch/x"] {
            let p = dir.path().join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "x").unwrap();
        }
        std::fs::write(dir.path().join(".pyn/ignore"), "*.log\n").unwrap();
        std::fs::write(
            dir.path().join(".pyn/local_only/ignore"),
            "# mine\nnotes.txt\nscratch/\n",
        )
        .unwrap();
        assert_eq!(w.scan().unwrap(), [".pyn/ignore", "a.cpp"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_policy_file_that_is_a_link_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::create(&dir.path().join("w")).unwrap();
        let text = "[exclusive]\nread_only = false\n";
        let (outside, policy) = (dir.path().join("outside"), ws.dir.join("pyn.toml"));
        std::fs::write(&outside, text).unwrap();
        std::fs::write(&policy, text).unwrap();
        assert!(ws.policy().is_some());
        std::fs::remove_file(&policy).unwrap();
        std::os::unix::fs::symlink(&outside, &policy).unwrap();
        assert!(ws.policy().is_none() && ws.exclusive_read_only());
    }

    #[cfg(unix)]
    #[test]
    fn a_shared_ignore_file_that_is_not_a_regular_file_holds_no_rules() {
        let dir = tempfile::tempdir().unwrap();
        let w = Workspace::create(dir.path()).unwrap();
        std::fs::write(dir.path().join("debug.log"), "x").unwrap();
        std::fs::write(dir.path().join("rules"), "*.log\n").unwrap();
        let shared = dir.path().join(".pyn/ignore");
        std::os::unix::fs::symlink("../rules", &shared).unwrap();
        assert_eq!(w.scan().unwrap(), [".pyn/ignore", "debug.log", "rules"]);
        std::fs::remove_file(&shared).unwrap();
        std::fs::create_dir(&shared).unwrap();
        assert_eq!(w.scan().unwrap(), ["debug.log", "rules"]);
        std::fs::remove_dir(&shared).unwrap();
        let personal = dir.path().join(".pyn/local_only/ignore");
        std::os::unix::fs::symlink("../../rules", personal).unwrap();
        assert!(w.is_ignored("rules").is_ok_and(|hidden| !hidden));
        assert!(
            w.is_ignored("debug.log").unwrap(),
            "the personal file is followed"
        );
    }

    #[test]
    fn state_with_sha256_hashes_is_rekeyed_where_the_file_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::create(dir.path()).unwrap();
        std::fs::write(dir.path().join("same.txt"), b"hello").unwrap();
        std::fs::write(dir.path().join("edited.txt"), b"changed").unwrap();
        let old = |content: &[u8]| FileState {
            revision: Some(1),
            hash: hex::encode(Sha256::digest(content)),
            legacy: false,
            mode: "shared".into(),
            file_mode: api::FileMode::Regular,
            base: None,
            exclusive_hash: None,
        };
        let text = format!(
            "[files.\"same.txt\"]\nrevision = 1\nhash = \"{}\"\nmode = \"shared\"\n\n[files.\"edited.txt\"]\nrevision = 1\nhash = \"{}\"\nmode = \"shared\"\n",
            old(b"hello").hash,
            old(b"original").hash
        );
        std::fs::write(ws.state_path(), text).unwrap();

        let state = ws.load_state().unwrap();
        assert_eq!(state["same.txt"].hash, hash_of(b"hello"));
        assert!(state["same.txt"].matches(b"hello") && !state["same.txt"].legacy);
        assert!(state["edited.txt"].legacy);
        assert!(!state["edited.txt"].matches(b"changed"));
        assert!(state["edited.txt"].matches(b"original"));

        ws.save_state(&state).unwrap();
        assert_eq!(ws.load_state().unwrap(), state);
    }

    #[cfg(unix)]
    #[test]
    fn writes_go_through_real_folders_and_replace_a_link_at_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::create(dir.path()).unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("f"), "keep").unwrap();

        ws.write_file("a/b/c.txt", b"one").unwrap();
        assert_eq!(std::fs::read(dir.path().join("a/b/c.txt")).unwrap(), b"one");

        std::os::unix::fs::symlink(outside.path().join("f"), dir.path().join("a/b/l")).unwrap();
        ws.write_file("a/b/l", b"new").unwrap();
        assert_eq!(std::fs::read(outside.path().join("f")).unwrap(), b"keep");
        assert!(!crate::localfile::is_symlink(&dir.path().join("a/b/l")));

        std::os::unix::fs::symlink(outside.path(), dir.path().join("linked")).unwrap();
        let err = ws.write_file("linked/x", b"no").unwrap_err().to_string();
        assert!(err.contains("symbolic link"), "{err}");
        assert!(!outside.path().join("x").exists());
        assert!(ws.dest("a/b/c.txt/d").is_err());
        assert!(ws.dest("../x").is_err() && ws.dest(".git/x").is_err());
    }
}
