//! Repository registry types: who owns a repository, what it is called and how it is configured.

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};

use crate::error::{PynError, Result};
use crate::types::{RepoId, UserId};
use pyn_object::{Algorithm, ObjectId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Visibility {
    Public,
    Private,
}

impl Visibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Private => "private",
        }
    }
}

impl fmt::Display for Visibility {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Visibility {
    type Err = PynError;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "public" => Ok(Self::Public),
            "private" => Ok(Self::Private),
            _ => Err(PynError::InvalidRequest(format!(
                "unknown visibility {s:?}: use public or private"
            ))),
        }
    }
}

pub const DEFAULT_LEASE_HOURS: u32 = 8;
pub const MAX_LEASE_HOURS: u32 = 24 * 30;
/// The largest `meta.max_lease_hours` a policy may set: a year.
pub const MAX_HOLD_HOURS: u32 = 24 * 365;
pub const DEFAULT_MAX_LOCKS_PER_USER: u32 = 5;
pub const MAX_LOCKS_PER_USER_CEILING: u32 = 10_000;

/// A lock limit is 1 to `MAX_LOCKS_PER_USER_CEILING`.
pub fn validate_max_locks(limit: u32) -> Result<u32> {
    if (1..=MAX_LOCKS_PER_USER_CEILING).contains(&limit) {
        Ok(limit)
    } else {
        Err(PynError::InvalidRequest(format!(
            "a lock limit is 1 to {MAX_LOCKS_PER_USER_CEILING}"
        )))
    }
}

/// Per-repository configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepoSettings {
    pub lease_hours: u32,
    /// Locks one user may hold here; `None` follows the server default. The policy file overrides it.
    pub max_locks: Option<u32>,
    /// Whether people who can read this private repository may fork it; a public one can always be forked.
    pub allow_private_forks: bool,
}

impl Default for RepoSettings {
    fn default() -> Self {
        Self {
            lease_hours: DEFAULT_LEASE_HOURS,
            max_locks: None,
            allow_private_forks: false,
        }
    }
}

impl RepoSettings {
    pub fn validate(self) -> Result<Self> {
        if !(1..=MAX_LEASE_HOURS).contains(&self.lease_hours) {
            return Err(PynError::InvalidRequest(format!(
                "a lease is 1 to {MAX_LEASE_HOURS} hours"
            )));
        }
        self.max_locks.map(validate_max_locks).transpose()?;
        Ok(self)
    }
}

/// The object format a repository's ids are in, recorded per repository.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ObjectFormat {
    #[default]
    Sha256,
}

impl ObjectFormat {
    pub fn as_str(self) -> &'static str {
        self.algorithm().name()
    }

    pub fn algorithm(self) -> Algorithm {
        match self {
            Self::Sha256 => Algorithm::Sha256,
        }
    }
}

impl FromStr for ObjectFormat {
    type Err = PynError;

    fn from_str(name: &str) -> Result<Self> {
        match name {
            "sha256" => Ok(Self::Sha256),
            other => Err(PynError::Storage(format!(
                "unknown object format {other:?}"
            ))),
        }
    }
}

/// A registered repository. `id` is the opaque key for its locks, revisions, roles and audit log and never
/// changes; `owner` and `name` are the address and can be renamed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRecord {
    pub id: RepoId,
    pub owner: UserId,
    pub name: String,
    pub visibility: Visibility,
    pub settings: RepoSettings,
    /// Bytes this repository may use; `None` is no cap of its own.
    pub storage_cap: Option<u64>,
    /// Fixed when the repository is created; a fork keeps its source's.
    pub object_format: ObjectFormat,
    /// `pyn.toml` text in force for a branch with no policy commit; `None` (older repositories) uses the server fallback.
    pub initial_policy: Option<String>,
    /// `pyn.toml` text used instead of `initial_policy` until the default branch has a policy file (decision #2092).
    pub import_policy: Option<String>,
    pub created_at: DateTime<Utc>,
    pub about: RepoAbout,
    /// The repository this one was forked from; `None` for an original, or once the source is deleted.
    pub fork_of: Option<RepoId>,
    /// An administrator's restriction; `None` for a repository that works normally.
    pub restriction: Option<RepoRestriction>,
}

