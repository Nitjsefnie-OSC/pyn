//! Per-owner limits and usage. Every limit is opt-in: unset means unlimited, and nothing is enforced until
//! an operator sets one.

use async_trait::async_trait;

use crate::error::{PynError, Result};
use crate::types::UserId;

/// The largest value a limit can take; stores keep it in a signed 64-bit column.
pub const MAX_LIMIT_VALUE: u64 = i64::MAX as u64;

/// Limits on one owner (a user or an organization). `None` is unlimited, or "follow the server default"
/// when these are an owner's own settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Limits {
    pub repositories: Option<u64>,
    /// Organization members; users have no member limit.
    pub members: Option<u64>,
    /// Organizations a user may own; organizations have no such limit.
    pub owned_orgs: Option<u64>,
    /// Bytes the owner's repositories use, each piece of content once per repository.
    pub storage_bytes: Option<u64>,
}

impl Limits {
    pub fn validate(self) -> Result<Self> {
        for value in [
            self.repositories,
            self.members,
            self.owned_orgs,
            self.storage_bytes,
        ]
        .into_iter()
        .flatten()
        {
            if value > MAX_LIMIT_VALUE {
                return Err(PynError::InvalidRequest(format!(
                    "a limit is at most {MAX_LIMIT_VALUE}"
                )));
            }
        }
        Ok(self)
    }

    /// Each field of `self` where set, else the field of `fallback`.
    pub fn or(self, fallback: Limits) -> Limits {
        Limits {
            repositories: self.repositories.or(fallback.repositories),
            members: self.members.or(fallback.members),
            owned_orgs: self.owned_orgs.or(fallback.owned_orgs),
            storage_bytes: self.storage_bytes.or(fallback.storage_bytes),
        }
    }

    pub fn is_unset(&self) -> bool {
        *self == Limits::default()
    }
}

/// A partial change to an owner's own limits: `None` leaves a field, `Some(None)` clears it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LimitsChange {
    pub repositories: Option<Option<u64>>,
    pub members: Option<Option<u64>>,
    pub owned_orgs: Option<Option<u64>>,
    pub storage_bytes: Option<Option<u64>>,
}

impl LimitsChange {
    pub fn validate(self) -> Result<Self> {
        Limits {
            repositories: self.repositories.flatten(),
            members: self.members.flatten(),
            owned_orgs: self.owned_orgs.flatten(),
            storage_bytes: self.storage_bytes.flatten(),
        }
        .validate()?;
        Ok(self)
    }

    pub fn apply(self, current: Limits) -> Limits {
        Limits {
            repositories: self.repositories.unwrap_or(current.repositories),
            members: self.members.unwrap_or(current.members),
            owned_orgs: self.owned_orgs.unwrap_or(current.owned_orgs),
            storage_bytes: self.storage_bytes.unwrap_or(current.storage_bytes),
        }
    }
}

/// What an owner uses now. `members` is `None` for a user, `owned_orgs` for an organization.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub repositories: u64,
    pub members: Option<u64>,
    /// Organizations the user owns; `None` for an organization.
    pub owned_orgs: Option<u64>,
    /// Bytes of content a commit names, each piece once.
    pub stored_bytes: u64,
    /// Bytes of LFS objects, each piece once; counted with `stored_bytes` against the storage cap.
    pub lfs_bytes: u64,
    /// Bytes failed, lapsed or cancelled uploads left behind, kept until cleanup; not counted.
    pub failed_bytes: u64,
    /// Uploaded and not named by a commit yet; not counted.
    pub unnamed_bytes: u64,
    /// Parts of open resumable uploads; not counted.
    pub open_upload_bytes: u64,
    /// Large files stored before the upgrade still count at their full size.
    pub still_counting: bool,
}

/// What one repository uses now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RepoUsage {
    /// Bytes of content a commit names, each piece once.
    pub stored_bytes: u64,
    /// Bytes of LFS objects, each piece once; counted with `stored_bytes` against the storage cap.
    pub lfs_bytes: u64,
    /// Bytes failed, lapsed or cancelled uploads left behind, kept until cleanup; not counted.
    pub failed_bytes: u64,
    /// Uploaded and not named by a commit yet; not counted.
    pub unnamed_bytes: u64,
    /// Parts of open resumable uploads; not counted.
    pub open_upload_bytes: u64,
    /// Paths with a head revision.
    pub files: u64,
    pub revisions: u64,
    /// As `Usage::still_counting`.
    pub still_counting: bool,
}

/// A resource owner's storage ceiling, shared by the owners in `owners`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupCap {
    /// The resource owner's stable id; capped writes of every member serialize on it.
    pub id: String,
    /// The resource owner's name, for the refusal message.
    pub name: String,
    pub max_bytes: u64,
    /// The member owners when the cap was read. A store that can read the membership itself does so under its
    /// lock and ignores this; the memory store cannot, and counts exactly these.
    pub owners: Vec<UserId>,
}

impl GroupCap {
    /// The refusal for a write that would take the group past its ceiling with `used` bytes held.
    pub fn refusal(&self, used: u64) -> PynError {
        PynError::StorageLimitReached {
            owner: format!("resource owner {}", self.name),
            limit: self.max_bytes,
            used,
        }
    }
}

/// A storage ceiling a store enforces together with a revision write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageCap {
    pub owner: UserId,
    /// The ceiling of the owner's resource owner, counting every member's bytes.
    pub group: Option<GroupCap>,
    /// The owner's ceiling across its repositories.
    pub max_bytes: Option<u64>,
    /// The ceiling on the one repository written to.
    pub repo_max_bytes: Option<u64>,
    /// `owner/name` of that repository, for the refusal message.
    pub repository: String,
}

/// Counted bytes of one top-level folder (`""` is the files at the root), by the path that first kept them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderUsage {
    pub folder: String,
    pub stored_bytes: u64,
    pub files: u64,
}

/// Counted bytes first kept by one path; `revisions` counts its named versions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathUsage {
    pub path: String,
    pub stored_bytes: u64,
    pub revisions: u64,
}

/// Where a repository's counted bytes sit; the folders add up to `stored_bytes`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoBreakdown {
    pub folders: Vec<FolderUsage>,
    pub largest_paths: Vec<PathUsage>,
}

impl RepoBreakdown {
    /// Folders by size then name, and the `BREAKDOWN_PATHS` largest paths by size then name.
    pub fn new(mut folders: Vec<FolderUsage>, mut paths: Vec<PathUsage>) -> Self {
        folders.sort_by(|a, b| (b.stored_bytes, &a.folder).cmp(&(a.stored_bytes, &b.folder)));
        paths.sort_by(|a, b| (b.stored_bytes, &a.path).cmp(&(a.stored_bytes, &b.path)));
        paths.truncate(BREAKDOWN_PATHS);
        Self {
            folders,
            largest_paths: paths,
        }
    }
}

/// Paths a breakdown lists.
pub const BREAKDOWN_PATHS: usize = 20;

/// The top-level folder of `path`, `""` for a file at the root.
pub fn top_folder(path: &str) -> &str {
    path.split_once('/').map_or("", |(dir, _)| dir)
}

/// Where a repository's service finds the storage ceiling of its owner.
#[async_trait]
pub trait StorageCaps: Send + Sync {
    async fn storage_cap(&self, owner: &UserId) -> Result<Option<u64>>;

    /// The storage ceiling of the owner's resource owner, when it has one.
    async fn group_cap(&self, _owner: &UserId) -> Result<Option<GroupCap>> {
        Ok(None)
    }
}
