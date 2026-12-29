//! Issues: who may open, comment, edit, close, label and assign (docs/concepts/issues.md).

use super::RepoService;
use crate::access::{Permission, Principal};
use crate::audit::{AuditAction, AuditScope, NewAuditEvent};
use crate::error::{PynError, Result};
use crate::issue::{
    CloseReason, ISSUE_PAGE_DEFAULT, ISSUE_PAGE_MAX, Issue, IssueCaller, IssueComment, IssueEdit,
    IssueEvent, IssueFilter, IssueHost, IssueOpeners, IssueRights, IssueState, IssueStateChange,
    IssueStore, IssueType, IssueVisibility, IssueWrite, Label, LabelEdit, Milestone,
    MilestoneCursor, MilestoneEdit, NewIssue, NewIssueComment, NewLabel, NewMilestone,
    validate_due_date, validate_issue_body, validate_issue_title, validate_label_color,
    validate_label_description, validate_label_name, validate_milestone_description,
    validate_milestone_title,
};
use crate::types::UserId;

#[derive(Debug, Clone, Default)]
pub struct OpenIssue {
    pub title: String,
    pub body: String,
    pub issue_type: IssueType,
    /// Team only.
    pub internal: bool,
}

fn page(limit: Option<usize>) -> usize {
    limit.unwrap_or(ISSUE_PAGE_DEFAULT).clamp(1, ISSUE_PAGE_MAX)
}

fn visibility(internal: bool) -> IssueVisibility {
    match internal {
        true => IssueVisibility::Internal,
        false => IssueVisibility::Public,
    }
}

fn forbidden() -> PynError {
    PynError::Forbidden(Permission::Checkin)
}

fn comment_body(body: &str) -> Result<()> {
    if body.trim().is_empty() {
        return Err(PynError::InvalidRequest("a comment needs a body".into()));
    }
    validate_issue_body(body)
}

fn require_triage(caller: &IssueCaller) -> Result<()> {
    caller.rights.triage.then_some(()).ok_or_else(forbidden)
}

fn require_labels(caller: &IssueCaller) -> Result<()> {
    caller
        .rights
        .labels
        .then_some(())
        .ok_or(PynError::Forbidden(Permission::EditPolicy))
}

impl RepoService {
    fn issues(&self) -> &dyn IssueStore {
        self.meta.issues()
    }

    pub async fn get_issue(&self, caller: &IssueCaller, number: u64) -> Result<Issue> {
        self.issues()
            .get_issue(&self.repo, number, caller.rights.viewer())
            .await?
            .ok_or(PynError::IssueNotFound(number))
    }

    /// A page newest first, the count across pages, and the page size.
    pub async fn list_issues(
        &self,
        caller: &IssueCaller,
        filter: &IssueFilter,
        before: Option<u64>,
        limit: Option<usize>,
    ) -> Result<(Vec<Issue>, u64, usize)> {
        let limit = page(limit);
        let viewer = caller.rights.viewer();
        let issues = self
            .issues()
            .list_issues(&self.repo, filter, viewer, before, limit)
            .await?;
        let total = self
            .issues()
            .count_issues(&self.repo, filter, viewer)
            .await?;
        Ok((issues, total, limit))
    }

    pub async fn issue_comments(
        &self,
        caller: &IssueCaller,
        number: u64,
        after: Option<u64>,
        limit: Option<usize>,
    ) -> Result<(Vec<IssueComment>, usize)> {
        let limit = page(limit);
        let comments = self
            .issues()
            .list_issue_comments(&self.repo, number, caller.rights.viewer(), after, limit)
            .await?;
        Ok((comments, limit))
    }

    pub async fn issue_timeline(
        &self,
        caller: &IssueCaller,
        number: u64,
        after: Option<u64>,
        limit: Option<usize>,
    ) -> Result<(Vec<IssueEvent>, usize)> {
        let limit = page(limit);
        let events = self
            .issues()
            .issue_events(&self.repo, number, caller.rights.viewer(), after, limit)
            .await?;
        Ok((events, limit))
    }

