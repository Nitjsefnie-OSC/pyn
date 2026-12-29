//! Wire types for the HTTP API, independent of `pyn-core`. The OpenAPI document is generated from them.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

mod access_session;
pub use access_session::*;
mod announcements;
pub use announcements::*;
mod account_deletion;
pub use account_deletion::*;
mod diff;
pub use diff::*;
mod owner_locks;
pub use owner_locks::*;
mod owners;
pub use owners::*;
mod events;
pub use events::*;
mod pulls;
pub use pulls::*;
mod issues;
pub use issues::*;
mod reviews;
pub use reviews::*;
mod readiness;
pub use readiness::*;
mod update;
pub use update::*;
mod server_invitations;
pub use server_invitations::*;
mod webhooks;
pub use webhooks::*;

/// A live lock. A caller with no role in a public repository sees only `path`: the holder and the times are member-only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Lock {
    pub path: String,
    /// The holder. Member-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// The owner's public identity; absent when the account is gone or not active. Member-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<PublicIdentity>,
    /// Member-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acquired_at: Option<DateTime<Utc>>,
    /// Member-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    /// Only in the response to a lock request: other branches whose revision of the path the locking branch does not
    /// contain. A warning; the lock is granted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmerged_changes: Vec<UnmergedChange>,
    /// Whether the calling credential holds the lock: use this, not a comparison of `owner`, which names the account for
    /// its agent tokens too. Absent from a server without agent tokens, in an access session and for an outsider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yours: Option<bool>,
    /// The agent token that holds it, shown only to the account it belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<LockAgent>,
}

/// An agent token holding a lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct LockAgent {
    /// The token's id.
    pub id: String,
    pub name: String,
}

/// A change to a locked path on another branch that has not been merged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct UnmergedChange {
    pub branch: String,
    /// The path's revision number on that branch; null for a version of a shared path, which `commit` names.
    #[schema(required = true)]
    pub revision: Option<u64>,
    /// The commit the version belongs to; absent from a server that predates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub commit: Option<String>,
    /// Who made the revision.
    pub author: String,
    pub at: DateTime<Utc>,
}

/// A live lock the caller holds, with the repository it is in. A person's include those of their agents; an agent token
/// lists only its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct MyLock {
    pub owner: String,
    pub name: String,
    pub path: String,
    pub acquired_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    /// As `Lock.yours`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yours: Option<bool>,
    /// As `Lock.agent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<LockAgent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct LockPage {
    /// Ordered by path.
    pub locks: Vec<Lock>,
    /// Pass as `after` to fetch the next page; null on the last page.
    #[schema(required = true)]
    pub next_after: Option<String>,
}

/// A repository's lock count, without the list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RepoLockSummary {
    /// Live locks in the repository.
    pub live: u64,
}

/// The caller's lock counts, without the list: what `GET /v1/me/locks` lists in all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct MyLockSummary {
    /// The caller's live locks.
    pub held: u64,
    /// Deprecated: use `expiring_soon`. Of `held`, the leases that end within the hour, whatever the server's lead is.
    #[schema(deprecated)]
    pub expiring_within_hour: u64,
    /// Of `held`, the leases that end within `expiring_lead_minutes`.
    pub expiring_soon: u64,
    /// How long before its end a lease counts as expiring soon: the server's `lock.expiring` lead
    /// (`PYN_LOCK_EXPIRING_MINUTES`), or 30 when the server raises no such event.
    pub expiring_lead_minutes: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct MyLockPage {
    /// Ordered by repository (`owner/name`), then path.
    pub locks: Vec<MyLock>,
    /// Pass as `after` to fetch the next page; null on the last page.
    #[schema(required = true)]
    pub next_after: Option<String>,
}

/// Git's file mode for a file: regular, executable or symbolic link (whose content is the link target).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub enum FileMode {
    #[default]
    #[serde(rename = "100644")]
    Regular,
    #[serde(rename = "100755")]
    Executable,
    #[serde(rename = "120000")]
    Symlink,
}

impl FileMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Regular => "100644",
            Self::Executable => "100755",
            Self::Symlink => "120000",
        }
    }
}

/// A commit's author or committer, apart from the time (the commit's `created_at`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Person {
    pub name: String,
    pub email: String,
    /// Minutes east of UTC.
    pub offset_minutes: i32,
}

/// What an answer that lists revisions shows of each commit they name, once per commit however many revisions it
/// made. Only the subject is listed; whole messages come from `GET /commits/messages` or `GET /commits/{commit}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CommitSubject {
    pub id: String,
    /// Git's subject: the message's first paragraph joined on single spaces, cut to 1024 bytes on a character boundary.
    pub subject: String,
    /// Set when the subject is longer than `subject`.
    pub subject_truncated: bool,
    /// Set when the message goes on after its first paragraph.
    pub has_body: bool,
    pub author: Person,
    pub created_at: DateTime<Utc>,
}

/// A commit's whole message, from `GET /commits/messages`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CommitMessage {
    pub id: String,
    /// The message as stored, without its final newline.
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Revision {
    /// The revision number; null for a version of a shared path, which `commit` names. `id`, `hash` and
    /// `hash_version` are all set (an exclusive revision) or all null.
    #[schema(required = true)]
    pub id: Option<u64>,
    pub path: String,
    /// The content's git blob id (SHA-256 hex of `blob <len>\0` followed by the content).
    pub content: String,
    /// The content string this revision's `hash` covers, when it differs from `content`: revisions that predate blob
    /// ids, whose hash covers the SHA-256 hex of the bare content.
    #[serde(default)]
    pub legacy_content: Option<String>,
    pub author: String,
    /// The author's name now, when the account was renamed after writing this revision (decision #986). `author`
    /// stays as written because the hash covers it; show this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_current: Option<String>,
    /// The author's public identity (the current name's account when renamed); absent when no active account holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_public: Option<PublicIdentity>,
    /// The structured author a version 2 or 3 hash covers; absent for the other versions. From version 4 the author
    /// is the commit's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_identity: Option<Person>,
    /// The encoding `hash` uses, 1 to 5 (docs/concepts/integrity.md). Versions 2 and 3 require `author_identity`.
    /// Null with `hash`; the message is then on the commit.
    #[schema(required = true)]
    pub hash_version: Option<u32>,
    /// The message a version 1 to 3 hash covers, which those revisions carry. From version 4 it is absent: the
    /// commit's subject is listed once in the `commits` of a listing, its whole message by `GET /commits/{commit}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The time a version 1 to 3 hash covers; from version 4 it is absent and the commit's is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<DateTime<Utc>>,
    /// When the revision was written, its commit's time from version 4: the server's own, never sent.
    #[serde(skip)]
    pub written_at: DateTime<Utc>,
    /// Set when this revision restored the content of an earlier one.
    pub restored_from: Option<u64>,
    /// The path's mode when the revision was made; absent for revisions that predate recording it.
    pub mode: Option<Mode>,
    /// Shared by the revisions checked in together as one changeset; absent for a single-path checkin.
    pub changeset: Option<String>,
    /// The git file mode of the content.
    pub file_mode: FileMode,
    /// The revision removes the path from its branch; `content` and `file_mode` are those of the version removed.
    /// Its `hash_version` is 3 or 5.
    #[serde(default)]
    pub deleted: bool,
    /// The id of the commit this revision belongs to; see `Commit`.
    pub commit: String,
    /// SHA-256 hex over the revision's canonical encoding, by `hash_version` (docs/concepts/integrity.md). Null for a
    /// shared version that only its commit's id covers.
    #[schema(required = true)]
    pub hash: Option<String>,
    /// The hash of the path's previous revision by number; absent for the first.
    pub previous: Option<String>,
    /// The revision this one was based on, the committing branch's revision of the path; absent when the branch had
    /// none. Not covered by `hash`; `pyn verify` checks that it names an older revision of the path.
    #[serde(default)]
    pub base: Option<u64>,
    /// Only in the response to checking in or restoring `.pyn/pyn.toml` on the default branch: the diverged shared
    /// versions on other branches that the change stranded. Empty, and omitted, everywhere else.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stranded: Vec<StrandedVersion>,
    /// Whether the signature of the commit the revision belongs to verifies; filled in history pages and tree
    /// listings, absent elsewhere and from servers that predate it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<SignatureVerification>,
}

/// Whether a commit's signature verifies against an SSH key registered on this server, computed when read so it
/// follows keys and verified addresses as they change (docs/concepts/commits.md#signed-commits).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SignatureVerification {
    pub state: VerificationState,
    /// Why a signed commit is unverified; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<UnverifiedReason>,
    /// The signing key's `SHA256:...` fingerprint, when the signature names a key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_fingerprint: Option<String>,
    /// The account the key is registered to; only when verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signer: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum VerificationState {
    Verified,
    Unverified,
    Unsigned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnverifiedReason {
    /// Not an SSH signature (OpenPGP, X.509), an unknown algorithm or version, or not in the header the repository's hash verifies.
    UnsupportedFormat,
    /// Malformed, outside the `git` namespace, or not a signature of the commit's bytes.
    BadSignature,
    /// No account registered the signing key.
    UnknownKey,
    /// The key's account does not hold the committer email as a verified address.
    EmailMismatch,
}

/// A shared version a branch holds of a path that became exclusive on the default branch (decision #38). It stays in
/// history but can no longer merge into the path's single line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct StrandedVersion {
    pub path: String,
    /// The branch that holds the version.
    pub branch: String,
    /// Who created the branch; the audit log tells them (`version_stranded`).
    pub branch_owner: String,
    /// The stranded revision of the path; null for a version of a shared path, which `commit` names.
    #[schema(required = true)]
    pub revision: Option<u64>,
    /// The commit the revision belongs to.
    pub commit: String,
    /// Who made the stranded revision.
    pub author: String,
    /// The author's name now, when it differs from `author` (decision #986).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_current: Option<String>,
    /// The author's public identity (the current name's account when renamed); absent when no active account holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_public: Option<PublicIdentity>,
    pub created_at: DateTime<Utc>,
    /// The conversion revision the default branch made when the path became exclusive; absent in a preview.
    pub conversion: Option<u64>,
}

/// One atomic write: a single checkin or a whole changeset, recorded as a git commit on a branch. `id` is the git
/// commit id, so a commit can be fetched with a unique abbreviation of at least 4 digits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Commit {
    pub id: String,
    /// Empty for the first commit of the repository, otherwise the commit it was made on top of.
    pub parents: Vec<String>,
    /// The id of the root git tree of the repository as of this commit.
    pub tree: String,
    pub author: Person,
    /// The author's account name now, when it was renamed after the commit (decision #986); `author.name` stays as
    /// written because the commit id covers it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_current: Option<String>,
    /// The author's public identity (the current name's account when renamed); absent when no active account holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_public: Option<PublicIdentity>,
    pub committer: Person,
    /// The committer time, in whole seconds.
    pub created_at: DateTime<Utc>,
    /// The author time, in whole seconds; its timezone is `author.offset_minutes`. Absent from servers that predate it.
    #[serde(default)]
    pub authored_at: Option<DateTime<Utc>>,
    /// The message decoded lossily; a commit's exact bytes are never altered.
    pub message: String,
    /// The commit's `gpgsig` header, when it is signed.
    pub signature: Option<String>,
    /// Whether `signature` verifies; absent from servers that predate it and for commits not yet on a server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<SignatureVerification>,
    /// Set when the commit was made as a changeset.
    pub changeset: Option<String>,
    /// The revisions the commit made, ordered by path.
    pub revisions: Vec<Revision>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CommitPage {
    /// Newest first.
    pub commits: Vec<Commit>,
    /// Opaque: pass as `before` to fetch the next, older page; null on the last page.
    #[schema(required = true)]
    pub next_before: Option<String>,
}

/// A path as of a commit: the revision the commit's ancestry gives it. `mode` is what `.pyn/pyn.toml` says at that commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SnapshotEntry {
    pub path: String,
    pub mode: Mode,
    /// Null for a shared path.
    #[schema(required = true)]
    pub revision: Option<u64>,
    /// The content's git blob id as of the commit.
    pub content: String,
    pub file_mode: FileMode,
}

/// The whole repository as of one commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SnapshotPage {
    /// The id of the commit the entries are as of; null for a repository with no commits.
    #[schema(required = true)]
    pub commit: Option<String>,
    /// Ordered by path.
    pub entries: Vec<SnapshotEntry>,
    /// Pass as `after` to fetch the next page; null on the last page.
    #[schema(required = true)]
    pub next_after: Option<String>,
}

/// A branch: a name pointing at a commit. The default branch's `.pyn/pyn.toml` is the repository's policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Branch {
    pub name: String,
    /// The commit the branch points at; null only for the default branch of a repository with no commits.
    #[schema(required = true)]
    pub commit: Option<String>,
    pub default: bool,
    pub created_at: DateTime<Utc>,
    pub created_by: String,
    /// The committed time of the head commit; absent for a branch with no commits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
    /// The author of the head commit; absent for a branch with no commits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_by: Option<String>,
    /// Commits this branch has and the default branch lacks, at most 1000; 0 for the default branch.
    #[serde(default)]
    pub ahead: u32,
    /// Commits the default branch has and this branch lacks, at most 1000; 0 for the default branch.
    #[serde(default)]
    pub behind: u32,
    /// `ahead` or `behind` reached 1000, so the real number is larger.
    #[serde(default)]
    pub counts_capped: bool,
    /// The caller created the branch or wrote its head commit; always false without a sign-in.
    #[serde(default)]
    pub yours: bool,
    /// The head commit is older than the server's stale period (`PYN_BRANCH_STALE_DAYS`, 90 days by default). Never the default branch.
    #[serde(default)]
    pub stale: bool,
    /// Not stale: the default branch and every branch committed to within the stale period.
    #[serde(default)]
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct BranchPage {
    /// The default branch first, then by name.
    pub branches: Vec<Branch>,
    /// Pass as `after` to fetch the next page; null on the last page.
    #[schema(required = true)]
    pub next_after: Option<String>,
}

