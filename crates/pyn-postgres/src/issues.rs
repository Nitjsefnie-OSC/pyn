//! Issues in PostgreSQL. A person is stored as an account id and a name; the account's current name wins when read.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use pyn_core::issue::{
    CloseReason, ISSUE_ASSIGNEES_MAX, ISSUE_LABELS_MAX, Issue, IssueComment, IssueEdit, IssueEvent,
    IssueEventKind, IssueFilter, IssueOpeners, IssueState, IssueStateChange, IssueStore, IssueType,
    IssueViewer, IssueVisibility, Label, LabelEdit, Milestone, MilestoneCursor, MilestoneEdit,
    MilestoneFilter, MilestoneRef, NewIssue, NewIssueComment, NewLabel, NewMilestone,
    REPO_LABELS_MAX, REPO_MILESTONES_MAX, SearchQuery, SearchTerm,
};
use pyn_core::{Actor, Permission, PynError, RepoId, Result, UserId};
use sqlx::postgres::PgRow;
use sqlx::{AssertSqlSafe, Connection, PgConnection, Postgres, Row, Transaction};

use super::{PgMetadataStore, QUERY_CANCELED, UNIQUE_VIOLATION, db, hold_repo};
use crate::num::{key, row_limit, stored};
use crate::numbers::next_number;

/// The current name of a stored person.
macro_rules! name {
    ($table:literal, $column:literal) => {
        concat!(
            "COALESCE((SELECT u.id FROM users u WHERE u.account_id = ",
            $table,
            ".",
            $column,
            "_account_id), ",
            $table,
            ".",
            $column,
            ")"
        )
    };
}

/// The current name of an assignee row `a`.
macro_rules! assignee_name {
    () => {
        "COALESCE((SELECT u.id FROM users u WHERE u.account_id = a.account_id), a.name)"
    };
}

/// `$2` is whether the viewer is of the team.
macro_rules! issue_select {
    ($($tail:expr),+) => {
        concat!(
            "SELECT i.number, i.title, i.body, i.type, i.state, i.state_reason, i.visibility, i.created_at,
                    i.updated_at, i.closed_at, ",
            name!("i", "author"), " AS author, ",
            name!("i", "acting_admin"), " AS acting_admin, ",
            name!("i", "closed_by"), " AS closed_by,
                    (SELECT count(*) FROM issue_comments c
                      WHERE c.repo = i.repo AND c.number = i.number AND c.deleted_at IS NULL
                        AND ($2 OR c.visibility = 'public')) AS comments
             FROM issues i WHERE i.repo = $1 AND ($2 OR i.visibility = 'public') ",
            $($tail),+
        )
    };
}

/// A name kept from a deleted account never matches the account that has since taken it.
macro_rules! not_retaken {
    ($account:literal, $name:literal) => {
        concat!(
            " AND (",
            $account,
            " IS NOT NULL OR NOT EXISTS (SELECT 1 FROM users u WHERE lower(u.id) = lower(",
            $name,
            ")))"
        )
    };
}