    /// Refuses an account the repository's setting keeps from opening and commenting.
    async fn require_contributor(&self, caller: &IssueCaller) -> Result<()> {
        match self.issues().issue_openers(&self.repo).await? {
            IssueOpeners::Everyone => Ok(()),
            IssueOpeners::Members if caller.rights.team => Ok(()),
            IssueOpeners::Members => Err(PynError::IssuesRestricted(
                "only people with a role here may open issues and comment".into(),
            )),
            IssueOpeners::Nobody => Err(PynError::IssuesRestricted(
                "opening issues and commenting is turned off here".into(),
            )),
        }
    }

    fn require_team_for_internal(caller: &IssueCaller, internal: bool) -> Result<()> {
        match internal && !caller.rights.team {
            true => Err(PynError::IssuesRestricted(
                "only people with a role here write internal issues and comments".into(),
            )),
            false => Ok(()),
        }
    }

    pub async fn open_issue(
        &self,
        caller: &IssueCaller,
        req: OpenIssue,
        host: &dyn IssueHost,
    ) -> Result<Issue> {
        let (who, _) = caller.writer()?;
        self.ensure_writable().await?;
        self.require_contributor(caller).await?;
        Self::require_team_for_internal(caller, req.internal)?;
        let title = validate_issue_title(&req.title)?;
        validate_issue_body(&req.body)?;
        host.count_issue_write(&who.user, IssueWrite::Open, caller.rights.team)
            .await?;
        self.issues()
            .create_issue(
                &self.repo,
                NewIssue {
                    title,
                    body: req.body,
                    issue_type: req.issue_type,
                    visibility: visibility(req.internal),
                    author: who.user.clone(),
                    acting_admin: who.acting_admin.clone(),
                    now: self.clock.now(),
                },
            )
            .await
    }

    /// The author of the issue, or whoever may triage.
    async fn require_own_or_triage(&self, caller: &IssueCaller, number: u64) -> Result<()> {
        if caller.rights.triage {
            return Ok(());
        }
        let (who, _) = caller.writer()?;
        match self
            .issues()
            .is_issue_author(&self.repo, number, None, &who.user)
            .await?
        {
            true => Ok(()),
            false => Err(forbidden()),
        }
    }

    /// Visibility is changed by triage only.
    pub async fn edit_issue(
        &self,
        caller: &IssueCaller,
        number: u64,
        mut edit: IssueEdit,
        host: &dyn IssueHost,
    ) -> Result<Issue> {
        let (who, actor) = caller.writer()?;
        self.ensure_writable().await?;
        let issue = self.get_issue(caller, number).await?;
        self.require_own_or_triage(caller, number).await?;
        if edit.visibility.is_some_and(|v| v != issue.visibility) {
            require_triage(caller)?;
        }
        let text = edit.title.is_some() || edit.body.is_some() || edit.issue_type.is_some();
        if text && !caller.rights.triage {
            self.require_contributor(caller).await?;
        }
        if let Some(title) = edit.title.take() {
            edit.title = Some(validate_issue_title(&title)?);
        }
        if let Some(body) = &edit.body {
            validate_issue_body(body)?;
        }
        host.count_issue_write(&who.user, IssueWrite::Change, caller.rights.team)
            .await?;
        self.issues()
            .edit_issue(
                &self.repo,
                number,
                edit,
                actor,
                self.clock.now(),
                caller.rights.viewer(),
            )
            .await
    }

    /// Closes with `reason`, or reopens without one.
    pub async fn set_issue_state(
        &self,
        caller: &IssueCaller,
        number: u64,
        reason: Option<CloseReason>,
        host: &dyn IssueHost,
    ) -> Result<Issue> {
        let (who, actor) = caller.writer()?;
        self.ensure_writable().await?;
        self.get_issue(caller, number).await?;
        self.require_own_or_triage(caller, number).await?;
        let change = match (reason, caller.rights.triage) {
            (Some(r), true) => IssueStateChange::Close(r),
            (Some(r), false) => IssueStateChange::CloseOwn(r),
            (None, true) => IssueStateChange::Reopen,
            (None, false) => IssueStateChange::ReopenOwn,
        };
        if change == IssueStateChange::ReopenOwn {
            self.require_contributor(caller).await?;
        }
        host.count_issue_write(&who.user, IssueWrite::Change, caller.rights.team)
            .await?;
        self.issues()
            .set_issue_state(
                &self.repo,
                number,
                change,
                actor,
                self.clock.now(),
                caller.rights.viewer(),
            )
            .await
    }

