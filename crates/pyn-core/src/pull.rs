//! Pull requests: a proposal to merge one branch into another, with comments and events (docs/concepts/pull-requests.md).

use chrono::{DateTime, Utc};
use pyn_object::ObjectId;

use crate::audit::Actor;
use crate::error::{PynError, Result};
use crate::review::{ReviewState, ReviewStore};
use crate::types::{RepoId, UserId};

pub const PULL_TITLE_MAX: usize = 256;
pub const PULL_BODY_MAX: usize = 64 * 1024;
pub const PULL_LIST_MAX: usize = 100;
pub const PULL_LIST_DEFAULT: usize = 30;
/// Most commits a pull request lists.
pub const PULL_COMMITS_MAX: usize = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullState {
    Open,
    Merged,
    Closed,
}

impl PullState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Merged => "merged",
            Self::Closed => "closed",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "open" => Ok(Self::Open),
            "merged" => Ok(Self::Merged),
            "closed" => Ok(Self::Closed),
            other => Err(PynError::InvalidRequest(format!(
                "unknown pull request state {other:?}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequest {
    pub number: u64,
    pub title: String,
    pub body: String,
    pub state: PullState,
    pub draft: bool,
    /// The branch that moves when the pull request merges.
    pub base: String,
    /// The branch whose commits are proposed.
    pub head: String,
    pub author: UserId,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub closed_at: Option<DateTime<Utc>>,
    pub merged_at: Option<DateTime<Utc>>,
    pub merged_by: Option<UserId>,
    /// The commit a merge wrote, or the head's own commit for a fast-forward; none when the head was already in the base.
    pub merge_commit: Option<ObjectId>,
    /// The two branch heads when the pull request was closed or merged (the base's before the merge), so its commits and
    /// diff stay readable after the branches move or go.
    pub frozen: Option<(ObjectId, ObjectId)>,
    /// Comments on it.
    pub comments: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullEventKind {
    Comment,
    Merged,
    Closed,
    Reopened,
    Reviewed,
    ReviewDismissed,
    ReviewRequested,
    ReviewRequestRemoved,
}

impl PullEventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Comment => "comment",
            Self::Merged => "merged",
            Self::Closed => "closed",
            Self::Reopened => "reopened",
            Self::Reviewed => "reviewed",
            Self::ReviewDismissed => "review_dismissed",
            Self::ReviewRequested => "review_requested",
            Self::ReviewRequestRemoved => "review_request_removed",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "comment" => Ok(Self::Comment),
            "merged" => Ok(Self::Merged),
            "closed" => Ok(Self::Closed),
            "reopened" => Ok(Self::Reopened),
            "reviewed" => Ok(Self::Reviewed),
            "review_dismissed" => Ok(Self::ReviewDismissed),
            "review_requested" => Ok(Self::ReviewRequested),
            "review_request_removed" => Ok(Self::ReviewRequestRemoved),
            other => Err(PynError::Storage(format!("unknown pull event {other:?}"))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullEvent {
    /// Unique and increasing within the repository.
    pub id: u64,
    pub number: u64,
    pub kind: PullEventKind,
    pub actor: UserId,
    pub at: DateTime<Utc>,
    pub body: Option<String>,
    /// The commit a `merged` event wrote, or the head a `reviewed` one was given on.
    pub commit: Option<ObjectId>,
    /// The review a `reviewed` or `review_dismissed` event is about.
    pub review: Option<u64>,
    pub review_state: Option<ReviewState>,
    /// The reviewer a review request event names.
    pub subject: Option<UserId>,
}

/// What an activity entry says happened to a pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullActivityAction {
    Opened,
    Reviewed(ReviewState),
    Merged,
    Closed,
    Reopened,
}

impl PullActivityAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Opened => "pull_opened",
            Self::Reviewed(_) => "pull_reviewed",
            Self::Merged => "pull_merged",
            Self::Closed => "pull_closed",
            Self::Reopened => "pull_reopened",
        }
    }

    /// The action of a stored pull request event; `None` for one the activity feed leaves out.
    pub fn of(kind: PullEventKind, review: Option<ReviewState>) -> Option<Self> {
        match kind {
            PullEventKind::Reviewed => review.map(Self::Reviewed),
            PullEventKind::Merged => Some(Self::Merged),
            PullEventKind::Closed => Some(Self::Closed),
            PullEventKind::Reopened => Some(Self::Reopened),
            PullEventKind::Comment
            | PullEventKind::ReviewDismissed
            | PullEventKind::ReviewRequested
            | PullEventKind::ReviewRequestRemoved => None,
        }
    }
}

/// One pull request change as the activity feed lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullActivity {
    /// Shares the order of audit event ids.
    pub id: i64,
    pub repo: RepoId,
    pub at: DateTime<Utc>,
    pub actor: UserId,
    pub acting_admin: Option<UserId>,
    pub action: PullActivityAction,
    pub number: u64,
    /// The pull request's title now.
    pub title: String,
}

#[derive(Debug, Clone)]
pub struct NewPull {
    pub title: String,
    pub body: String,
    pub draft: bool,
    pub base: String,
    pub head: String,
    pub author: UserId,
    /// The administrator opening it as `author` in an access session.
    pub acting_admin: Option<UserId>,
    pub now: DateTime<Utc>,
}