/// A tag: a name pointing at a commit. It moves only when forced; deleting it frees the name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Tag {
    pub name: String,
    /// The commit the tag points at.
    pub commit: String,
    /// The note given when the tag was made; null when there was none.
    #[schema(required = true)]
    pub message: Option<String>,
    pub created_at: DateTime<Utc>,
    pub created_by: String,
    /// The committed time of the tagged commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CompareStatus {
    /// Neither side has a commit the other lacks.
    Identical,
    /// The head has commits the base lacks and no more.
    Ahead,
    /// The base has commits the head lacks and no more.
    Behind,
    /// Each side has commits the other lacks.
    Diverged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CompareChangeKind {
    Added,
    Modified,
    Deleted,
}

/// A path the head changes relative to the merge base.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CompareChange {
    pub path: String,
    pub kind: CompareChangeKind,
}

/// How far a head is from a base. Commits are counted as git does: the head's ahead are those reachable from it and
/// not from the base, the behind the reverse.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct BranchComparison {
    /// The base as named in the request (the default branch when none was given).
    pub base: String,
    pub base_commit: String,
    pub head: String,
    pub head_commit: String,
    /// The first (by id) of the lowest common ancestors; `changes` are measured from it. Absent for unrelated histories.
    #[schema(required = true)]
    pub merge_base: Option<String>,
    pub status: CompareStatus,
    /// Commits in the head and not in the base, at most `max_commits`.
    pub ahead: u32,
    /// Commits in the base and not in the head, at most `max_commits`.
    pub behind: u32,
    /// The limit on `ahead`, `behind` and the commits whose paths are examined.
    pub max_commits: u32,
    /// Either count reached `max_commits`: the real number is larger and `changes` covers only the oldest commits.
    pub counts_capped: bool,
    /// Paths the head adds, modifies or deletes relative to the merge base, by path, at most `max_changes`.
    pub changes: Vec<CompareChange>,
    pub max_changes: u32,
    /// `changes` is incomplete: more paths changed than listed, or more commits than `max_commits`.
    pub truncated: bool,
    /// The submodules the head changes, which `changes` does not list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub submodules: Vec<SubmoduleChange>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateBranchRequest {
    /// Git ref rules apply: no spaces, none of `~ ^ : ? * [ \`, no `..`.
    pub name: String,
    /// A branch name, or a commit id or abbreviation of at least 4 digits; the default branch's head if omitted.
    pub start: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateTagRequest {
    /// Git ref rules apply: no spaces, none of `~ ^ : ? * [ \`, no `..`.
    pub name: String,
    /// A branch or tag name, or a commit id or abbreviation of at least 4 digits; the default branch's head if omitted.
    pub target: Option<String>,
    /// An optional note kept with the tag.
    pub message: Option<String>,
    /// Move the tag if the name is taken, as `git push --force` does. A server without it answers `tag_exists`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RenameBranchRequest {
    pub name: String,
}

/// Whether a merge may or must fast-forward.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MergeFastForward {
    /// Fast-forward when the target is behind the source, otherwise make a merge commit.
    #[default]
    Allow,
    /// Always make a merge commit when the histories differ.
    Never,
    /// Refuse (`not_fast_forward`) unless the target can fast-forward.
    Only,
}

/// A source (a branch, or a commit) merged into a target branch.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MergeRequest {
    /// A branch name, or a commit id or abbreviation of at least 4 digits.
    pub source: String,
    /// The branch that moves; the default branch if omitted.
    pub target: Option<String>,
    pub fast_forward: Option<MergeFastForward>,
    /// The merge commit's message; `Merge branch '<source>' into <target>` if omitted.
    pub message: Option<String>,
    /// The commit the caller saw as the target's head; if the branch has moved the answer is `merge_stale`.
    pub expect_target: Option<String>,
    /// The content chosen for each conflicted path (and optionally for a path that merged cleanly).
    #[serde(default)]
    pub resolutions: Vec<MergeResolution>,
}

/// The content chosen for one path of a merge: an uploaded object, by its blob id.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MergeResolution {
    pub path: String,
    pub content: String,
    /// Git's file mode of the content; regular if omitted.
    pub file_mode: Option<FileMode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MergeOutcome {
    /// The source is already in the target.
    UpToDate,
    /// The target moves to the source's commit; no commit is made.
    FastForward,
    /// A merge commit with two parents.
    Merge,
    /// A preview only: paths conflict and need a resolution each.
    Conflicted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MergeConflictKind {
    /// Both sides changed the same lines of a text file.
    Content,
    /// Both sides added the path with different content.
    BothAdded,
    /// Both sides changed a file that cannot be merged line by line; the whole file is the unit of conflict.
    Binary,
    /// One side removed the path and the other changed it.
    DeleteModify,
    /// Both sides changed the git file mode differently.
    FileMode,
    /// A shared path changed on a branch that meets the path's conversion to exclusive (decision #195 item 4).
    ExclusiveConversion,
}

/// One version of a path in a merge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct MergeSide {
    /// The revision that holds this version; null for the virtual base of a criss-cross merge.
    #[schema(required = true)]
    pub revision: Option<u64>,
    /// The git blob id of the content.
    pub content: String,
    pub file_mode: FileMode,
}

/// The versions a path's merge is made from; a side is null where the path does not exist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct MergeInputs {
    #[schema(required = true)]
    pub base: Option<MergeSide>,
    #[schema(required = true)]
    pub ours: Option<MergeSide>,
    #[schema(required = true)]
    pub theirs: Option<MergeSide>,
    /// The base's bytes, base64, when no revision holds it (a virtual base), so a client can still merge against it.
    #[schema(required = true)]
    pub base_inline: Option<String>,
}

/// A path the merge changes in the target, with the content it ends up with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct MergeChange {
    pub path: String,
    pub mode: Mode,
    /// The git blob id of the merged content.
    pub content: String,
    pub file_mode: FileMode,
    /// A revision of the path that holds exactly this content and file mode, when one does.
    #[schema(required = true)]
    pub revision: Option<u64>,
    /// The versions to merge line by line, present only when neither a revision nor a side of the merge holds the result.
    #[schema(required = true)]
    pub inputs: Option<MergeInputs>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct MergeConflict {
    pub path: String,
    pub mode: Mode,
    pub kind: MergeConflictKind,
    pub inputs: MergeInputs,
    /// For `exclusive_conversion`: what happened to the path and when, when the history shows it.
    #[serde(default)]
    pub conversion: Option<MergeConversion>,
}

/// The conversion of a path to exclusive that a merge conflict met, and the shared version it stranded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct MergeConversion {
    /// The conversion revision, the first of the path's exclusive line.
    pub revision: u64,
    /// The policy revision in force at the conversion.
    pub policy_revision: Option<u64>,
    /// Who made the policy change.
    pub by: String,
    pub at: DateTime<Utc>,
    /// The diverged shared revision the conversion stranded, with its author and time; null once shared versions
    /// have no number, when `diverged_commit` names it.
    #[schema(required = true)]
    pub diverged_revision: Option<u64>,
    /// The commit of that version; absent from a server that predates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub diverged_commit: Option<String>,
    pub diverged_by: String,
    pub diverged_at: DateTime<Utc>,
}

/// What a merge does, or did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct MergeReport {
    pub target: String,
    /// The target's head the merge was computed on; null for a branch with no commits.
    #[schema(required = true)]
    pub target_commit: Option<String>,
    pub source: String,
    /// The merge base commits; more than one means a criss-cross history.
    pub bases: Vec<String>,
    /// True when the bases were merged into a virtual one.
    pub virtual_base: bool,
    pub outcome: MergeOutcome,
    /// Paths whose content changes in the target, ordered by path.
    pub changes: Vec<MergeChange>,
    /// Paths the target has and the merged result does not, ordered by path; absent from a server that predates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub removed: Option<Vec<String>>,
    pub conflicts: Vec<MergeConflict>,
    /// The commit the merge wrote; null for a preview and for an up-to-date merge.
    #[schema(required = true)]
    pub commit: Option<String>,
    /// Shared versions on other branches that the policy file a merge into the default branch brought stranded;
    /// empty for a preview and for every other merge.
    #[serde(default)]
    pub stranded: Vec<StrandedVersion>,
    /// The submodules the merge moves in the target.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub submodules: Vec<SubmoduleChange>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CheckoutRequest {
    pub path: String,
    /// The commit the caller's copy is based on (full id or a unique prefix), on any branch: the path's revision there
    /// must be the locking branch's current one (`stale_base` otherwise). Omit if the caller has no copy. Needs contents
    /// read on top of locks write (`forbidden` otherwise); empty or non-hex is `invalid_request`.
    #[serde(default)]
    pub base_commit: Option<String>,
    /// Deprecated: send `base_commit`. Without it, the revision the caller's copy is at (omit if none); must equal the
    /// head. Ignored when `base_commit` is set.
    #[schema(deprecated)]
    pub base_revision: Option<u64>,
    /// The branch the lock is for: the path must be exclusive under that branch's effective policy. The default
    /// branch if omitted.
    #[serde(default)]
    pub branch: Option<String>,
    /// Also take the path from one of the caller's own agents that holds it, in one step and as a new lease. Any other
    /// holder still refuses (`lock_held`), and it gives an agent token nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub take_over: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RestoreRequest {
    pub path: String,
    /// The older revision whose content becomes the new head; this or `commit` is required.
    pub revision: Option<u64>,
    /// A commit of any branch (id or unique prefix) whose version of the file becomes the new head; wins over `revision`.
    pub commit: Option<String>,
    /// The current head the caller is looking at; must still be the head.
    pub base_revision: u64,
    /// `<path>@r<base_revision>`, confirming the caller knows which head is being replaced.
    pub confirm: String,
    pub message: Option<String>,
    /// The branch the restore is committed on; the default branch if omitted.
    pub branch: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ReleaseRequest {
    pub path: String,
}

/// Paths whose leases to renew; empty or absent renews every lock the caller holds in the repository.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct RenewRequest {
    #[serde(default)]
    pub paths: Vec<String>,
}

/// The result of a renewal, each list ordered by path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RenewResponse {
    /// The locks whose lease moved, with the new expiry.
    pub renewed: Vec<Lock>,
    /// Locks left as they were because they already end at the policy's `meta.max_lease_hours`; only when no
    /// paths were named (a named one is refused with `lease_limit_reached`).
    pub at_limit: Vec<Lock>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CheckinRequest {
    pub path: String,
    /// Blob id returned by `PUT /v1/repos/{owner}/{name}/objects`.
    pub content: String,
    /// Defaults to `100644`.
    #[serde(default)]
    pub file_mode: Option<FileMode>,
    /// The path's revision on the branch the commit is made on; omit for a new file. Ignored when `base_commit` is set.
    pub base_revision: Option<u64>,
    /// The commit the caller's copy is based on (full id or a unique prefix), on any branch. A shared path is
    /// `stale_base` when its content, file mode or presence there differs from the branch's; an exclusive one when
    /// its revision there is not the branch's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
    pub message: String,
    /// The branch the commit is made on; the default branch if omitted.
    pub branch: Option<String>,
}

/// One path of a changeset.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ChangesetEntry {
    pub path: String,
    /// Blob id returned by `PUT /v1/repos/{owner}/{name}/objects`.
    pub content: String,
    /// Defaults to `100644`.
    #[serde(default)]
    pub file_mode: Option<FileMode>,
    pub base_revision: Option<u64>,
    /// As `CheckinRequest.base_commit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
}

/// One path a changeset removes. The path stays in history as a deletion revision (`Revision.deleted`).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ChangesetDeletion {
    pub path: String,
    /// The path's revision on the branch: the one being removed. Ignored when `base_commit` is set.
    pub base_revision: Option<u64>,
    /// As `CheckinRequest.base_commit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
}

/// Paths checked in and removed together: every base and lock check passes or nothing is written. An exclusive path,
/// written or removed, needs the caller's live lock, which the commit consumes.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ChangesetRequest {
    pub entries: Vec<ChangesetEntry>,
    /// Paths to remove; a changeset needs at least one entry or deletion.
    #[serde(default)]
    pub deletions: Vec<ChangesetDeletion>,
    pub message: String,
    /// The branch the commit is made on; the default branch if omitted.
    pub branch: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ChangesetResponse {
    pub changeset: String,
    /// One revision per requested path: the entries in request order, then the deletions.
    pub revisions: Vec<Revision>,
}

/// One git object of a push: its id and its body (the bytes after git's `<kind> <length>` header), base64.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PushObject {
    /// The object id the body hashes to under the repository's algorithm (SHA-256).
    pub id: String,
    pub data: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PushRequest {
    /// The branch to append to; the default branch if omitted. A name the server does not have is created by the push,
    /// from the first commit's parent (any commit the server has, or none on an empty repository).
    pub branch: Option<String>,
    /// The commits, oldest first; the first is a child of the branch's head, each next one of the one before.
    pub commits: Vec<PushObject>,
    /// The trees the commits need that the server may not have. Blobs are uploaded beforehand through the object routes.
    pub trees: Vec<PushObject>,
    /// By exclusive path, one claim per push about the target branch: the blob id of the target's content that the push's
    /// first change of the path on that line replaced, or null for no file (for a merge resolution, the target side's).
    /// The push is `stale_base` unless that is what the branch has, or a stored version made after it. A path left out
    /// claims nothing. Send it only to a server with `push_edited_from`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub edited_from: BTreeMap<String, Option<String>>,
}

/// The JSON of a meta frame of a packed push.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct PackedPushMeta {
    /// As `PushRequest.edited_from`; several frames add up, and a path may be named once.
    #[serde(default)]
    pub edited_from: BTreeMap<String, Option<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PushResponse {
    pub branch: String,
    /// The branch's head commit after the push.
    pub head: String,
    /// The push created the branch; omitted when it already existed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub created: bool,
    /// The revisions the commits made, in commit order, each commit's by path. Empty for the first push to a repository
    /// with no commits: the client reads the branch afterwards.
    pub revisions: Vec<Revision>,
    /// Shared versions on other branches that a policy file in the push stranded; omitted when there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stranded: Vec<StrandedVersion>,
    /// Live locks that a policy file in the push released because their paths became shared; omitted when there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub released_locks: Vec<Lock>,
    /// With `revisions=paths`: each path the push changed, at its last revision in the push, by path; `revisions` is
    /// then empty. Omitted otherwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<PushedPath>,
    /// With `revisions=paths`: what the push made, every revision counted. Omitted otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts: Option<PushCounts>,
}

