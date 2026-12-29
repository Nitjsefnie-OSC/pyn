//! Issues of a repository, with comments, a timeline, labels and assignees.

use chrono::{DateTime, Utc};

use crate::audit::Actor;
use crate::error::{PynError, Result};
use crate::types::{RepoId, UserId};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum IssueType {
    Epic,
    #[default]
    Issue,
    Task,
    Bug,
    /// A stored type this release does not know.
    Other(String),
}

impl IssueType {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Epic => "epic",
            Self::Issue => "issue",
            Self::Task => "task",
            Self::Bug => "bug",
            Self::Other(s) => s,
        }
    }

    /// As read from storage: an unknown value is kept, never an error.
    pub fn stored(s: &str) -> Self {
        match s {
            "epic" => Self::Epic,
            "issue" => Self::Issue,
            "task" => Self::Task,
            "bug" => Self::Bug,
            other => Self::Other(other.to_string()),
        }
    }

    /// As named by a request.
    pub fn parse(s: &str) -> Result<Self> {
        match Self::stored(s) {
            Self::Other(o) => Err(PynError::InvalidRequest(format!(
                "unknown issue type {o:?}"
            ))),
            t => Ok(t),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueState {
    Open,
    Closed,
}

impl IssueState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "open" => Ok(Self::Open),
            "closed" => Ok(Self::Closed),
            other => Err(PynError::InvalidRequest(format!(
                "unknown issue state {other:?}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseReason {
    Completed,
    NotPlanned,
    Duplicate,
}

impl CloseReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::NotPlanned => "not_planned",
            Self::Duplicate => "duplicate",
        }
    }

    /// `None` for a reason this release does not know.
    pub fn stored(s: &str) -> Option<Self> {
        match s {
            "completed" => Some(Self::Completed),
            "not_planned" => Some(Self::NotPlanned),
            "duplicate" => Some(Self::Duplicate),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueVisibility {
    Public,
    /// The repository's team only.
    Internal,
}

impl IssueVisibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Internal => "internal",
        }
    }

    /// Anything but `public` is team-only.
    pub fn stored(s: &str) -> Self {
        match s {
            "public" => Self::Public,
            _ => Self::Internal,
        }
    }
}

/// Who is reading: the caller decides which from the repository roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueViewer {
    Team,
    Outsider,
}

