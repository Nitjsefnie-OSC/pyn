//! The in-memory review store.

use super::pulls::PullData;
use super::*;
use crate::pull::{PullEvent, PullEventKind, PullState};
use crate::review::{
    Dismissal, NewReview, NewThread, Review, ReviewRequest, ReviewRule, ReviewState, ReviewStore,
    ReviewThread, ThreadComment,
};
use crate::sync::Locked;

#[derive(Default, Clone)]
pub(super) struct ReviewData {
    reviews: Vec<Review>,
    threads: Vec<ReviewThread>,
    requests: Vec<(u64, ReviewRequest)>,
    rule: ReviewRule,
    next_id: u64,
}

impl ReviewData {
    pub(super) fn rename_user(&mut self, swap: &impl Fn(&mut UserId)) {
        for r in &mut self.reviews {
            swap(&mut r.reviewer);
            r.dismissed.iter_mut().for_each(|d| swap(&mut d.by));
        }
        for t in &mut self.threads {
            swap(&mut t.author);
            t.resolved.iter_mut().for_each(|(by, _)| swap(by));
            t.comments.iter_mut().for_each(|c| swap(&mut c.author));
        }
        for (_, request) in &mut self.requests {
            swap(&mut request.reviewer);
            swap(&mut request.requested_by);
        }
    }

    /// The review state a write's guard compares: the rule, and pull request `pull`'s review counts.
    pub(super) fn stamp(&self, pull: Option<u64>) -> crate::enforce::ReviewStamp {
        crate::enforce::ReviewStamp {
            rule: self.rule,
            pull: pull.map(|n| crate::enforce::PullReviews::of(n, &self.reviews)),
        }
    }

    fn next(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn thread(&mut self, number: u64, id: u64) -> Result<&mut ReviewThread> {
        self.threads
            .iter_mut()
            .find(|t| t.number == number && t.id == id)
            .ok_or(PynError::ReviewThreadNotFound(id))
    }

    fn start_thread(
        &mut self,
        number: u64,
        author: &UserId,
        t: NewThread,
        review: Option<u64>,
        now: DateTime<Utc>,
    ) -> ReviewThread {
        let id = self.next();
        let comment = ThreadComment {
            id: self.next(),
            thread: id,
            author: author.clone(),
            body: t.body,
            created_at: now,
            review,
        };
        let thread = ReviewThread {
            id,
            number,
            path: t.path,
            side: t.side,
            line: t.line,
            commit: t.commit,
            content: t.content,
            author: author.clone(),
            created_at: now,
            resolved: None,
            comments: vec![comment],
        };
        self.threads.push(thread.clone());
        thread
    }

    fn requests(&self, number: u64) -> Vec<ReviewRequest> {
        self.requests
            .iter()
            .filter(|(n, _)| *n == number)
            .map(|(_, r)| r.clone())
            .collect()
    }
}

fn event(number: u64, kind: PullEventKind, actor: &UserId, at: DateTime<Utc>) -> PullEvent {
    PullEvent {
        id: 0,
        number,
        kind,
        actor: actor.clone(),
        at,
        body: None,
        commit: None,
        review: None,
        review_state: None,
        subject: None,
    }
}

fn open_pull(data: &mut PullData, number: u64) -> Result<()> {
    let p = data.find(number)?;
    if p.state != PullState::Open {
        return Err(PynError::PullRequestNotOpen {
            number,
            state: p.state.as_str().into(),
        });
    }
    Ok(())
}

#[async_trait::async_trait]
impl ReviewStore for MemoryMetadataStore {
    async fn submit_review(
        &self,
        repo: &RepoId,
        number: u64,
        new: NewReview,
        events: Option<crate::pull::PullEventBuilder<'_>>,
    ) -> Result<(Review, Vec<ReviewThread>)> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let data = st.pulls.entry(repo.clone()).or_default();
        open_pull(data, number)?;
        let id = data.reviews.next();
        let review = Review {
            id,
            number,
            reviewer: new.reviewer.clone(),
            state: new.state,
            body: new.body.clone(),
            commit: new.commit,
            submitted_at: new.now,
            dismissed: None,
        };
        if let Some(build) = events {
            let current = data.find(number)?.clone();
            let pull = data.view(&current);
            self.outbox
                .queue(&[build(crate::pull::PullChange::Reviewed(&pull, &review))?])?;
        }
        data.find(number)?.updated_at = new.now;
        data.reviews.reviews.push(review.clone());
        let threads = new
            .threads
            .into_iter()
            .map(|t| {
                data.reviews
                    .start_thread(number, &new.reviewer, t, Some(id), new.now)
            })
            .collect();
        data.reviews
            .requests
            .retain(|(n, r)| !(*n == number && r.reviewer == new.reviewer));
        data.push(PullEvent {
            body: (!new.body.is_empty()).then_some(new.body),
            commit: Some(new.commit),
            review: Some(id),
            review_state: Some(new.state),
            ..event(number, PullEventKind::Reviewed, &new.reviewer, new.now)
        });
        let actor = crate::audit::Actor {
            user: &new.reviewer,
            acting_admin: new.acting_admin.as_ref(),
            agent: None,
        };
        let id = self.activity_ids.next();
        data.note(
            (id, repo),
            number,
            crate::pull::PullActivityAction::Reviewed(new.state),
            actor,
            new.now,
        );
        Ok((review, threads))
    }