impl RepoRecord {
    /// `RepoDisabled` while an administrator disables the repository.
    pub fn ensure_readable(&self) -> Result<()> {
        match &self.restriction {
            Some(r) if r.mode == RestrictionMode::Disabled => Err(r.error(self)),
            _ => Ok(()),
        }
    }

    /// `RepoDisabled` or `RepoReadOnly` while an administrator restricts the repository.
    pub fn ensure_writable(&self) -> Result<()> {
        match &self.restriction {
            Some(r) => Err(r.error(self)),
            None => Ok(()),
        }
    }
}

/// What an administrator's restriction leaves open: nothing, or reads only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RestrictionMode {
    Disabled,
    ReadOnly,
}

impl RestrictionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::ReadOnly => "read_only",
        }
    }
}

impl fmt::Display for RestrictionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RestrictionMode {
    type Err = PynError;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "disabled" => Ok(Self::Disabled),
            "read_only" => Ok(Self::ReadOnly),
            other => Err(PynError::InvalidRequest(format!(
                "unknown restriction {other:?}: use disabled or read_only"
            ))),
        }
    }
}

/// An administrator's restriction on one repository, with the reason its readers are shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRestriction {
    pub mode: RestrictionMode,
    pub reason: String,
    pub at: DateTime<Utc>,
}

impl RepoRestriction {
    fn error(&self, record: &RepoRecord) -> PynError {
        let (repository, reason) = (record.address(), self.reason.clone());
        match self.mode {
            RestrictionMode::Disabled => PynError::RepoDisabled { repository, reason },
            RestrictionMode::ReadOnly => PynError::RepoReadOnly { repository, reason },
        }
    }
}

/// What a fork is checked against, in the same step that creates it; `None` is no limit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForkLimits {
    /// Repositories the forking owner may own.
    pub repositories: Option<u64>,
    /// Bytes the forking owner may store, counting the revision and LFS bytes the fork copies in full.
    pub storage_bytes: Option<u64>,
    /// The forking owner's resource owner ceiling, counting the same bytes across all its members.
    pub group: Option<crate::limits::GroupCap>,
    /// Forks the source may have.
    pub per_repository: Option<u64>,
    /// Forks the forking owner may own.
    pub per_owner: Option<u64>,
}

/// What a fork copies besides the repository record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForkCopy {
    /// Every branch and tag, the whole history, the recorded uploads and the LFS objects.
    All,
    /// The source's default branch at `head`, the commits, trees and tags it reaches, each path's revisions up to the
    /// newest one it reaches (the revision chain needs the earlier ones), and the uploads those revisions name and the
    /// LFS objects among `lfs` (oids) with theirs.
    DefaultBranch {
        /// The branch that was the default when `head` was read; the fork's default whatever the source's is now.
        name: String,
        head: Option<ObjectId>,
        lfs: Vec<String>,
    },
}

/// The subtrees that tree `id`, stored as `body`, names.
pub fn subtree_ids(id: &ObjectId, body: &[u8]) -> Result<Vec<ObjectId>> {
    let entries = pyn_object::parse_tree(id.algorithm(), body)
        .map_err(|e| PynError::Storage(format!("tree {id}: {e}")))?;
    Ok(entries
        .into_iter()
        .filter(|e| e.mode.is_tree())
        .map(|e| e.id)
        .collect())
}

/// The files and links that tree `id`, stored as `body`, names; submodule commits are not blobs.
pub fn blob_ids(id: &ObjectId, body: &[u8]) -> Result<Vec<ObjectId>> {
    let entries = pyn_object::parse_tree(id.algorithm(), body)
        .map_err(|e| PynError::Storage(format!("tree {id}: {e}")))?;
    Ok(entries
        .into_iter()
        .filter(|e| {
            !matches!(
                e.mode,
                pyn_object::FileMode::Tree | pyn_object::FileMode::Gitlink
            )
        })
        .map(|e| e.id)
        .collect())
}

pub const DEFAULT_MAX_FORKS_PER_REPOSITORY: u64 = 1_000;
pub const DEFAULT_MAX_FORKS_PER_OWNER: u64 = 100;