/// `$3` to `$9` are the filter.
macro_rules! issue_filter {
    () => {
        concat!(
            "AND ($3::text IS NULL OR i.state = $3) AND ($4::text IS NULL OR i.type = $4)
             AND ($5::text IS NULL OR (",
            name!("i", "author"),
            " = $5",
            not_retaken!("i.author_account_id", "$5"),
            "))
             AND ($6::text IS NULL OR EXISTS (SELECT 1 FROM item_assignees a
                    WHERE a.repo = i.repo AND a.kind = 'issue' AND a.number = i.number AND ",
            assignee_name!(),
            " = $6",
            not_retaken!("a.account_id", "$6"),
            "))
             AND ($7::bigint IS NULL OR EXISTS (SELECT 1 FROM item_labels l
                    WHERE l.repo = i.repo AND l.kind = 'issue' AND l.number = i.number AND l.label_id = $7))
             AND ($8::boolean IS NULL OR $8 = EXISTS (SELECT 1 FROM item_milestones s
                    WHERE s.repo = i.repo AND s.kind = 'issue' AND s.number = i.number
                      AND ($9::bigint IS NULL OR s.milestone = $9))) "
        )
    };
}

/// Bounds the statements of a search, keeping a shorter server bound, and gives its hashed sets room.
async fn bound_search(conn: &mut PgConnection) -> Result<()> {
    sqlx::query(
        "SELECT set_config(name, CASE name
                WHEN 'statement_timeout' THEN LEAST(NULLIF(setting::bigint, 0), 5000)
                ELSE GREATEST(setting::bigint, 32768) END::text, true)
         FROM pg_settings WHERE name IN ('statement_timeout', 'work_mem')",
    )
    .execute(conn)
    .await
    .map_err(db)?;
    Ok(())
}

/// A search that ran out of time is the request's to narrow, not a busy server.
fn search_error(e: sqlx::Error, searching: bool) -> PynError {
    match &e {
        sqlx::Error::Database(d) if searching && d.code().as_deref() == Some(QUERY_CANCELED) => {
            tracing::warn!(error = %e, "an issue search ran out of time");
            PynError::InvalidRequest(
                "the search took too long; search for fewer or less common words".into(),
            )
        }
        _ => db(e),
    }
}

/// A search as SQL over `issues i`, its phrases bound from `$10` on.
struct SearchSql {
    phrases: Vec<String>,
    condition: String,
    /// `SearchQuery::rank`: the title carries weight `A`.
    rank: String,
}

impl SearchSql {
    fn new(query: Option<&SearchQuery>) -> Self {
        let mut phrases: Vec<String> = Vec::new();
        let Some(query) = query else {
            return Self {
                phrases,
                condition: "TRUE".into(),
                rank: "0::int".into(),
            };
        };
        let mut param = |term: &SearchTerm| {
            let phrase = format!("\"{}\"", term.phrase());
            let at = phrases
                .iter()
                .position(|p| *p == phrase)
                .unwrap_or_else(|| {
                    phrases.push(phrase);
                    phrases.len() - 1
                });
            format!("websearch_to_tsquery('simple', ${})", at + 10)
        };
        let groups: Vec<String> = query
            .any
            .iter()
            .map(|group| {
                let terms: Vec<String> = group
                    .iter()
                    .map(|term| {
                        let is = if term.negated { "IS NOT TRUE" } else { "IS TRUE" };
                        let t = param(term);
                        // `IS` keeps the planner from joining the terms to each other.
                        format!(
                            "(i.number IN (SELECT s.number FROM issues s WHERE s.repo = $1 AND s.search @@ {t}
                              UNION ALL SELECT c.number FROM issue_comments c
                              WHERE c.repo = $1 AND c.search @@ {t} AND c.deleted_at IS NULL
                                AND ($2 OR c.visibility = 'public'))) {is}"
                        )
                    })
                    .collect();
                format!("({})", terms.join(" AND "))
            })
            .collect();
        let scores: Vec<String> = query
            .wanted()
            .into_iter()
            .map(|term| {
                let t = param(term);
                format!(
                    "CASE WHEN ts_filter(i.search, '{{a}}') @@ {t} THEN 2 WHEN i.search @@ {t} THEN 1 ELSE 0 END"
                )
            })
            .collect();
        let or = |parts: Vec<String>, sep: &str, none: &str| match parts.is_empty() {
            true => none.to_string(),
            false => parts.join(sep),
        };
        Self {
            condition: or(groups, " OR ", "FALSE"),
            // A bare integer in ORDER BY names a column.
            rank: or(scores, " + ", "0::int"),
            phrases,
        }
    }

    /// The first parameter after the phrases.
    fn next_param(&self) -> usize {
        10 + self.phrases.len()
    }
}

/// Binds `$1` to `$9` of `issue_filter!` and the phrases after them.
macro_rules! bind_filter {
    ($query:expr, $repo:expr, $filter:expr, $viewer:expr, $search:expr) => {{
        let mut query = $query
            .bind($repo.as_str())
            .bind($viewer == IssueViewer::Team)
            .bind($filter.state.map(IssueState::as_str))
            .bind($filter.issue_type.as_ref().map(IssueType::as_str))
            .bind($filter.author.as_ref().map(UserId::as_str))
            .bind($filter.assignee.as_ref().map(UserId::as_str))
            .bind($filter.label.map(key))
            .bind(milestone_binds($filter.milestone).0)
            .bind(milestone_binds($filter.milestone).1);
        for phrase in &$search.phrases {
            query = query.bind(phrase);
        }
        query
    }};
}

macro_rules! comment_select {
    ($tail:literal) => {
        concat!(
            "SELECT c.id, c.number, c.body, c.visibility, c.created_at, c.edited_at, ",
            name!("c", "author"),
            " AS author, ",
            name!("c", "acting_admin"),
            " AS acting_admin
             FROM issue_comments c WHERE c.repo = $1 AND c.number = $2 AND c.deleted_at IS NULL ",
            $tail
        )
    };
}

fn person(row: &PgRow, column: &str) -> Option<UserId> {
    row.get::<Option<String>, _>(column).map(UserId::new)
}

fn issue_from(row: &PgRow) -> Result<Issue> {
    Ok(Issue {
        number: stored(row.get::<i64, _>("number"), "number")?,
        title: row.get("title"),
        body: row.get("body"),
        issue_type: IssueType::stored(&row.get::<String, _>("type")),
        state: IssueState::parse(&row.get::<String, _>("state"))?,
        state_reason: row
            .get::<Option<String>, _>("state_reason")
            .and_then(|r| CloseReason::stored(&r)),
        visibility: IssueVisibility::stored(&row.get::<String, _>("visibility")),
        author: UserId::new(row.get::<String, _>("author")),
        acting_admin: person(row, "acting_admin"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        closed_at: row.get("closed_at"),
        closed_by: person(row, "closed_by"),
        assignees: Vec::new(),
        labels: Vec::new(),
        milestone: None,
        comments: stored(row.get::<i64, _>("comments"), "comments")?,
    })
}

fn comment_from(row: &PgRow) -> Result<IssueComment> {
    Ok(IssueComment {
        id: stored(row.get::<i64, _>("id"), "id")?,
        number: stored(row.get::<i64, _>("number"), "number")?,
        author: UserId::new(row.get::<String, _>("author")),
        acting_admin: person(row, "acting_admin"),
        body: row.get("body"),
        visibility: IssueVisibility::stored(&row.get::<String, _>("visibility")),
        created_at: row.get("created_at"),
        edited_at: row.get("edited_at"),
    })
}

fn label_from(row: &PgRow) -> Result<Label> {
    Ok(Label {
        id: stored(row.get::<i64, _>("id"), "id")?,
        name: row.get("name"),
        color: row.get("color"),
        description: row.get("description"),
    })
}

/// Fills in the assignees, labels and milestone of `issues`.
async fn fill(conn: &mut PgConnection, repo: &RepoId, issues: &mut [Issue]) -> Result<()> {
    let numbers: Vec<i64> = issues.iter().map(|i| key(i.number)).collect();
    let assignees = sqlx::query(concat!(
        "SELECT a.number, ",
        assignee_name!(),
        " AS name FROM item_assignees a WHERE a.repo = $1 AND a.kind = 'issue' AND a.number = ANY($2) ORDER BY a.id"
    ))
    .bind(repo.as_str())
    .bind(&numbers)
    .fetch_all(&mut *conn)
    .await
    .map_err(db)?;
    let labels = sqlx::query(
        "SELECT i.number, l.id, l.name, l.color, l.description FROM item_labels i
         JOIN labels l ON l.id = i.label_id
         WHERE i.repo = $1 AND i.kind = 'issue' AND i.number = ANY($2) ORDER BY lower(l.name) COLLATE \"C\"",
    )
    .bind(repo.as_str())
    .bind(&numbers)
    .fetch_all(&mut *conn)
    .await
    .map_err(db)?;
    let milestones = sqlx::query(
        "SELECT i.number, i.milestone, m.title FROM item_milestones i
         JOIN milestones m ON m.repo = i.repo AND m.number = i.milestone
         WHERE i.repo = $1 AND i.kind = 'issue' AND i.number = ANY($2)",
    )
    .bind(repo.as_str())
    .bind(&numbers)
    .fetch_all(&mut *conn)
    .await
    .map_err(db)?;
    for issue in issues {
        let number = key(issue.number);
        issue.assignees = assignees
            .iter()
            .filter(|r| r.get::<i64, _>("number") == number)
            .map(|r| UserId::new(r.get::<String, _>("name")))
            .collect();
        issue.milestone = milestones
            .iter()
            .find(|r| r.get::<i64, _>("number") == number)
            .map(|r| {
                Ok::<_, PynError>(MilestoneRef {
                    number: stored(r.get::<i64, _>("milestone"), "milestone")?,
                    title: r.get("title"),
                })
            })
            .transpose()?;
        issue.labels = labels
            .iter()
            .filter(|r| r.get::<i64, _>("number") == number)
            .map(label_from)
            .collect::<Result<_>>()?;
    }
    Ok(())
}

async fn load(
    conn: &mut PgConnection,
    repo: &RepoId,
    number: u64,
    viewer: IssueViewer,
) -> Result<Option<Issue>> {
    let row = sqlx::query(issue_select!("AND i.number = $3"))
        .bind(repo.as_str())
        .bind(viewer == IssueViewer::Team)
        .bind(key(number))
        .fetch_optional(&mut *conn)
        .await
        .map_err(db)?;
    let Some(row) = row else { return Ok(None) };
    let mut issues = [issue_from(&row)?];
    fill(conn, repo, &mut issues).await?;
    let [issue] = issues;
    Ok(Some(issue))
}

/// The issue `viewer` can see, its row locked until the transaction ends.
async fn locked(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    number: u64,
    viewer: IssueViewer,
) -> Result<Issue> {
    sqlx::query("SELECT 1 FROM issues WHERE repo = $1 AND number = $2 FOR UPDATE")
        .bind(repo.as_str())
        .bind(key(number))
        .fetch_optional(&mut **tx)
        .await
        .map_err(db)?;
    load(tx, repo, number, viewer)
        .await?
        .ok_or(PynError::IssueNotFound(number))
}

async fn finish(
    mut tx: Transaction<'_, Postgres>,
    repo: &RepoId,
    number: u64,
    viewer: IssueViewer,
) -> Result<Issue> {
    let issue = load(&mut tx, repo, number, viewer)
        .await?
        .ok_or(PynError::IssueNotFound(number))?;
    tx.commit().await.map_err(db)?;
    Ok(issue)
}

async fn touch(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    number: u64,
    now: DateTime<Utc>,
) -> Result<()> {
    sqlx::query("UPDATE issues SET updated_at = $3 WHERE repo = $1 AND number = $2")
        .bind(repo.as_str())
        .bind(key(number))
        .bind(now)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(())
}

fn too_many(of: &str, max: usize, what: &str) -> PynError {
    PynError::InvalidRequest(format!("{of} takes at most {max} {what}"))
}

/// What an event says besides its issue and actor. The subject is a name and its account.
struct Note {
    kind: IssueEventKind,
    visibility: IssueVisibility,
    subject: Option<(String, Option<String>)>,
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

async fn note(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    number: u64,
    actor: Actor<'_>,
    at: DateTime<Utc>,
    note: Note,
) -> Result<()> {
    let (subject, account) = note.subject.unzip();
    sqlx::query(
        "INSERT INTO issue_events (repo, number, kind, visibility, actor, actor_account_id, acting_admin,
             acting_admin_account_id, subject, subject_account_id, old_value, new_value, at)
         VALUES ($1, $2, $3, $4, $5, (SELECT account_id FROM users WHERE id = $5),
             $6, (SELECT account_id FROM users WHERE id = $6), $7, $8, $9, $10, $11)",
    )
    .bind(repo.as_str())
    .bind(key(number))
    .bind(note.kind.as_str())
    .bind(note.visibility.as_str())
    .bind(actor.user.as_str())
    .bind(actor.acting_admin.map(UserId::as_str))
    .bind(subject)
    .bind(account.flatten())
    .bind(note.from)
    .bind(note.to)
    .bind(at)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

/// Whether the issue must be in a milestone, and which.
fn milestone_binds(filter: Option<MilestoneFilter>) -> (Option<bool>, Option<i64>) {
    match filter {
        None => (None, None),
        Some(MilestoneFilter::Any) => (Some(true), None),
        Some(MilestoneFilter::None) => (Some(false), None),
        Some(MilestoneFilter::Number(n)) => (Some(true), Some(key(n))),
    }
}

/// `$2` is whether the viewer is of the team; the counts hold only what the viewer reads.
macro_rules! milestone_select {
    ($tail:literal) => {
        concat!(
            "SELECT m.number, m.title, m.description, m.due_on, m.state, m.created_at, m.updated_at, m.closed_at,
                    count(i.number) FILTER (WHERE i.state = 'open') AS open_issues,
                    count(i.number) FILTER (WHERE i.state = 'closed') AS closed_issues
             FROM milestones m
             LEFT JOIN item_milestones s ON s.repo = m.repo AND s.milestone = m.number AND s.kind = 'issue'
             LEFT JOIN issues i ON i.repo = s.repo AND i.number = s.number AND ($2 OR i.visibility = 'public')
             WHERE m.repo = $1 ",
            $tail
        )
    };
}

fn milestone_from(row: &PgRow) -> Result<Milestone> {
    Ok(Milestone {
        number: stored(row.get::<i64, _>("number"), "number")?,
        title: row.get("title"),
        description: row.get("description"),
        due_on: row.get("due_on"),
        state: IssueState::parse(&row.get::<String, _>("state"))?,
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        closed_at: row.get("closed_at"),
        open_issues: stored(row.get::<i64, _>("open_issues"), "open_issues")?,
        closed_issues: stored(row.get::<i64, _>("closed_issues"), "closed_issues")?,
    })
}

async fn load_milestone(
    conn: &mut PgConnection,
    repo: &RepoId,
    number: u64,
    viewer: IssueViewer,
) -> Result<Milestone> {
    let row = sqlx::query(milestone_select!(
        "AND m.number = $3 GROUP BY m.repo, m.number"
    ))
    .bind(repo.as_str())
    .bind(viewer == IssueViewer::Team)
    .bind(key(number))
    .fetch_optional(conn)
    .await
    .map_err(db)?
    .ok_or(PynError::MilestoneNotFound(number))?;
    milestone_from(&row)
}

/// `MilestoneExists` when the title is what an insert or update ran into.
fn milestone_error(e: sqlx::Error, title: &str) -> PynError {
    let taken = e
        .as_database_error()
        .and_then(|d| d.code())
        .is_some_and(|c| c == UNIQUE_VIOLATION);
    match taken {
        true => PynError::MilestoneExists(title.to_string()),
        false => db(e),
    }
}

/// `LabelExists` when the name is what an insert or update ran into.
fn label_error(e: sqlx::Error, name: &str) -> PynError {
    let taken = e
        .as_database_error()
        .and_then(|d| d.code())
        .is_some_and(|c| c == UNIQUE_VIOLATION);
    match taken {
        true => PynError::LabelExists(name.to_string()),
        false => db(e),
    }
}

impl PgMetadataStore {
    /// A transaction for a write to `repo`, which holds off its deletion.
    async fn write_to(&self, repo: &RepoId) -> Result<Transaction<'_, Postgres>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        Ok(tx)
    }

    /// `IssueNotFound` unless `viewer` can see the issue.
    async fn require_issue(&self, repo: &RepoId, number: u64, viewer: IssueViewer) -> Result<()> {
        let found: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM issues
              WHERE repo = $1 AND number = $2 AND ($3 OR visibility = 'public'))",
        )
        .bind(repo.as_str())
        .bind(key(number))
        .bind(viewer == IssueViewer::Team)
        .fetch_one(&self.pool)
        .await
        .map_err(db)?;
        match found {
            true => Ok(()),
            false => Err(PynError::IssueNotFound(number)),
        }
    }
}

