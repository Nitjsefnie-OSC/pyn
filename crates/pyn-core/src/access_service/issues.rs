//! Who an issue caller is here, and what issue operations ask of accounts.

use chrono::Duration;

use super::*;
use crate::issue::{IssueCaller, IssueHost, IssueRights, IssueWrite};

const ISSUE_WINDOW: Duration = Duration::hours(1);

impl AccessService {
    /// `principal` is what the repository was opened with. A token reads as team, and writes, only with its issues
    /// grant in a repository it covers; its person's role then decides, not the permissions the token carries.
    pub async fn issue_caller(
        &self,
        repo: &RepoId,
        owner: &UserId,
        who: Option<&Identity>,
        principal: Principal,
    ) -> Result<IssueCaller> {
        let Some(who) = who else {
            return Ok(IssueCaller {
                who: None,
                rights: IssueRights::default(),
                may_write: false,
            });
        };
        let holds = |level| {
            who.covers_repo(repo, owner)
                && who
                    .require_grant(GrantNeed::new(TokenResource::Issues, level))
                    .is_ok()
        };
        let blocked = principal.require_unblocked().is_err();
        let role = match &who.credential {
            _ if blocked => BTreeSet::new(),
            Credential::Token(_) if holds(GrantLevel::Read) => {
                self.role_permissions(repo, &who.user).await?
            }
            Credential::Token(_) => BTreeSet::new(),
            _ if principal.outsider => BTreeSet::new(),
            _ => principal.permissions.clone(),
        };
        let may_write = holds(GrantLevel::Write);
        Ok(IssueCaller {
            who: Some(principal),
            rights: IssueRights::of(&role),
            may_write,
        })
    }
}

#[async_trait]
impl IssueHost for AccessService {
    async fn count_issue_write(&self, user: &UserId, write: IssueWrite, team: bool) -> Result<()> {
        let limits = &self.config.limits;
        let (kind, max) = match (write, team) {
            (IssueWrite::Open, false) => ("open", limits.issues_per_outsider),
            (IssueWrite::Open, true) => ("open", limits.issues_per_member),
            (IssueWrite::Comment, false) => ("comment", limits.comments_per_outsider),
            (IssueWrite::Comment, true) => ("comment", limits.comments_per_member),
            (IssueWrite::Change, false) => ("change", limits.comments_per_outsider),
            (IssueWrite::Change, true) => ("change", limits.comments_per_member),
        };
        if max == 0 {
            return Ok(());
        }
        let key = format!("issue-{kind}:user:{}", bounded_key(user.as_str()));
        self.count_limited(&key, max, ISSUE_WINDOW).await
    }

    async fn holds_role(&self, repo: &RepoId, user: &UserId) -> Result<bool> {
        Ok(!self.role_permissions(repo, user).await?.is_empty())
    }
}
