use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::commit_record::TreeChange;
use crate::error::{PynError, Result};
use crate::holder::{Claimant, Holder};
use crate::rules::Mode;
use pyn_object::{FileMode, ObjectId, is_git_dir_name, safepath::is_local_state};

macro_rules! string_id {
    ($(#[$m:meta])* $name:ident) => {
        $(#[$m])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub Arc<str>);

        impl $name {
            pub fn new(s: impl Into<String>) -> Self {
                Self(s.into().into())
            }
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

string_id!(RepoId);
string_id!(UserId);
string_id!(
    /// Opaque key of a user or organization that never changes and is never issued again; the name is only the address.
    AccountId
);
string_id!(
    /// Opaque key of a team that never changes and is never issued again; the slug is only the address.
    TeamId
);
string_id!(
    /// SHA-256 hex over a revision's canonical encoding (docs/concepts/integrity.md).
    RevisionHash
);

/// Longest accepted path, in bytes.
pub const MAX_PATH_BYTES: usize = 4096;
/// Longest accepted path component, in bytes.
pub const MAX_PATH_COMPONENT_BYTES: usize = 255;

/// Repo-relative `/`-separated path; rejects absolute, `.`/`..` and backslash forms. Copies share the text.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RepoPath(Arc<str>);

fn structurally_valid(s: &str) -> bool {
    !(s.is_empty()
        || s.starts_with('/')
        || s.ends_with('/')
        || s.contains('\\')
        || s.contains('\0')
        || s.split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == ".."))
}

impl RepoPath {
    /// A path for a new write: structural rules plus length, control character and reserved-name limits.
    pub fn new(s: impl Into<String>) -> Result<Self> {
        let s = s.into();
        if structurally_valid(&s)
            && let Some(seg) = s.split('/').find(|seg| is_git_dir_name(seg.as_bytes()))
        {
            return Err(PynError::ReservedPathComponent {
                component: seg.to_string(),
                path: s,
            });
        }
        let bad = !structurally_valid(&s)
            || s.len() > MAX_PATH_BYTES
            || s.chars().any(char::is_control)
            || s.split('/').any(|seg| seg.len() > MAX_PATH_COMPONENT_BYTES)
            || is_local_state(s.as_bytes());
        if bad {
            Err(PynError::InvalidPath(s))
        } else {
            Ok(Self(s.into()))
        }
    }

    /// A path read back from existing data or used to look one up: only the structural rules apply.
    pub fn from_stored(s: impl Into<String>) -> Result<Self> {
        let s = s.into();
        if structurally_valid(&s) {
            Ok(Self(s.into()))
        } else {
            Err(PynError::InvalidPath(s))
        }
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RepoPath {
    type Error = PynError;
    fn try_from(s: String) -> Result<Self> {
        Self::from_stored(s)
    }
}

impl From<RepoPath> for String {
    fn from(p: RepoPath) -> String {
        p.0.as_ref().into()
    }
}

impl std::borrow::Borrow<str> for RepoPath {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for RepoPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Longest name or title (token, SSH key), in bytes.
pub const MAX_LABEL_BYTES: usize = 256;
/// Most paths in one changeset.
pub const MAX_CHANGESET_ITEMS: usize = 10_000;
/// Most commits in one push.
pub const MAX_PUSH_COMMITS: usize = 10_000;
/// Most merge commits in one push; each is accounted against whole snapshots.
pub const MAX_PUSH_MERGES: usize = 50;
/// Most file changes (added, changed or removed paths) in one pushed commit.
pub const MAX_COMMIT_CHANGES: usize = MAX_CHANGESET_ITEMS;
/// Most file changes across all the commits of one push.
pub const MAX_PUSH_CHANGES: usize = 50_000;
/// Most folders the commits of one push change, counted in each commit. No repository comes near it: 50000 files alone in
/// folders 19 deep do not reach it.
pub const MAX_PUSH_FOLDERS: usize = 1_000_000;
/// Most commits in the first push to a repository with no commits, which is accepted whole as an import.
pub const MAX_IMPORT_COMMITS: usize = 20_000;
/// Most merge commits in an import.
pub const MAX_IMPORT_MERGES: usize = 500;
/// Most file changes in one commit of an import, and across all of its commits.
pub const MAX_IMPORT_CHANGES: usize = 250_000;
/// Most folders the commits of an import change, counted in each commit.
pub const MAX_IMPORT_FOLDERS: usize = 5_000_000;
/// Most bytes of the paths of the files an import changes, a path counted for each change. Messages and authors are held once
/// for their commit and bound by the size of the push.
pub const MAX_IMPORT_PATH_BYTES: usize = 32 * 1024 * 1024;
/// Most folders deep a path in a built tree may be; git's default `core.maxTreeDepth`.
pub const MAX_TREE_DEPTH: usize = 2048;
/// Most entries in one tree a push brings or a check-in builds.
pub const MAX_TREE_ENTRIES: usize = 100_000;

/// A name or title: 1 to `MAX_LABEL_BYTES` bytes, no control characters. Returns it trimmed.
pub fn validate_label(what: &str, text: &str) -> Result<String> {
    let text = text.trim();
    if text.is_empty() || text.len() > MAX_LABEL_BYTES || text.chars().any(char::is_control) {
        return Err(PynError::InvalidRequest(format!(
            "a {what} is 1 to {MAX_LABEL_BYTES} bytes without control characters"
        )));
    }
    Ok(text.to_string())
}

/// A message of any length (git has no limit), with control characters only newline, tab and carriage return.
pub fn validate_message(text: &str) -> Result<()> {
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\t' | '\r'))
    {
        return Err(PynError::InvalidRequest(
            "a message has no control characters other than newline and tab".into(),
        ));
    }
    Ok(())
}

/// Per-path revision number, starting at 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RevisionId(pub u64);

impl std::fmt::Display for RevisionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A commit's author or committer as git records it, apart from the time: the commit's own time applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Person {
    pub name: Arc<str>,
    pub email: Arc<str>,
    /// Minutes east of UTC.
    pub offset_minutes: i32,
}

impl Person {
    /// Strips the characters git's identity line cannot hold; an empty name becomes `unknown`.
    pub fn new(name: &str, email: &str, offset_minutes: i32) -> Self {
        let clean = |s: &str| {
            s.chars()
                .filter(|c| !matches!(c, '<' | '>' | '\n' | '\0'))
                .collect::<String>()
                .trim()
                .to_string()
        };
        let name = clean(name);
        Self {
            name: if name.is_empty() {
                "unknown".into()
            } else {
                name.into()
            },
            email: clean(email).into(),
            offset_minutes,
        }
    }

    /// The account's name and email, UTC; the `.invalid` placeholder stands in for an account without an email.
    pub fn for_user(user: &UserId, email: Option<&str>) -> Self {
        match email {
            Some(e) => Self::new(user.as_str(), e, 0),
            None => Self::new(user.as_str(), &format!("{user}@pyn.invalid"), 0),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revision {
    pub id: RevisionId,
    pub path: RepoPath,
    /// The git blob id of the content.
    pub content: ObjectId,
    /// The content string the v1 hash covers, when it is not the blob id: revisions migrated from SHA-256 content hashes.
    pub legacy_content: Option<String>,
    pub author: UserId,
    /// The structured author a v2 or v3 hash covers; `None` for v1 and from v4, which read it from the commit.
    pub person: Option<Person>,
    /// The encoding `hash` uses (`pyn_hash::REVISION_V1` to `REVISION_V5`); it must agree with
    /// `person` and `deleted`.
    pub hash_version: u32,
    /// The message a v1 to v3 hash covers; later versions leave it out and read it from the commit.
    pub legacy_message: Option<Arc<str>>,
    pub created_at: DateTime<Utc>,
    /// Set when this revision restores the content of an earlier one.
    pub restored_from: Option<RevisionId>,
    /// The path's mode when the revision was made; `None` for revisions that predate recording.
    pub mode: Option<Mode>,
    /// Git's file mode of the content: regular, executable or symlink.
    pub file_mode: FileMode,
    /// The revision removes the path; `content` and `file_mode` are those of the version it removed.
    pub deleted: bool,
    /// Shared by the revisions a changeset checked in together; `None` for a single-path checkin.
    pub changeset: Option<String>,
    /// The id of the commit this revision belongs to.
    pub commit: ObjectId,
    pub hash: RevisionHash,
    /// Hash of the path's previous revision by number; `None` for the first.
    pub previous: Option<RevisionHash>,
    /// The revision this one was based on: the committing branch's pointer for the path. Revisions of an exclusive
    /// path form a tree through it; `None` when the branch had no revision of the path. Not covered by `hash`.
    pub base: Option<RevisionId>,
}

/// One atomic write: a single checkin or a whole changeset, recorded as a git commit on the single mainline. Its id is
/// the git commit id over `tree`, `parents`, the author and committer and the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    pub id: ObjectId,
    pub parents: Vec<ObjectId>,
    /// The root git tree of the repository as of this commit.
    pub tree: ObjectId,
    pub author: Person,
    pub committer: Person,
    /// Whole seconds; the author time. Its timezone is `author.offset_minutes`.
    pub authored_at: DateTime<Utc>,
    /// Whole seconds; the committer time.
    pub created_at: DateTime<Utc>,
    /// Display text: the message bytes decoded lossily; `raw` holds them exactly.
    pub message: String,
    /// The commit's `gpgsig` header, if it is signed.
    pub signature: Option<String>,
    pub changeset: Option<String>,
    /// The exact git commit bytes; `id` is their hash and the fields above are derived from them.
    pub raw: Vec<u8>,
    /// The revisions it made, ordered by path.
    pub revisions: Vec<Revision>,
}

/// A file as one commit holds it, read from trees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileVersion {
    /// The revision the making commit gave the path; `None` if it gave none.
    pub number: Option<RevisionId>,
    pub path: RepoPath,
    pub content: ObjectId,
    pub file_mode: FileMode,
    /// The commit that last changed the path.
    pub commit: ObjectId,
    /// The mode recorded with the revision; `None` without a number, or for revisions that predate recording.
    pub mode: Option<Mode>,
    /// The user who pushed `commit`. `None` is unrecorded: its git author never stands in.
    pub pushed_by: Option<UserId>,
}

/// A submodule that differs between two trees, its commit id on each side that has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkChange {
    pub path: RepoPath,
    pub old: Option<ObjectId>,
    pub new: Option<ObjectId>,
    /// Both sides of a merge changed it, so the merge is refused.
    pub conflict: bool,
}

/// A submodule as a folder of a commit's tree holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmoduleEntry {
    pub name: String,
    pub path: RepoPath,
    pub commit: ObjectId,
    pub last_commit: Option<ObjectId>,
}

/// A file as a commit's tree holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadFile {
    pub path: RepoPath,
    pub content: ObjectId,
    pub file_mode: FileMode,
    /// The revision the commit points at, when it has one for what the file holds.
    pub revision: Option<Revision>,
}

impl HeadFile {
    /// The revision number; `None` for a file without one.
    #[must_use]
    pub fn number(&self) -> Option<RevisionId> {
        self.revision.as_ref().map(|r| r.id)
    }
}

/// Longest subject a listing of revisions carries per commit, in bytes; longer subjects are cut, as GitHub
/// shortens long titles in lists. The stored message is never shortened.
pub const MAX_SUBJECT_BYTES: usize = 1024;

/// What a listing of revisions shows of a commit they name, once per commit: the message's subject, the author
/// and the time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitSubject {
    pub id: ObjectId,
    /// Git's subject: the first paragraph joined on single spaces, at most `MAX_SUBJECT_BYTES`.
    pub subject: String,
    /// Set when the subject was longer than `subject`.
    pub subject_truncated: bool,
    /// Set when the message goes on after its first paragraph.
    pub has_body: bool,
    pub author: Person,
    pub created_at: DateTime<Utc>,
}

/// The characters git's blank-line rule strips: not Unicode whitespace.
const GIT_BLANK: [char; 4] = [' ', '\t', '\n', '\r'];

impl CommitSubject {
    /// `subject` cut to `MAX_SUBJECT_BYTES` on a character boundary, and whether it was longer.
    pub fn cut(subject: &str) -> (String, bool) {
        let mut end = subject.len().min(MAX_SUBJECT_BYTES);
        while !subject.is_char_boundary(end) {
            end -= 1;
        }
        (
            subject.get(..end).unwrap_or_default().to_string(),
            subject.len() > MAX_SUBJECT_BYTES,
        )
    }

    /// Git's subject (`%s`) of `message`, cut, with `subject_truncated` and `has_body`. `message` may be a prefix of
    /// the stored one (`complete` false): a first paragraph that does not end inside it counts as truncated.
    pub fn split(message: &str, complete: bool) -> (String, bool, bool) {
        let blank = |line: &str| line.trim_matches(GIT_BLANK).is_empty();
        let mut lines = message.split('\n').peekable();
        while lines.next_if(|l| blank(l)).is_some() {}
        let mut joined = String::new();
        while let Some(line) = lines.next_if(|l| !blank(l)) {
            if !joined.is_empty() {
                joined.push(' ');
            }
            joined.push_str(line.trim_end_matches(GIT_BLANK));
        }
        let ended = lines.peek().is_some();
        let has_body = lines.any(|l| !blank(l));
        let (subject, cut) = Self::cut(&joined);
        match (complete, ended) {
            (true, _) => (subject, cut, has_body),
            (false, true) => (subject, cut, true),
            (false, false) => (subject, true, true),
        }
    }

    pub fn of(commit: &Commit) -> Self {
        let (subject, subject_truncated, has_body) = Self::split(&commit.message, true);
        Self {
            id: commit.id,
            subject,
            subject_truncated,
            has_body,
            author: commit.author.clone(),
            created_at: commit.created_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRevision {
    pub path: RepoPath,
    pub content: ObjectId,
    pub file_mode: FileMode,
    pub author: UserId,
    pub person: Person,
    /// The commit's message, kept once in the commit; a revision does not copy it. Shared by the items of a commit.
    pub message: Arc<str>,
    pub created_at: DateTime<Utc>,
    pub restored_from: Option<RevisionId>,
    pub mode: Mode,
    /// Removes the path; `content` and `file_mode` are those of the version removed.
    pub deleted: bool,
    /// Length of the content in bytes.
    pub size: u64,
    pub changeset: Option<String>,
    /// The content came from a client: the repository must already hold a record of it.
    pub from_client: bool,
    /// The pieces of content over `SMALL_OBJECT` that the server cut itself, in order with their lengths.
    pub pieces: Vec<(ObjectId, u64)>,
}

/// What a write requires the path to hold on the branch, checked inside the write transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExpectedHead {
    /// The branch's pointer for the path is this revision.
    Revision(Option<RevisionId>),
    /// The path holds this content and mode, or no file. `revision` only names the base in a refusal.
    Content {
        revision: Option<RevisionId>,
        file: Option<(ObjectId, FileMode)>,
    },
    /// Both the pointer and the file: an exclusive path.
    Exact {
        revision: Option<RevisionId>,
        file: Option<(ObjectId, FileMode)>,
    },
}

impl ExpectedHead {
    pub fn revision(&self) -> Option<RevisionId> {
        match self {
            Self::Revision(revision)
            | Self::Content { revision, .. }
            | Self::Exact { revision, .. } => *revision,
        }
    }

    /// Whether `pointer`, holding `file`, is what the writer saw; `file` is not read for `Revision`.
    pub fn holds(&self, pointer: Option<RevisionId>, file: Option<(ObjectId, FileMode)>) -> bool {
        match self {
            Self::Revision(revision) => *revision == pointer,
            Self::Content { file: seen, .. } => *seen == file,
            Self::Exact {
                revision,
                file: seen,
            } => *revision == pointer && *seen == file,
        }
    }
}

impl From<Option<RevisionId>> for ExpectedHead {
    fn from(revision: Option<RevisionId>) -> Self {
        Self::Revision(revision)
    }
}

/// One path of a changeset: its revision, the head it must be based on and, for an exclusive path, the lock holder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangesetItem {
    pub revision: NewRevision,
    pub expected_head: ExpectedHead,
    pub lock_holder: Option<Claimant>,
}

/// Which commits a listing keeps. Every field narrows the result; `Default` keeps everything.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommitFilter {
    /// Case-insensitive substring of the author's name or email.
    pub author: Option<String>,
    /// Author date at or after this instant.
    pub since: Option<DateTime<Utc>>,
    /// Author date at or before this instant.
    pub until: Option<DateTime<Utc>>,
    /// Case-insensitive substring of the message.
    pub grep: Option<String>,
    /// Commits that changed this path, or a path under it, as `git log -- <path>` simplifies history, and commits that
    /// made an exclusive revision of it.
    pub path: Option<RepoPath>,
    /// Drops this commit and its ancestors, which also stay out of the walk that simplifies history for `path`.
    pub exclude: Option<ObjectId>,
}

impl CommitFilter {
    /// Every criterion except `path` and `exclude`, which need the store.
    pub fn matches_record(&self, c: &Commit) -> bool {
        let has = |hay: &str, needle: &str| hay.to_lowercase().contains(&needle.to_lowercase());
        self.author
            .as_deref()
            .is_none_or(|a| has(&c.author.name, a) || has(&c.author.email, a))
            && self.since.is_none_or(|t| c.authored_at >= t)
            && self.until.is_none_or(|t| c.authored_at <= t)
            && self.grep.as_deref().is_none_or(|g| has(&c.message, g))
    }

    /// Whether the commit made an exclusive revision of `path` or of a path under it, which a path listing keeps
    /// whatever the tree says.
    pub fn holds_exclusive(&self, c: &Commit) -> bool {
        self.path.as_ref().is_some_and(|p| {
            c.revisions.iter().any(|r| {
                r.mode == Some(Mode::Exclusive)
                    && (r.path == *p
                        || r.path
                            .as_str()
                            .strip_prefix(p.as_str())
                            .is_some_and(|rest| rest.starts_with('/')))
            })
        })
    }
}

/// A client-built commit the service has verified, for `MetadataStore::push_commits_on`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushedCommit {
    /// The commit as its raw bytes describe it, without revisions.
    pub record: Commit,
    /// The trees the commit adds, as `(id, body)`.
    pub trees: Vec<(ObjectId, Vec<u8>)>,
    /// One revision per changed path, ordered by path.
    pub items: Vec<NewRevision>,
    /// Paths of `items` that need no lock although they are exclusive: the policy file's bootstrap.
    pub unlocked: Vec<RepoPath>,
    /// For a merge commit: existing revisions the merge points paths at, taken from the second parent.
    pub adopted: Vec<Revision>,
    /// For a merge commit: paths whose line revision differs from what their pointer and first parent give.
    pub lines: Vec<Revision>,
    /// Versions no revision names that a merge commit takes from its second parent.
    pub taken: Vec<TreeChange>,
    /// The repository already holds this commit (from another branch): the push only moves the branch onto it.
    pub known: bool,
    /// A side commit a merge of the push brings in: stored with the push, and no branch moves to it.
    pub side: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lock {
    pub path: RepoPath,
    pub holder: Holder,
    pub acquired_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// An open resumable (tus) LFS upload: what was stored so far and who may continue it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TusSession {
    pub repo: RepoId,
    pub oid: String,
    pub owner: UserId,
    pub size: u64,
    pub offset: u64,
    /// The stored pieces in order, each with its length.
    pub parts: Vec<(ObjectId, u64)>,
    /// Objects the upload created, removed with it unless something else records them.
    pub created: Vec<ObjectId>,
    pub expires: DateTime<Utc>,
    /// While set and in the future, an append holds the session.
    pub busy_until: Option<DateTime<Utc>>,
    /// The folder the parts are kept in; `None` for a session opened before folders, whose parts sit among the LFS objects.
    pub upload: Option<crate::UploadId>,
}

/// The result of claiming a session for one append.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TusClaim {
    Claimed(TusSession),
    Missing,
    Busy,
    Offset { expected: u64 },
    TooLong,
}

/// The result of cancelling a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TusCancel {
    Removed(TusSession),
    Missing,
    Busy,
}

/// An object uploaded through the LFS API: its sha256 `oid` (lowercase hex), its length, and where the bytes live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LfsObject {
    pub oid: String,
    pub size: u64,
    pub object: ObjectId,
    pub created_at: DateTime<Utc>,
    pub created_by: UserId,
}

/// What a repository's object record adds up to, in bytes: each piece of content counted once.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RepoStorage {
    /// Content a commit names.
    pub named: u64,
    /// Content uploaded and not named yet.
    pub unnamed: u64,
    pub lfs: u64,
    /// Bytes failed, lapsed and cancelled uploads left.
    pub leftover: u64,
}