/// What the repository's About block shows; edited like the repository's settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoAbout {
    /// One line of plain text.
    pub description: Option<String>,
    /// At most `MAX_LINKS` named http or https links, in the order given; see `validate_links`.
    pub links: Vec<RepoLink>,
    /// Lowercase labels, in the order given; see `languages::validate_topics`.
    pub topics: Vec<String>,
    /// An image stored like an avatar; never copied to a fork.
    pub icon: Option<crate::profile::Avatar>,
}

impl RepoAbout {
    pub fn validated(self) -> Result<Self> {
        Ok(Self {
            description: validate_description(self.description)?,
            links: validate_links(self.links)?,
            topics: crate::languages::validate_topics(self.topics)?,
            icon: self.icon,
        })
    }
}

impl RepoRecord {
    pub fn address(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

/// Fields to change; `None` leaves a field as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoUpdate {
    pub name: Option<String>,
    pub visibility: Option<Visibility>,
    pub settings: Option<RepoSettings>,
    /// `Some(None)` removes the repository's storage cap.
    pub storage_cap: Option<Option<u64>>,
    /// `Some(None)` clears the description.
    pub description: Option<Option<String>>,
    /// Replaces every link; an empty list removes them.
    pub links: Option<Vec<RepoLink>>,
    /// Replaces every topic; an empty list removes them.
    pub topics: Option<Vec<String>>,
    /// `Some(None)` removes the icon.
    pub icon: Option<Option<crate::profile::Avatar>>,
    /// `Some(None)` lifts an administrator's restriction.
    pub restriction: Option<Option<RepoRestriction>>,
    /// Makes this branch the default; the store refuses one whose policy file revision differs from the current one's.
    pub default_branch: Option<String>,
    /// The branch heads the change was checked against; `Repositories::update` fills them.
    pub default_heads: Vec<ObjectId>,
}

pub const MAX_DESCRIPTION_CHARS: usize = 350;

/// Trims a description; blank becomes `None`. One line of at most `MAX_DESCRIPTION_CHARS` characters.
pub fn validate_description(value: Option<String>) -> Result<Option<String>> {
    crate::profile::text("description", value, MAX_DESCRIPTION_CHARS, false)
}

/// A named link in a repository's About block, shown as `<name>: <url>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoLink {
    pub name: String,
    pub url: String,
}

pub const MAX_LINKS: usize = 2;
pub const MAX_LINK_NAME_CHARS: usize = 40;

/// Trims each link and drops blank ones. A name is one line of at most `MAX_LINK_NAME_CHARS` characters,
/// a url is checked like an organization's url, and there are at most `MAX_LINKS`.
pub fn validate_links(links: Vec<RepoLink>) -> Result<Vec<RepoLink>> {
    let mut valid = Vec::new();
    for RepoLink { name, url } in links {
        let name = crate::profile::text("link name", Some(name), MAX_LINK_NAME_CHARS, false)?;
        let url = url.trim();
        match (name, url) {
            (None, "") => continue,
            (None, _) => {
                return Err(PynError::InvalidRequest(
                    "invalid link name: required".into(),
                ));
            }
            (Some(_), "") => {
                return Err(PynError::InvalidRequest(
                    "invalid link url: required".into(),
                ));
            }
            (Some(name), url) => valid.push(RepoLink {
                name,
                url: crate::profile::link("link url", url)?,
            }),
        }
    }
    if valid.len() > MAX_LINKS {
        return Err(PynError::InvalidRequest(format!(
            "invalid links: at most {MAX_LINKS}"
        )));
    }
    Ok(valid)
}

pub const MAX_NAME_LEN: usize = 100;

/// The canonical form of a typed repository name: trimmed, each run of whitespace one `-`, ASCII lowercase.
pub fn normalize_name(name: &str) -> String {
    crate::access::account::normalize_name(name)
}

