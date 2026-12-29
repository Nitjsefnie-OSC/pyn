//! The in-memory pull request store.

use super::*;
use crate::audit::Actor;
use crate::pull::{
    NewPull, PullActivity, PullActivityAction, PullChange, PullEdit, PullEvent, PullEventBuilder,
    PullEventKind, PullFilter, PullRequest, PullState, PullStore, PullTransition,
};
use crate::sync::Locked;

#[derive(Default, Clone)]
pub(super) struct PullData {
    pulls: Vec<PullRequest>,
    events: Vec<PullEvent>,
    next_event: u64,
    /// Oldest first; titles are filled in when read.
    activity: Vec<PullActivity>,
    pub(super) reviews: super::reviews::ReviewData,
}

impl PullData {
    pub(super) fn rename_user(&mut self, old: &UserId, new: &UserId) {
        let swap = |u: &mut UserId| {
            if u == old {
                *u = new.clone();
            }
        };
        for p in &mut self.pulls {
            swap(&mut p.author);
            p.merged_by.iter_mut().for_each(swap);
        }
        for e in &mut self.events {
            swap(&mut e.actor);
            e.subject.iter_mut().for_each(swap);
        }
        for a in &mut self.activity {
            swap(&mut a.actor);
        }
        self.reviews.rename_user(&swap);
    }

    pub(super) fn find(&mut self, number: u64) -> Result<&mut PullRequest> {
        self.pulls
            .iter_mut()
            .find(|p| p.number == number)
            .ok_or(PynError::PullRequestNotFound(number))
    }

    fn comments(&self, number: u64) -> u32 {
        let count = self
            .events
            .iter()
            .filter(|e| e.number == number && e.kind == PullEventKind::Comment)
            .count();
        crate::types::count_u32(count)
    }

    pub(super) fn view(&self, p: &PullRequest) -> PullRequest {
        PullRequest {
            comments: self.comments(p.number),
            ..p.clone()
        }
    }

    fn push_event(
        &mut self,
        number: u64,
        kind: PullEventKind,
        actor: &UserId,
        at: DateTime<Utc>,
        body: Option<String>,
        commit: Option<ObjectId>,
    ) -> PullEvent {
        self.push(PullEvent {
            id: 0,
            number,
            kind,
            actor: actor.clone(),
            at,
            body,
            commit,
            review: None,
            review_state: None,
            subject: None,
        })
    }

    /// Records the event under the next id.
    pub(super) fn push(&mut self, mut event: PullEvent) -> PullEvent {
        self.next_event += 1;
        event.id = self.next_event;
        self.events.push(event.clone());
        event
    }

    /// Lists a change in the activity feed under `id`.
    pub(super) fn note(
        &mut self,
        (id, repo): (i64, &RepoId),
        number: u64,
        action: PullActivityAction,
        actor: Actor<'_>,
        at: DateTime<Utc>,
    ) {
        self.activity.push(PullActivity {
            id,
            repo: repo.clone(),
            at,
            actor: actor.user.clone(),
            acting_admin: actor.acting_admin.cloned(),
            action,
            number,
            title: String::new(),
        });
    }

    fn open_twin(&self, base: &str, head: &str, except: u64) -> Option<u64> {
        self.pulls
            .iter()
            .find(|p| {
                p.state == PullState::Open && p.base == base && p.head == head && p.number != except
            })
            .map(|p| p.number)
    }
}

impl State {
    /// The number after every one the repository has given; the caller records it in `numbers` once used.
    fn next_number(&self, repo: &RepoId) -> u64 {
        let pulls = self.pulls.get(repo).into_iter().flat_map(|d| &d.pulls);
        let last = self.numbers.get(repo).copied().unwrap_or(0);
        pulls.map(|p| p.number).fold(last, u64::max) + 1
    }
}

fn matches(filter: &PullFilter, p: &PullRequest) -> bool {
    filter.state.is_none_or(|s| p.state == s)
        && filter.base.as_ref().is_none_or(|b| &p.base == b)
        && filter.head.as_ref().is_none_or(|h| &p.head == h)
        && filter.author.as_ref().is_none_or(|a| &p.author == a)
}