/// A path a push changed, at the last revision the push made of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PushedPath {
    pub path: String,
    /// Null for a shared path.
    #[schema(required = true)]
    pub revision: Option<u64>,
    /// The mode the path's last revision was made under.
    pub mode: Mode,
    /// The revision removes the path from the branch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PushCounts {
    /// Commits the push added to the branch.
    pub commits: u64,
    /// Revisions the commits made, deletions included.
    pub revisions: u64,
}

/// What a push answer lists of the revisions it made.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum PushRevisions {
    /// Every revision in full, in `revisions`.
    #[default]
    All,
    /// Each changed path at its last revision, in `paths`, with `counts`; the full revisions stay readable through the
    /// history routes.
    Paths,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct FetchRequest {
    /// The branches to fetch; every branch if empty. Ignored when `cursor` is given.
    #[serde(default)]
    pub branches: Vec<String>,
    /// Commits the client already has, normally its branch heads; ids the repository does not know are ignored.
    #[serde(default)]
    pub haves: Vec<String>,
    /// The `next` of the previous page.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Commits per page; the server's default and cap apply when omitted or larger.
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct FetchRef {
    pub branch: String,
    /// The branch's head when the fetch started; null for a branch with no commit.
    pub head: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct FetchCommit {
    pub id: String,
    /// Base64 of the commit's body, as in a push.
    pub data: String,
    /// The revisions the commit's pointer cache records: what it wrote and what a merge adopted, ordered by path.
    pub pointers: Vec<Revision>,
    /// The trees the commit adds against its first parent, as in a push.
    pub trees: Vec<PushObject>,
}

/// A packed fetch: the JSON fetch's negotiation, answered with one pack of every missing commit and tree, and blobs.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct PackedFetchRequest {
    /// The branches to fetch; every branch if empty.
    #[serde(default)]
    pub branches: Vec<String>,
    /// Commits the client already has, normally its branch heads; ids the repository does not know are ignored.
    #[serde(default)]
    pub haves: Vec<String>,
    /// A wanted branch, or a commit id, whose files at or under 1 MiB are sent as blobs; none when omitted.
    /// `refs/heads/<name>` names only a branch: `branch_not_found` when it is not a wanted one.
    #[serde(default)]
    pub blobs_at: Option<String>,
    /// A commit whose files the client already has, so their blobs are left out; ignored when the repository lacks it.
    #[serde(default)]
    pub blobs_since: Option<String>,
    /// With `blobs_at`: also list every file of that commit, as `/files` would, in meta frames after the first.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub files: bool,
}

/// The JSON of the first frame of a packed fetch.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PackedFetchMeta {
    /// Each wanted branch with the head the fetch is pinned to.
    pub refs: Vec<FetchRef>,
    /// The commit `blobs_at` named; null without one.
    #[serde(default)]
    pub blobs_at: Option<String>,
    /// With `files`: `PackedFetchFiles` frames follow this one, the last with `more` false; false when the server does
    /// not list them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub files: bool,
}

/// A meta frame after the first of a packed fetch: the next files of `blobs_at`, by path.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PackedFetchFiles {
    /// Each path with its revision, mode and file mode at `blobs_at`, and its live lock.
    pub files: Vec<FileEntry>,
    /// Another page of files follows.
    pub more: bool,
}

/// The query of a packed push.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct PackedPushQuery {
    /// The branch to push to; the default branch when omitted.
    #[serde(default)]
    pub branch: Option<String>,
    /// What the answer lists of the revisions made: `all` when omitted.
    #[serde(default)]
    pub revisions: Option<PushRevisions>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct FetchResponse {
    pub refs: Vec<FetchRef>,
    /// Parents before children.
    pub commits: Vec<FetchCommit>,
    /// Opaque; send it as `cursor` for the next page. Absent on the last page.
    pub next: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PutObjectResponse {
    /// The object's git blob id; for a chunk upload, the SHA-256 hex of its bytes.
    pub content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Shared,
    Exclusive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct FileEntry {
    pub path: String,
    pub mode: Mode,
    /// Head revision; null if the path is locked but has no file yet, and for a shared path.
    pub revision: Option<u64>,
    /// The file's git blob id at the commit read; absent for a path that is only locked, and from a server that
    /// predates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub content: Option<String>,
    /// The head revision's git file mode; `100644` when there is no revision.
    pub file_mode: FileMode,
    pub lock: Option<Lock>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct FilePage {
    pub entries: Vec<FileEntry>,
    /// Pass as `after` to fetch the next page; null on the last page.
    #[schema(required = true)]
    pub next_after: Option<String>,
    /// What the read was made at: the `ref` or `branch` asked for, resolved.
    #[serde(rename = "ref")]
    pub at: ReadRef,
}

/// Live paths that are one file on a disk that ignores case and Unicode form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CollisionGroup {
    /// The case-folded, NFC form the paths share; groups are ordered by it.
    pub key: String,
    /// One entry per path, listing its spellings. Spellings in one entry differ only in the extension's case or in
    /// Unicode form, so are the same path; different entries are separate names.
    pub names: Vec<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CollisionPage {
    pub groups: Vec<CollisionGroup>,
    /// Pass as `after` to fetch the next page; null on the last page.
    #[schema(required = true)]
    pub next_after: Option<String>,
    #[serde(rename = "ref")]
    pub at: ReadRef,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum RefKind {
    Branch,
    Tag,
    Commit,
}

/// A read target: a `ref` resolves to a branch, else a tag, else a commit id or unique abbreviation. Only a branch has
/// locks and takes writes; a tag or a commit is read-only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ReadRef {
    pub kind: RefKind,
    /// The branch or tag name, or the full commit id.
    pub name: String,
    /// The full id of the commit read, for a stable link; null only for a default branch with no commits.
    #[schema(required = true)]
    pub commit: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum TreeEntryKind {
    File,
    Folder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum TreeMode {
    Shared,
    Exclusive,
    /// A folder whose files do not all have the same mode.
    Mixed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TreeEntry {
    /// The last path segment.
    pub name: String,
    /// Repo-relative path; pass it as `path` to list a folder.
    pub path: String,
    pub kind: TreeEntryKind,
    pub mode: TreeMode,
    /// Git's mode of the file. Absent for a folder, and for a locked file the commit does not hold.
    #[serde(default)]
    pub file_mode: Option<FileMode>,
    /// The newest revision at or under the entry (`path` on it names the file). Absent for a file with a lock but no revision.
    pub last_change: Option<Revision>,
    /// The commit that last changed the entry, as `git log -1 -- path` names it, revision or not. Absent for a locked
    /// file the commit does not hold, and until the server has indexed the commit.
    #[serde(default)]
    pub last_commit: Option<String>,
    /// The live lock on a file; always absent for folders.
    pub lock: Option<Lock>,
    /// Live locks at any depth under a folder, 0 when read at a tag or commit; always absent for files.
    #[serde(default)]
    pub locked_count: Option<u64>,
}

/// A submodule in a listed folder: a link to a commit of another repository, not a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TreeSubmodule {
    /// The last path segment.
    pub name: String,
    pub path: String,
    /// The id of the commit it links to.
    pub commit: String,
    /// The commit that last changed the link, as `TreeEntry.last_commit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_commit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TreeListing {
    /// The listed folder; empty for the root.
    pub path: String,
    /// Folders first, then files, each by name.
    pub entries: Vec<TreeEntry>,
    /// The commits the `last_change` and `last_commit` of the entries name, each once.
    #[serde(default)]
    pub commits: Vec<CommitSubject>,
    /// What the read was made at: the `ref` or `branch` asked for, resolved.
    #[serde(rename = "ref")]
    pub at: ReadRef,
    /// The submodules directly in the folder, by name; they are not among `entries`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub submodules: Vec<TreeSubmodule>,
}

/// A file or lock event from the audit log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ActivityEntry {
    pub id: i64,
    pub at: DateTime<Utc>,
    /// Who acted. Member-only: absent, with `actor_current` and `actor_public`, for a caller with no role in a public
    /// repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    /// The actor's name now, when it differs from `actor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_current: Option<String>,
    /// The actor's public identity (the current name's account when renamed); absent when no active account holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_public: Option<PublicIdentity>,
    /// checkout, release, checkin, restore or force_unlock.
    pub action: String,
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RepoSummary {
    pub default_branch: String,
    pub branch_count: u32,
    /// Paths that exist in the commit `ref` resolves to.
    pub files: u64,
    /// Those of `files` the policy in force makes exclusive.
    pub exclusive_files: u64,
    pub shared_files: u64,
    /// Time of the newest revision; absent for an empty repository.
    pub updated_at: Option<DateTime<Utc>>,
    /// Live locks ordered by path, with their holders for a member.
    pub locks: Vec<Lock>,
    /// Newest first.
    pub activity: Vec<ActivityEntry>,
    /// What `files`, `exclusive_files`, `shared_files` and `updated_at` describe: the `ref` or `branch` asked for, resolved.
    #[serde(rename = "ref")]
    pub at: ReadRef,
}

/// The signed-in account, independent of any repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Account {
    /// Stable, never reused: the name can be recycled after a delete, the id cannot.
    pub id: String,
    pub user: String,
    /// Runs the server: may approve and disable accounts under `/v1/admin`.
    #[serde(default)]
    pub admin: bool,
    /// Whether the account has a password. False for an account created through external sign-in until it sets
    /// one, in which case `PUT /v1/me/password` takes no current password. Absent for a credential that is not
    /// full-scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_password: Option<bool>,
    /// True while an administrator-set one-time password stands: every other route answers `403
    /// password_change_required` until `PUT /v1/me/password` replaces it.
    #[serde(default)]
    pub password_change_required: bool,
    /// The account's profile; the email address is never part of it.
    #[serde(default)]
    pub profile: Profile,
    /// A second factor the account must still set up, with its deadline: the client's cue to nag. Absent when none is
    /// required or the account has one, and for a credential that is not full-scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub two_factor_required: Option<TwoFactorRequired>,
    /// The email the server records on the commits it makes for the account, and the CLI's default for local commits:
    /// the private commit address unless the account chose a verified one. Absent for a caller without an account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_email: Option<String>,
    /// What made this request. Always sent; absent only from an older server, which a client treats as not full scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<CallingCredential>,
    /// Present only while this request is an administrator acting as the account. The response then also leaves out
    /// `has_password`, `two_factor_required` and `commit_email`, and `password_change_required` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_session: Option<ActiveAccessSession>,
}

/// The credential behind a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CallingCredential {
    pub kind: CredentialKind,
    /// Whether it manages the account: a web session, a sign-in token (`pyn login`) or the development identity.
    pub full_scope: bool,
    /// Set when the credential is an agent token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentCredential>,
}

/// What the calling agent token is and may do, within what its account may at that moment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AgentCredential {
    /// The token's id.
    pub id: String,
    pub name: String,
    pub repository_access: RepositoryAccess,
    /// The grants it was given; empty with `full_access`.
    pub permissions: Vec<TokenPermission>,
    pub full_access: bool,
    /// Absent means the token never expires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CredentialKind {
    /// A web session cookie.
    Session,
    /// An administrator acting as the account.
    AccessSession,
    /// A bearer token; `full_scope` tells a sign-in token from a fine-grained one.
    Token,
    /// The development header, on a server with development auth on.
    Development,
}

/// A requirement that the account hold a second factor, and what happens at the deadline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TwoFactorRequired {
    /// `server` (an administrator requires it of everyone) or `organization`.
    pub by: String,
    /// The organization that requires it, when `by` is `organization`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    /// From this moment the account can only set up a second factor (`403 two_factor_enrolment_required`).
    pub deadline: DateTime<Utc>,
    /// True once the deadline has passed.
    pub enforced: bool,
}

/// Whether second factors are required, and the grace period.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TwoFactorSetting {
    pub required: bool,
    /// When the requirement was set; absent when none is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<DateTime<Utc>>,
    /// Days an account without a factor keeps full access after `since` (or after it was created).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grace_days: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SetTwoFactorRequest {
    pub required: bool,
    /// 0 to 90 days, default 7. Setting the same requirement again changes nothing; a different grace period starts
    /// the clock again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grace_days: Option<u32>,
}

/// A message for the account, shown by the web app until dismissed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Notice {
    pub id: String,
    /// `two_factor_reset`: an administrator reset the account's second factors.
    /// `sessions_revoked`: every session and sign-in on the server was ended.
    /// `passkey_clone_suspected`: a passkey was refused as a possible copy. `identity_linked`: a provider identity was linked.
    pub kind: String,
    pub detail: String,
    pub created_at: DateTime<Utc>,
}

/// The optional, user-edited part of an account: what others see on its profile page.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Profile {
    /// At most 64 characters, trimmed, no control characters.
    pub display_name: Option<String>,
    /// At most 160 characters; may span lines.
    pub bio: Option<String>,
    /// At most 64 characters.
    pub location: Option<String>,
    /// At most 64 characters.
    pub company: Option<String>,
    /// Up to 5 `http` or `https` URLs.
    #[serde(default)]
    pub links: Vec<String>,
    /// Where the avatar image is served, with a `v` parameter that changes when the image does; absent when the
    /// account has none.
    pub avatar_url: Option<String>,
    /// Which fields others may see. Present only for the account's own view; the other fields are already filtered
    /// by it, so a hidden one is absent (null, empty or no `avatar_url`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<ProfileVisibility>,
}

fn visible() -> bool {
    true
}

