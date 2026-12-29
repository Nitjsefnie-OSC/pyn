//! Issues (`/v1/repos/{owner}/{name}/issues`), their comments and timeline, labels, milestones and who may open them.

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::PublicIdentity;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum IssueState {
    Open,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum IssueCloseReason {
    Completed,
    NotPlanned,
    Duplicate,
}

/// Who may open issues and comment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum IssueOpeners {
    /// Every signed-in account that can read the repository.
    Everyone,
    /// People with a role in the repository.
    Members,
    Nobody,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct IssueSettings {
    pub open_to: IssueOpeners,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct IssueLabel {
    pub id: u64,
    pub name: String,
    /// Six hex digits.
    pub color: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CreateIssueLabel {
    /// 1 to 50 characters, unique in any letter case.
    pub name: String,
    /// Six hex digits.
    pub color: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct UpdateIssueLabel {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// A milestone of a repository; numbered apart from issues and pull requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Milestone {
    pub number: u64,
    pub title: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_on: Option<NaiveDate>,
    pub state: IssueState,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<DateTime<Utc>>,
    /// The issues the caller can read.
    pub open_issues: u64,
    pub closed_issues: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct MilestonePage {
    /// By due date, the undated last, then by number.
    pub milestones: Vec<Milestone>,
    /// Pass as `after` to fetch the next page; null on the last page.
    #[schema(required = true)]
    pub next_after: Option<String>,
    /// The milestones in the asked state, across every page.
    pub total: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CreateMilestone {
    /// 1 to 256 characters, unique in any letter case.
    pub title: String,
    /// At most 4096 bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_on: Option<NaiveDate>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct UpdateMilestone {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `null` removes the date.
    #[serde(
        default,
        deserialize_with = "crate::present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<NaiveDate>)]
    pub due_on: Option<Option<NaiveDate>>,
    /// `closed` closes it, `open` reopens it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<IssueState>,
}

/// The milestone an issue is in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct IssueMilestone {
    pub number: u64,
    pub title: String,
}

/// An issue as a list shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct IssueSummary {
    pub number: u64,
    pub title: String,
    /// `epic`, `issue`, `task` or `bug`.
    #[serde(rename = "type")]
    pub issue_type: String,
    pub state: IssueState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_reason: Option<IssueCloseReason>,
    /// Seen only by people with a role in the repository.
    pub internal: bool,
    pub author: PublicIdentity,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_by: Option<PublicIdentity>,
    pub assignees: Vec<PublicIdentity>,
    pub labels: Vec<IssueLabel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub milestone: Option<IssueMilestone>,
    /// The comments the caller can read.
    pub comments: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Issue {
    #[serde(flatten)]
    pub summary: IssueSummary,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct IssueAssigneeCandidates {
    /// Accounts that can be assigned, ordered by name.
    pub assignees: Vec<PublicIdentity>,
    /// Pass as `after` to fetch the next page; null on the last page.
    #[schema(required = true)]
    pub next_after: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct IssuePage {
    /// Newest first; with a search, best matches first.
    pub issues: Vec<IssueSummary>,
    /// Pass as `before` to fetch the next page; null on the last page.
    #[schema(required = true)]
    pub next_before: Option<u64>,
    /// The matching issues the caller can read, across every page.
    pub total: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CreateIssue {
    /// One line, 1 to 256 characters.
    pub title: String,
    /// At most 64 KiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// `epic`, `issue` (the default), `task` or `bug`.
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub issue_type: Option<String>,
    /// Only people with a role may ask for this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct UpdateIssue {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub issue_type: Option<String>,
    /// Changed by people who may triage only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CloseIssue {
    /// `completed` if omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<IssueCloseReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct IssueComment {
    pub id: u64,
    pub author: PublicIdentity,
    pub body: String,
    /// Seen only by people with a role in the repository.
    pub internal: bool,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct IssueCommentPage {
    /// Oldest first.
    pub comments: Vec<IssueComment>,
    /// Pass as `after` to fetch the next page; null on the last page.
    #[schema(required = true)]
    pub next_after: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CreateIssueComment {
    /// 1 byte to 64 KiB.
    pub body: String,
    /// Only people with a role may ask for this; a comment on an internal issue is hidden with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct UpdateIssueComment {
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct IssueEvent {
    pub id: u64,
    /// `closed`, `reopened`, `retitled`, `retyped`, `visibility_changed`, `labeled`, `unlabeled`, `assigned`,
    /// `unassigned`, `milestoned`, `demilestoned`, `comment_deleted` or `body_edited` (by someone other than the author,
    /// or an administrator acting as them); more may be added.
    pub kind: String,
    pub actor: PublicIdentity,
    pub at: DateTime<Utc>,
    pub internal: bool,
    /// The person an assignment names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<PublicIdentity>,
    /// The title, type, visibility, label or milestone before the change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// The same after it, or the reason of a close.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct IssueEventPage {
    /// Oldest first.
    pub events: Vec<IssueEvent>,
    #[schema(required = true)]
    pub next_after: Option<u64>,
}