#[async_trait::async_trait]
impl PullStore for MemoryMetadataStore {
    async fn create_pull(
        &self,
        repo: &RepoId,
        new: NewPull,
        events: Option<PullEventBuilder<'_>>,
    ) -> Result<PullRequest> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let number = st.next_number(repo);
        let data = st.pulls.entry(repo.clone()).or_default();
        if let Some(n) = data.open_twin(&new.base, &new.head, 0) {
            return Err(PynError::PullRequestExists(n));
        }
        let pull = PullRequest {
            number,
            title: new.title,
            body: new.body,
            state: PullState::Open,
            draft: new.draft,
            base: new.base,
            head: new.head,
            author: new.author,
            created_at: new.now,
            updated_at: new.now,
            closed_at: None,
            merged_at: None,
            merged_by: None,
            merge_commit: None,
            frozen: None,
            comments: 0,
        };
        if let Some(build) = events {
            self.outbox.queue(&[build(PullChange::Opened(&pull))?])?;
        }
        data.pulls.push(pull.clone());
        let actor = Actor {
            user: &pull.author,
            acting_admin: new.acting_admin.as_ref(),
            agent: None,
        };
        let id = self.activity_ids.next();
        data.note(
            (id, repo),
            pull.number,
            PullActivityAction::Opened,
            actor,
            new.now,
        );
        st.numbers.insert(repo.clone(), number);
        Ok(pull)
    }

    async fn get_pull(&self, repo: &RepoId, number: u64) -> Result<Option<PullRequest>> {
        let st = self.state.locked();
        Ok(st.pulls.get(repo).and_then(|d| {
            d.pulls
                .iter()
                .find(|p| p.number == number)
                .map(|p| d.view(p))
        }))
    }

    async fn list_pulls(
        &self,
        repo: &RepoId,
        filter: &PullFilter,
        before: Option<u64>,
        limit: usize,
    ) -> Result<Vec<PullRequest>> {
        let st = self.state.locked();
        let Some(d) = st.pulls.get(repo) else {
            return Ok(Vec::new());
        };
        let mut found: Vec<_> = d
            .pulls
            .iter()
            .filter(|p| before.is_none_or(|b| p.number < b) && matches(filter, p))
            .collect();
        found.sort_by_key(|p| std::cmp::Reverse(p.number));
        Ok(found.into_iter().take(limit).map(|p| d.view(p)).collect())
    }

    async fn count_pulls(&self, repo: &RepoId, filter: &PullFilter) -> Result<u64> {
        let st = self.state.locked();
        Ok(st.pulls.get(repo).map_or(0, |d| {
            d.pulls.iter().filter(|p| matches(filter, p)).count() as u64
        }))
    }

    async fn edit_pull(
        &self,
        repo: &RepoId,
        number: u64,
        edit: PullEdit,
        now: DateTime<Utc>,
    ) -> Result<PullRequest> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let data = st.pulls.entry(repo.clone()).or_default();
        let p = data.find(number)?;
        if p.state != PullState::Open {
            return Err(PynError::PullRequestNotOpen {
                number,
                state: p.state.as_str().into(),
            });
        }
        if let Some(t) = edit.title {
            p.title = t;
        }
        if let Some(b) = edit.body {
            p.body = b;
        }
        if let Some(d) = edit.draft {
            p.draft = d;
        }
        p.updated_at = now;
        let p = p.clone();
        Ok(data.view(&p))
    }

    async fn transition_pull(
        &self,
        repo: &RepoId,
        number: u64,
        transition: PullTransition,
        actor: Actor<'_>,
        now: DateTime<Utc>,
        events: Option<PullEventBuilder<'_>>,
    ) -> Result<PullRequest> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let data = st.pulls.entry(repo.clone()).or_default();
        let (state, base, head) = {
            let p = data.find(number)?;
            (p.state, p.base.clone(), p.head.clone())
        };
        let refuse = || PynError::PullRequestNotOpen {
            number,
            state: state.as_str().into(),
        };
        let (kind, commit) = match &transition {
            PullTransition::Close { .. } if state == PullState::Open => {
                (PullEventKind::Closed, None)
            }
            PullTransition::Reopen if state == PullState::Closed => {
                if let Some(n) = data.open_twin(&base, &head, number) {
                    return Err(PynError::PullRequestExists(n));
                }
                (PullEventKind::Reopened, None)
            }
            PullTransition::Merge { commit, .. } if state != PullState::Merged => {
                (PullEventKind::Merged, *commit)
            }
            _ => return Err(refuse()),
        };
        let mut next = data.find(number)?.clone();
        next.updated_at = now;
        match transition {
            PullTransition::Close { base, head } => {
                next.state = PullState::Closed;
                next.closed_at = Some(now);
                next.frozen = Some((base, head));
            }
            PullTransition::Reopen => {
                next.state = PullState::Open;
                next.closed_at = None;
                next.frozen = None;
            }
            PullTransition::Merge { base, head, commit } => {
                next.state = PullState::Merged;
                next.closed_at = Some(now);
                next.merged_at = Some(now);
                next.merged_by = Some(actor.user.clone());
                next.merge_commit = commit;
                next.frozen = Some((base, head));
            }
        }
        let view = data.view(&next);
        if let Some(build) = events {
            let change = match kind {
                PullEventKind::Closed => PullChange::Closed(&view),
                PullEventKind::Reopened => PullChange::Reopened(&view),
                _ => PullChange::Merged(&view),
            };
            self.outbox.queue(&[build(change)?])?;
        }
        *data.find(number)? = next;
        data.push_event(number, kind, actor.user, now, None, commit);
        if let Some(action) = PullActivityAction::of(kind, None) {
            let id = self.activity_ids.next();
            data.note((id, repo), number, action, actor, now);
        }
        Ok(view)
    }

    async fn comment_pull(
        &self,
        repo: &RepoId,
        number: u64,
        actor: &UserId,
        body: &str,
        now: DateTime<Utc>,
    ) -> Result<PullEvent> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let data = st.pulls.entry(repo.clone()).or_default();
        data.find(number)?.updated_at = now;
        Ok(data.push_event(
            number,
            PullEventKind::Comment,
            actor,
            now,
            Some(body.to_string()),
            None,
        ))
    }

    async fn pull_events(
        &self,
        repo: &RepoId,
        number: u64,
        after: Option<u64>,
        limit: usize,
    ) -> Result<Vec<PullEvent>> {
        let st = self.state.locked();
        let Some(d) = st.pulls.get(repo) else {
            return Ok(Vec::new());
        };
        Ok(d.events
            .iter()
            .filter(|e| e.number == number && after.is_none_or(|a| e.id > a))
            .take(limit)
            .cloned()
            .collect())
    }

    async fn pull_activity(
        &self,
        repos: &[RepoId],
        before: Option<i64>,
        limit: usize,
    ) -> Result<Vec<PullActivity>> {
        let st = self.state.locked();
        let mut found: Vec<_> = repos
            .iter()
            .filter_map(|r| st.pulls.get(r))
            .flat_map(|d| d.activity.iter().map(move |a| (d, a)))
            .filter(|(_, a)| before.is_none_or(|b| a.id < b))
            .collect();
        found.sort_by_key(|(_, a)| std::cmp::Reverse(a.id));
        Ok(found
            .into_iter()
            .take(limit)
            .map(|(d, a)| PullActivity {
                title: d
                    .pulls
                    .iter()
                    .find(|p| p.number == a.number)
                    .map_or_else(String::new, |p| p.title.clone()),
                ..a.clone()
            })
            .collect())
    }

    async fn rename_pull_branch(&self, repo: &RepoId, from: &str, to: &str) -> Result<()> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        if let Some(d) = st.pulls.get_mut(repo) {
            for p in &mut d.pulls {
                if p.base == from {
                    p.base = to.to_string();
                }
                if p.head == from {
                    p.head = to.to_string();
                }
            }
        }
        Ok(())
    }
}