impl IssueViewer {
    pub fn sees(self, visibility: IssueVisibility) -> bool {
        self == Self::Team || visibility == IssueVisibility::Public
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    pub id: u64,
    pub name: String,
    /// Six hex digits.
    pub color: String,
    pub description: String,
}

#[derive(Debug, Clone)]
pub struct NewLabel {
    pub name: String,
    pub color: String,
    pub description: String,
}

#[derive(Debug, Clone, Default)]
pub struct LabelEdit {
    pub name: Option<String>,
    pub color: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub number: u64,
    pub title: String,
    pub body: String,
    pub issue_type: IssueType,
    pub state: IssueState,
    pub state_reason: Option<CloseReason>,
    pub visibility: IssueVisibility,
    pub author: UserId,
    /// The administrator who opened it as `author` in an access session.
    pub acting_admin: Option<UserId>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub closed_at: Option<DateTime<Utc>>,
    pub closed_by: Option<UserId>,
    /// In the order assigned.
    pub assignees: Vec<UserId>,
    /// By name.
    pub labels: Vec<Label>,
    /// Comments the viewer can read.
    pub comments: u32,
}

#[derive(Debug, Clone)]
pub struct NewIssue {
    pub title: String,
    pub body: String,
    pub issue_type: IssueType,
    pub visibility: IssueVisibility,
    pub author: UserId,
    pub acting_admin: Option<UserId>,
    pub now: DateTime<Utc>,
}

#[derive(Debug, Clone, Default)]
pub struct IssueEdit {
    pub title: Option<String>,
    pub body: Option<String>,
    pub issue_type: Option<IssueType>,
    pub visibility: Option<IssueVisibility>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueStateChange {
    Close(CloseReason),
    Reopen,
}

#[derive(Debug, Clone, Default)]
pub struct IssueFilter {
    pub state: Option<IssueState>,
    pub issue_type: Option<IssueType>,
    pub author: Option<UserId>,
    pub assignee: Option<UserId>,
    pub label: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueComment {
    /// Unique and increasing.
    pub id: u64,
    pub number: u64,
    pub author: UserId,
    pub acting_admin: Option<UserId>,
    pub body: String,
    /// Fixed when written; a comment on an internal issue is hidden with it whatever this says.
    pub visibility: IssueVisibility,
    pub created_at: DateTime<Utc>,
    pub edited_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct NewIssueComment {
    pub author: UserId,
    pub acting_admin: Option<UserId>,
    pub body: String,
    pub visibility: IssueVisibility,
    pub now: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueEventKind {
    Closed,
    Reopened,
    Retitled,
    Retyped,
    VisibilityChanged,
    Labeled,
    Unlabeled,
    Assigned,
    Unassigned,
    CommentDeleted,
}

impl IssueEventKind {
    pub const ALL: [IssueEventKind; 10] = [
        Self::Closed,
        Self::Reopened,
        Self::Retitled,
        Self::Retyped,
        Self::VisibilityChanged,
        Self::Labeled,
        Self::Unlabeled,
        Self::Assigned,
        Self::Unassigned,
        Self::CommentDeleted,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Reopened => "reopened",
            Self::Retitled => "retitled",
            Self::Retyped => "retyped",
            Self::VisibilityChanged => "visibility_changed",
            Self::Labeled => "labeled",
            Self::Unlabeled => "unlabeled",
            Self::Assigned => "assigned",
            Self::Unassigned => "unassigned",
            Self::CommentDeleted => "comment_deleted",
        }
    }

    /// `None` for a kind this release does not know: such an event is left out of the timeline.
    pub fn stored(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueEvent {
    /// Unique and increasing.
    pub id: u64,
    pub number: u64,
    pub kind: IssueEventKind,
    pub visibility: IssueVisibility,
    pub actor: UserId,
    pub acting_admin: Option<UserId>,
    pub at: DateTime<Utc>,
    /// The person an assignment names.
    pub subject: Option<UserId>,
    /// The title, type, visibility or label name before the change.
    pub from: Option<String>,
    /// The same after it, or the reason of a close.
    pub to: Option<String>,
}

/// Storage for issues, reached through `MetadataStore::issues`. Every write is an atomic check-and-write that records
/// its timeline event with it, team-only for good if the issue was internal on either side of it; who may do what is the caller's. Reads show only what `viewer` may see.
#[async_trait::async_trait]
pub trait IssueStore: Send + Sync {
    /// Numbers the repository's issues from 1, apart from its pull requests.
    async fn create_issue(&self, repo: &RepoId, new: NewIssue) -> Result<Issue>;

    async fn get_issue(
        &self,
        repo: &RepoId,
        number: u64,
        viewer: IssueViewer,
    ) -> Result<Option<Issue>>;

    /// Newest first, the numbers below `before` when given.
    async fn list_issues(
        &self,
        repo: &RepoId,
        filter: &IssueFilter,
        viewer: IssueViewer,
        before: Option<u64>,
        limit: usize,
    ) -> Result<Vec<Issue>>;

    async fn count_issues(
        &self,
        repo: &RepoId,
        filter: &IssueFilter,
        viewer: IssueViewer,
    ) -> Result<u64>;

    /// `IssueNotFound`, also for an issue `viewer` cannot see, as every write to an issue here; an outsider's
    /// edit leaves the visibility alone.
    async fn edit_issue(
        &self,
        repo: &RepoId,
        number: u64,
        edit: IssueEdit,
        actor: Actor<'_>,
        now: DateTime<Utc>,
        viewer: IssueViewer,
    ) -> Result<Issue>;

    /// `IssueNotFound`. A change to the state it already has writes nothing, except a different close reason.
    async fn set_issue_state(
        &self,
        repo: &RepoId,
        number: u64,
        change: IssueStateChange,
        actor: Actor<'_>,
        now: DateTime<Utc>,
        viewer: IssueViewer,
    ) -> Result<Issue>;

    /// `IssueNotFound`, also for an issue `viewer` cannot see; an outsider's comment is always public. Only a public
    /// comment moves the issue's update time.
    async fn add_issue_comment(
        &self,
        repo: &RepoId,
        number: u64,
        new: NewIssueComment,
        viewer: IssueViewer,
    ) -> Result<IssueComment>;

    async fn get_issue_comment(
        &self,
        repo: &RepoId,
        number: u64,
        id: u64,
        viewer: IssueViewer,
    ) -> Result<Option<IssueComment>>;

    /// Oldest first, ids above `after`; `IssueNotFound`, also for an issue `viewer` cannot see.
    async fn list_issue_comments(
        &self,
        repo: &RepoId,
        number: u64,
        viewer: IssueViewer,
        after: Option<u64>,
        limit: usize,
    ) -> Result<Vec<IssueComment>>;

    /// `IssueCommentNotFound`.
    async fn edit_issue_comment(
        &self,
        repo: &RepoId,
        number: u64,
        id: u64,
        body: &str,
        now: DateTime<Utc>,
        viewer: IssueViewer,
    ) -> Result<IssueComment>;

    /// Removes the text and leaves an event, internal if the comment or the issue is; `IssueCommentNotFound`.
    async fn delete_issue_comment(
        &self,
        repo: &RepoId,
        number: u64,
        id: u64,
        actor: Actor<'_>,
        now: DateTime<Utc>,
        viewer: IssueViewer,
    ) -> Result<()>;

    /// Oldest first, ids above `after`; `IssueNotFound`, also for an issue `viewer` cannot see.
    async fn issue_events(
        &self,
        repo: &RepoId,
        number: u64,
        viewer: IssueViewer,
        after: Option<u64>,
        limit: usize,
    ) -> Result<Vec<IssueEvent>>;

    /// `LabelExists` for a name taken in any letter case.
    async fn create_label(&self, repo: &RepoId, new: NewLabel) -> Result<Label>;

    /// By name.
    async fn list_labels(&self, repo: &RepoId) -> Result<Vec<Label>>;

    /// `LabelNotFound`, or `LabelExists`.
    async fn edit_label(&self, repo: &RepoId, id: u64, edit: LabelEdit) -> Result<Label>;

    /// Takes it off every issue; `LabelNotFound`.
    async fn delete_label(&self, repo: &RepoId, id: u64) -> Result<()>;

    /// Puts the label on the issue or takes it off; `IssueNotFound`, or `LabelNotFound`.
    #[allow(clippy::too_many_arguments)]
    async fn set_issue_label(
        &self,
        repo: &RepoId,
        number: u64,
        label: u64,
        on: bool,
        actor: Actor<'_>,
        now: DateTime<Utc>,
        viewer: IssueViewer,
    ) -> Result<Issue>;

    /// Assigns the person or takes them off; `IssueNotFound`.
    #[allow(clippy::too_many_arguments)]
    async fn set_issue_assignee(
        &self,
        repo: &RepoId,
        number: u64,
        assignee: &UserId,
        on: bool,
        actor: Actor<'_>,
        now: DateTime<Utc>,
        viewer: IssueViewer,
    ) -> Result<Issue>;
}
