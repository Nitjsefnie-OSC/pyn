//! Reviews of pull requests: who may review, comment on lines, resolve threads and request reviewers, the line anchors,
//! and whether the repository's review rule lets a pull request merge (docs/concepts/pull-requests.md#reviews).

use crate::types::count_u32;
use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use pyn_diff::Op;
use pyn_object::ObjectId;

use super::RepoService;
use super::diff::{DIFF_MAX_FILE_BYTES, Diff};
use crate::access::{Permission, Principal};
use crate::audit::{AuditAction, brief};
use crate::enforce::{PullReviews, ReviewStamp};
use crate::error::{PynError, Result};
use crate::pull::{PullRequest, PullState, validate_body};
use crate::review::{
    Dismissal, NewReview, NewThread, REVIEW_APPROVALS_MAX, REVIEW_COMMENTS_MAX, REVIEW_REQUEST_MAX,
    Review, ReviewRequest, ReviewRule, ReviewState, ReviewThread, Side, ThreadComment,
};
use crate::types::{RepoPath, UserId};

/// A comment on one line of a pull request's diff.
#[derive(Debug, Clone)]
pub struct LineComment {
    pub path: RepoPath,
    pub side: Side,
    pub line: u32,
    pub body: String,
}

#[derive(Debug, Clone)]
pub struct SubmitReview {
    pub state: ReviewState,
    pub body: String,
    /// The head commit the reviewer saw; a different head is `pull_head_moved`.
    pub commit: Option<ObjectId>,
    pub comments: Vec<LineComment>,
}

/// A thread placed on the pull request as it is now.
#[derive(Debug, Clone)]
pub struct ThreadView {
    pub thread: ReviewThread,
    /// The line it was on changed or left the diff since.
    pub outdated: bool,
    /// Where the line is now; `None` when outdated.
    pub line: Option<u32>,
}

/// A reviewer's standing review: their latest approval or request for changes that was not dismissed, or their latest
/// comment review when they gave neither.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub reviewer: UserId,
    pub review: u64,
    pub state: ReviewState,
    pub commit: ObjectId,
    pub at: DateTime<Utc>,
    /// Given on an earlier head commit.
    pub stale: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewBlock {
    ChangesRequested(Vec<UserId>),
    ApprovalsRequired { approvals: u32, required: u32 },
}

impl ReviewBlock {
    pub fn error(&self, number: u64) -> PynError {
        match self {
            Self::ChangesRequested(by) => PynError::PullChangesRequested {
                number,
                by: by.clone(),
            },
            Self::ApprovalsRequired {
                approvals,
                required,
            } => PynError::PullApprovalsRequired {
                number,
                approvals: *approvals,
                required: *required,
            },
        }
    }
}

/// Where a pull request's reviews stand against the review rule.
#[derive(Debug, Clone)]
pub struct ReviewStatus {
    pub rule: ReviewRule,
    pub verdicts: Vec<Verdict>,
    /// Approvals that count toward the rule.
    pub approvals: u32,
    pub stale_approvals: u32,
    pub changes_requested: Vec<UserId>,
    pub requested: Vec<ReviewRequest>,
    pub unresolved_threads: u32,
    /// Why the rule refuses the merge; `None` when it allows it.
    pub blocked: Option<ReviewBlock>,
    /// The rule and review counts the status was worked out from, which a merge's store write checks again.
    pub stamp: ReviewStamp,
}

/// Where line `line` (1-based) of `old` is in `new`; `None` when it changed or went.
fn follow_line(old: &[u8], new: &[u8], line: u32) -> Option<u32> {
    let (a, b) = (pyn_diff::split_lines(old), pyn_diff::split_lines(new));
    let target = line as usize;
    let (mut o, mut n) = (0usize, 0usize);
    for op in pyn_diff::diff(&a, &b) {
        match op {
            Op::Equal => {
                o += 1;
                n += 1;
                if o == target {
                    return u32::try_from(n).ok();
                }
            }
            Op::Delete => {
                o += 1;
                if o == target {
                    return None;
                }
            }
            Op::Insert => n += 1,
        }
    }
    None
}