/// Per-field visibility of a profile. A missing field is visible.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProfileVisibility {
    #[serde(default = "visible")]
    pub display_name: bool,
    #[serde(default = "visible")]
    pub bio: bool,
    #[serde(default = "visible")]
    pub location: bool,
    #[serde(default = "visible")]
    pub company: bool,
    #[serde(default = "visible")]
    pub links: bool,
    #[serde(default = "visible")]
    pub avatar: bool,
    /// The list of repositories the account starred.
    #[serde(default = "visible")]
    pub starred: bool,
}

impl Default for ProfileVisibility {
    fn default() -> Self {
        Self {
            display_name: true,
            bio: true,
            location: true,
            company: true,
            links: true,
            avatar: true,
            starred: true,
        }
    }
}

/// The new profile text: every field is replaced, and one left out or blank is cleared.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct UpdateProfileRequest {
    pub display_name: Option<String>,
    pub bio: Option<String>,
    pub location: Option<String>,
    pub company: Option<String>,
    #[serde(default)]
    pub links: Vec<String>,
    /// Left out, the stored visibility is kept; given, it replaces it (a field missing from it is visible).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<ProfileVisibility>,
}

/// An account's public profile as the caller may see it: no email address, and only the repositories and
/// organizations the caller may know about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PublicProfile {
    /// Stable, never reused.
    pub id: String,
    pub user: String,
    pub created_at: DateTime<Utc>,
    pub profile: Profile,
    /// The repositories the user owns that the caller may see: public ones, and private ones where the caller has
    /// a role. `role` is the caller's.
    pub repositories: Vec<RepoInfo>,
    /// How many repositories are listed.
    pub repository_count: u64,
    /// How many repositories the user starred that the caller may see: what `GET /v1/users/{user}/starred` lists in
    /// all, 0 when the profile hides its stars from the caller.
    #[serde(default)]
    pub starred_count: u64,
    /// The organizations the user belongs to that the caller belongs to as well, with the caller's role; always
    /// empty when signed out.
    pub organizations: Vec<OrgInfo>,
}

/// An organization: a namespace that owns repositories.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OrgInfo {
    /// Stable and never reused: an organization recreated under a deleted name gets a new id.
    pub id: String,
    pub name: String,
    pub created_at: DateTime<Utc>,
    /// The caller's standing in it (`owner` or `member`); absent when they have none.
    #[schema(value_type = Option<OrgRole>)]
    pub role: Option<String>,
}

/// What an organization shows about itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OrgProfile {
    pub name: String,
    /// At most 256 characters; null when unset.
    pub description: Option<String>,
    /// 1 to 80 characters, shown beside the name; null when unset.
    #[serde(default)]
    pub display_name: Option<String>,
    /// An http or https website link of at most 200 characters, without credentials; null when unset.
    #[serde(default)]
    pub url: Option<String>,
    /// `/v1/orgs/{org}/avatar?v=` and the start of the image's hash; null when there is no avatar.
    pub avatar_url: Option<String>,
}

/// The organization profile text; each field that is blank or left out is cleared.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct UpdateOrgProfileRequest {
    pub description: Option<String>,
    /// 1 to 80 characters, no control characters.
    #[serde(default)]
    pub display_name: Option<String>,
    /// http or https only, at most 200 characters, no user name or password.
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateOrgRequest {
    /// Normalised to a canonical name (trimmed, spaces become `-`, lowercased); shares the namespace with user names: 2 to 39 letters, digits, `-` or `_`, not reserved. The typed form becomes the display name when it differs.
    pub name: String,
}

/// A server administrator or service credential creating an organization for an existing user.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AdminCreateOrgRequest {
    /// Same rules as `CreateOrgRequest.name`.
    pub name: String,
    /// An existing active user, who becomes the organization's first owner.
    pub owner: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateServiceCredentialRequest {
    /// 1 to 64 lowercase letters, digits, `-` or `_`; unique, and never reused after revocation.
    pub name: String,
    /// At least one of `manage_accounts`, `manage_organizations`, `manage_limits`, `manage_webhooks`, `manage_freeze`,
    /// `delete_accounts`.
    pub scopes: Vec<String>,
    /// The credential is refused from this instant on; it must be in the future. Omit for no expiry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    /// Addresses or CIDR blocks (`192.0.2.7`, `10.0.0.0/8`, `2001:db8::/32`) the credential may be used from, at most 64.
    /// Omit or leave empty to allow any address.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_sources: Vec<String>,
    /// Requests per minute this credential may make, at least 1. Omit to use the server default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_per_minute: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ServiceCredentialInfo {
    pub name: String,
    pub scopes: Vec<String>,
    /// The server administrator who created it.
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub last_used_at: Option<DateTime<Utc>>,
    /// The address of the last accepted request; absent when the server could not tell.
    #[serde(default)]
    pub last_used_from: Option<String>,
    /// When set and not in the future, the credential is expired: refused, but still listed.
    #[serde(default)]
    pub expires_at: Option<DateTime<Utc>>,
    /// Empty means any address.
    #[serde(default)]
    pub allowed_sources: Vec<String>,
    /// The credential's own limit in requests per minute; absent means the server default.
    #[serde(default)]
    pub rate_limit_per_minute: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreatedServiceCredential {
    /// Presented as a bearer credential. Shown once and never stored.
    pub secret: String,
    pub info: ServiceCredentialInfo,
}

// Fields typed by these are `String` in Rust and enums in the schema (`value_type`), so an unknown value in a
// request still reaches the handler and gets `invalid_request`.
/// An account's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AccountStatus {
    PendingVerification,
    PendingApproval,
    Active,
    Disabled,
}

/// Who may create an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum RegistrationMode {
    Open,
    Invite,
    Closed,
}

/// Whether a signed-out caller can read anything: `private` shows nothing, `public` shows public things.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum AccessMode {
    Private,
    Public,
}

/// A role in a repository, lowest to highest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Reader,
    Writer,
    Maintainer,
    Admin,
}

/// A person's standing in an organization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum OrgRole {
    Owner,
    Member,
}

/// Whether a creation rule permits or forbids.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum CreationEffect {
    Allow,
    Deny,
}

/// What a creation rule's subject names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum CreationSubjectKind {
    Team,
    User,
    Role,
}

/// Which repository visibilities a rule or policy covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum CreationScope {
    Public,
    Private,
    Both,
}

/// What members may create when no rule applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum MemberCreation {
    None,
    Private,
    Both,
}

/// What decides a member's effective role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MemberSource {
    Direct,
    Team,
    OrgOwner,
    /// The repository's base role, held by every member of the owning organization.
    Base,
}

/// What others may see of an account next to its name: the account name, display name and avatar address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PublicIdentity {
    pub user: String,
    pub display_name: Option<String>,
    /// Same form as `Profile.avatar_url`.
    pub avatar_url: Option<String>,
}

/// A person in the people directory: the public identity and the profile fields their owner shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PersonEntry {
    pub identity: PublicIdentity,
    pub bio: Option<String>,
    pub location: Option<String>,
    pub company: Option<String>,
    #[serde(default)]
    pub links: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PeoplePage {
    /// Ordered by account name.
    pub people: Vec<PersonEntry>,
    /// Pass as `after` to fetch the next page; null on the last page.
    #[schema(required = true)]
    pub next_after: Option<String>,
}

/// A person in an organization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OrgMember {
    pub user: String,
    /// The member's public identity; absent when the account is not active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<PublicIdentity>,
    #[schema(value_type = OrgRole)]
    pub role: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OrgMemberPage {
    /// Ordered by user name.
    pub members: Vec<OrgMember>,
    /// Pass as `after` to fetch the next page; null on the last page.
    #[schema(required = true)]
    pub next_after: Option<String>,
}

/// A pending offer of organization membership. It becomes a membership with `role` when `user` accepts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OrgInvitation {
    pub org: String,
    /// The invited user.
    pub user: String,
    #[schema(value_type = OrgRole)]
    pub role: String,
    pub invited_by: String,
    pub created_at: DateTime<Utc>,
    /// After this the invitation is gone and cannot be accepted.
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AddOrgMemberRequest {
    /// An existing user account.
    pub user: String,
    /// Defaults to `member`.
    #[serde(default)]
    #[schema(value_type = Option<OrgRole>)]
    pub role: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SetOrgRoleRequest {
    #[schema(value_type = OrgRole)]
    pub role: String,
}

/// The caller and what they may do in one repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Me {
    /// The id of `user`.
    pub user_id: String,
    pub user: String,
    pub permissions: Vec<String>,
    /// Whether the server's delete rule lets this caller, with this credential, delete the repository.
    pub can_delete: bool,
    /// Holds no role here and reads only because the repository is public.
    #[serde(default)]
    pub outsider: bool,
}

/// Public: anyone, signed in or not, may read the repository. Private: members only, and everyone else gets 404.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    Public,
    Private,
}

fn default_true() -> bool {
    true
}

/// Where a repository's read-only default came from, most specific first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ReadOnlySource {
    Repository,
    Organization,
    #[default]
    Default,
}

/// An organization's repository defaults; a field that is absent or null is not set by the organization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OrgSettingsInfo {
    /// Whether the organization's repositories make exclusive files read-only until their lock is held, where a
    /// repository's own `.pyn/pyn.toml` does not say; unset means the built-in default (on).
    #[serde(default)]
    pub exclusive_read_only: Option<bool>,
    /// The base role a new repository of the organization starts with; unset means none. Existing repositories keep
    /// their own.
    #[serde(default)]
    #[schema(value_type = Option<Role>)]
    pub base_role: Option<String>,
    /// Whether agent tokens may reach the organization's repositories; on unless turned off.
    #[serde(default = "agent_tokens_on")]
    pub agent_tokens: bool,
}

fn agent_tokens_on() -> bool {
    true
}

/// Replaces the organization's settings: a field left out or null is cleared, except `agent_tokens`, which stays as it
/// was so a request that does not know it cannot turn agent tokens back on.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct SetOrgSettingsRequest {
    #[serde(default)]
    pub exclusive_read_only: Option<bool>,
    #[serde(default)]
    #[schema(value_type = Option<Role>)]
    pub base_role: Option<String>,
    /// Allows or refuses agent tokens in the organization's repositories. Only a person can change it; refusing
    /// releases the locks agents hold there.
    #[serde(default)]
    pub agent_tokens: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RepoInfo {
    /// Stable, never reused and unchanged by a rename; a deleted repository's id is never issued again.
    pub id: String,
    /// The id of `owner`, a user or an organization.
    pub owner_id: String,
    pub owner: String,
    /// The owner's public identity: a user's as a stranger sees it (a hidden display name or avatar is null), an
    /// organization's avatar with a null display name; absent when no active account holds the name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_identity: Option<PublicIdentity>,
    pub name: String,
    /// The branch whose `.pyn/pyn.toml` is the policy and that requests naming no branch use.
    #[serde(default)]
    #[schema(required = true)]
    pub default_branch: String,
    /// One line of plain text for the About block; null when unset.
    #[serde(default)]
    #[schema(required = true)]
    pub description: Option<String>,
    /// Named links for the About block, shown as `<name>: <url>`, in the owner's order; empty when none.
    #[serde(default)]
    #[schema(required = true)]
    pub links: Vec<RepoLink>,
    /// Lowercase labels set by the owner, in their order; empty when none.
    #[serde(default)]
    #[schema(required = true)]
    pub topics: Vec<String>,
    /// `/v1/repos/{owner}/{name}/icon?v=` and the start of the image's hash; null when the repository has no icon,
    /// and a client then shows the owner's avatar.
    #[serde(default)]
    #[schema(required = true)]
    pub icon_url: Option<String>,
    /// Bytes of each programming language at the head of the default branch, largest first; empty for an empty
    /// repository or one with no recognised source files. A client computes percentages from `bytes`.
    #[serde(default)]
    #[schema(required = true)]
    pub languages: Vec<LanguageShare>,
    /// The first entry of `languages`; null when there is none.
    #[serde(default)]
    #[schema(required = true)]
    pub language: Option<String>,
    /// When the newest commit of the default branch was made; null for an empty repository.
    #[serde(default)]
    #[schema(required = true)]
    pub updated_at: Option<DateTime<Utc>>,
    /// The repository this one was forked from; null for an original, when the source was deleted, and when the
    /// caller cannot see the source.
    #[serde(default)]
    #[schema(required = true)]
    pub fork_of: Option<RepoRef>,
    /// How many repositories were forked from this one, whoever owns them and whatever their visibility.
    #[serde(default)]
    #[schema(required = true)]
    pub fork_count: u64,
    /// An administrator's restriction and its reason; null for a repository that works normally. A disabled
    /// repository appears only in listings: opening it answers `403 repo_disabled`.
    #[serde(default)]
    #[schema(required = true)]
    pub restriction: Option<RepoRestriction>,
    /// Whether people who can read this private repository may fork it; a public one can always be forked.
    #[serde(default)]
    #[schema(required = true)]
    pub allow_private_forks: bool,
    pub visibility: Visibility,
    /// How long a lock lasts before it expires unless renewed.
    pub lease_hours: u32,
    /// Locks one user may hold in the repository: the policy file's `meta.max_locks_per_user` if it sets one, else
    /// the repository setting, else the server default.
    pub max_locks_per_user: u32,
    /// The repository setting alone; absent when it follows the server default. Not in force while the policy file sets one.
    pub max_locks_per_user_setting: Option<u32>,
    /// True when `.pyn/pyn.toml` sets the limit; the setting then cannot be changed.
    pub max_locks_set_by_policy: bool,
    /// The policy file's `meta.max_lease_hours`: the longest one lock may be held, renewals included; absent when it
    /// sets none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lease_hours: Option<u32>,
    /// Whether exclusive files are read-only in a work tree until their lock is held: the policy file's
    /// `meta.exclusive_read_only`, else the owning organization's setting, else on.
    #[serde(default = "default_true")]
    pub exclusive_read_only: bool,
    /// Which of the three decided `exclusive_read_only`.
    #[serde(default)]
    pub exclusive_read_only_source: ReadOnlySource,
    pub created_at: DateTime<Utc>,
    /// How many accounts starred the repository. Anyone who can read the repository sees it, private ones included.
    #[serde(default)]
    #[schema(required = true)]
    pub star_count: u64,
    /// Whether the caller starred it; false for a signed-out caller.
    #[serde(default)]
    #[schema(required = true)]
    pub starred: bool,
    /// The caller's role in the repository; absent when they have none.
    #[schema(value_type = Option<Role>)]
    pub role: Option<String>,
    /// The caller's watch level; null when they chose none, and for a signed-out caller.
    #[serde(default)]
    #[schema(required = true)]
    pub watching: Option<WatchLevel>,
    /// How many accounts watch the repository at `all` or `locks`. Anyone who can read the repository sees it.
    #[serde(default)]
    #[schema(required = true)]
    pub watcher_count: u64,
}