/// The canonical form of a typed name, which is then lowercase letters, digits, `-`, `_` and `.`, 1 to 100
/// characters, starting with a letter or digit and not ending in `.`.
pub fn validate_name(typed: &str) -> Result<String> {
    let name = normalize_name(typed);
    let name = name.as_str();
    let ok_chars = name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    let starts_ok = name
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric());
    if (1..=MAX_NAME_LEN).contains(&name.len()) && ok_chars && starts_ok && !name.ends_with('.') {
        Ok(name.to_string())
    } else {
        Err(PynError::InvalidRepoName(typed.to_string()))
    }
}

/// A fresh opaque repository id.
pub fn generate_id() -> Result<RepoId> {
    Ok(RepoId::new(format!(
        "r{}",
        crate::access::token::random_hex(12)?
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_recorded_object_format_parses() {
        assert_eq!("sha256".parse::<ObjectFormat>().unwrap().as_str(), "sha256");
        for other in ["sha1", "SHA256", ""] {
            assert!(other.parse::<ObjectFormat>().is_err(), "{other}");
        }
    }

    #[test]
    fn typed_names_normalise_to_one_canonical_form() {
        for (typed, canonical) in [
            ("game", "game"),
            ("a", "a"),
            ("my-repo_2.0", "my-repo_2.0"),
            ("0day", "0day"),
            ("MyGame", "mygame"),
            ("UPPER", "upper"),
            ("Test Repo", "test-repo"),
            ("test repo", "test-repo"),
            ("test-repo", "test-repo"),
            ("  TeSt\t  rEpO ", "test-repo"),
            ("a - b", "a---b"),
        ] {
            assert_eq!(normalize_name(typed), canonical, "{typed:?}");
            assert_eq!(validate_name(typed).unwrap(), canonical, "{typed:?}");
        }
    }

    #[test]
    fn names_outside_the_alphabet_are_refused() {
        for bad in [
            "",
            " ",
            "-x",
            "_x",
            ".x",
            "x.",
            "a/b",
            "a!b",
            "é",
            "ünï",
            "x y.",
            &"x".repeat(101),
        ] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
        assert!(validate_name(&"X".repeat(100)).is_ok());
    }

    #[test]
    fn a_description_is_one_trimmed_bounded_line() {
        let ok = |s: &str| validate_description(Some(s.into())).unwrap();
        assert_eq!(ok("  A game  "), Some("A game".into()));
        assert_eq!(ok("   "), None);
        assert_eq!(
            ok(&"é".repeat(MAX_DESCRIPTION_CHARS))
                .unwrap()
                .chars()
                .count(),
            MAX_DESCRIPTION_CHARS
        );
        for bad in [
            "two\nlines",
            "tab\there",
            &"x".repeat(MAX_DESCRIPTION_CHARS + 1),
        ] {
            assert!(validate_description(Some(bad.into())).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn links_are_trimmed_named_http_links_and_blank_ones_drop() {
        let link = |name: &str, url: &str| RepoLink {
            name: name.into(),
            url: url.into(),
        };
        assert_eq!(
            validate_links(vec![
                link("  Docs ", " https://example.com/docs "),
                link(" ", ""),
            ])
            .unwrap(),
            [link("Docs", "https://example.com/docs")]
        );
        assert!(validate_links(Vec::new()).unwrap().is_empty());
        let max_name = "é".repeat(MAX_LINK_NAME_CHARS);
        assert_eq!(
            validate_links(vec![link(&max_name, "http://a.example")]).unwrap()[0].name,
            max_name
        );
        for bad in [
            vec![link("Docs", "ftp://example.com")],
            vec![link("Docs", "example.com")],
            vec![link("Docs", "https://u:p@example.com")],
            vec![link(
                "Docs",
                &format!("https://example.com/{}", "x".repeat(200)),
            )],
            vec![link("", "https://example.com")],
            vec![link("Docs", " ")],
            vec![link("Do\ncs", "https://example.com")],
            vec![link("Do\tcs", "https://example.com")],
            vec![link(
                &"x".repeat(MAX_LINK_NAME_CHARS + 1),
                "https://example.com",
            )],
            vec![
                link("A", "https://a.example"),
                link("B", "https://b.example"),
                link("C", "https://c.example"),
            ],
        ] {
            assert!(validate_links(bad.clone()).is_err(), "{bad:?}");
        }
    }
}