    pub async fn comment_issue(
        &self,
        caller: &IssueCaller,
        number: u64,
        body: String,
        internal: bool,
        host: &dyn IssueHost,
    ) -> Result<IssueComment> {
        let (who, _) = caller.writer()?;
        self.ensure_writable().await?;
        self.get_issue(caller, number).await?;
        self.require_contributor(caller).await?;
        Self::require_team_for_internal(caller, internal)?;
        comment_body(&body)?;
        host.count_issue_write(&who.user, IssueWrite::Comment, caller.rights.team)
            .await?;
        self.issues()
            .add_issue_comment(
                &self.repo,
                number,
                NewIssueComment {
                    author: who.user.clone(),
                    acting_admin: who.acting_admin.clone(),
                    body,
                    visibility: visibility(internal),
                    now: self.clock.now(),
                },
                caller.rights.viewer(),
            )
            .await
    }

    /// `IssueNotFound` or `IssueCommentNotFound` for what the caller cannot see.
    async fn require_comment(&self, caller: &IssueCaller, number: u64, id: u64) -> Result<()> {
        self.get_issue(caller, number).await?;
        self.issues()
            .get_issue_comment(&self.repo, number, id, caller.rights.viewer())
            .await?
            .map(|_| ())
            .ok_or(PynError::IssueCommentNotFound(id))
    }

    pub async fn edit_issue_comment(
        &self,
        caller: &IssueCaller,
        number: u64,
        id: u64,
        body: &str,
        host: &dyn IssueHost,
    ) -> Result<IssueComment> {
        let (who, _) = caller.writer()?;
        // A comment edit leaves no event to name the administrator.
        if who.acting_admin.is_some() {
            return Err(PynError::AccessSessionNotAllowed);
        }
        self.ensure_writable().await?;
        self.require_comment(caller, number, id).await?;
        let own = self
            .issues()
            .is_issue_author(&self.repo, number, Some(id), &who.user)
            .await?;
        if !own {
            require_triage(caller)?;
            return Err(PynError::IssuesRestricted(
                "only its author edits a comment".into(),
            ));
        }
        if !caller.rights.triage {
            self.require_contributor(caller).await?;
        }
        comment_body(body)?;
        host.count_issue_write(&who.user, IssueWrite::Change, caller.rights.team)
            .await?;
        self.issues()
            .edit_issue_comment(
                &self.repo,
                number,
                id,
                body,
                self.clock.now(),
                caller.rights.viewer(),
            )
            .await
    }

    pub async fn delete_issue_comment(
        &self,
        caller: &IssueCaller,
        number: u64,
        id: u64,
    ) -> Result<()> {
        let (_, actor) = caller.writer()?;
        self.ensure_writable().await?;
        self.require_comment(caller, number, id).await?;
        require_triage(caller)?;
        self.issues()
            .delete_issue_comment(
                &self.repo,
                number,
                id,
                actor,
                self.clock.now(),
                caller.rights.viewer(),
            )
            .await
    }

    pub async fn set_issue_label(
        &self,
        caller: &IssueCaller,
        number: u64,
        label: u64,
        on: bool,
        host: &dyn IssueHost,
    ) -> Result<Issue> {
        let (who, actor) = caller.writer()?;
        self.ensure_writable().await?;
        require_triage(caller)?;
        host.count_issue_write(&who.user, IssueWrite::Change, caller.rights.team)
            .await?;
        self.issues()
            .set_issue_label(
                &self.repo,
                number,
                label,
                on,
                actor,
                self.clock.now(),
                caller.rights.viewer(),
            )
            .await
    }