#[derive(Debug, Clone, Default)]
pub struct PullEdit {
    pub title: Option<String>,
    pub body: Option<String>,
    pub draft: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub struct PullFilter {
    pub state: Option<PullState>,
    pub base: Option<String>,
    pub head: Option<String>,
    pub author: Option<UserId>,
}

/// A change of state; each writes its event in the same step.
#[derive(Debug, Clone)]
pub enum PullTransition {
    /// Open to closed, freezing the two heads.
    Close { base: ObjectId, head: ObjectId },
    /// Closed to open; an open pull request with the same branches blocks it.
    Reopen,
    /// Open or closed to merged, freezing the heads.
    Merge {
        base: ObjectId,
        head: ObjectId,
        commit: Option<ObjectId>,
    },
}

/// A pull request change a store reports in the transaction that makes it, to be turned into a queued event.
#[derive(Debug, Clone, Copy)]
pub enum PullChange<'a> {
    Opened(&'a PullRequest),
    Closed(&'a PullRequest),
    Reopened(&'a PullRequest),
    Merged(&'a PullRequest),
    Reviewed(&'a PullRequest, &'a crate::review::Review),
}

/// Builds the event of a pull request change inside the store's transaction.
pub type PullEventBuilder<'a> =
    &'a (dyn Fn(PullChange<'_>) -> Result<crate::EventDraft> + Send + Sync);

/// Storage for pull requests and their reviews, reached through `MetadataStore::pulls`. Every method is an atomic
/// check-and-write; the rules of who may do what live in `RepoService`.
#[async_trait::async_trait]
pub trait PullStore: ReviewStore {
    /// Numbers the repository's pull requests from 1. `PullRequestExists` when an open one has the same branches.
    /// Queues the event `events` builds in the same transaction, as every method that takes one does.
    async fn create_pull(
        &self,
        repo: &RepoId,
        new: NewPull,
        events: Option<PullEventBuilder<'_>>,
    ) -> Result<PullRequest>;

    async fn get_pull(&self, repo: &RepoId, number: u64) -> Result<Option<PullRequest>>;

    /// Newest first, the numbers below `before` when given.
    async fn list_pulls(
        &self,
        repo: &RepoId,
        filter: &PullFilter,
        before: Option<u64>,
        limit: usize,
    ) -> Result<Vec<PullRequest>>;

    /// How many pull requests match the filter, across every page.
    async fn count_pulls(&self, repo: &RepoId, filter: &PullFilter) -> Result<u64>;

    /// Edits an open pull request; `PullRequestNotFound`, or `PullRequestNotOpen`.
    async fn edit_pull(
        &self,
        repo: &RepoId,
        number: u64,
        edit: PullEdit,
        now: DateTime<Utc>,
    ) -> Result<PullRequest>;

    /// `PullRequestNotFound`, `PullRequestNotOpen` when the state does not allow it, `PullRequestExists` for a reopen.
    async fn transition_pull(
        &self,
        repo: &RepoId,
        number: u64,
        transition: PullTransition,
        actor: Actor<'_>,
        now: DateTime<Utc>,
        events: Option<PullEventBuilder<'_>>,
    ) -> Result<PullRequest>;

    /// Adds a comment in any state; `PullRequestNotFound`.
    async fn comment_pull(
        &self,
        repo: &RepoId,
        number: u64,
        actor: &UserId,
        body: &str,
        now: DateTime<Utc>,
    ) -> Result<PullEvent>;

    /// The events of one pull request, oldest first, with ids above `after`.
    async fn pull_events(
        &self,
        repo: &RepoId,
        number: u64,
        after: Option<u64>,
        limit: usize,
    ) -> Result<Vec<PullEvent>>;

    /// What happened to the pull requests of `repos`, newest first, the ids below `before` when given. Ids come from the
    /// audit log's sequence, so the two can be read as one list; changes stored without such an id are left out.
    async fn pull_activity(
        &self,
        repos: &[RepoId],
        before: Option<i64>,
        limit: usize,
    ) -> Result<Vec<PullActivity>>;

    /// Points the pull requests that name branch `from` at `to`.
    async fn rename_pull_branch(&self, repo: &RepoId, from: &str, to: &str) -> Result<()>;
}

/// A title is one line of 1 to `PULL_TITLE_MAX` characters.
pub fn validate_title(title: &str) -> Result<String> {
    let title = title.trim();
    if title.is_empty()
        || title.chars().count() > PULL_TITLE_MAX
        || title.chars().any(char::is_control)
    {
        return Err(PynError::InvalidRequest(format!(
            "a pull request title is 1 to {PULL_TITLE_MAX} characters on one line"
        )));
    }
    Ok(title.to_string())
}

/// A body is at most `PULL_BODY_MAX` bytes without control characters other than newline and tab.
pub fn validate_body(body: &str) -> Result<()> {
    if body.len() > PULL_BODY_MAX
        || body
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t' | '\r'))
    {
        return Err(PynError::InvalidRequest(format!(
            "text is at most {PULL_BODY_MAX} bytes without control characters other than newline and tab"
        )));
    }
    Ok(())
}