/// Each reviewer's standing review, in order of first review: the latest approval or request for changes unless it was
/// dismissed, otherwise the latest comment review.
fn standing(reviews: &[Review], head: Option<ObjectId>) -> Vec<Verdict> {
    let mut order: Vec<&UserId> = Vec::new();
    for r in reviews {
        if !order.contains(&&r.reviewer) {
            order.push(&r.reviewer);
        }
    }
    order
        .into_iter()
        .filter_map(|who| {
            let mine = || reviews.iter().rev().filter(|r| &r.reviewer == who);
            let decisive = mine().find(|r| r.state != ReviewState::Comment);
            let r = match decisive {
                Some(r) if r.dismissed.is_none() => r,
                _ => mine().find(|r| r.state == ReviewState::Comment)?,
            };
            Some(Verdict {
                reviewer: r.reviewer.clone(),
                review: r.id,
                state: r.state,
                commit: r.commit,
                at: r.submitted_at,
                stale: head != Some(r.commit),
            })
        })
        .collect()
}

fn text(body: &str, what: &str) -> Result<String> {
    let body = body.trim();
    if body.is_empty() {
        return Err(PynError::InvalidRequest(format!("{what} cannot be empty")));
    }
    validate_body(body)?;
    Ok(body.to_string())
}

impl RepoService {
    /// The head commit a pull request shows: the frozen one once it closed, otherwise its branch's.
    pub async fn pull_head(&self, p: &PullRequest) -> Result<Option<ObjectId>> {
        match p.frozen {
            Some((_, head)) => Ok(Some(head)),
            None => self.head_of(&p.head).await,
        }
    }

    /// A text file's bytes, `None` when it is binary or over the diff's per-file limit.
    async fn text_of(&self, content: &ObjectId) -> Result<Option<Vec<u8>>> {
        let size = self
            .objects
            .size(content)
            .await?
            .ok_or_else(|| PynError::ObjectMissing(content.to_string()))?;
        if size > DIFF_MAX_FILE_BYTES {
            return Ok(None);
        }
        let bytes = self
            .objects
            .get_limited(content, DIFF_MAX_FILE_BYTES)
            .await?
            .ok_or_else(|| PynError::ObjectMissing(content.to_string()))?;
        Ok((!pyn_diff::is_binary(&bytes)).then_some(bytes))
    }

    /// Checks that the line exists on that side of a path the diff changes and pins it to that side's content.
    async fn anchor(&self, diff: &Diff, c: &LineComment, body: String) -> Result<NewThread> {
        let file = diff
            .files
            .iter()
            .find(|f| f.path == c.path)
            .ok_or_else(|| {
                PynError::InvalidRequest(format!("the pull request does not change {}", c.path))
            })?;
        let content = match c.side {
            Side::Left => file.old_content,
            Side::Right => file.new_content,
        }
        .ok_or_else(|| {
            PynError::InvalidRequest(format!(
                "{} has no {} side in the pull request",
                c.path,
                c.side.as_str()
            ))
        })?;
        let bytes = self.text_of(&content).await?.ok_or_else(|| {
            PynError::InvalidRequest(format!(
                "{} is binary or too large to comment on by line",
                c.path
            ))
        })?;
        let lines = pyn_diff::split_lines(&bytes).len();
        if c.line == 0 || c.line as usize > lines {
            return Err(PynError::InvalidRequest(format!(
                "{} has {lines} lines on the {} side",
                c.path,
                c.side.as_str()
            )));
        }
        Ok(NewThread {
            path: c.path.clone(),
            side: c.side,
            line: c.line,
            commit: diff.head_commit,
            content,
            body,
        })
    }

    /// The pull request open, and its head as the caller expects it.
    async fn open_at(&self, number: u64, commit: Option<ObjectId>) -> Result<PullRequest> {
        let p = self.get_pull(number).await?;
        if p.state != PullState::Open {
            return Err(PynError::PullRequestNotOpen {
                number,
                state: p.state.as_str().into(),
            });
        }
        if let Some(seen) = commit
            && self.pull_head(&p).await? != Some(seen)
        {
            return Err(PynError::PullHeadMoved(number));
        }
        Ok(p)
    }

