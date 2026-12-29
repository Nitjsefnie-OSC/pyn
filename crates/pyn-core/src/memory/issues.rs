//! The in-memory issue store.

use super::*;
use crate::access::Permission;
use crate::audit::Actor;
use crate::issue::{
    ISSUE_ASSIGNEES_MAX, ISSUE_LABELS_MAX, Issue, IssueComment, IssueEdit, IssueEvent,
    IssueEventKind, IssueFilter, IssueOpeners, IssueState, IssueStateChange, IssueStore,
    IssueViewer, IssueVisibility, Label, LabelEdit, Milestone, MilestoneCursor, MilestoneEdit,
    MilestoneFilter, MilestoneRef, NewIssue, NewIssueComment, NewLabel, NewMilestone,
    REPO_LABELS_MAX, REPO_MILESTONES_MAX, SearchQuery, search_words,
};
use crate::sync::Locked;

#[derive(Clone)]
struct CommentRow {
    comment: IssueComment,
    deleted: bool,
}

#[derive(Default, Clone)]
pub(super) struct IssueData {
    /// The last issue number given.
    last_number: u64,
    issues: BTreeMap<u64, Issue>,
    comments: Vec<CommentRow>,
    events: Vec<IssueEvent>,
    labels: Vec<Label>,
    item_labels: BTreeSet<(u64, u64)>,
    assignees: Vec<(u64, UserId)>,
    /// The last milestone number given.
    last_milestone: u64,
    /// Without their counts.
    milestones: BTreeMap<u64, Milestone>,
    item_milestones: BTreeMap<u64, u64>,
    openers: IssueOpeners,
}

fn too_many(of: &str, max: usize, what: &str) -> PynError {
    PynError::InvalidRequest(format!("{of} takes at most {max} {what}"))
}

/// What an event says besides its issue and actor.
struct Note {
    kind: IssueEventKind,
    visibility: IssueVisibility,
    subject: Option<UserId>,
    from: Option<String>,
    to: Option<String>,
}

impl Note {
    fn new(kind: IssueEventKind, visibility: IssueVisibility) -> Self {
        Self {
            kind,
            visibility,
            subject: None,
            from: None,
            to: None,
        }
    }
}

impl IssueData {
    /// Whether anyone `is` accepts wrote, closed, commented, acted or was assigned here.
    pub(super) fn names_person(&self, is: impl Fn(&UserId) -> bool) -> bool {
        let any = |people: [Option<&UserId>; 3]| people.into_iter().flatten().any(&is);
        self.issues.values().any(|i| {
            any([
                Some(&i.author),
                i.acting_admin.as_ref(),
                i.closed_by.as_ref(),
            ])
        }) || self.comments.iter().any(|c| {
            any([
                Some(&c.comment.author),
                c.comment.acting_admin.as_ref(),
                None,
            ])
        }) || self
            .events
            .iter()
            .any(|e| any([Some(&e.actor), e.acting_admin.as_ref(), e.subject.as_ref()]))
            || self.assignees.iter().any(|(_, u)| is(u))
    }

    pub(super) fn rename_user(&mut self, old: &UserId, new: &UserId) {
        let swap = |u: &mut UserId| {
            if u == old {
                *u = new.clone();
            }
        };
        for i in self.issues.values_mut() {
            swap(&mut i.author);
            i.acting_admin.iter_mut().for_each(swap);
            i.closed_by.iter_mut().for_each(swap);
        }
        for c in &mut self.comments {
            swap(&mut c.comment.author);
            c.comment.acting_admin.iter_mut().for_each(swap);
        }
        for e in &mut self.events {
            swap(&mut e.actor);
            e.acting_admin.iter_mut().for_each(swap);
            e.subject.iter_mut().for_each(swap);
        }
        self.assignees.iter_mut().for_each(|(_, u)| swap(u));
    }
}

/// Title then body, as one text: a phrase may run from one into the other.
fn issue_words(i: &Issue) -> Vec<String> {
    let mut words = search_words(&i.title);
    words.extend(search_words(&i.body));
    words
}