    /// Who may see the people that can be assigned: whoever may assign.
    pub fn require_assigner(&self, caller: &IssueCaller) -> Result<()> {
        caller.writer()?;
        require_triage(caller)
    }

    /// Only someone with a role can be assigned; anyone can be taken off.
    pub async fn set_issue_assignee(
        &self,
        caller: &IssueCaller,
        number: u64,
        assignee: &UserId,
        on: bool,
        host: &dyn IssueHost,
    ) -> Result<Issue> {
        let (_, actor) = caller.writer()?;
        self.ensure_writable().await?;
        require_triage(caller)?;
        if on && !host.holds_role(&self.repo, assignee).await? {
            return Err(PynError::InvalidRequest(format!(
                "{assignee} has no role here"
            )));
        }
        self.issues()
            .set_issue_assignee(
                &self.repo,
                number,
                assignee,
                on,
                actor,
                self.clock.now(),
                caller.rights.viewer(),
            )
            .await
    }

    pub async fn list_labels(&self) -> Result<Vec<Label>> {
        self.issues().list_labels(&self.repo).await
    }

    pub async fn create_label(&self, caller: &IssueCaller, mut new: NewLabel) -> Result<Label> {
        caller.writer()?;
        self.ensure_writable().await?;
        require_labels(caller)?;
        new.name = validate_label_name(&new.name)?;
        new.color = validate_label_color(&new.color)?;
        validate_label_description(&new.description)?;
        self.issues().create_label(&self.repo, new).await
    }

    pub async fn edit_label(
        &self,
        caller: &IssueCaller,
        id: u64,
        mut edit: LabelEdit,
    ) -> Result<Label> {
        caller.writer()?;
        self.ensure_writable().await?;
        require_labels(caller)?;
        if let Some(name) = edit.name.take() {
            edit.name = Some(validate_label_name(&name)?);
        }
        if let Some(color) = edit.color.take() {
            edit.color = Some(validate_label_color(&color)?);
        }
        if let Some(text) = &edit.description {
            validate_label_description(text)?;
        }
        self.issues().edit_label(&self.repo, id, edit).await
    }

    pub async fn delete_label(&self, caller: &IssueCaller, id: u64) -> Result<()> {
        caller.writer()?;
        self.ensure_writable().await?;
        require_labels(caller)?;
        self.issues().delete_label(&self.repo, id).await
    }

    pub async fn issue_openers(&self) -> Result<IssueOpeners> {
        self.issues().issue_openers(&self.repo).await
    }

    /// Needs a role with `manage_roles`; the route asks the credential for administration write.
    pub async fn set_issue_openers(
        &self,
        caller: &IssueCaller,
        openers: IssueOpeners,
    ) -> Result<()> {
        let who = caller
            .who
            .as_ref()
            .ok_or_else(|| PynError::Unauthenticated("sign in to write".into()))?;
        IssueRights::configures(who)?;
        self.ensure_writable().await?;
        self.issues().set_issue_openers(&self.repo, openers).await?;
        let detail = format!("issues may be opened by {}", openers.as_str());
        self.audit_issues(who, detail).await
    }

    async fn audit_issues(&self, who: &Principal, detail: String) -> Result<()> {
        let event = NewAuditEvent {
            at: self.clock.now(),
            actor: who.user.clone(),
            acting_admin: who.acting_admin.clone(),
            action: AuditAction::RepoUpdated,
            path: None,
            detail,
            times: Default::default(),
        };
        self.audit
            .record(&AuditScope::Repo(self.repo.clone()), event)
            .await
    }

    pub async fn list_milestones(
        &self,
        caller: &IssueCaller,
        state: Option<IssueState>,
        after: Option<MilestoneCursor>,
        limit: Option<usize>,
    ) -> Result<(Vec<Milestone>, u64, usize)> {
        let limit = page(limit);
        let viewer = caller.rights.viewer();
        let found = self
            .issues()
            .list_milestones(&self.repo, state, viewer, after, limit)
            .await?;
        let total = self.issues().count_milestones(&self.repo, state).await?;
        Ok((found, total, limit))
    }