/// A count for a `u32` field, saturating at `u32::MAX`.
pub(crate) fn count_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_git_blanks_end_a_paragraph() {
        let split = |m: &str| CommitSubject::split(m, true);
        assert_eq!(
            split("見出し\u{3000}\n"),
            ("見出し\u{3000}".into(), false, false)
        );
        assert_eq!(split("a\n\u{a0}\nb"), ("a \u{a0} b".into(), false, false));
        assert_eq!(split("a\n\x0c\nb"), ("a \x0c b".into(), false, false));
    }

    #[test]
    fn paths_cannot_escape_or_alias() {
        for bad in ["", "/etc/passwd", "a/../b", "a//b", "a/", "./a", "a\\b"] {
            assert!(RepoPath::new(bad).is_err(), "{bad:?} should be rejected");
        }
        assert!(RepoPath::new("Content/World/Main.umap").is_ok());
    }

    #[test]
    fn new_writes_reject_reserved_and_oversized_paths() {
        let long_component = "a".repeat(256);
        let long_path = vec!["a".repeat(200); 21].join("/");
        for bad in [
            ".git",
            ".GIT/config",
            "a/.Git/b",
            "a/.git",
            "GIT~1",
            "a/git~12/b",
            "dir/.git. ",
            ".pyn/local_only",
            ".pyn/LOCAL_ONLY/state",
            ".pyn/local_only./config.toml",
            ".pyn/LOCAL_~1/config.toml",
            ".PYN/local\u{200c}_only/config.toml",
            "a\u{1}b",
            "a\u{7f}b",
            "a\u{85}b",
            "a\nb",
            long_component.as_str(),
            long_path.as_str(),
        ] {
            assert!(RepoPath::new(bad).is_err(), "{bad:?} should be rejected");
        }
        for ok in [
            ".pyn/pyn.toml",
            ".pyn/ignore",
            ".pyn/local_only_notes",
            ".gitignore",
            ".github/ci.yml",
            "a.git/b",
            "git~x",
            "git~",
            "digit~1",
        ] {
            assert!(RepoPath::new(ok).is_ok(), "{ok:?} should be accepted");
        }
        assert!(RepoPath::new("a".repeat(255)).is_ok());
    }

    #[test]
    fn a_short_name_error_names_the_component() {
        let err = RepoPath::new("docs/GIT~1/x").unwrap_err();
        assert_eq!(err.code(), "invalid_path");
        assert!(err.to_string().contains("\"GIT~1\""), "{err}");
    }

    #[test]
    fn labels_are_bounded_and_messages_are_not() {
        assert_eq!(validate_label("name", "  ci  ").unwrap(), "ci");
        for bad in ["", "a\u{1}b", "a\nb", &"x".repeat(257)] {
            assert!(validate_label("name", bad).is_err(), "{bad:?}");
        }
        assert!(validate_message("line\n\tindented").is_ok());
        assert!(validate_message("a\u{0}b").is_err());
        assert!(validate_message(&"x".repeat(1 << 20)).is_ok());
    }

    #[test]
    fn stored_paths_keep_reading() {
        assert!(RepoPath::from_stored(".git/config").is_ok());
        assert!(RepoPath::from_stored("a/../b").is_err());
        assert_eq!(
            RepoPath::try_from(".git/x".to_string()).unwrap().as_str(),
            ".git/x"
        );
    }
}