fn rank_key(query: &SearchQuery, i: &Issue) -> (u32, u64) {
    let rank = query.rank(&search_words(&i.title), &search_words(&i.body));
    (rank, i.number)
}

impl IssueData {
    fn search_matches(&self, query: &SearchQuery, issue: &Issue, viewer: IssueViewer) -> bool {
        let mut texts = vec![issue_words(issue)];
        texts.extend(
            self.comments
                .iter()
                .filter(|c| {
                    c.comment.number == issue.number
                        && !c.deleted
                        && viewer.sees(c.comment.visibility)
                })
                .map(|c| search_words(&c.comment.body)),
        );
        query.matches(|term| texts.iter().any(|text| term.found_in(text)))
    }
}

impl State {
    fn issue_view(&self, data: &IssueData, row: &Issue, viewer: IssueViewer) -> Issue {
        let number = row.number;
        let mut labels: Vec<Label> = data
            .labels
            .iter()
            .filter(|l| data.item_labels.contains(&(number, l.id)))
            .cloned()
            .collect();
        labels.sort_by_key(|l| l.name.to_lowercase());
        let comments = data
            .comments
            .iter()
            .filter(|c| {
                c.comment.number == number && !c.deleted && viewer.sees(c.comment.visibility)
            })
            .count();
        Issue {
            assignees: data
                .assignees
                .iter()
                .filter(|(n, _)| *n == number)
                .map(|(_, u)| u.clone())
                .collect(),
            labels,
            milestone: data
                .item_milestones
                .get(&number)
                .and_then(|m| data.milestones.get(m))
                .map(|m| MilestoneRef {
                    number: m.number,
                    title: m.title.clone(),
                }),
            comments: crate::types::count_u32(comments),
            ..row.clone()
        }
    }

    /// The row of an issue `viewer` can see.
    fn visible_issue(
        &self,
        repo: &RepoId,
        number: u64,
        viewer: IssueViewer,
    ) -> Option<(&IssueData, &Issue)> {
        let data = self.issues.get(repo)?;
        let row = data.issues.get(&number)?;
        viewer.sees(row.visibility).then_some((data, row))
    }

    fn view(&self, repo: &RepoId, number: u64, viewer: IssueViewer) -> Result<Issue> {
        self.visible_issue(repo, number, viewer)
            .map(|(data, row)| self.issue_view(data, row, viewer))
            .ok_or(PynError::IssueNotFound(number))
    }

    fn matching(&self, repo: &RepoId, filter: &IssueFilter, viewer: IssueViewer) -> Vec<Issue> {
        let Some(data) = self.issues.get(repo) else {
            return Vec::new();
        };
        let mut found: Vec<Issue> = data
            .issues
            .values()
            .rev()
            .filter(|row| viewer.sees(row.visibility))
            .map(|row| self.issue_view(data, row, viewer))
            .filter(|i| {
                filter.state.is_none_or(|s| i.state == s)
                    && filter
                        .issue_type
                        .as_ref()
                        .is_none_or(|t| &i.issue_type == t)
                    && filter.author.as_ref().is_none_or(|a| &i.author == a)
                    && filter
                        .assignee
                        .as_ref()
                        .is_none_or(|a| i.assignees.contains(a))
                    && filter
                        .label
                        .is_none_or(|l| i.labels.iter().any(|x| x.id == l))
                    && filter.milestone.is_none_or(|m| {
                        let held = i.milestone.as_ref().map(|x| x.number);
                        match m {
                            MilestoneFilter::Any => held.is_some(),
                            MilestoneFilter::None => held.is_none(),
                            MilestoneFilter::Number(n) => held == Some(n),
                        }
                    })
                    && filter
                        .search
                        .as_ref()
                        .is_none_or(|q| data.search_matches(q, i, viewer))
            })
            .collect();
        if let Some(query) = &filter.search {
            found.sort_by_cached_key(|i| std::cmp::Reverse(rank_key(query, i)));
        }
        found
    }