#[async_trait]
impl IssueStore for PgMetadataStore {
    async fn create_issue(&self, repo: &RepoId, new: NewIssue) -> Result<Issue> {
        let mut tx = self.write_to(repo).await?;
        let number = next_number(&mut tx, repo, "issue").await?;
        sqlx::query(
            "INSERT INTO issues (repo, number, title, body, type, state, visibility, author, author_account_id,
                 acting_admin, acting_admin_account_id, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, 'open', $6, $7, (SELECT account_id FROM users WHERE id = $7),
                 $8, (SELECT account_id FROM users WHERE id = $8), $9, $9)",
        )
        .bind(repo.as_str())
        .bind(number)
        .bind(&new.title)
        .bind(&new.body)
        .bind(new.issue_type.as_str())
        .bind(new.visibility.as_str())
        .bind(new.author.as_str())
        .bind(new.acting_admin.as_ref().map(UserId::as_str))
        .bind(new.now)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        let number = stored(number, "number")?;
        finish(tx, repo, number, IssueViewer::Team).await
    }

    async fn get_issue(
        &self,
        repo: &RepoId,
        number: u64,
        viewer: IssueViewer,
    ) -> Result<Option<Issue>> {
        let mut conn = self.pool.acquire().await.map_err(db)?;
        load(&mut conn, repo, number, viewer).await
    }

    async fn list_issues(
        &self,
        repo: &RepoId,
        filter: &IssueFilter,
        viewer: IssueViewer,
        before: Option<u64>,
        limit: usize,
    ) -> Result<Vec<Issue>> {
        let searching = filter.search.is_some();
        let mut conn = self.pool.acquire().await.map_err(db)?;
        let mut tx = conn.begin().await.map_err(db)?;
        if searching {
            bound_search(&mut tx).await?;
        }
        let search = SearchSql::new(filter.search.as_ref());
        let SearchSql {
            condition, rank, ..
        } = &search;
        let (at, max) = (search.next_param(), search.next_param() + 1);
        let tail = match &filter.search {
            None => format!(
                "AND (${at}::bigint IS NULL OR i.number < ${at}) ORDER BY i.number DESC LIMIT ${max}"
            ),
            Some(_) => format!(
                "AND ({condition})
                 AND (${at}::bigint IS NULL OR ({rank}, i.number) < (SELECT {rank}, i.number FROM issues i
                      WHERE i.repo = $1 AND i.number = ${at} AND ($2 OR i.visibility = 'public')))
                 ORDER BY {rank} DESC, i.number DESC LIMIT ${max}"
            ),
        };
        let sql = format!("{}{tail}", issue_select!(issue_filter!()));
        let rows = bind_filter!(
            sqlx::query(AssertSqlSafe(sql)),
            repo,
            filter,
            viewer,
            search
        )
        .bind(before.map(key))
        .bind(row_limit(limit))
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| search_error(e, searching))?;
        let mut issues = rows.iter().map(issue_from).collect::<Result<Vec<_>>>()?;
        fill(&mut tx, repo, &mut issues).await?;
        tx.commit().await.map_err(db)?;
        Ok(issues)
    }

    async fn count_issues(
        &self,
        repo: &RepoId,
        filter: &IssueFilter,
        viewer: IssueViewer,
    ) -> Result<u64> {
        let searching = filter.search.is_some();
        let mut conn = self.pool.acquire().await.map_err(db)?;
        let mut tx = conn.begin().await.map_err(db)?;
        if searching {
            bound_search(&mut tx).await?;
        }
        let search = SearchSql::new(filter.search.as_ref());
        let sql = format!(
            "{}AND ({})",
            concat!(
                "SELECT count(*) FROM issues i WHERE i.repo = $1 AND ($2 OR i.visibility = 'public') ",
                issue_filter!()
            ),
            search.condition
        );
        let n: i64 = bind_filter!(
            sqlx::query_scalar(AssertSqlSafe(sql)),
            repo,
            filter,
            viewer,
            search
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| search_error(e, searching))?;
        tx.commit().await.map_err(db)?;
        stored(n, "issues")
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
        let mut tx = self.write_to(repo).await?;
        let old = locked(&mut tx, repo, number, viewer).await?;
        let title = edit.title.filter(|t| t != &old.title);
        let body = edit.body.filter(|b| b != &old.body);
        let issue_type = edit.issue_type.filter(|t| t != &old.issue_type);
        let visibility = edit
            .visibility
            .filter(|v| viewer == IssueViewer::Team && *v != old.visibility);
        if title.is_none() && body.is_none() && issue_type.is_none() && visibility.is_none() {
            return finish(tx, repo, number, viewer).await;
        }
        sqlx::query(
            "UPDATE issues SET title = COALESCE($3, title), body = COALESCE($4, body), type = COALESCE($5, type),
                 visibility = COALESCE($6, visibility), updated_at = $7
             WHERE repo = $1 AND number = $2",
        )
        .bind(repo.as_str())
        .bind(key(number))
        .bind(title.as_deref())
        .bind(body.as_deref())
        .bind(issue_type.as_ref().map(IssueType::as_str))
        .bind(visibility.map(IssueVisibility::as_str))
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        // A change of visibility has an internal side, and its events take that one.
        let seen = match visibility {
            Some(_) => IssueVisibility::Internal,
            None => old.visibility,
        };
        if let Some(to) = title {
            let mut event = Note::new(IssueEventKind::Retitled, seen);
            (event.from, event.to) = (Some(old.title), Some(to));
            note(&mut tx, repo, number, actor, now, event).await?;
        }
        if body.is_some() {
            let author: bool = sqlx::query_scalar(concat!(
                "SELECT EXISTS (SELECT 1 FROM issues i WHERE i.repo = $1 AND i.number = $2 AND ",
                name!("i", "author"),
                " = $3",
                not_retaken!("i.author_account_id", "$3"),
                ")"
            ))
            .bind(repo.as_str())
            .bind(key(number))
            .bind(actor.user.as_str())
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
            if !author || actor.acting_admin.is_some() {
                let event = Note::new(IssueEventKind::BodyEdited, seen);
                note(&mut tx, repo, number, actor, now, event).await?;
            }
        }
        if let Some(to) = issue_type {
            let mut event = Note::new(IssueEventKind::Retyped, seen);
            event.from = Some(old.issue_type.as_str().to_string());
            event.to = Some(to.as_str().to_string());
            note(&mut tx, repo, number, actor, now, event).await?;
        }
        if let Some(to) = visibility {
            let mut event = Note::new(IssueEventKind::VisibilityChanged, seen);
            event.from = Some(old.visibility.as_str().to_string());
            event.to = Some(to.as_str().to_string());
            note(&mut tx, repo, number, actor, now, event).await?;
        }
        finish(tx, repo, number, viewer).await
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
        let mut tx = self.write_to(repo).await?;
        let old = locked(&mut tx, repo, number, viewer).await?;
        let (state, reason) = match change {
            IssueStateChange::Close(r) | IssueStateChange::CloseOwn(r) => {
                (IssueState::Closed, Some(r))
            }
            IssueStateChange::Reopen | IssueStateChange::ReopenOwn => (IssueState::Open, None),
        };
        let own = matches!(
            change,
            IssueStateChange::CloseOwn(_) | IssueStateChange::ReopenOwn
        );
        if own && old.state == IssueState::Closed {
            let closer: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM issues i JOIN users u ON u.account_id = i.closed_by_account_id
                  WHERE i.repo = $1 AND i.number = $2 AND u.id = $3)",
            )
            .bind(repo.as_str())
            .bind(key(number))
            .bind(actor.user.as_str())
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
            if !closer {
                return Err(PynError::Forbidden(Permission::Checkin));
            }
        }
        if old.state == state && (reason.is_none() || old.state_reason == reason) {
            return finish(tx, repo, number, viewer).await;
        }
        let closed = (state == IssueState::Closed).then_some((now, actor.user.as_str()));
        sqlx::query(
            "UPDATE issues SET state = $3, state_reason = $4, closed_at = $5, closed_by = $6,
                 closed_by_account_id = (SELECT account_id FROM users WHERE id = $6), updated_at = $7
             WHERE repo = $1 AND number = $2",
        )
        .bind(repo.as_str())
        .bind(key(number))
        .bind(state.as_str())
        .bind(reason.map(CloseReason::as_str))
        .bind(closed.map(|c| c.0))
        .bind(closed.map(|c| c.1))
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        let kind = match state {
            IssueState::Closed => IssueEventKind::Closed,
            IssueState::Open => IssueEventKind::Reopened,
        };
        let mut event = Note::new(kind, old.visibility);
        event.to = reason.map(|r| r.as_str().to_string());
        note(&mut tx, repo, number, actor, now, event).await?;
        finish(tx, repo, number, viewer).await
    }

    async fn add_issue_comment(
        &self,
        repo: &RepoId,
        number: u64,
        new: NewIssueComment,
        viewer: IssueViewer,
    ) -> Result<IssueComment> {
        let mut tx = self.write_to(repo).await?;
        let issue = locked(&mut tx, repo, number, viewer).await?;
        let visibility = match (issue.visibility, viewer) {
            (IssueVisibility::Internal, _) => IssueVisibility::Internal,
            (_, IssueViewer::Team) => new.visibility,
            (_, IssueViewer::Outsider) => IssueVisibility::Public,
        };
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO issue_comments (repo, number, body, visibility, author, author_account_id, acting_admin,
                 acting_admin_account_id, created_at)
             VALUES ($1, $2, $3, $4, $5, (SELECT account_id FROM users WHERE id = $5),
                 $6, (SELECT account_id FROM users WHERE id = $6), $7)
             RETURNING id",
        )
        .bind(repo.as_str())
        .bind(key(number))
        .bind(&new.body)
        .bind(visibility.as_str())
        .bind(new.author.as_str())
        .bind(new.acting_admin.as_ref().map(UserId::as_str))
        .bind(new.now)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if visibility == IssueVisibility::Public {
            touch(&mut tx, repo, number, new.now).await?;
        }
        tx.commit().await.map_err(db)?;
        Ok(IssueComment {
            id: stored(id, "id")?,
            number,
            author: new.author,
            acting_admin: new.acting_admin,
            body: new.body,
            visibility,
            created_at: new.now,
            edited_at: None,
        })
    }

    async fn get_issue_comment(
        &self,
        repo: &RepoId,
        number: u64,
        id: u64,
        viewer: IssueViewer,
    ) -> Result<Option<IssueComment>> {
        let row = sqlx::query(comment_select!(
            "AND c.id = $3 AND ($4 OR c.visibility = 'public') AND EXISTS (SELECT 1 FROM issues i
                 WHERE i.repo = c.repo AND i.number = c.number AND ($4 OR i.visibility = 'public'))"
        ))
        .bind(repo.as_str())
        .bind(key(number))
        .bind(key(id))
        .bind(viewer == IssueViewer::Team)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(comment_from).transpose()
    }

    async fn list_issue_comments(
        &self,
        repo: &RepoId,
        number: u64,
        viewer: IssueViewer,
        after: Option<u64>,
        limit: usize,
    ) -> Result<Vec<IssueComment>> {
        self.require_issue(repo, number, viewer).await?;
        let rows = sqlx::query(comment_select!(
            "AND ($3 OR c.visibility = 'public') AND c.id > $4 ORDER BY c.id LIMIT $5"
        ))
        .bind(repo.as_str())
        .bind(key(number))
        .bind(viewer == IssueViewer::Team)
        .bind(after.map_or(0, key))
        .bind(row_limit(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(comment_from).collect()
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
        let mut tx = self.write_to(repo).await?;
        locked(&mut tx, repo, number, viewer).await?;
        let visibility: Option<String> = sqlx::query_scalar(
            "UPDATE issue_comments SET body = $4, edited_at = $5
             WHERE repo = $1 AND number = $2 AND id = $3 AND deleted_at IS NULL AND ($6 OR visibility = 'public')
             RETURNING visibility",
        )
        .bind(repo.as_str())
        .bind(key(number))
        .bind(key(id))
        .bind(body)
        .bind(now)
        .bind(viewer == IssueViewer::Team)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let visibility = visibility.ok_or(PynError::IssueCommentNotFound(id))?;
        if IssueVisibility::stored(&visibility) == IssueVisibility::Public {
            touch(&mut tx, repo, number, now).await?;
        }
        let row = sqlx::query(comment_select!("AND c.id = $3"))
            .bind(repo.as_str())
            .bind(key(number))
            .bind(key(id))
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
        let comment = comment_from(&row)?;
        tx.commit().await.map_err(db)?;
        Ok(comment)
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
        let mut tx = self.write_to(repo).await?;
        let issue = locked(&mut tx, repo, number, viewer).await?;
        let visibility: Option<String> = sqlx::query_scalar(
            "UPDATE issue_comments SET body = '', deleted_at = $4
             WHERE repo = $1 AND number = $2 AND id = $3 AND deleted_at IS NULL AND ($5 OR visibility = 'public')
             RETURNING visibility",
        )
        .bind(repo.as_str())
        .bind(key(number))
        .bind(key(id))
        .bind(now)
        .bind(viewer == IssueViewer::Team)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let visibility = visibility.ok_or(PynError::IssueCommentNotFound(id))?;
        let mut event = Note::new(IssueEventKind::CommentDeleted, issue.visibility);
        if IssueVisibility::stored(&visibility) == IssueVisibility::Public {
            touch(&mut tx, repo, number, now).await?;
        } else {
            event.visibility = IssueVisibility::Internal;
        }
        note(&mut tx, repo, number, actor, now, event).await?;
        tx.commit().await.map_err(db)?;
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
        self.require_issue(repo, number, viewer).await?;
        let known: Vec<&str> = IssueEventKind::ALL.iter().map(|k| k.as_str()).collect();
        let rows = sqlx::query(concat!(
            "SELECT e.id, e.number, e.kind, e.visibility, e.at, e.old_value, e.new_value, ",
            name!("e", "actor"),
            " AS actor, ",
            name!("e", "acting_admin"),
            " AS acting_admin, ",
            name!("e", "subject"),
            " AS subject
             FROM issue_events e
             WHERE e.repo = $1 AND e.number = $2 AND ($3 OR e.visibility = 'public') AND e.id > $4
               AND e.kind = ANY($5)
             ORDER BY e.id LIMIT $6"
        ))
        .bind(repo.as_str())
        .bind(key(number))
        .bind(viewer == IssueViewer::Team)
        .bind(after.map_or(0, key))
        .bind(&known)
        .bind(row_limit(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        let mut events = Vec::with_capacity(rows.len());
        for row in &rows {
            let Some(kind) = IssueEventKind::stored(&row.get::<String, _>("kind")) else {
                continue;
            };
            events.push(IssueEvent {
                id: stored(row.get::<i64, _>("id"), "id")?,
                number: stored(row.get::<i64, _>("number"), "number")?,
                kind,
                visibility: IssueVisibility::stored(&row.get::<String, _>("visibility")),
                actor: UserId::new(row.get::<String, _>("actor")),
                acting_admin: person(row, "acting_admin"),
                at: row.get("at"),
                subject: person(row, "subject"),
                from: row.get("old_value"),
                to: row.get("new_value"),
            });
        }
        Ok(events)
    }

    async fn is_issue_author(
        &self,
        repo: &RepoId,
        number: u64,
        comment: Option<u64>,
        user: &UserId,
    ) -> Result<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS (
               SELECT 1 FROM issues i JOIN users u ON u.account_id = i.author_account_id
                WHERE $4::bigint IS NULL AND i.repo = $1 AND i.number = $2 AND u.id = $3
               UNION ALL
               SELECT 1 FROM issue_comments c JOIN users u ON u.account_id = c.author_account_id
                WHERE c.repo = $1 AND c.number = $2 AND c.id = $4 AND u.id = $3)",
        )
        .bind(repo.as_str())
        .bind(key(number))
        .bind(user.as_str())
        .bind(comment.map(key))
        .fetch_one(&self.pool)
        .await
        .map_err(db)
    }

    async fn issue_openers(&self, repo: &RepoId) -> Result<IssueOpeners> {
        let stored: Option<String> =
            sqlx::query_scalar("SELECT openers FROM issue_settings WHERE repo = $1")
                .bind(repo.as_str())
                .fetch_optional(&self.pool)
                .await
                .map_err(db)?;
        Ok(stored.map_or_else(IssueOpeners::default, |s| IssueOpeners::stored(&s)))
    }

    async fn set_issue_openers(&self, repo: &RepoId, openers: IssueOpeners) -> Result<()> {
        let mut tx = self.write_to(repo).await?;
        sqlx::query(
            "INSERT INTO issue_settings (repo, openers) VALUES ($1, $2)
             ON CONFLICT (repo) DO UPDATE SET openers = excluded.openers",
        )
        .bind(repo.as_str())
        .bind(openers.as_str())
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)
    }

    async fn create_label(&self, repo: &RepoId, new: NewLabel) -> Result<Label> {
        let mut tx = self.write_to(repo).await?;
        // One creation at a time, so the count holds.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("repo-labels:{repo}"))
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        let held: i64 = sqlx::query_scalar("SELECT count(*) FROM labels WHERE repo = $1")
            .bind(repo.as_str())
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
        let full = held >= row_limit(REPO_LABELS_MAX);
        let row = sqlx::query(
            "INSERT INTO labels (repo, name, color, description) VALUES ($1, $2, $3, $4)
             RETURNING id, name, color, description",
        )
        .bind(repo.as_str())
        .bind(&new.name)
        .bind(&new.color)
        .bind(&new.description)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| label_error(e, &new.name))?;
        // After the insert, so a taken name is reported as taken.
        if full {
            return Err(too_many("a repository", REPO_LABELS_MAX, "labels"));
        }
        let label = label_from(&row)?;
        tx.commit().await.map_err(db)?;
        Ok(label)
    }

    async fn list_labels(&self, repo: &RepoId) -> Result<Vec<Label>> {
        let rows = sqlx::query(
            "SELECT id, name, color, description FROM labels WHERE repo = $1 ORDER BY lower(name) COLLATE \"C\"",
        )
        .bind(repo.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(label_from).collect()
    }

    async fn edit_label(&self, repo: &RepoId, id: u64, edit: LabelEdit) -> Result<Label> {
        let mut tx = self.write_to(repo).await?;
        let row = sqlx::query(
            "UPDATE labels SET name = COALESCE($3, name), color = COALESCE($4, color),
                 description = COALESCE($5, description)
             WHERE repo = $1 AND id = $2
             RETURNING id, name, color, description",
        )
        .bind(repo.as_str())
        .bind(key(id))
        .bind(edit.name.as_deref())
        .bind(edit.color.as_deref())
        .bind(edit.description.as_deref())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| label_error(e, edit.name.as_deref().unwrap_or_default()))?
        .ok_or(PynError::LabelNotFound(id))?;
        let label = label_from(&row)?;
        tx.commit().await.map_err(db)?;
        Ok(label)
    }

    async fn delete_label(&self, repo: &RepoId, id: u64) -> Result<()> {
        let mut tx = self.write_to(repo).await?;
        let gone = sqlx::query("DELETE FROM labels WHERE repo = $1 AND id = $2")
            .bind(repo.as_str())
            .bind(key(id))
            .execute(&mut *tx)
            .await
            .map_err(db)?
            .rows_affected();
        if gone == 0 {
            return Err(PynError::LabelNotFound(id));
        }
        tx.commit().await.map_err(db)?;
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
        let mut tx = self.write_to(repo).await?;
        let issue = locked(&mut tx, repo, number, viewer).await?;
        // Held, so the label is not deleted before the item row names it.
        let name: String =
            sqlx::query_scalar("SELECT name FROM labels WHERE repo = $1 AND id = $2 FOR KEY SHARE")
                .bind(repo.as_str())
                .bind(key(label))
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?
                .ok_or(PynError::LabelNotFound(label))?;
        let sql = match on {
            true => {
                "INSERT INTO item_labels (repo, kind, number, label_id) VALUES ($1, 'issue', $2, $3) ON CONFLICT DO NOTHING"
            }
            false => {
                "DELETE FROM item_labels WHERE repo = $1 AND kind = 'issue' AND number = $2 AND label_id = $3"
            }
        };
        let changed = sqlx::query(sql)
            .bind(repo.as_str())
            .bind(key(number))
            .bind(key(label))
            .execute(&mut *tx)
            .await
            .map_err(db)?
            .rows_affected();
        if on && changed > 0 && issue.labels.len() >= ISSUE_LABELS_MAX {
            return Err(too_many("an issue", ISSUE_LABELS_MAX, "labels"));
        }
        if changed > 0 {
            let kind = if on {
                IssueEventKind::Labeled
            } else {
                IssueEventKind::Unlabeled
            };
            let mut event = Note::new(kind, issue.visibility);
            *(if on { &mut event.to } else { &mut event.from }) = Some(name);
            touch(&mut tx, repo, number, now).await?;
            note(&mut tx, repo, number, actor, now, event).await?;
        }
        finish(tx, repo, number, viewer).await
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
        let mut tx = self.write_to(repo).await?;
        let mut issue = locked(&mut tx, repo, number, viewer).await?;
        if on {
            // A deleted account's assignment gives way to the account that has since taken its name.
            let stale = sqlx::query(
                "DELETE FROM item_assignees WHERE repo = $1 AND kind = 'issue' AND number = $2 AND name = $3
                   AND account_id IS NULL AND EXISTS (SELECT 1 FROM users WHERE id = $3)",
            )
            .bind(repo.as_str())
            .bind(key(number))
            .bind(assignee.as_str())
            .execute(&mut *tx)
            .await
            .map_err(db)?
            .rows_affected();
            if stale > 0 {
                fill(&mut tx, repo, std::slice::from_mut(&mut issue)).await?;
            }
        }
        if issue.assignees.contains(assignee) == on {
            return finish(tx, repo, number, viewer).await;
        }
        if on && issue.assignees.len() >= ISSUE_ASSIGNEES_MAX {
            return Err(too_many("an issue", ISSUE_ASSIGNEES_MAX, "assignees"));
        }
        let sql = match on {
            true => {
                "INSERT INTO item_assignees (repo, kind, number, name, account_id)
                 VALUES ($1, 'issue', $2, $3, (SELECT account_id FROM users WHERE id = $3))
                 RETURNING account_id"
            }
            false => concat!(
                "DELETE FROM item_assignees a WHERE a.repo = $1 AND a.kind = 'issue' AND a.number = $2 AND ",
                assignee_name!(),
                " = $3 RETURNING a.account_id"
            ),
        };
        let account: Option<String> = sqlx::query_scalar(sql)
            .bind(repo.as_str())
            .bind(key(number))
            .bind(assignee.as_str())
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
        let kind = if on {
            IssueEventKind::Assigned
        } else {
            IssueEventKind::Unassigned
        };
        let mut event = Note::new(kind, issue.visibility);
        event.subject = Some((assignee.to_string(), account));
        touch(&mut tx, repo, number, now).await?;
        note(&mut tx, repo, number, actor, now, event).await?;
        finish(tx, repo, number, viewer).await
    }

    async fn create_milestone(&self, repo: &RepoId, new: NewMilestone) -> Result<Milestone> {
        let mut tx = self.write_to(repo).await?;
        // Holds the sequence, so one creation at a time and the count holds.
        let number = next_number(&mut tx, repo, "milestone").await?;
        let held: i64 = sqlx::query_scalar("SELECT count(*) FROM milestones WHERE repo = $1")
            .bind(repo.as_str())
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
        sqlx::query(
            "INSERT INTO milestones (repo, number, title, description, due_on, state, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, 'open', $6, $6)",
        )
        .bind(repo.as_str())
        .bind(number)
        .bind(&new.title)
        .bind(&new.description)
        .bind(new.due_on)
        .bind(new.now)
        .execute(&mut *tx)
        .await
        .map_err(|e| milestone_error(e, &new.title))?;
        // After the insert, so a taken title is reported as taken.
        if held >= row_limit(REPO_MILESTONES_MAX) {
            return Err(too_many("a repository", REPO_MILESTONES_MAX, "milestones"));
        }
        let number = stored(number, "number")?;
        let made = load_milestone(&mut tx, repo, number, IssueViewer::Team).await?;
        tx.commit().await.map_err(db)?;
        Ok(made)
    }

    async fn get_milestone(
        &self,
        repo: &RepoId,
        number: u64,
        viewer: IssueViewer,
    ) -> Result<Milestone> {
        let mut conn = self.pool.acquire().await.map_err(db)?;
        load_milestone(&mut conn, repo, number, viewer).await
    }

    async fn list_milestones(
        &self,
        repo: &RepoId,
        state: Option<IssueState>,
        viewer: IssueViewer,
        after: Option<MilestoneCursor>,
        limit: usize,
    ) -> Result<Vec<Milestone>> {
        let rows = sqlx::query(milestone_select!(
            "AND ($3::text IS NULL OR m.state = $3)
             AND ($4::bigint IS NULL OR CASE WHEN $5::date IS NULL THEN m.due_on IS NULL AND m.number > $4
                  ELSE m.due_on IS NULL OR (m.due_on, m.number) > ($5, $4) END)
             GROUP BY m.repo, m.number
             ORDER BY m.due_on NULLS LAST, m.number
             LIMIT $6"
        ))
        .bind(repo.as_str())
        .bind(viewer == IssueViewer::Team)
        .bind(state.map(IssueState::as_str))
        .bind(after.map(|a| key(a.number)))
        .bind(after.and_then(|a| a.due_on))
        .bind(row_limit(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(milestone_from).collect()
    }

    async fn count_milestones(&self, repo: &RepoId, state: Option<IssueState>) -> Result<u64> {
        let held: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM milestones WHERE repo = $1 AND ($2::text IS NULL OR state = $2)",
        )
        .bind(repo.as_str())
        .bind(state.map(IssueState::as_str))
        .fetch_one(&self.pool)
        .await
        .map_err(db)?;
        stored(held, "count")
    }

    async fn edit_milestone(
        &self,
        repo: &RepoId,
        number: u64,
        edit: MilestoneEdit,
        now: DateTime<Utc>,
        viewer: IssueViewer,
    ) -> Result<(Milestone, Milestone)> {
        let mut tx = self.write_to(repo).await?;
        sqlx::query("SELECT 1 FROM milestones WHERE repo = $1 AND number = $2 FOR NO KEY UPDATE")
            .bind(repo.as_str())
            .bind(key(number))
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
        let old = load_milestone(&mut tx, repo, number, viewer).await?;
        let title = edit.title.unwrap_or_else(|| old.title.clone());
        let description = edit.description.unwrap_or_else(|| old.description.clone());
        let due_on = edit.due_on.unwrap_or(old.due_on);
        let state = edit.state.unwrap_or(old.state);
        if (&title, &description, due_on, state)
            == (&old.title, &old.description, old.due_on, old.state)
        {
            return Ok((old.clone(), old));
        }
        let closed_at = match state {
            _ if state == old.state => old.closed_at,
            IssueState::Closed => Some(now),
            IssueState::Open => None,
        };
        sqlx::query(
            "UPDATE milestones SET title = $3, description = $4, due_on = $5, state = $6, closed_at = $7,
                 updated_at = $8
             WHERE repo = $1 AND number = $2",
        )
        .bind(repo.as_str())
        .bind(key(number))
        .bind(&title)
        .bind(&description)
        .bind(due_on)
        .bind(state.as_str())
        .bind(closed_at)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| milestone_error(e, &title))?;
        let after = load_milestone(&mut tx, repo, number, viewer).await?;
        tx.commit().await.map_err(db)?;
        Ok((old, after))
    }

    async fn delete_milestone(&self, repo: &RepoId, number: u64) -> Result<()> {
        let mut tx = self.write_to(repo).await?;
        let gone = sqlx::query("DELETE FROM milestones WHERE repo = $1 AND number = $2")
            .bind(repo.as_str())
            .bind(key(number))
            .execute(&mut *tx)
            .await
            .map_err(db)?
            .rows_affected();
        if gone == 0 {
            return Err(PynError::MilestoneNotFound(number));
        }
        tx.commit().await.map_err(db)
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
        let mut tx = self.write_to(repo).await?;
        let issue = locked(&mut tx, repo, number, viewer).await?;
        // Held, so the milestone is not deleted before the item row names it.
        let title: Option<String> = match milestone {
            Some(m) => Some(
                sqlx::query_scalar(
                    "SELECT title FROM milestones WHERE repo = $1 AND number = $2 FOR KEY SHARE",
                )
                .bind(repo.as_str())
                .bind(key(m))
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?
                .ok_or(PynError::MilestoneNotFound(m))?,
            ),
            None => None,
        };
        if issue.milestone.as_ref().map(|m| m.number) == milestone {
            return finish(tx, repo, number, viewer).await;
        }
        let change = match milestone {
            Some(_) => {
                "INSERT INTO item_milestones (repo, kind, number, milestone) VALUES ($1, 'issue', $2, $3)
                 ON CONFLICT (repo, kind, number) DO UPDATE SET milestone = excluded.milestone"
            }
            None => {
                "DELETE FROM item_milestones WHERE repo = $1 AND kind = 'issue' AND number = $2
                   AND $3::bigint IS NULL"
            }
        };
        sqlx::query(change)
            .bind(repo.as_str())
            .bind(key(number))
            .bind(milestone.map(key))
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        touch(&mut tx, repo, number, now).await?;
        if let Some(old) = issue.milestone {
            let mut event = Note::new(IssueEventKind::Demilestoned, issue.visibility);
            event.from = Some(old.title);
            note(&mut tx, repo, number, actor, now, event).await?;
        }
        if let Some(title) = title {
            let mut event = Note::new(IssueEventKind::Milestoned, issue.visibility);
            event.to = Some(title);
            note(&mut tx, repo, number, actor, now, event).await?;
        }
        finish(tx, repo, number, viewer).await
    }
}
