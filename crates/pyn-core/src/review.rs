//! Pull request reviews: verdicts, line comment threads, review requests and the repository's review rule
//! (docs/concepts/pull-requests.md#reviews).

use chrono::{DateTime, Utc};
use pyn_object::ObjectId;

use crate::error::{PynError, Result};
use crate::types::{RepoId, RepoPath, UserId};

/// The most approvals a review rule can require.
pub const REVIEW_APPROVALS_MAX: u32 = 10;
/// The most reviewers one request names.
pub const REVIEW_REQUEST_MAX: usize = 20;
/// The most line comments one review carries.
pub const REVIEW_COMMENTS_MAX: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewState {
    Comment,
    Approve,
    RequestChanges,
}

impl ReviewState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Comment => "comment",
            Self::Approve => "approve",
            Self::RequestChanges => "request_changes",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "comment" => Ok(Self::Comment),
            "approve" => Ok(Self::Approve),
            "request_changes" => Ok(Self::RequestChanges),
            other => Err(PynError::Storage(format!("unknown review state {other:?}"))),
        }
    }
}

/// Which file of a diff a line number counts in: `left` the merge base's, `right` the head's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

impl Side {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            other => Err(PynError::Storage(format!("unknown diff side {other:?}"))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dismissal {
    pub by: UserId,
    pub at: DateTime<Utc>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Review {
    /// Unique and increasing within the repository.
    pub id: u64,
    pub number: u64,
    pub reviewer: UserId,
    pub state: ReviewState,
    pub body: String,
    /// The head commit the review was given on.
    pub commit: ObjectId,
    pub submitted_at: DateTime<Utc>,
    pub dismissed: Option<Dismissal>,
}

/// A line comment that starts a thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewThread {
    pub path: RepoPath,
    pub side: Side,
    pub line: u32,
    /// The head commit the comment was made on.
    pub commit: ObjectId,
    /// The file content on `side` that `line` counts in.
    pub content: ObjectId,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadComment {
    /// Unique and increasing within the repository.
    pub id: u64,
    pub thread: u64,
    pub author: UserId,
    pub body: String,
    pub created_at: DateTime<Utc>,
    /// The review it was submitted with.
    pub review: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewThread {
    /// Unique and increasing within the repository.
    pub id: u64,
    pub number: u64,
    pub path: RepoPath,
    pub side: Side,
    /// The line as it was when the thread started.
    pub line: u32,
    pub commit: ObjectId,
    pub content: ObjectId,
    pub author: UserId,
    pub created_at: DateTime<Utc>,
    pub resolved: Option<(UserId, DateTime<Utc>)>,
    /// Oldest first; the first one starts the thread.
    pub comments: Vec<ThreadComment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewRequest {
    pub reviewer: UserId,
    pub requested_by: UserId,
    pub requested_at: DateTime<Utc>,
}

/// The repository's rule for merging pull requests; the default requires nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReviewRule {
    /// Approvals from people other than the author, each reviewer counted once.
    pub required_approvals: u32,
    /// Only approvals given on the current head commit count.
    pub dismiss_stale_approvals: bool,
    /// A standing request for changes blocks the merge.
    pub block_on_requested_changes: bool,
}

#[derive(Debug, Clone)]
pub struct NewReview {
    pub reviewer: UserId,
    /// The administrator reviewing as `reviewer` in an access session.
    pub acting_admin: Option<UserId>,
    pub state: ReviewState,
    pub body: String,
    pub commit: ObjectId,
    pub threads: Vec<NewThread>,
    pub now: DateTime<Utc>,
}

/// Review storage, part of `PullStore`. Every method is an atomic check-and-write; who may do what lives in
/// `RepoService`.
#[async_trait::async_trait]
pub trait ReviewStore: Send + Sync {
    /// Records the review with its threads, writes a `reviewed` event and drops the reviewer's request;
    /// `PullRequestNotFound`, or `PullRequestNotOpen`.
    async fn submit_review(
        &self,
        repo: &RepoId,
        number: u64,
        review: NewReview,
        events: Option<crate::pull::PullEventBuilder<'_>>,
    ) -> Result<(Review, Vec<ReviewThread>)>;

    /// Oldest first.
    async fn reviews(&self, repo: &RepoId, number: u64) -> Result<Vec<Review>>;

    /// Dismisses an approval or a request for changes and writes a `review_dismissed` event; `ReviewNotFound`, or
    /// `InvalidRequest` for a comment or a review already dismissed.
    async fn dismiss_review(
        &self,
        repo: &RepoId,
        number: u64,
        id: u64,
        dismissal: Dismissal,
    ) -> Result<Review>;

    /// Starts a thread on an open pull request; `PullRequestNotFound`, or `PullRequestNotOpen`.
    async fn create_thread(
        &self,
        repo: &RepoId,
        number: u64,
        author: &UserId,
        thread: NewThread,
        now: DateTime<Utc>,
    ) -> Result<ReviewThread>;

    /// Replies in any state; `ReviewThreadNotFound`.
    async fn reply_thread(
        &self,
        repo: &RepoId,
        number: u64,
        thread: u64,
        author: &UserId,
        body: &str,
        now: DateTime<Utc>,
    ) -> Result<ThreadComment>;

    /// Resolves the thread when `by` is given, reopens it otherwise; `ReviewThreadNotFound`.
    async fn resolve_thread(
        &self,
        repo: &RepoId,
        number: u64,
        thread: u64,
        by: Option<&UserId>,
        now: DateTime<Utc>,
    ) -> Result<ReviewThread>;

    /// Oldest first, each with its comments.
    async fn threads(&self, repo: &RepoId, number: u64) -> Result<Vec<ReviewThread>>;

    /// Adds the reviewers not already requested, each with a `review_requested` event, and returns every request;
    /// `PullRequestNotFound`, or `PullRequestNotOpen`.
    async fn request_reviews(
        &self,
        repo: &RepoId,
        number: u64,
        reviewers: &[UserId],
        actor: &UserId,
        now: DateTime<Utc>,
    ) -> Result<Vec<ReviewRequest>>;

    /// Drops a request with a `review_request_removed` event (nothing when there is none) and returns the rest;
    /// `PullRequestNotFound`.
    async fn remove_review_request(
        &self,
        repo: &RepoId,
        number: u64,
        reviewer: &UserId,
        actor: &UserId,
        now: DateTime<Utc>,
    ) -> Result<Vec<ReviewRequest>>;

    /// Oldest first.
    async fn review_requests(&self, repo: &RepoId, number: u64) -> Result<Vec<ReviewRequest>>;

    async fn review_rule(&self, repo: &RepoId) -> Result<ReviewRule>;

    async fn set_review_rule(&self, repo: &RepoId, rule: ReviewRule) -> Result<()>;
}