    /// The row of an issue `viewer` can see, to write.
    fn issue_row(&mut self, repo: &RepoId, number: u64, viewer: IssueViewer) -> Result<&mut Issue> {
        self.issues
            .get_mut(repo)
            .and_then(|d| d.issues.get_mut(&number))
            .filter(|i| viewer.sees(i.visibility))
            .ok_or(PynError::IssueNotFound(number))
    }

    fn comment_row(
        &mut self,
        repo: &RepoId,
        number: u64,
        id: u64,
        viewer: IssueViewer,
    ) -> Result<&mut CommentRow> {
        self.issues
            .get_mut(repo)
            .and_then(|d| {
                d.comments.iter_mut().find(|c| {
                    c.comment.id == id
                        && c.comment.number == number
                        && !c.deleted
                        && viewer.sees(c.comment.visibility)
                })
            })
            .ok_or(PynError::IssueCommentNotFound(id))
    }

    fn note_issue(
        &mut self,
        repo: &RepoId,
        number: u64,
        actor: Actor<'_>,
        at: DateTime<Utc>,
        note: Note,
    ) {
        self.issue_ids += 1;
        let event = IssueEvent {
            id: self.issue_ids,
            number,
            kind: note.kind,
            visibility: note.visibility,
            actor: actor.user.clone(),
            acting_admin: actor.acting_admin.cloned(),
            at,
            subject: note.subject,
            from: note.from,
            to: note.to,
        };
        self.issues
            .entry(repo.clone())
            .or_default()
            .events
            .push(event);
    }

    fn label_taken(&self, repo: &RepoId, name: &str, except: u64) -> bool {
        let name = name.to_lowercase();
        self.issues.get(repo).is_some_and(|d| {
            d.labels
                .iter()
                .any(|l| l.id != except && l.name.to_lowercase() == name)
        })
    }

    fn milestone(&self, repo: &RepoId, number: u64, viewer: IssueViewer) -> Result<Milestone> {
        let data = self.issues.get(repo);
        let mut found = data
            .and_then(|d| d.milestones.get(&number))
            .cloned()
            .ok_or(PynError::MilestoneNotFound(number))?;
        for (issue, _) in data
            .into_iter()
            .flat_map(|d| d.item_milestones.iter().filter(|(_, m)| **m == number))
        {
            match data.and_then(|d| d.issues.get(issue)) {
                Some(i) if viewer.sees(i.visibility) => match i.state {
                    IssueState::Open => found.open_issues += 1,
                    IssueState::Closed => found.closed_issues += 1,
                },
                _ => {}
            }
        }
        Ok(found)
    }

    fn milestone_taken(&self, repo: &RepoId, title: &str, except: u64) -> bool {
        let title = title.to_lowercase();
        self.issues.get(repo).is_some_and(|d| {
            d.milestones
                .values()
                .any(|m| m.number != except && m.title.to_lowercase() == title)
        })
    }

    fn label(&self, repo: &RepoId, id: u64) -> Result<Label> {
        self.issues
            .get(repo)
            .and_then(|d| d.labels.iter().find(|l| l.id == id))
            .cloned()
            .ok_or(PynError::LabelNotFound(id))
    }
}