/// A repository's address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RepoRef {
    pub owner: String,
    pub name: String,
}

/// Body of `POST /v1/repos/{owner}/{name}/forks`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct ForkRepoRequest {
    /// The namespace to fork into: the caller, or an organization whose repository-creation policy allows the source's
    /// visibility. Defaults to the caller.
    #[serde(default)]
    pub owner: Option<String>,
    /// Defaults to the source's name.
    #[serde(default)]
    pub name: Option<String>,
    /// Copy only the default branch: its history, the tags pointing into it, and the uploads and LFS objects that
    /// history names. `false` copies every branch and tag. Defaults to `true`.
    #[serde(default)]
    pub default_branch_only: Option<bool>,
}

/// One programming language's share of a repository, detected from file names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct LanguageShare {
    /// A display name such as `Rust` or `C++`.
    pub name: String,
    pub bytes: u64,
}

/// What a watcher hears about: every event of the repository, only its lock events, or nothing at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum WatchLevel {
    All,
    Locks,
    Ignore,
}

/// The caller's watch level on a repository and how many accounts watch it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct WatchState {
    /// Null when the caller chose no level.
    #[schema(required = true)]
    pub level: Option<WatchLevel>,
    pub watchers: u64,
}

/// Body of `PUT /v1/repos/{owner}/{name}/watch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SetWatchRequest {
    pub level: WatchLevel,
}

/// One repository in the caller's list of watched repositories.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct WatchedRepo {
    pub level: WatchLevel,
    /// When the level was last set.
    pub updated_at: DateTime<Utc>,
    pub repo: RepoInfo,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct WatchedRepoPage {
    /// Most recently changed first.
    pub repos: Vec<WatchedRepo>,
    /// Pass as `before` to fetch the next, older page; null on the last page.
    #[schema(required = true)]
    pub next_before: Option<String>,
}

/// A repository's star count and whether the caller starred it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct StarState {
    pub starred: bool,
    pub count: u64,
}

/// One repository in an account's list of stars.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct StarredRepo {
    pub starred_at: DateTime<Utc>,
    pub repo: RepoInfo,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct StarredRepoPage {
    /// Newest star first.
    pub repos: Vec<StarredRepo>,
    /// Pass as `before` to fetch the next, older page; null on the last page.
    #[schema(required = true)]
    pub next_before: Option<String>,
}

/// A repository in the administrator's listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AdminRepoEntry {
    pub id: String,
    pub owner: String,
    pub name: String,
    pub visibility: Visibility,
    pub created_at: DateTime<Utc>,
}

/// One page of every repository on the server, of any visibility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AdminRepoPage {
    /// Ordered by owner, then name.
    pub repos: Vec<AdminRepoEntry>,
    /// Pass as `after` to fetch the next page; null on the last page.
    #[schema(required = true)]
    pub next_after: Option<String>,
}

/// An organization in the administrator's listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AdminOrgEntry {
    pub id: String,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub member_count: u64,
}

/// One page of every organization on the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AdminOrgPage {
    /// Ordered by name.
    pub organizations: Vec<AdminOrgEntry>,
    /// Pass as `after` to fetch the next page; null on the last page.
    #[schema(required = true)]
    pub next_after: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RepoPage {
    /// Ordered by owner, then name.
    pub repos: Vec<RepoInfo>,
    /// Pass as `after` to fetch the next page; null on the last page.
    #[schema(required = true)]
    pub next_after: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateRepoRequest {
    /// The namespace to create it in: the caller's own account name, or an organization whose repository-creation
    /// policy lets them. Defaults to the caller.
    pub owner: Option<String>,
    /// Normalised to a canonical name (trimmed, spaces become `-`, lowercased): 1 to 100 letters, digits, `-`, `_` or `.`, starting with a letter or digit and not ending in `.`.
    pub name: String,
    /// Defaults to `private`.
    pub visibility: Option<Visibility>,
    /// Defaults to 8.
    pub lease_hours: Option<u32>,
    /// Locks one user may hold; defaults to the server's. A limit in the repository's policy file overrides it.
    pub max_locks_per_user: Option<u32>,
    /// Defaults to `true`: the first commit holds `.pyn/pyn.toml` with the starter policy (shared by default, exclusive
    /// rules for object and binary files). `false` leaves the repository empty, under the server's initial policy.
    pub starter_policy: Option<bool>,
    /// The starter policy's `[meta] default`: whether paths no entry covers are `shared` or `exclusive`. Defaults to
    /// `shared`; ignored when `starter_policy` is `false`.
    pub starter_default: Option<Mode>,
    /// One line, at most 350 characters; blank means none.
    #[serde(default)]
    pub description: Option<String>,
    /// At most two named links; entries with a blank name and url are dropped.
    #[serde(default)]
    pub links: Option<Vec<RepoLink>>,
    /// At most 20 topics of 1 to 50 lowercase letters, digits or `-`; uppercase is lowered and repeats dropped.
    #[serde(default)]
    pub topics: Option<Vec<String>>,
    /// Whether people who can read the repository may fork it while it is private. Defaults to `false`.
    #[serde(default)]
    pub allow_private_forks: Option<bool>,
    /// The name of the default branch, by git's ref rules. Defaults to `main`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
    /// `pyn.toml` text for importing history: it replaces the server's initial policy until the default branch has a
    /// `.pyn/pyn.toml`. Needs `starter_policy` `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_policy: Option<String>,
}

/// A named link in a repository's About block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RepoLink {
    /// 1 to 40 characters with no control characters, trimmed.
    pub name: String,
    /// An http or https link of at most 200 bytes, without credentials.
    pub url: String,
}

/// Fields left out stay as they are.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct UpdateRepoRequest {
    /// The new name, normalised like a new repository's.
    pub name: Option<String>,
    /// Changing it needs the owner with admin rights and is recorded in the audit log.
    pub visibility: Option<Visibility>,
    pub lease_hours: Option<u32>,
    /// A number sets the limit, `null` returns to the server default. Refused while the policy file sets one.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<u32>)]
    pub max_locks_per_user: Option<Option<u32>>,
    /// One line, at most 350 characters; `null` or blank clears it.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<String>)]
    pub description: Option<Option<String>>,
    /// Replaces every link, at most two; `[]` removes them all and entries with a blank name and url are dropped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub links: Option<Vec<RepoLink>>,
    /// Replaces every topic; `[]` removes them all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topics: Option<Vec<String>>,
    /// Whether people who can read the repository may fork it while it is private.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_private_forks: Option<bool>,
    /// The branch to make the default. It must exist (any name while the repository has no commits) and hold the
    /// same `.pyn/pyn.toml` revision as the current default branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
}

/// Tells an explicit `null` (`Some(None)`) from an absent field (`None`).
fn present<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::deserialize(d).map(Some)
}

/// One permission of a fine-grained token: a resource at a level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TokenPermission {
    /// Repository permissions: `metadata`, `contents`, `locks`, `policy`, `members`, `administration`, `audit` or `issues`.
    /// Organization permissions, for an organization owner: `org_members`, `org_teams`, `org_administration` or
    /// `org_audit`. Account permissions, for the caller's own account as owner: `account_profile`,
    /// `account_ssh_keys` or `account_locks`.
    pub resource: String,
    /// `read` or `write` (write includes read); `admin` for `locks` only (includes write). `org_audit` and
    /// `account_locks` take `read` only.
    pub level: String,
}

/// Which repositories of the token's owner it reaches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RepositoryAccess {
    /// `public` (none beyond the public repositories every token can read), `all` (every repository the owner
    /// has now and later) or `selected` (only `repos`).
    pub mode: String,
    /// `owner/name` of each selected repository, all owned by the token's owner (any the account can use for an agent
    /// token); empty unless `selected`.
    #[serde(default)]
    pub repos: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateTokenRequest {
    pub name: String,
    pub description: Option<String>,
    /// The resource owner: the caller's own account or an organization they belong to. Defaults to the caller.
    pub owner: Option<String>,
    /// When the token expires; without it and without `never` the token lasts 30 days.
    pub expires_at: Option<DateTime<Utc>>,
    /// Never expires; not combinable with `expires_at`.
    #[serde(default)]
    pub never: bool,
    pub repository_access: RepositoryAccess,
    /// Metadata read is implied for `all` and `selected`, which need at least one repository permission; `public`
    /// takes no repository permissions. Organization and account permissions go with any repository access.
    #[serde(default)]
    pub permissions: Vec<TokenPermission>,
    /// Make it an agent token, whose locks are its own. It takes repository permissions only, with `selected` or `all`
    /// repositories of any owner the caller can use, and no `owner`; the caller's rights in each are its ceiling on every
    /// request. Its name is unique among the caller's working agent tokens, ignoring case.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub agent: bool,
    /// For an agent token, instead of `permissions`: everything the caller may do in its repositories and, with `all`,
    /// creating repositories and managing organizations. Never account management or server administration.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub full_access: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TokenInfo {
    pub id: String,
    /// The account that created the token and whose role it is capped by.
    pub user: String,
    pub name: String,
    pub description: Option<String>,
    /// The resource owner.
    pub owner: String,
    pub repository_access: RepositoryAccess,
    /// Empty for an agent token with `full_access`.
    pub permissions: Vec<TokenPermission>,
    /// An agent token. Present only in the account's own listing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub agent: bool,
    /// An agent token that may do everything its account may in its repositories. Present only in the account's own
    /// listing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub full_access: bool,
    /// Issued by `pyn login`: a full-scope credential rather than a fine-grained token.
    pub sign_in: bool,
    pub created_at: DateTime<Utc>,
    /// Absent means the token never expires.
    pub expires_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub last_used_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreatedToken {
    /// The token to present as a bearer credential. Shown once and never stored.
    pub token: String,
    pub info: TokenInfo,
    /// `POST /v1/login` only: proof that this device signed in to the account; keep it and send it as
    /// `device_proof` at the next sign-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_proof: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RoleGrant {
    #[schema(value_type = Role)]
    pub role: String,
    pub permissions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SetRoleRequest {
    pub permissions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Member {
    pub user: String,
    /// The member's public identity; absent when the account is not active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<PublicIdentity>,
    /// The effective role: the highest of the direct grant, team grants, organization ownership and the base role.
    #[schema(value_type = Role)]
    pub role: String,
    #[schema(value_type = MemberSource)]
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct MemberPage {
    /// Ordered by user name.
    pub members: Vec<Member>,
    /// Pass as `after` to fetch the next page; null on the last page.
    #[schema(required = true)]
    pub next_after: Option<String>,
}

/// A team of the owning organization and its role in a repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RepoTeam {
    /// Stable id of the team; never reused after a delete.
    pub team_id: String,
    pub slug: String,
    pub name: String,
    pub description: String,
    #[schema(value_type = Role)]
    pub role: String,
}

/// The role every member of the owning organization holds on a repository; `null` is none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RepoBaseRole {
    #[schema(value_type = Option<Role>)]
    pub role: Option<String>,
}

/// Sets the repository's base role; `null` or left out removes it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct SetBaseRoleRequest {
    #[serde(default)]
    #[schema(value_type = Option<Role>)]
    pub role: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SetTeamRoleRequest {
    #[schema(value_type = Role)]
    pub role: String,
}

/// A repository where a team holds a role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TeamRepo {
    /// `owner/name`.
    pub repo: String,
    #[schema(value_type = Role)]
    pub role: String,
}

/// A team of an organization with its members and repository roles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TeamInfo {
    /// Stable id: never changes and is never issued again after a delete, so key data on it, not the slug.
    pub id: String,
    pub slug: String,
    pub name: String,
    pub description: String,
    pub created_at: DateTime<Utc>,
    /// User names, ordered.
    pub members: Vec<String>,
    /// Ordered by repository address.
    pub repos: Vec<TeamRepo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateTeamRequest {
    /// The display name: 1 to 100 characters, trimmed.
    pub name: String,
    /// Unique in the organization: 1 to 39 lowercase letters, digits, `-` or `_`, starting with a letter or digit.
    /// Derived from the name when left out: trimmed, each run of whitespace one `-`, lowercased, other characters a slug
    /// cannot hold dropped, runs of `-` collapsed and leading or trailing `-` and `_` trimmed. The response carries it.
    #[serde(default)]
    pub slug: Option<String>,
    /// At most 500 characters; defaults to empty.
    #[serde(default)]
    pub description: Option<String>,
}

/// Fields left out stay as they are.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UpdateTeamRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

/// An organization's repository-creation policy. Owners can always create repositories and are not listed in it.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RepoPolicyInfo {
    /// What members may create when no rule applies; `none` (owners only) is the default.
    #[schema(value_type = MemberCreation)]
    pub member_creation: String,
    /// Ordered by kind, subject, then effect.
    pub rules: Vec<CreationRuleInfo>,
}