    pub async fn get_milestone(&self, caller: &IssueCaller, number: u64) -> Result<Milestone> {
        self.issues()
            .get_milestone(&self.repo, number, caller.rights.viewer())
            .await
    }

    /// Who may create, edit, close and delete milestones: `checkin`, as GitHub's write role.
    async fn manage_milestones<'a>(
        &self,
        caller: &'a IssueCaller,
        host: &dyn IssueHost,
    ) -> Result<&'a Principal> {
        let (who, _) = caller.writer()?;
        self.ensure_writable().await?;
        require_triage(caller)?;
        host.count_issue_write(&who.user, IssueWrite::Change, caller.rights.team)
            .await?;
        Ok(who)
    }

    pub async fn create_milestone(
        &self,
        caller: &IssueCaller,
        title: &str,
        description: String,
        due_on: Option<chrono::NaiveDate>,
        host: &dyn IssueHost,
    ) -> Result<Milestone> {
        let title = validate_milestone_title(title)?;
        validate_milestone_description(&description)?;
        due_on.map_or(Ok(()), validate_due_date)?;
        let who = self.manage_milestones(caller, host).await?;
        let new = NewMilestone {
            title,
            description,
            due_on,
            now: self.clock.now(),
        };
        let made = self.issues().create_milestone(&self.repo, new).await?;
        let detail = format!("milestone {} created: {}", made.number, made.title);
        self.audit_issues(who, detail).await?;
        Ok(made)
    }

    /// Edits, closes or reopens.
    pub async fn edit_milestone(
        &self,
        caller: &IssueCaller,
        number: u64,
        mut edit: MilestoneEdit,
        host: &dyn IssueHost,
    ) -> Result<Milestone> {
        if let Some(title) = edit.title.take() {
            edit.title = Some(validate_milestone_title(&title)?);
        }
        if let Some(text) = &edit.description {
            validate_milestone_description(text)?;
        }
        edit.due_on.flatten().map_or(Ok(()), validate_due_date)?;
        let who = self.manage_milestones(caller, host).await?;
        let (before, after) = self
            .issues()
            .edit_milestone(
                &self.repo,
                number,
                edit,
                self.clock.now(),
                caller.rights.viewer(),
            )
            .await?;
        let verb = match after.state {
            IssueState::Closed if before.state != after.state => Some("closed"),
            IssueState::Open if before.state != after.state => Some("reopened"),
            _ => {
                let kept = (&before.title, &before.description, before.due_on);
                let now = (&after.title, &after.description, after.due_on);
                (kept != now).then_some("edited")
            }
        };
        if let Some(verb) = verb {
            let detail = format!("milestone {number} {verb}: {}", after.title);
            self.audit_issues(who, detail).await?;
        }
        Ok(after)
    }

    pub async fn delete_milestone(
        &self,
        caller: &IssueCaller,
        number: u64,
        host: &dyn IssueHost,
    ) -> Result<()> {
        let who = self.manage_milestones(caller, host).await?;
        let title = self.get_milestone(caller, number).await?.title;
        self.issues().delete_milestone(&self.repo, number).await?;
        let detail = format!("milestone {number} deleted: {title}");
        self.audit_issues(who, detail).await
    }

    pub async fn set_issue_milestone(
        &self,
        caller: &IssueCaller,
        number: u64,
        milestone: Option<u64>,
        host: &dyn IssueHost,
    ) -> Result<Issue> {
        let (who, actor) = caller.writer()?;
        self.ensure_writable().await?;
        require_triage(caller)?;
        host.count_issue_write(&who.user, IssueWrite::Change, caller.rights.team)
            .await?;
        self.issues()
            .set_issue_milestone(
                &self.repo,
                number,
                milestone,
                actor,
                self.clock.now(),
                caller.rights.viewer(),
            )
            .await
    }
}