#[async_trait::async_trait]
impl IssueStore for MemoryMetadataStore {
    async fn create_issue(&self, repo: &RepoId, new: NewIssue) -> Result<Issue> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let number = st.issues.get(repo).map_or(0, |d| d.last_number) + 1;
        let issue = Issue {
            number,
            title: new.title,
            body: new.body,
            issue_type: new.issue_type,
            state: IssueState::Open,
            state_reason: None,
            visibility: new.visibility,
            author: new.author,
            acting_admin: new.acting_admin,
            created_at: new.now,
            updated_at: new.now,
            closed_at: None,
            closed_by: None,
            assignees: Vec::new(),
            labels: Vec::new(),
            milestone: None,
            comments: 0,
        };
        let data = st.issues.entry(repo.clone()).or_default();
        data.last_number = number;
        data.issues.insert(number, issue);
        st.view(repo, number, IssueViewer::Team)
    }

    async fn get_issue(
        &self,
        repo: &RepoId,
        number: u64,
        viewer: IssueViewer,
    ) -> Result<Option<Issue>> {
        let st = self.state.locked();
        Ok(st
            .visible_issue(repo, number, viewer)
            .map(|(data, row)| st.issue_view(data, row, viewer)))
    }

    async fn list_issues(
        &self,
        repo: &RepoId,
        filter: &IssueFilter,
        viewer: IssueViewer,
        before: Option<u64>,
        limit: usize,
    ) -> Result<Vec<Issue>> {
        let state = self.state.locked();
        let mut out = state.matching(repo, filter, viewer);
        match (&filter.search, before) {
            (_, None) => {}
            (None, Some(b)) => out.retain(|i| i.number < b),
            (Some(query), Some(b)) => match state.view(repo, b, viewer) {
                Ok(cursor) => {
                    let cursor = rank_key(query, &cursor);
                    out.retain(|i| rank_key(query, i) < cursor);
                }
                Err(_) => out.clear(),
            },
        }
        out.truncate(limit);
        Ok(out)
    }

    async fn count_issues(
        &self,
        repo: &RepoId,
        filter: &IssueFilter,
        viewer: IssueViewer,
    ) -> Result<u64> {
        Ok(self.state.locked().matching(repo, filter, viewer).len() as u64)
    }

    async fn edit_issue(
        &self,
        repo: &RepoId,
        number: u64,
        edit: IssueEdit,
        actor: Actor<'_>,
        now: DateTime<Utc>,
        viewer: IssueViewer,
    ) -> Result<Issue> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let row = st.issue_row(repo, number, viewer)?;
        let to_visibility = edit
            .visibility
            .filter(|v| viewer == IssueViewer::Team && *v != row.visibility);
        // A change of visibility has an internal side, and its events take that one.
        let seen = match to_visibility {
            Some(_) => IssueVisibility::Internal,
            None => row.visibility,
        };
        let mut notes = Vec::new();
        let mut changed = false;
        if let Some(title) = edit.title.filter(|t| t != &row.title) {
            let mut note = Note::new(IssueEventKind::Retitled, seen);
            note.from = Some(std::mem::replace(&mut row.title, title.clone()));
            note.to = Some(title);
            notes.push(note);
        }
        if let Some(body) = edit.body.filter(|b| b != &row.body) {
            row.body = body;
            changed = true;
            if &row.author != actor.user || actor.acting_admin.is_some() {
                notes.push(Note::new(IssueEventKind::BodyEdited, seen));
            }
        }
        if let Some(t) = edit.issue_type.filter(|t| t != &row.issue_type) {
            let mut note = Note::new(IssueEventKind::Retyped, seen);
            note.from = Some(row.issue_type.as_str().to_string());
            note.to = Some(t.as_str().to_string());
            row.issue_type = t;
            notes.push(note);
        }
        if let Some(v) = to_visibility {
            let mut note = Note::new(IssueEventKind::VisibilityChanged, seen);
            note.from = Some(row.visibility.as_str().to_string());
            note.to = Some(v.as_str().to_string());
            row.visibility = v;
            notes.push(note);
        }
        if changed || !notes.is_empty() {
            row.updated_at = now;
        }
        for note in notes {
            st.note_issue(repo, number, actor, now, note);
        }
        st.view(repo, number, viewer)
    }

    async fn set_issue_state(
        &self,
        repo: &RepoId,
        number: u64,
        change: IssueStateChange,
        actor: Actor<'_>,
        now: DateTime<Utc>,
        viewer: IssueViewer,
    ) -> Result<Issue> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let row = st.issue_row(repo, number, viewer)?;
        let own = matches!(
            change,
            IssueStateChange::CloseOwn(_) | IssueStateChange::ReopenOwn
        );
        if own && row.closed_by.as_ref().is_some_and(|u| u != actor.user) {
            return Err(PynError::Forbidden(Permission::Checkin));
        }
        let note = match change {
            IssueStateChange::Close(reason) | IssueStateChange::CloseOwn(reason)
                if row.state != IssueState::Closed || row.state_reason != Some(reason) =>
            {
                row.state = IssueState::Closed;
                row.state_reason = Some(reason);
                row.closed_at = Some(now);
                row.closed_by = Some(actor.user.clone());
                let mut note = Note::new(IssueEventKind::Closed, row.visibility);
                note.to = Some(reason.as_str().to_string());
                Some(note)
            }
            IssueStateChange::Reopen | IssueStateChange::ReopenOwn
                if row.state != IssueState::Open =>
            {
                row.state = IssueState::Open;
                row.state_reason = None;
                row.closed_at = None;
                row.closed_by = None;
                Some(Note::new(IssueEventKind::Reopened, row.visibility))
            }
            _ => None,
        };
        if let Some(note) = note {
            row.updated_at = now;
            st.note_issue(repo, number, actor, now, note);
        }
        st.view(repo, number, viewer)
    }

    async fn add_issue_comment(
        &self,
        repo: &RepoId,
        number: u64,
        new: NewIssueComment,
        viewer: IssueViewer,
    ) -> Result<IssueComment> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let visibility = match (st.issue_row(repo, number, viewer)?.visibility, viewer) {
            (IssueVisibility::Internal, _) => IssueVisibility::Internal,
            (_, IssueViewer::Team) => new.visibility,
            (_, IssueViewer::Outsider) => IssueVisibility::Public,
        };
        if visibility == IssueVisibility::Public {
            st.issue_row(repo, number, viewer)?.updated_at = new.now;
        }
        st.issue_ids += 1;
        let comment = IssueComment {
            id: st.issue_ids,
            number,
            author: new.author,
            acting_admin: new.acting_admin,
            body: new.body,
            visibility,
            created_at: new.now,
            edited_at: None,
        };
        st.issues
            .entry(repo.clone())
            .or_default()
            .comments
            .push(CommentRow {
                comment: comment.clone(),
                deleted: false,
            });
        Ok(comment)
    }

    async fn get_issue_comment(
        &self,
        repo: &RepoId,
        number: u64,
        id: u64,
        viewer: IssueViewer,
    ) -> Result<Option<IssueComment>> {
        let st = self.state.locked();
        Ok(st
            .visible_issue(repo, number, viewer)
            .and_then(|(data, _)| {
                data.comments
                    .iter()
                    .find(|c| {
                        c.comment.id == id
                            && c.comment.number == number
                            && !c.deleted
                            && viewer.sees(c.comment.visibility)
                    })
                    .map(|c| c.comment.clone())
            }))
    }

    async fn list_issue_comments(
        &self,
        repo: &RepoId,
        number: u64,
        viewer: IssueViewer,
        after: Option<u64>,
        limit: usize,
    ) -> Result<Vec<IssueComment>> {
        let st = self.state.locked();
        let (data, _) = st
            .visible_issue(repo, number, viewer)
            .ok_or(PynError::IssueNotFound(number))?;
        Ok(data
            .comments
            .iter()
            .filter(|c| {
                c.comment.number == number
                    && !c.deleted
                    && viewer.sees(c.comment.visibility)
                    && after.is_none_or(|a| c.comment.id > a)
            })
            .take(limit)
            .map(|c| c.comment.clone())
            .collect())
    }

    async fn edit_issue_comment(
        &self,
        repo: &RepoId,
        number: u64,
        id: u64,
        body: &str,
        now: DateTime<Utc>,
        viewer: IssueViewer,
    ) -> Result<IssueComment> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        st.issue_row(repo, number, viewer)?;
        let row = st.comment_row(repo, number, id, viewer)?;
        row.comment.body = body.to_string();
        row.comment.edited_at = Some(now);
        let row = row.clone();
        if row.comment.visibility == IssueVisibility::Public {
            st.issue_row(repo, number, viewer)?.updated_at = now;
        }
        Ok(row.comment)
    }

    async fn delete_issue_comment(
        &self,
        repo: &RepoId,
        number: u64,
        id: u64,
        actor: Actor<'_>,
        now: DateTime<Utc>,
        viewer: IssueViewer,
    ) -> Result<()> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let issue = st.issue_row(repo, number, viewer)?.visibility;
        let row = st.comment_row(repo, number, id, viewer)?;
        row.deleted = true;
        row.comment.body.clear();
        let mut note = Note::new(IssueEventKind::CommentDeleted, issue);
        if row.comment.visibility == IssueVisibility::Public {
            st.issue_row(repo, number, viewer)?.updated_at = now;
        } else {
            note.visibility = IssueVisibility::Internal;
        }
        st.note_issue(repo, number, actor, now, note);
        Ok(())
    }

    async fn issue_events(
        &self,
        repo: &RepoId,
        number: u64,
        viewer: IssueViewer,
        after: Option<u64>,
        limit: usize,
    ) -> Result<Vec<IssueEvent>> {
        let st = self.state.locked();
        let (data, _) = st
            .visible_issue(repo, number, viewer)
            .ok_or(PynError::IssueNotFound(number))?;
        Ok(data
            .events
            .iter()
            .filter(|e| {
                e.number == number && viewer.sees(e.visibility) && after.is_none_or(|a| e.id > a)
            })
            .take(limit)
            .cloned()
            .collect())
    }

    async fn is_issue_author(
        &self,
        repo: &RepoId,
        number: u64,
        comment: Option<u64>,
        user: &UserId,
    ) -> Result<bool> {
        let st = self.state.locked();
        let Some(data) = st.issues.get(repo) else {
            return Ok(false);
        };
        Ok(match comment {
            None => data.issues.get(&number).is_some_and(|i| &i.author == user),
            Some(id) => data.comments.iter().any(|c| {
                c.comment.id == id && c.comment.number == number && &c.comment.author == user
            }),
        })
    }

    async fn issue_openers(&self, repo: &RepoId) -> Result<IssueOpeners> {
        let st = self.state.locked();
        Ok(st.issues.get(repo).map(|d| d.openers).unwrap_or_default())
    }

    async fn set_issue_openers(&self, repo: &RepoId, openers: IssueOpeners) -> Result<()> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        st.issues.entry(repo.clone()).or_default().openers = openers;
        Ok(())
    }

    async fn create_label(&self, repo: &RepoId, new: NewLabel) -> Result<Label> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        if st.label_taken(repo, &new.name, 0) {
            return Err(PynError::LabelExists(new.name));
        }
        if st.issues.get(repo).map_or(0, |d| d.labels.len()) >= REPO_LABELS_MAX {
            return Err(too_many("a repository", REPO_LABELS_MAX, "labels"));
        }
        st.issue_ids += 1;
        let label = Label {
            id: st.issue_ids,
            name: new.name,
            color: new.color,
            description: new.description,
        };
        st.issues
            .entry(repo.clone())
            .or_default()
            .labels
            .push(label.clone());
        Ok(label)
    }

    async fn list_labels(&self, repo: &RepoId) -> Result<Vec<Label>> {
        let st = self.state.locked();
        let mut out = st
            .issues
            .get(repo)
            .map_or_else(Vec::new, |d| d.labels.clone());
        out.sort_by_key(|l| l.name.to_lowercase());
        Ok(out)
    }

    async fn edit_label(&self, repo: &RepoId, id: u64, edit: LabelEdit) -> Result<Label> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let mut label = st.label(repo, id)?;
        if let Some(name) = edit.name {
            if st.label_taken(repo, &name, id) {
                return Err(PynError::LabelExists(name));
            }
            label.name = name;
        }
        label.color = edit.color.unwrap_or(label.color);
        label.description = edit.description.unwrap_or(label.description);
        let data = st.issues.entry(repo.clone()).or_default();
        for l in data.labels.iter_mut().filter(|l| l.id == id) {
            *l = label.clone();
        }
        Ok(label)
    }

    async fn delete_label(&self, repo: &RepoId, id: u64) -> Result<()> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        st.label(repo, id)?;
        let data = st.issues.entry(repo.clone()).or_default();
        data.labels.retain(|l| l.id != id);
        data.item_labels.retain(|(_, l)| *l != id);
        Ok(())
    }

    async fn set_issue_label(
        &self,
        repo: &RepoId,
        number: u64,
        label: u64,
        on: bool,
        actor: Actor<'_>,
        now: DateTime<Utc>,
        viewer: IssueViewer,
    ) -> Result<Issue> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let visibility = st.issue_row(repo, number, viewer)?.visibility;
        let name = st.label(repo, label)?.name;
        let data = st.issues.entry(repo.clone()).or_default();
        let held = data
            .item_labels
            .iter()
            .filter(|(n, _)| *n == number)
            .count();
        if on && held >= ISSUE_LABELS_MAX && !data.item_labels.contains(&(number, label)) {
            return Err(too_many("an issue", ISSUE_LABELS_MAX, "labels"));
        }
        let changed = match on {
            true => data.item_labels.insert((number, label)),
            false => data.item_labels.remove(&(number, label)),
        };
        if changed {
            let kind = if on {
                IssueEventKind::Labeled
            } else {
                IssueEventKind::Unlabeled
            };
            let mut note = Note::new(kind, visibility);
            *(if on { &mut note.to } else { &mut note.from }) = Some(name);
            st.issue_row(repo, number, viewer)?.updated_at = now;
            st.note_issue(repo, number, actor, now, note);
        }
        st.view(repo, number, viewer)
    }

    async fn set_issue_assignee(
        &self,
        repo: &RepoId,
        number: u64,
        assignee: &UserId,
        on: bool,
        actor: Actor<'_>,
        now: DateTime<Utc>,
        viewer: IssueViewer,
    ) -> Result<Issue> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let visibility = st.issue_row(repo, number, viewer)?.visibility;
        let found = st.issues.get(repo).and_then(|d| {
            d.assignees
                .iter()
                .position(|(n, u)| *n == number && u == assignee)
        });
        let data = st.issues.entry(repo.clone()).or_default();
        let held = data.assignees.iter().filter(|(n, _)| *n == number).count();
        if on && found.is_none() && held >= ISSUE_ASSIGNEES_MAX {
            return Err(too_many("an issue", ISSUE_ASSIGNEES_MAX, "assignees"));
        }
        let kind = match (on, found) {
            (true, None) => {
                data.assignees.push((number, assignee.clone()));
                IssueEventKind::Assigned
            }
            (false, Some(at)) => {
                data.assignees.remove(at);
                IssueEventKind::Unassigned
            }
            _ => return st.view(repo, number, viewer),
        };
        let mut note = Note::new(kind, visibility);
        note.subject = Some(assignee.clone());
        st.issue_row(repo, number, viewer)?.updated_at = now;
        st.note_issue(repo, number, actor, now, note);
        st.view(repo, number, viewer)
    }

    async fn create_milestone(&self, repo: &RepoId, new: NewMilestone) -> Result<Milestone> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        if st.milestone_taken(repo, &new.title, 0) {
            return Err(PynError::MilestoneExists(new.title));
        }
        let data = st.issues.entry(repo.clone()).or_default();
        if data.milestones.len() >= REPO_MILESTONES_MAX {
            return Err(too_many("a repository", REPO_MILESTONES_MAX, "milestones"));
        }
        data.last_milestone += 1;
        let milestone = Milestone {
            number: data.last_milestone,
            title: new.title,
            description: new.description,
            due_on: new.due_on,
            state: IssueState::Open,
            created_at: new.now,
            updated_at: new.now,
            closed_at: None,
            open_issues: 0,
            closed_issues: 0,
        };
        data.milestones.insert(milestone.number, milestone.clone());
        Ok(milestone)
    }

    async fn get_milestone(
        &self,
        repo: &RepoId,
        number: u64,
        viewer: IssueViewer,
    ) -> Result<Milestone> {
        self.state.locked().milestone(repo, number, viewer)
    }

    async fn list_milestones(
        &self,
        repo: &RepoId,
        state: Option<IssueState>,
        viewer: IssueViewer,
        after: Option<MilestoneCursor>,
        limit: usize,
    ) -> Result<Vec<Milestone>> {
        let st = self.state.locked();
        let mut out = st
            .issues
            .get(repo)
            .into_iter()
            .flat_map(|d| d.milestones.values())
            .filter(|m| state.is_none_or(|s| m.state == s))
            .map(|m| st.milestone(repo, m.number, viewer))
            .collect::<Result<Vec<_>>>()?;
        out.sort_by_key(|m| m.cursor().sort_key());
        out.retain(|m| after.is_none_or(|a| m.cursor().sort_key() > a.sort_key()));
        out.truncate(limit);
        Ok(out)
    }

    async fn count_milestones(&self, repo: &RepoId, state: Option<IssueState>) -> Result<u64> {
        let st = self.state.locked();
        let held = st
            .issues
            .get(repo)
            .into_iter()
            .flat_map(|d| d.milestones.values())
            .filter(|m| state.is_none_or(|s| m.state == s))
            .count();
        Ok(held as u64)
    }

    async fn edit_milestone(
        &self,
        repo: &RepoId,
        number: u64,
        edit: MilestoneEdit,
        now: DateTime<Utc>,
        viewer: IssueViewer,
    ) -> Result<(Milestone, Milestone)> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let before = st.milestone(repo, number, viewer)?;
        if let Some(title) = &edit.title
            && st.milestone_taken(repo, title, number)
        {
            return Err(PynError::MilestoneExists(title.clone()));
        }
        let data = st.issues.entry(repo.clone()).or_default();
        if let Some(row) = data.milestones.get_mut(&number) {
            let mut new = row.clone();
            new.title = edit.title.unwrap_or(new.title);
            new.description = edit.description.unwrap_or(new.description);
            new.due_on = edit.due_on.unwrap_or(new.due_on);
            if let Some(state) = edit.state.filter(|s| *s != new.state) {
                new.state = state;
                new.closed_at = (state == IssueState::Closed).then_some(now);
            }
            if new != *row {
                new.updated_at = now;
                *row = new;
            }
        }
        Ok((before, st.milestone(repo, number, viewer)?))
    }

    async fn delete_milestone(&self, repo: &RepoId, number: u64) -> Result<()> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let data = st.issues.entry(repo.clone()).or_default();
        data.milestones
            .remove(&number)
            .ok_or(PynError::MilestoneNotFound(number))?;
        data.item_milestones.retain(|_, m| *m != number);
        Ok(())
    }

    async fn set_issue_milestone(
        &self,
        repo: &RepoId,
        number: u64,
        milestone: Option<u64>,
        actor: Actor<'_>,
        now: DateTime<Utc>,
        viewer: IssueViewer,
    ) -> Result<Issue> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let visibility = st.issue_row(repo, number, viewer)?.visibility;
        let title = match milestone {
            Some(m) => Some(st.milestone(repo, m, viewer)?.title),
            None => None,
        };
        let data = st.issues.entry(repo.clone()).or_default();
        let old = data.item_milestones.get(&number).copied();
        if old == milestone {
            return st.view(repo, number, viewer);
        }
        let old = old
            .and_then(|m| data.milestones.get(&m))
            .map(|m| m.title.clone());
        match milestone {
            Some(m) => data.item_milestones.insert(number, m),
            None => data.item_milestones.remove(&number),
        };
        st.issue_row(repo, number, viewer)?.updated_at = now;
        if let Some(title) = old {
            let mut note = Note::new(IssueEventKind::Demilestoned, visibility);
            note.from = Some(title);
            st.note_issue(repo, number, actor, now, note);
        }
        if let Some(title) = title {
            let mut note = Note::new(IssueEventKind::Milestoned, visibility);
            note.to = Some(title);
            st.note_issue(repo, number, actor, now, note);
        }
        st.view(repo, number, viewer)
    }
}