/// A subject holds at most one rule per effect. A matching `deny` beats any `allow`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreationRuleInfo {
    #[schema(value_type = CreationEffect)]
    pub effect: String,
    #[schema(value_type = CreationSubjectKind)]
    pub kind: String,
    /// The team slug, user name, or organization role (`owner` or `member`).
    pub subject: String,
    #[schema(value_type = CreationScope)]
    pub scope: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SetRepoPolicyRequest {
    #[schema(value_type = MemberCreation)]
    pub member_creation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SetCreationRuleRequest {
    #[schema(value_type = CreationScope)]
    pub scope: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SetMemberRequest {
    #[schema(value_type = Role)]
    pub role: String,
}

/// Chunk digests to check against the server's object store.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MissingObjectsRequest {
    /// SHA-256 hex of each chunk's bytes; at most 10000.
    pub hashes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct MissingObjectsResponse {
    /// The digests from the request that the server does not store.
    pub missing: Vec<String>,
}

/// Chunks already uploaded as objects, to be joined into one object.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AssembleObjectRequest {
    /// SHA-256 hex digests of stored chunks, in order; each at most 4 MiB.
    pub chunks: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PolicyPreviewRequest {
    /// The proposed contents of `.pyn/pyn.toml`.
    pub content: String,
}

/// The collaboration mode of a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum PolicyMode {
    Shared,
    Exclusive,
}

/// One path entry of the policy, in the order the file lists them (exclusive entries, then shared).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PolicyRule {
    /// The entry as written: an exact path, a glob, or a folder with a trailing `/`.
    pub pattern: String,
    pub mode: PolicyMode,
}

/// Where the active policy came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum PolicySource {
    /// `.pyn/pyn.toml` at the default branch head.
    File,
    /// The server's initial policy: the repository has no policy file yet, or the file is invalid.
    Initial,
}

/// The mode of one requested path and the rule that decided it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PolicyPath {
    pub path: String,
    pub mode: PolicyMode,
    /// The deciding entry; absent when the default mode (or the policy file's own rule) applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<PolicyPathRule>,
}

/// The entry of `rules` that decided a path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PolicyPathRule {
    /// Position in `rules`.
    pub index: u32,
    pub pattern: String,
}

/// The policy in force at the default branch head.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ActivePolicy {
    /// The mode of a path no rule covers.
    pub default_mode: PolicyMode,
    pub rules: Vec<PolicyRule>,
    pub source: PolicySource,
    /// The default branch head the policy was read at; absent before the first commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Set when `.pyn/pyn.toml` is invalid at the head and the initial policy is shown instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// One entry per `path` query parameter, in request order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<PolicyPath>,
}

/// What a proposed policy would change in the repository, without applying it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PolicyPreview {
    /// Paths that are exclusive now and would become shared.
    pub to_shared: Vec<String>,
    /// Paths that are shared now and would become exclusive.
    pub to_exclusive: Vec<String>,
    /// Live locks that would be released because their path becomes shared.
    pub released_locks: Vec<Lock>,
    /// Diverged shared versions on other branches of the paths that would become exclusive; each would be stranded.
    #[serde(default)]
    pub stranded: Vec<StrandedVersion>,
    /// Paths where `lockable` in `.gitattributes` (at the default branch tip) and the proposed policy's mode disagree. Advisory: the policy stays the authority.
    #[serde(default)]
    pub disagreements: Vec<LockableDisagreement>,
}

/// A path whose `lockable` attribute and policy mode disagree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct LockableDisagreement {
    pub path: String,
    pub kind: LockableDisagreementKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LockableDisagreementKind {
    /// Marked `lockable`, but the policy makes it shared.
    LockableShared,
    /// Exclusive in the policy, but not marked `lockable`.
    ExclusiveNotLockable,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ForceUnlockRequest {
    pub path: String,
    /// Why the lock is being removed; required and recorded in the audit log.
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AuditEntry {
    pub id: i64,
    pub at: DateTime<Utc>,
    /// The name the event was recorded with; the log never rewrites it.
    pub actor: String,
    /// The actor's name now, when it differs from `actor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_current: Option<String>,
    /// The actor's public identity (the current name's account when renamed); absent when no active account holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_public: Option<PublicIdentity>,
    /// The administrator who acted as `actor` in an access session; absent for an ordinary request. Covered by `hash`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acting_admin: Option<String>,
    pub action: String,
    pub path: Option<String>,
    /// What happened, in words; times the event names are in `times`, not here.
    pub detail: String,
    /// Times the event names, by name (`expires_at`, `purge_at`, `written_at`), for clients to format; absent when none. Covered by `hash`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub times: BTreeMap<String, DateTime<Utc>>,
    /// SHA-256 hex over the event's canonical encoding, which includes `previous`.
    pub hash: String,
    /// The hash of the preceding event in the same log; absent for the first.
    pub previous: Option<String>,
    /// The request that caused the event. Absent for background work and for events older servers wrote. Not covered
    /// by `hash`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// The user action the event belongs to; see `request_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
}

/// The accounts that wrote revisions on a branch, for a history author filter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct HistoryAuthors {
    /// Account names as written in the revisions (what `author` filters on), sorted; a renamed account's older revisions keep its old name.
    pub authors: Vec<String>,
    /// What the read was made at: the `ref` or `branch` asked for, resolved.
    #[serde(rename = "ref")]
    pub at: ReadRef,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct HistoryPage {
    /// With `path`: that path's revisions, oldest first. Without: newest first.
    pub revisions: Vec<Revision>,
    /// The commits the revisions name, each once.
    #[serde(default)]
    pub commits: Vec<CommitSubject>,
    /// Pass as `before` to fetch the next page (the next newer one with `path`, the next older one without); null on the last page.
    #[schema(required = true)]
    pub next_cursor: Option<String>,
    /// What the read was made at: the `ref` or `branch` asked for, resolved.
    #[serde(rename = "ref")]
    pub at: ReadRef,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AuditPage {
    /// Newest first.
    pub entries: Vec<AuditEntry>,
    /// Pass as `before` to fetch the next, older page; null on the last page.
    #[schema(required = true)]
    pub next_before: Option<i64>,
}

/// What kind of change a recent activity entry records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    /// A file version written or deleted by a checkin or push, or restored (`checkin`, `delete`, `restore`).
    Push,
    /// `branch_created`, `branch_deleted`, `branch_renamed`, `branch_merged`.
    Branch,
    /// `tag_created`, `tag_deleted`.
    Tag,
    /// `checkout` (a lock taken), `release`, `force_unlock`.
    Lock,
    /// `member_added`, `member_removed`, `role_changed`, `role_permissions_changed`, `team_access_set`,
    /// `team_access_removed`, `base_role_changed`; only where the caller holds `view_audit` or `manage_users`.
    Access,
    /// `pull_opened`, `pull_reviewed`, `pull_merged`, `pull_closed`, `pull_reopened`; the entry carries `pull`. A token
    /// sees them in a private repository only with `contents:read`.
    Pull,
}

/// The pull request of an activity entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ActivityPull {
    pub number: u64,
    /// Its title now.
    pub title: String,
    /// The verdict of a `pull_reviewed` entry: `comment`, `approve` or `request_changes`; absent for the others.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_state: Option<String>,
}

/// One event in a repository the caller can read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RecentActivity {
    /// Unique across every kind and decreasing down the list: the audit event id, or for a `pull` entry an id of the same
    /// sequence that names no audit event. Pass the last one as `before` for older entries.
    pub id: i64,
    pub at: DateTime<Utc>,
    /// The repository's owner and name now.
    pub owner: String,
    pub name: String,
    pub kind: ActivityKind,
    /// The audit action, such as `checkin` or `branch_created`, or what happened to the pull request.
    pub action: String,
    /// The name the event was recorded with, or for a `pull` entry the account's name now. Member-only: absent, with
    /// `actor_current`, `actor_public` and `acting_admin`, in a public repository where the caller has no role (one they
    /// watch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    /// The actor's name now, when it differs from `actor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_current: Option<String>,
    /// The actor's public identity; absent when no active account holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_public: Option<PublicIdentity>,
    /// The administrator who acted as `actor` in an access session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acting_admin: Option<String>,
    /// The file the event is about, for push and lock events.
    pub path: Option<String>,
    /// The pull request a `pull` entry is about; absent for every other kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull: Option<ActivityPull>,
    pub detail: String,
    /// Times the event names, by name, for clients to format; absent when none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub times: BTreeMap<String, DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RecentActivityPage {
    /// Newest first.
    pub entries: Vec<RecentActivity>,
    /// Pass as `before` to fetch the next, older page; null on the last page.
    #[schema(required = true)]
    pub next_before: Option<i64>,
}

/// What this server supports beyond the base API; a client checks it before it relies on a newer route.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ServerCapabilities {
    /// The server accepts pushed commits and serves fetches (`/push`, `/fetch`), so a client may keep commits locally.
    pub local_commits: bool,
    /// The server can register and sign in with passkeys: it has a public address WebAuthn accepts (a host name over
    /// https, or localhost). Without it, only authenticator apps are offered.
    #[serde(default)]
    pub passkeys: bool,
    /// The server's release version; empty when an older server did not report one.
    #[serde(default)]
    #[schema(required = true)]
    pub version: String,
    /// The commit the server binary was built from; null when the build did not record one.
    #[serde(default)]
    pub revision: Option<String>,
    /// The server takes and serves packed transfers (`/push/packed`, `/fetch/packed`); false from an older server.
    #[serde(default)]
    pub packed_transfer: bool,
    /// A pushed commit's `pyn-restored-from` header records a restore; an older server records an ordinary revision.
    #[serde(default)]
    pub push_restores: bool,
    /// A push may carry the unpublished commits its merges bring in (side commits); an older server needs them pushed
    /// first.
    #[serde(default)]
    pub push_side_commits: bool,
    /// `POST /v1/tokens` makes agent tokens; an older server ignores `agent` and makes an ordinary token.
    #[serde(default)]
    pub agent_tokens: bool,
    /// The first push to a repository with no commits is accepted whole, as an import: merges, unrelated roots and
    /// policy changes on side branches included, with no lock asked for. An older server refuses such a push.
    #[serde(default)]
    pub push_import: bool,
    /// A push may say what its exclusive edits were made from (`edited_from`), and the server checks it.
    #[serde(default)]
    pub push_edited_from: bool,
    /// A push may carry commits that change no file; an older server refuses them.
    #[serde(default)]
    pub push_empty_commits: bool,
    /// Pushed trees may hold submodule entries, which are kept and not worked with; an older server refuses them.
    #[serde(default)]
    pub submodules: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RegistrationInfo {
    #[schema(value_type = RegistrationMode)]
    pub registration: String,
    /// With `open` registration: sign-up needs an email address, and the account stays inactive until its
    /// link is followed. `/v1/registration` reports false in other modes; `/v1/admin/registration` does not.
    #[serde(default)]
    pub email_verification: bool,
    /// With `open` registration: an administrator approves each new account after it is verified. Reported as above.
    #[serde(default)]
    pub approval: bool,
}

/// Whether first-run setup has happened; carries no secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SetupStatus {
    pub initialised: bool,
    /// Set once setup recorded a name.
    pub server_name: Option<String>,
    /// What setup recorded; before setup, the address the server is configured with.
    pub public_url: String,
    /// What setup recorded, or the configured default before setup.
    #[schema(value_type = RegistrationMode)]
    pub registration: String,
    /// What setup recorded or an administrator set later; before setup, the configured default.
    #[schema(value_type = AccessMode)]
    pub access_mode: String,
}

/// The server's access mode, as read and as changed by an administrator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ServerAccess {
    #[schema(value_type = AccessMode)]
    pub access_mode: String,
}

/// The registration mode an administrator sets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ServerRegistration {
    #[schema(value_type = RegistrationMode)]
    pub registration: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SetupRequest {
    /// The one-time setup token printed by the server on first run (stderr) or from its `PYN_SETUP_TOKEN` setting.
    pub token: String,
    /// The first administrator's user name.
    pub username: String,
    pub password: String,
    pub email: Option<String>,
    pub server_name: Option<String>,
    /// The address people reach the web app at; verification links use it.
    pub public_url: Option<String>,
    #[schema(value_type = RegistrationMode)]
    pub registration: String,
    /// Omit it to take the server's configured default (`PYN_ACCESS`, else `private`).
    #[serde(default)]
    #[schema(value_type = Option<AccessMode>)]
    pub access_mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SetupCompleted {
    /// The first administrator, who can now sign in with the password.
    pub user: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RegisterRequest {
    pub username: String,
    pub password: String,
    /// Required when the server is invite only.
    pub invite: Option<String>,
    /// Required when the server is open and verifies email addresses (`RegistrationInfo.email_verification`).
    pub email: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Registered {
    pub user: String,
    /// `active`, or what the account still needs: `pending_verification` (follow the link in the email) or
    /// `pending_approval` (an administrator must approve it).
    #[schema(value_type = AccountStatus)]
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct VerifyEmailRequest {
    /// The token from the verification link.
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ResendVerificationRequest {
    pub email: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PasswordResetRequest {
    /// A user name or a verified email address.
    pub account: String,
}

#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct PasswordResetConfirm {
    /// The token from the emailed link.
    pub token: String,
    /// The new password; the same rules as at sign-up.
    pub new: String,
}

impl std::fmt::Debug for PasswordResetConfirm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PasswordResetConfirm")
            .finish_non_exhaustive()
    }
}

/// An account as an administrator sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AccountInfo {
    /// Stable, never reused.
    pub id: String,
    pub user: String,
    pub email: Option<String>,
    pub email_verified: bool,
    #[schema(value_type = AccountStatus)]
    pub status: String,
    pub disabled_at: Option<DateTime<Utc>>,
    pub disabled_reason: Option<String>,
    /// When the account's scheduled deletion runs, as in `GET /v1/account/deletion`; null when none is scheduled
    /// (an account disabled with no schedule is deleted by the server's retention setting instead). Filled on
    /// `GET /v1/admin/users`.
    #[serde(default)]
    pub purge_at: Option<DateTime<Utc>>,
    pub admin: bool,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct DisableAccountRequest {
    /// Shown to administrators; not to the account holder.
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
    /// The authenticator-app code (or a recovery code) of an account with a second factor. Without it such an
    /// account gets `401 second_factor_required` after a right password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// `POST /v1/session` only: stay signed in for `PYN_SESSION_REMEMBER_DAYS` instead of `PYN_SESSION_DAYS`.
    /// Absent or false keeps the usual lifetime.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remember: bool,
    /// `POST /v1/login` only: the proof an earlier sign-in from this device returned. A web session uses a
    /// cookie instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_proof: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ChangePasswordRequest {
    /// Required when the account already has a password.
    pub current: Option<String>,
    pub new: String,
}

/// A second factor the account has turned on.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TwoFactorFactor {
    pub id: String,
    /// `totp` (an authenticator app).
    pub kind: String,
    pub label: String,
    pub created_at: DateTime<Utc>,
}

/// The caller's second-factor state.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TwoFactorStatus {
    /// Whether the account has a confirmed factor or a passkey, so sign-in asks for a second step.
    pub enabled: bool,
    pub factors: Vec<TwoFactorFactor>,
    /// Passkeys and security keys; each one also counts as a second factor, so `enabled` is true when there is one.
    #[serde(default)]
    pub passkeys: Vec<Passkey>,
    /// Whether this server can register passkeys (see `ServerCapabilities.passkeys`).
    #[serde(default)]
    pub passkeys_available: bool,
    pub recovery_codes_left: usize,
    /// What still requires the account to enrol (see `Account.two_factor_required`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<TwoFactorRequired>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct BeginTotpRequest {
    /// A name for the app, such as `phone`. Defaults to `Authenticator app`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The current password. Required to turn two-factor authentication on for an account that has a password; an
    /// account that already has a factor needs a fresh check instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

/// A pending authenticator-app enrolment. The seed is shown once; the factor counts only after `confirm`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TotpEnrolment {
    pub id: String,
    /// The seed in base32, for typing into an app.
    pub secret: String,
    /// The `otpauth://` URI to show as a QR code.
    pub uri: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CodeRequest {
    /// Six digits from the authenticator app, or a recovery code where the route says so.
    pub code: String,
}

/// A factor that is now on.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TotpConfirmed {
    pub factor: TwoFactorFactor,
    /// Ten single-use recovery codes, shown only now, and only with the account's first factor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_codes: Option<Vec<String>>,
    pub fresh_until: DateTime<Utc>,
}

/// New recovery codes, shown once. The old ones no longer work.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RecoveryCodes {
    pub recovery_codes: Vec<String>,
}