    /// Anyone who can read may comment; approving and requesting changes need `checkin` and are not the author's to give.
    pub async fn submit_review(
        &self,
        who: &Principal,
        number: u64,
        req: SubmitReview,
    ) -> Result<Review> {
        who.require(Permission::Read)?;
        self.ensure_writable().await?;
        if req.state != ReviewState::Comment {
            who.require(Permission::Checkin)?;
        }
        if req.comments.len() > REVIEW_COMMENTS_MAX {
            return Err(PynError::InvalidRequest(format!(
                "a review carries at most {REVIEW_COMMENTS_MAX} line comments"
            )));
        }
        let body = req.body.trim().to_string();
        validate_body(&body)?;
        match req.state {
            ReviewState::Comment if body.is_empty() && req.comments.is_empty() => {
                return Err(PynError::InvalidRequest(
                    "a comment review needs a body or line comments".into(),
                ));
            }
            ReviewState::RequestChanges if body.is_empty() => {
                return Err(PynError::InvalidRequest(
                    "a request for changes needs a body saying what to change".into(),
                ));
            }
            _ => {}
        }
        let p = self.open_at(number, req.commit).await?;
        if req.state != ReviewState::Comment && p.author == who.user {
            return Err(PynError::InvalidRequest(
                "the author cannot approve or request changes on their own pull request".into(),
            ));
        }
        let diff = self.pull_diff(number, 0).await?;
        let mut threads = Vec::with_capacity(req.comments.len());
        for c in &req.comments {
            let body = text(&c.body, "a line comment")?;
            threads.push(self.anchor(&diff, c, body).await?);
        }
        let events = self.pull_change_events(&who.user).await;
        let (review, _) = self
            .meta
            .pulls()
            .submit_review(
                &self.repo,
                number,
                NewReview {
                    reviewer: who.user.clone(),
                    acting_admin: who.acting_admin.clone(),
                    state: req.state,
                    body,
                    commit: diff.head_commit,
                    threads,
                    now: self.clock.now(),
                },
                events.as_deref(),
            )
            .await?;
        self.record_repo(
            who.into(),
            AuditAction::PullReviewSubmitted,
            format!("#{number} {} at {}", review.state.as_str(), review.commit),
        )
        .await?;
        Ok(review)
    }

    pub async fn pull_reviews(&self, number: u64) -> Result<Vec<Review>> {
        self.get_pull(number).await?;
        self.meta.pulls().reviews(&self.repo, number).await
    }

    /// Takes back an approval or a request for changes; repository administrators (`manage_roles`) only.
    pub async fn dismiss_review(
        &self,
        who: &Principal,
        number: u64,
        id: u64,
        message: &str,
    ) -> Result<Review> {
        who.require(Permission::ManageRoles)?;
        self.ensure_writable().await?;
        let message = text(message, "a dismissal message")?;
        self.get_pull(number).await?;
        let review = self
            .meta
            .pulls()
            .dismiss_review(
                &self.repo,
                number,
                id,
                Dismissal {
                    by: who.user.clone(),
                    at: self.clock.now(),
                    message: message.clone(),
                },
            )
            .await?;
        self.record_repo(
            who.into(),
            AuditAction::PullReviewDismissed,
            format!(
                "#{number} {} by {}: {}",
                review.state.as_str(),
                review.reviewer,
                brief(&message)
            ),
        )
        .await?;
        Ok(review)
    }

    /// Starts a thread on a line of an open pull request; anyone who can read may.
    pub async fn comment_line(
        &self,
        who: &Principal,
        number: u64,
        comment: LineComment,
        commit: Option<ObjectId>,
    ) -> Result<ThreadView> {
        who.require(Permission::Read)?;
        self.ensure_writable().await?;
        let body = text(&comment.body, "a line comment")?;
        self.open_at(number, commit).await?;
        let diff = self.pull_diff(number, 0).await?;
        let thread = self.anchor(&diff, &comment, body).await?;
        let thread = self
            .meta
            .pulls()
            .create_thread(&self.repo, number, &who.user, thread, self.clock.now())
            .await?;
        Ok(ThreadView {
            line: Some(thread.line),
            thread,
            outdated: false,
        })
    }

    /// Replies to a thread in any state; anyone who can read may.
    pub async fn reply_thread(
        &self,
        who: &Principal,
        number: u64,
        thread: u64,
        body: &str,
    ) -> Result<ThreadComment> {
        who.require(Permission::Read)?;
        self.ensure_writable().await?;
        let body = text(body, "a reply")?;
        self.get_pull(number).await?;
        self.meta
            .pulls()
            .reply_thread(
                &self.repo,
                number,
                thread,
                &who.user,
                &body,
                self.clock.now(),
            )
            .await
    }