    async fn reviews(&self, repo: &RepoId, number: u64) -> Result<Vec<Review>> {
        let st = self.state.locked();
        Ok(st.pulls.get(repo).map_or_else(Vec::new, |d| {
            d.reviews
                .reviews
                .iter()
                .filter(|r| r.number == number)
                .cloned()
                .collect()
        }))
    }

    async fn dismiss_review(
        &self,
        repo: &RepoId,
        number: u64,
        id: u64,
        dismissal: Dismissal,
    ) -> Result<Review> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let data = st.pulls.entry(repo.clone()).or_default();
        data.find(number)?;
        let review = data
            .reviews
            .reviews
            .iter_mut()
            .find(|r| r.number == number && r.id == id)
            .ok_or(PynError::ReviewNotFound(id))?;
        if review.state == ReviewState::Comment || review.dismissed.is_some() {
            return Err(PynError::InvalidRequest(
                "only an approval or a request for changes that stands can be dismissed".into(),
            ));
        }
        review.dismissed = Some(dismissal.clone());
        let review = review.clone();
        data.push(PullEvent {
            body: Some(dismissal.message),
            review: Some(id),
            review_state: Some(review.state),
            subject: Some(review.reviewer.clone()),
            ..event(
                number,
                PullEventKind::ReviewDismissed,
                &dismissal.by,
                dismissal.at,
            )
        });
        Ok(review)
    }

    async fn create_thread(
        &self,
        repo: &RepoId,
        number: u64,
        author: &UserId,
        thread: NewThread,
        now: DateTime<Utc>,
    ) -> Result<ReviewThread> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let data = st.pulls.entry(repo.clone()).or_default();
        open_pull(data, number)?;
        data.find(number)?.updated_at = now;
        Ok(data.reviews.start_thread(number, author, thread, None, now))
    }

    async fn reply_thread(
        &self,
        repo: &RepoId,
        number: u64,
        thread: u64,
        author: &UserId,
        body: &str,
        now: DateTime<Utc>,
    ) -> Result<ThreadComment> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let data = st.pulls.entry(repo.clone()).or_default();
        data.find(number)?;
        data.reviews.thread(number, thread)?;
        let comment = ThreadComment {
            id: data.reviews.next(),
            thread,
            author: author.clone(),
            body: body.to_string(),
            created_at: now,
            review: None,
        };
        data.reviews
            .thread(number, thread)?
            .comments
            .push(comment.clone());
        data.find(number)?.updated_at = now;
        Ok(comment)
    }

    async fn resolve_thread(
        &self,
        repo: &RepoId,
        number: u64,
        thread: u64,
        by: Option<&UserId>,
        now: DateTime<Utc>,
    ) -> Result<ReviewThread> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let data = st.pulls.entry(repo.clone()).or_default();
        data.find(number)?;
        let t = data.reviews.thread(number, thread)?;
        t.resolved = by.map(|u| (u.clone(), now));
        Ok(t.clone())
    }

    async fn threads(&self, repo: &RepoId, number: u64) -> Result<Vec<ReviewThread>> {
        let st = self.state.locked();
        Ok(st.pulls.get(repo).map_or_else(Vec::new, |d| {
            d.reviews
                .threads
                .iter()
                .filter(|t| t.number == number)
                .cloned()
                .collect()
        }))
    }

    async fn request_reviews(
        &self,
        repo: &RepoId,
        number: u64,
        reviewers: &[UserId],
        actor: &UserId,
        now: DateTime<Utc>,
    ) -> Result<Vec<ReviewRequest>> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let data = st.pulls.entry(repo.clone()).or_default();
        open_pull(data, number)?;
        for reviewer in reviewers {
            if data
                .reviews
                .requests
                .iter()
                .any(|(n, r)| *n == number && &r.reviewer == reviewer)
            {
                continue;
            }
            data.reviews.requests.push((
                number,
                ReviewRequest {
                    reviewer: reviewer.clone(),
                    requested_by: actor.clone(),
                    requested_at: now,
                },
            ));
            data.push(PullEvent {
                subject: Some(reviewer.clone()),
                ..event(number, PullEventKind::ReviewRequested, actor, now)
            });
        }
        Ok(data.reviews.requests(number))
    }

    async fn remove_review_request(
        &self,
        repo: &RepoId,
        number: u64,
        reviewer: &UserId,
        actor: &UserId,
        now: DateTime<Utc>,
    ) -> Result<Vec<ReviewRequest>> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let data = st.pulls.entry(repo.clone()).or_default();
        data.find(number)?;
        let before = data.reviews.requests.len();
        data.reviews
            .requests
            .retain(|(n, r)| !(*n == number && &r.reviewer == reviewer));
        if data.reviews.requests.len() < before {
            data.push(PullEvent {
                subject: Some(reviewer.clone()),
                ..event(number, PullEventKind::ReviewRequestRemoved, actor, now)
            });
        }
        Ok(data.reviews.requests(number))
    }

    async fn review_requests(&self, repo: &RepoId, number: u64) -> Result<Vec<ReviewRequest>> {
        let st = self.state.locked();
        Ok(st
            .pulls
            .get(repo)
            .map_or_else(Vec::new, |d| d.reviews.requests(number)))
    }

    async fn review_rule(&self, repo: &RepoId) -> Result<ReviewRule> {
        let st = self.state.locked();
        Ok(st
            .pulls
            .get(repo)
            .map(|d| d.reviews.rule)
            .unwrap_or_default())
    }

    async fn set_review_rule(&self, repo: &RepoId, rule: ReviewRule) -> Result<()> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        st.pulls.entry(repo.clone()).or_default().reviews.rule = rule;
        Ok(())
    }
}