/// Until when the calling credential may do sensitive actions without another second-factor check.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct FreshCheck {
    pub fresh_until: DateTime<Utc>,
}

/// A passkey or security key the account has registered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Passkey {
    pub id: String,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
    /// How the authenticator reaches the browser (`usb`, `nfc`, `ble`, `internal`, `hybrid`), as the browser reported.
    pub transports: Vec<String>,
    /// The signature counter last seen; 0 for authenticators that keep none.
    pub sign_count: u32,
    /// The passkey can be synced to other devices.
    pub backup_eligible: bool,
    /// The passkey is currently synced or backed up.
    pub backup_state: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct BeginPasskeyRequest {
    /// The current password. Required to add the account's first second factor when it has a password; an account that
    /// already has a factor needs a fresh check instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

/// A WebAuthn credential descriptor (`PublicKeyCredentialDescriptorJSON`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PasskeyDescriptor {
    /// Always `public-key`.
    #[serde(rename = "type")]
    pub kind: String,
    /// The credential id, base64url.
    pub id: String,
    pub transports: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PasskeyRp {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PasskeyUser {
    /// base64url
    pub id: String,
    pub name: String,
    pub display_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PasskeyParam {
    /// Always `public-key`.
    #[serde(rename = "type")]
    pub kind: String,
    /// COSE algorithm: -7 (ES256) or -8 (EdDSA).
    pub alg: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PasskeySelection {
    /// `required`: a discoverable credential, so a passkey can sign in without a user name.
    pub resident_key: String,
    /// `required`: the authenticator checks the person (PIN, biometrics).
    pub user_verification: String,
}

/// `PublicKeyCredentialCreationOptionsJSON`: pass it to `PublicKeyCredential.parseCreationOptionsFromJSON` or
/// decode the base64url fields for `navigator.credentials.create`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PasskeyCreationOptions {
    pub rp: PasskeyRp,
    pub user: PasskeyUser,
    /// base64url
    pub challenge: String,
    pub pub_key_cred_params: Vec<PasskeyParam>,
    /// Milliseconds.
    pub timeout: u64,
    pub exclude_credentials: Vec<PasskeyDescriptor>,
    pub authenticator_selection: PasskeySelection,
    /// Always `none`.
    pub attestation: String,
}

/// A registration ceremony to run in the browser; answer it with `RegisterPasskeyRequest` before `expires_at`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PasskeyRegistrationBegun {
    /// Send back with the answer. Single use.
    pub ceremony: String,
    pub public_key: PasskeyCreationOptions,
    pub expires_at: DateTime<Utc>,
}

/// `PublicKeyCredentialRequestOptionsJSON`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PasskeyRequestOptions {
    /// base64url
    pub challenge: String,
    pub timeout: u64,
    pub rp_id: String,
    /// Empty lets the browser offer any discoverable passkey for this server.
    pub allow_credentials: Vec<PasskeyDescriptor>,
    /// Always `required`.
    pub user_verification: String,
}

/// An authentication ceremony to run in the browser (`navigator.credentials.get`); answer it with
/// `PasskeyAssertionRequest` before `expires_at`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PasskeyAuthenticationBegun {
    /// Send back with the answer. Single use.
    pub ceremony: String,
    pub public_key: PasskeyRequestOptions,
    pub expires_at: DateTime<Utc>,
}

/// The authenticator's registration response (`AuthenticatorAttestationResponseJSON`), as `credential.toJSON()` yields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PasskeyAttestationResponse {
    /// base64url
    #[serde(rename = "clientDataJSON")]
    pub client_data_json: String,
    /// base64url
    pub attestation_object: String,
    #[serde(default)]
    pub transports: Vec<String>,
}

/// `RegistrationResponseJSON`; fields beyond these are accepted and ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PasskeyAttestationCredential {
    pub id: String,
    pub response: PasskeyAttestationResponse,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RegisterPasskeyRequest {
    pub ceremony: String,
    /// A name for the passkey, such as `laptop`. Defaults to `Passkey`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub credential: PasskeyAttestationCredential,
}

/// The authenticator's authentication response (`AuthenticatorAssertionResponseJSON`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PasskeyAssertionResponse {
    /// base64url
    #[serde(rename = "clientDataJSON")]
    pub client_data_json: String,
    /// base64url
    pub authenticator_data: String,
    /// base64url
    pub signature: String,
    /// base64url; absent for a credential that is not discoverable.
    #[serde(default)]
    pub user_handle: Option<String>,
}

/// `AuthenticationResponseJSON`; fields beyond these are accepted and ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PasskeyAssertionCredential {
    /// The credential id, base64url.
    pub id: String,
    pub response: PasskeyAssertionResponse,
}

/// An authentication answer, for a passkey sign-in or a fresh check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PasskeyAssertionRequest {
    pub ceremony: String,
    pub credential: PasskeyAssertionCredential,
    /// Passkey sign-in only: stay signed in for `PYN_SESSION_REMEMBER_DAYS`. Ignored by the fresh check.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remember: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct BeginPasskeySignInRequest {
    /// Accepted and ignored: the browser always picks a discoverable passkey, so nothing is said about the name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RenamePasskeyRequest {
    pub name: String,
}

/// A passkey that is now on.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PasskeyRegistered {
    pub passkey: Passkey,
    /// Ten single-use recovery codes, shown only now, and only with the account's first second factor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_codes: Option<Vec<String>>,
    pub fresh_until: DateTime<Utc>,
}

/// One address an account holds. Only the account's owner ever sees these.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AccountEmail {
    /// Lowercase.
    pub address: String,
    /// False until the link mailed to the address is used; a pending address cannot be the primary.
    pub verified: bool,
    pub verified_at: Option<DateTime<Utc>>,
    /// The address the server uses for the account; always verified.
    pub primary: bool,
    pub added_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AddEmailRequest {
    pub address: String,
}

/// The email recorded on the commits the server makes for the account. Only the account's owner sees this.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CommitEmail {
    /// True by default: commits carry `private_address`, never one of the account's addresses.
    pub keep_private: bool,
    /// `<account id>+<name>@users.noreply.<host>`; it follows a rename.
    pub private_address: String,
    /// The verified address commits carry instead; absent while the email is kept private.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chosen: Option<String>,
    /// The address commits carry now.
    pub address: String,
}

/// Keeps the email private, or chooses a verified address (the primary when `address` is omitted) for commits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SetCommitEmailRequest {
    pub keep_private: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
}

/// The order a pull request's conversation lists its comments in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CommentOrder {
    #[default]
    OldestFirst,
    NewestFirst,
}

/// The account's preferences, each at its default until the account sets it. Only the account's owner sees these.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Preferences {
    pub comment_order: CommentOrder,
}

/// A partial change to the preferences: a field that is present replaces that preference, an absent one keeps it.
/// Unknown fields and values are refused.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdatePreferencesRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment_order: Option<CommentOrder>,
}

/// A username change; the old name is free for anyone to take afterwards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RenameRequest {
    /// The new name, normalised like a registered one: 2 to 39 letters, digits, `-` or `_` (spaces become `-`, case is ignored).
    pub username: String,
    /// The account's current password; omitted only by an account with none, from a web session.
    pub password: Option<String>,
}

/// The answer to a username change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Renamed {
    pub old_name: String,
    pub new_name: String,
    /// The account's repositories; their old addresses now redirect (`X-Pyn-Moved-To`).
    pub repositories: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AddUserRequest {
    pub username: String,
    pub password: String,
    #[schema(value_type = Role)]
    pub role: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateInviteRequest {
    #[schema(value_type = Role)]
    pub role: String,
    /// How long the invitation can be used, in hours.
    pub hours: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct InviteInfo {
    pub id: String,
    #[schema(value_type = Role)]
    pub role: String,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub used_at: Option<DateTime<Utc>>,
    pub used_by: Option<String>,
    pub revoked_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreatedInvite {
    /// Give this to the person being invited. Shown once and never stored.
    pub code: String,
    pub info: InviteInfo,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AddKeyRequest {
    /// A name for the key; defaults to the key's own comment.
    pub title: Option<String>,
    /// The public key as an OpenSSH line: Ed25519, ECDSA, a security key, or RSA of 2048 to 8192 bits.
    pub key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SshKeyInfo {
    pub id: String,
    pub user: String,
    pub title: String,
    pub algorithm: String,
    /// `SHA256:...`, as `ssh-keygen -l` prints it.
    pub fingerprint: String,
    pub created_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
}

/// Body of every non-2xx response; `code` is stable and machine-readable.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
    /// What blocks the account's deletion; present only with `account_owns_resources`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blockers: Option<DeletionBlockers>,
    /// The number of the open pull request with the same branches; present only with `pull_request_exists`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<u64>,
    /// The administrator's reason; present only with `repo_disabled` and `repo_read_only`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// What the account can pass the second step with; present only with `second_factor_required`, which comes only
    /// after a right password. Empty when none is usable here (a passkey-only account on a server without passkeys).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub methods: Option<Vec<SecondFactorMethod>>,
    /// The lock that refused the request; present only with `lock_held`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock: Option<BlockingLock>,
    /// The id of the refused request, as in `X-Request-Id` and the server's logs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

/// A lock someone else holds, as a refusal names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct BlockingLock {
    pub path: String,
    /// The account that holds it.
    pub owner: String,
    pub expires_at: DateTime<Utc>,
    /// The agent token that holds it, shown only to the account it belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<LockAgent>,
}

/// A way to pass a password sign-in's second step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SecondFactorMethod {
    /// An authenticator-app code, sent as `code`.
    Totp,
    /// A passkey sign-in (`POST /v1/session/passkey/begin`), which stands for the password and the second factor.
    Passkey,
    /// An unused recovery code, sent as `code`.
    Recovery,
}

/// Response header carrying the revision number of returned content; absent for a file that has none.
pub const REVISION_HEADER: &str = "x-pyn-revision";
/// Carries the content's git blob id on `GET .../content`, so a client can verify what it downloaded.
pub const CONTENT_HASH_HEADER: &str = "x-pyn-content";
/// On `GET .../content`: `branch`, `tag` or `commit`, what the read resolved to (a `ReadRef`'s `kind`).
pub const REF_KIND_HEADER: &str = "x-pyn-ref-kind";
/// On `GET .../content`: the full id of the commit the `ref` or `branch` resolved to.
pub const REF_COMMIT_HEADER: &str = "x-pyn-ref-commit";

/// Set on a successful response for a repository address that only a rename keeps alive; its value is the
/// repository's current `owner/name`, so a client can update its remote.
pub const MOVED_TO_HEADER: &str = "x-pyn-moved-to";

/// Dev-only identity header.
pub const DEV_USER_HEADER: &str = "x-pyn-user";

/// Put before a cookie's name when it is marked `Secure`, so no other host can set it.
pub const HOST_COOKIE_PREFIX: &str = "__Host-";

/// Cookie holding the web session.
pub const SESSION_COOKIE: &str = "pyn_session";
/// Prefix of the cookie holding a device proof; one cookie per account follows it with a digest of the name.
pub const DEVICE_COOKIE_PREFIX: &str = "pyn_device_";

/// Cookie holding an administrator access session; it works only beside the administrator's own session cookie.
pub const ACCESS_SESSION_COOKIE: &str = "pyn_access_session";

/// Header carrying the CSRF token on state-changing requests made with a session cookie.
pub const CSRF_HEADER: &str = "x-pyn-csrf";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SessionInfo {
    pub user: String,
    /// True when an administrator set the password and the person must replace it (`PUT /v1/me/password`).
    /// Until then the server refuses other routes with `403 password_change_required`.
    #[serde(default)]
    pub password_change_required: bool,
    /// Send as the `X-Pyn-CSRF` header on every POST, PUT and DELETE.
    pub csrf_token: String,
    pub expires_at: DateTime<Utc>,
}

/// One of the caller's web sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct WebSession {
    /// Names the session to `DELETE /v1/me/sessions/{id}`; not a secret.
    pub id: String,
    pub created_at: DateTime<Utc>,
    /// The latest request made with it, up to a minute behind.
    pub last_used_at: DateTime<Utc>,
    /// The end of its lifetime; it ends sooner after 14 days without a request.
    pub expires_at: DateTime<Utc>,
    /// The session that made this request.
    pub current: bool,
}

/// Cookie that ties an external sign-in to the browser that started it; only sent to `/v1/oidc`.
pub const OIDC_BINDING_COOKIE: &str = "pyn_oidc";

/// How people can sign in to this server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SignInOptions {
    /// Whether anyone may sign in with a password. When false, server administrators still can.
    pub password: bool,
    /// Whether a passkey can sign in (`POST /v1/session/passkey/begin`); false when the server has no public address
    /// WebAuthn accepts.
    #[serde(default)]
    pub passkeys: bool,
    /// Whether a forgotten password can be reset by email (`POST /v1/password-reset`): the setting is on, the server
    /// sends mail and password sign-in is open to everyone. Show a "Forgot password?" link only when true.
    #[serde(default)]
    pub password_reset: bool,
    /// The configured external provider; null when the server has none.
    pub external: Option<ExternalProviderInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ExternalProviderInfo {
    /// What to call it on the sign-in button.
    pub name: String,
    /// Send the browser here (a full page navigation, with an optional `return_to` path) to start signing in.
    pub sign_in_url: String,
}

/// A provider identity linked to an account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ExternalIdentityInfo {
    pub id: String,
    pub issuer: String,
    pub subject: String,
    /// The address the provider last gave, if it vouched for one.
    pub email: Option<String>,
    pub created_at: DateTime<Utc>,
    pub last_sign_in_at: Option<DateTime<Utc>>,
}

/// Where to send the browser to link the provider to the signed-in account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OidcLink {
    pub url: String,
}