    /// Resolves or reopens a thread: the pull request's author, the thread's, or anyone with `checkin`.
    pub async fn resolve_thread(
        &self,
        who: &Principal,
        number: u64,
        thread: u64,
        resolved: bool,
    ) -> Result<ThreadView> {
        who.require(Permission::Read)?;
        self.ensure_writable().await?;
        let p = self.get_pull(number).await?;
        let found = self
            .meta
            .pulls()
            .threads(&self.repo, number)
            .await?
            .into_iter()
            .find(|t| t.id == thread)
            .ok_or(PynError::ReviewThreadNotFound(thread))?;
        if found.author != who.user {
            self.require_pull_manager(who, &p)?;
        }
        let by = resolved.then_some(&who.user);
        self.meta
            .pulls()
            .resolve_thread(&self.repo, number, thread, by, self.clock.now())
            .await?;
        self.pull_threads(number)
            .await?
            .into_iter()
            .find(|v| v.thread.id == thread)
            .ok_or(PynError::ReviewThreadNotFound(thread))
    }

    /// The threads, oldest first, placed on the pull request as it is now.
    pub async fn pull_threads(&self, number: u64) -> Result<Vec<ThreadView>> {
        self.get_pull(number).await?;
        let threads = self.meta.pulls().threads(&self.repo, number).await?;
        if threads.is_empty() {
            return Ok(Vec::new());
        }
        let diff = self.pull_diff(number, 0).await.ok();
        let mut out = Vec::with_capacity(threads.len());
        for thread in threads {
            let now = diff.as_ref().and_then(|d| {
                d.files
                    .iter()
                    .find(|f| f.path == thread.path)
                    .and_then(|f| match thread.side {
                        Side::Left => f.old_content,
                        Side::Right => f.new_content,
                    })
            });
            let line = match now {
                None => None,
                Some(c) if c == thread.content => Some(thread.line),
                Some(c) => self.follow(&thread.content, &c, thread.line).await?,
            };
            out.push(ThreadView {
                outdated: line.is_none(),
                line,
                thread,
            });
        }
        Ok(out)
    }

    async fn follow(&self, old: &ObjectId, new: &ObjectId, line: u32) -> Result<Option<u32>> {
        let (Some(old), Some(new)) = (self.text_of(old).await?, self.text_of(new).await?) else {
            return Ok(None);
        };
        let permit = self
            .merge_slots
            .acquire()
            .await
            .map_err(|e| PynError::Storage(e.to_string()))?;
        let found = tokio::task::spawn_blocking(move || follow_line(&old, &new, line))
            .await
            .map_err(|e| PynError::Storage(e.to_string()));
        drop(permit);
        found
    }

    /// Asks people to review; the pull request's author or anyone with `checkin` may. Each reviewer is given with what
    /// they may do in the repository and must hold `checkin`.
    pub async fn request_reviews(
        &self,
        who: &Principal,
        number: u64,
        reviewers: &[Principal],
    ) -> Result<Vec<ReviewRequest>> {
        who.require(Permission::Read)?;
        self.ensure_writable().await?;
        let p = self.get_pull(number).await?;
        self.require_pull_manager(who, &p)?;
        if reviewers.is_empty() || reviewers.len() > REVIEW_REQUEST_MAX {
            return Err(PynError::InvalidRequest(format!(
                "name 1 to {REVIEW_REQUEST_MAX} reviewers"
            )));
        }
        let mut names = Vec::new();
        let mut seen = BTreeSet::new();
        for r in reviewers {
            if r.user == p.author {
                return Err(PynError::InvalidRequest(
                    "the author cannot be asked to review their own pull request".into(),
                ));
            }
            if !r.has(Permission::Checkin) {
                return Err(PynError::InvalidRequest(format!(
                    "{} cannot review here: reviewing needs the checkin permission",
                    r.user
                )));
            }
            if seen.insert(r.user.clone()) {
                names.push(r.user.clone());
            }
        }
        self.meta
            .pulls()
            .request_reviews(&self.repo, number, &names, &who.user, self.clock.now())
            .await
    }

    /// The open pull request `who` may look up reviewers for: its author or anyone with `checkin`, and never someone
    /// who only reads a public repository, even as its author.
    pub async fn reviewer_pull(&self, who: &Principal, number: u64) -> Result<PullRequest> {
        who.require(Permission::Read)?;
        let p = self.get_pull(number).await?;
        if who.outsider {
            return Err(PynError::Forbidden(Permission::Checkin));
        }
        self.require_pull_manager(who, &p)?;
        if p.state != PullState::Open {
            return Err(PynError::PullRequestNotOpen {
                number,
                state: p.state.as_str().to_string(),
            });
        }
        Ok(p)
    }

    pub async fn remove_review_request(
        &self,
        who: &Principal,
        number: u64,
        reviewer: &UserId,
    ) -> Result<Vec<ReviewRequest>> {
        who.require(Permission::Read)?;
        self.ensure_writable().await?;
        let p = self.get_pull(number).await?;
        self.require_pull_manager(who, &p)?;
        self.meta
            .pulls()
            .remove_review_request(&self.repo, number, reviewer, &who.user, self.clock.now())
            .await
    }

    pub async fn review_rule(&self) -> Result<ReviewRule> {
        self.meta.pulls().review_rule(&self.repo).await
    }

    /// Sets the repository's review rule; repository administrators (`manage_roles`) only.
    pub async fn set_review_rule(&self, who: &Principal, rule: ReviewRule) -> Result<ReviewRule> {
        who.require(Permission::ManageRoles)?;
        self.ensure_writable().await?;
        if rule.required_approvals > REVIEW_APPROVALS_MAX {
            return Err(PynError::InvalidRequest(format!(
                "a rule requires at most {REVIEW_APPROVALS_MAX} approvals"
            )));
        }
        self.meta.pulls().set_review_rule(&self.repo, rule).await?;
        self.record_repo(
            who.into(),
            AuditAction::ReviewRuleChanged,
            format!(
                "required approvals {}, dismiss stale approvals {}, block on requested changes {}",
                rule.required_approvals,
                rule.dismiss_stale_approvals,
                rule.block_on_requested_changes
            ),
        )
        .await?;
        Ok(rule)
    }

    /// Each reviewer's standing review, the approvals that count and whether the rule allows the merge.
    pub async fn review_status(&self, p: &PullRequest) -> Result<ReviewStatus> {
        let head = self.pull_head(p).await.ok().flatten();
        self.review_status_at(p, head).await
    }

    /// Like `review_status`, judged at `head`: an approval given on another commit is stale.
    pub(super) async fn review_status_at(
        &self,
        p: &PullRequest,
        head: Option<ObjectId>,
    ) -> Result<ReviewStatus> {
        let pulls = self.meta.pulls();
        let rule = pulls.review_rule(&self.repo).await?;
        let reviews = pulls.reviews(&self.repo, p.number).await?;
        let requested = pulls.review_requests(&self.repo, p.number).await?;
        let unresolved_threads = count_u32(
            pulls
                .threads(&self.repo, p.number)
                .await?
                .iter()
                .filter(|t| t.resolved.is_none())
                .count(),
        );
        let verdicts = standing(&reviews, head);
        let approving = || {
            verdicts
                .iter()
                .filter(|v| v.state == ReviewState::Approve && v.reviewer != p.author)
        };
        let stale_approvals = count_u32(approving().filter(|v| v.stale).count());
        let approvals = count_u32(
            approving()
                .filter(|v| !v.stale || !rule.dismiss_stale_approvals)
                .count(),
        );
        let changes_requested: Vec<UserId> = verdicts
            .iter()
            .filter(|v| v.state == ReviewState::RequestChanges)
            .map(|v| v.reviewer.clone())
            .collect();
        let blocked = if rule.block_on_requested_changes && !changes_requested.is_empty() {
            Some(ReviewBlock::ChangesRequested(changes_requested.clone()))
        } else if approvals < rule.required_approvals {
            Some(ReviewBlock::ApprovalsRequired {
                approvals,
                required: rule.required_approvals,
            })
        } else {
            None
        };
        let stamp = ReviewStamp {
            rule,
            pull: Some(PullReviews::of(p.number, &reviews)),
        };
        Ok(ReviewStatus {
            stamp,
            rule,
            verdicts,
            approvals,
            stale_approvals,
            changes_requested,
            requested,
            unresolved_threads,
            blocked,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::follow_line;

    #[test]
    fn a_line_follows_insertions_and_is_lost_when_it_changes() {
        let old = b"a\nb\nc\n";
        assert_eq!(follow_line(old, b"x\na\nb\nc\n", 2), Some(3));
        assert_eq!(follow_line(old, b"a\nB\nc\n", 2), None);
        assert_eq!(follow_line(old, b"a\nB\nc\n", 3), Some(3));
        assert_eq!(follow_line(old, b"b\nc\n", 1), None);
        assert_eq!(follow_line(old, old, 4), None);
    }
}