/// What an owner (a user or an organization) is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OwnerKind {
    User,
    Org,
}

/// Limits on one owner. Every limit is opt-in: a null field is unlimited.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Limits {
    /// Repositories the owner may have.
    #[schema(required = true)]
    pub repositories: Option<u64>,
    /// Members an organization may have; always null for a user.
    #[schema(required = true)]
    pub members: Option<u64>,
    /// Organizations a user may own; always null for an organization.
    #[serde(default)]
    #[schema(required = true)]
    pub owned_orgs: Option<u64>,
    /// Bytes the owner's repositories use, each piece of content once per repository.
    #[schema(required = true)]
    pub storage_bytes: Option<u64>,
}

/// An owner's limits. Nothing is limited unless an operator sets a limit or a server default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OwnerLimits {
    /// The id of the user or organization these limits belong to.
    pub owner_id: String,
    pub kind: OwnerKind,
    /// The limits in force: the owner's own where set, else the server default, else null (unlimited).
    pub effective: Limits,
    /// Limits set for this owner alone; a null field follows the server default.
    pub own: Limits,
    /// The resource owner whose storage budget this owner shares with the others in it; null while it is in none.
    /// Its `storage_bytes` applies next to the owner's own, and the stricter one refuses a write.
    #[serde(default)]
    #[schema(required = true)]
    pub resource_owner: Option<ResourceOwner>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OwnerLimitsEntry {
    pub owner: String,
    pub limits: OwnerLimits,
}

/// The server default and every owner that has limits of its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct LimitsListing {
    /// Applies to owners with nothing of their own; all null unless the operator configures it.
    pub defaults: Limits,
    /// Ordered by name.
    pub owners: Vec<OwnerLimitsEntry>,
}

/// Whether an owner is frozen: every write under it is refused with `owner_frozen` while reads continue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OwnerFreeze {
    pub owner: String,
    /// The stable id of the user or organization.
    pub owner_id: String,
    pub kind: OwnerKind,
    pub frozen: bool,
    /// When it was frozen; null while it is not.
    #[schema(required = true)]
    pub frozen_at: Option<DateTime<Utc>>,
    /// Why it was frozen; null while it is not.
    #[schema(required = true)]
    pub reason: Option<String>,
}

/// What an administrator's restriction leaves open: `disabled` refuses every read and write, `read_only` every write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RepoRestrictionMode {
    Disabled,
    ReadOnly,
}

/// An administrator's restriction on one repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RepoRestriction {
    pub mode: RepoRestrictionMode,
    /// Shown to everyone who can see the repository.
    pub reason: String,
    pub restricted_at: DateTime<Utc>,
}

/// A repository and the administrator's restriction on it, if any.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RepoRestrictionState {
    /// `owner/name`.
    pub repository: String,
    pub repo_id: String,
    /// Null while the repository is not restricted.
    #[schema(required = true)]
    pub restriction: Option<RepoRestriction>,
}

/// Restricts a repository, or replaces the mode, reason and time of a restriction already in force.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RestrictRepoRequest {
    pub mode: RepoRestrictionMode,
    /// Shown to everyone who can see the repository: 1 to 512 bytes.
    pub reason: String,
}

/// Freezes an owner, or replaces the reason and time of a freeze already in force.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct FreezeRequest {
    /// Shown to the owner's members: 1 to 512 bytes.
    pub reason: String,
}

/// Fields left out stay as they are; a number sets the limit and `null` returns the field to the server default.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct SetLimitsRequest {
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<u64>)]
    pub repositories: Option<Option<u64>>,
    /// Organizations only; a user has no member limit.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<u64>)]
    pub members: Option<Option<u64>>,
    /// Users only; an organization has no owned-organization limit.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<u64>)]
    pub owned_orgs: Option<Option<u64>>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<u64>)]
    pub storage_bytes: Option<Option<u64>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Usage {
    pub repositories: u64,
    /// Organization members; null for a user.
    #[schema(required = true)]
    pub members: Option<u64>,
    /// Organizations the user owns; null for an organization.
    #[serde(default)]
    #[schema(required = true)]
    pub owned_orgs: Option<u64>,
    /// Bytes of content a commit names, each piece once per repository.
    pub stored_bytes: u64,
    /// Bytes of LFS objects, each piece once. The storage limit applies to `stored_bytes` plus this.
    pub lfs_bytes: u64,
    /// Bytes failed, lapsed or cancelled uploads left behind, kept until cleanup; no limit counts them.
    #[serde(default)]
    pub failed_bytes: u64,
    /// Bytes uploaded and not named by a commit yet. Server administrators and `manage_limits` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unnamed_bytes: Option<u64>,
    /// Bytes of open resumable uploads. Server administrators and `manage_limits` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_upload_bytes: Option<u64>,
    /// The numbers are still being worked out: large files stored before an upgrade count at their full size.
    #[serde(default)]
    pub still_counting: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RepoUsage {
    /// `owner/name`.
    pub repository: String,
    /// The repository's id.
    pub repo_id: String,
    /// Bytes of content a commit names, each piece once.
    pub stored_bytes: u64,
    /// Bytes of LFS objects, each piece once. The storage cap applies to `stored_bytes` plus this.
    pub lfs_bytes: u64,
    /// Bytes failed, lapsed or cancelled uploads left behind, kept until cleanup; no limit counts them.
    #[serde(default)]
    pub failed_bytes: u64,
    /// Bytes uploaded and not named by a commit yet. Server administrators and `manage_limits` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unnamed_bytes: Option<u64>,
    /// Bytes of open resumable uploads. Server administrators and `manage_limits` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_upload_bytes: Option<u64>,
    /// The numbers are still being worked out: large files stored before an upgrade count at their full size.
    #[serde(default)]
    pub still_counting: bool,
    /// Paths with a head revision.
    pub files: u64,
    pub revisions: u64,
    /// The repository's own storage cap in bytes; null when it has none.
    #[serde(default)]
    #[schema(required = true)]
    pub storage_cap: Option<u64>,
}

/// Stored bytes of one top-level folder, by the path that first kept them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct FolderUsage {
    /// The top-level folder; empty for the files at the root.
    pub folder: String,
    pub stored_bytes: u64,
    /// Paths with a revision under the folder.
    pub files: u64,
}

/// Distinct stored bytes of one path across its revisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PathUsage {
    pub path: String,
    pub stored_bytes: u64,
    pub revisions: u64,
}

/// Where a repository's stored bytes sit. Each piece counts under the path that first kept it, so the folders add up
/// to `stored_bytes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RepoUsageBreakdown {
    /// `owner/name`.
    pub repository: String,
    pub repo_id: String,
    /// Bytes of content a commit names in the whole repository, each piece once.
    pub stored_bytes: u64,
    /// Bytes of the repository's LFS objects, not part of the folders and paths.
    pub lfs_bytes: u64,
    #[schema(required = true)]
    pub storage_cap: Option<u64>,
    /// Largest first.
    pub folders: Vec<FolderUsage>,
    /// The 20 largest, largest first.
    pub largest_paths: Vec<PathUsage>,
}

/// The new storage cap of a repository; `null` removes it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SetRepoStorageCapRequest {
    #[serde(default)]
    #[schema(required = true)]
    pub storage_bytes: Option<u64>,
}

/// A repository's own storage cap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RepoStorageCap {
    /// `owner/name`.
    pub repository: String,
    pub repo_id: String,
    #[schema(required = true)]
    pub storage_bytes: Option<u64>,
}

/// What an owner uses against its limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OwnerUsage {
    pub owner: String,
    /// The id of `owner`.
    pub owner_id: String,
    pub limits: OwnerLimits,
    pub usage: Usage,
    /// What every owner in the resource owner uses together; null while this owner is in none.
    #[serde(default)]
    #[schema(required = true)]
    pub resource_owner_usage: Option<Usage>,
    /// Largest first, then by address.
    pub repositories: Vec<RepoUsage>,
}

/// One break found by verification: `hash_mismatch` (a record's fields do not give its hash), `version_mismatch` (a revision's or audit event's `hash_version` disagrees with its stored fields or is unknown), `broken_link` (it does
/// not follow the record before it) `base_mismatch` (a revision's base is not an older revision of its path) or `pointer_mismatch` (a commit's pointer cache differs from the revisions it made and adopted). Revision breaks carry `path` and `revision`; audit breaks carry `event`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct VerifyProblem {
    pub kind: String,
    pub path: Option<String>,
    pub revision: Option<u64>,
    pub event: Option<i64>,
    /// The commit id, for a problem in a commit record.
    #[serde(default)]
    pub commit: Option<String>,
}

/// What one `verify` request checked. With `paged=true` a request does a bounded share of the work: add the counts and
/// problems of the steps together, and send `next_cursor` back as `cursor` until it is null.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct VerifyReport {
    pub paths: u64,
    pub revisions: u64,
    pub commits: u64,
    /// Events checked; null when the audit log was not checked (a single path, or no `view_audit`).
    #[schema(required = true)]
    pub audit_events: Option<u64>,
    pub problems: Vec<VerifyProblem>,
    /// Opaque; send it as `cursor` for the next step. Null when everything has been checked. Absent from servers that
    /// check in one request.
    #[serde(default)]
    pub next_cursor: Option<String>,
}

/// A named group of owners that share one storage budget. An owner in no group is in one of its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ResourceOwner {
    /// Stable across renames.
    pub id: String,
    /// Lowercase, unique.
    pub name: String,
    /// Bytes the members may use together; null is unlimited.
    #[schema(required = true)]
    pub storage_bytes: Option<u64>,
    pub created_at: DateTime<Utc>,
}

/// Creates an empty resource owner with no limit.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateResourceOwnerRequest {
    /// 2 to 64 letters, digits, `-` or `_`; stored lowercase.
    pub name: String,
}

/// A member of a resource owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ResourceOwnerMember {
    pub owner: String,
    pub kind: OwnerKind,
}

/// A resource owner with its members, ordered by name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ResourceOwnerDetail {
    pub resource_owner: ResourceOwner,
    pub members: Vec<ResourceOwnerMember>,
}

/// Every resource owner, ordered by name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ResourceOwnerListing {
    pub resource_owners: Vec<ResourceOwner>,
}

/// Fields left out stay as they are; a number sets the limit and `null` removes it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct SetResourceOwnerLimitsRequest {
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<u64>)]
    pub storage_bytes: Option<Option<u64>>,
}

/// What one member of a resource owner uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ResourceOwnerMemberUsage {
    pub owner: String,
    pub kind: OwnerKind,
    pub usage: Usage,
}

/// What a resource owner's members use together, counted like each owner's own usage, and each member's share.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ResourceOwnerUsage {
    pub resource_owner: ResourceOwner,
    /// The sum over the members; `members` is always null here.
    pub usage: Usage,
    pub members: Vec<ResourceOwnerMemberUsage>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RevokeAllSessions {
    /// Also revoke every created token and service credential.
    #[serde(default)]
    pub include_tokens: bool,
}

/// How many of each were ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SessionsRevoked {
    pub web_sessions: u64,
    pub sign_in_tokens: u64,
    pub tokens: u64,
    pub service_credentials: u64,
    pub access_sessions: u64,
    pub invitations: u64,
    pub verification_links: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_revision_is_null_without_one() {
        let c = ServerCapabilities {
            local_commits: true,
            passkeys: false,
            version: "0.1.2".into(),
            revision: None,
            packed_transfer: true,
            push_restores: true,
            push_side_commits: true,
            agent_tokens: true,
            push_import: true,
            push_edited_from: true,
            push_empty_commits: true,
            submodules: false,
        };
        let v = serde_json::to_value(&c).unwrap();
        assert_eq!(v["version"], "0.1.2");
        assert!(v["revision"].is_null());
    }

    #[test]
    fn capabilities_from_an_older_server_still_parse() {
        let c: ServerCapabilities = serde_json::from_str(r#"{"local_commits":true}"#).unwrap();
        assert!(c.local_commits);
        assert_eq!(c.version, "");
        assert_eq!(c.revision, None);
        assert!(!c.packed_transfer);
        assert!(!c.push_import);
    }
}
