//! Agent tokens and their locks: whether a token still works inside a write's transaction, and the release of its locks
//! when it stops working.

use chrono::{DateTime, Utc};
use pyn_core::{
    AccountId, AgentRelease, AgentReleaseBuilder, Claimant, EventDraft, RepoId, Result, UserId,
};
use sqlx::{PgConnection, Postgres, Row, Transaction};

use crate::num::stored;
use crate::{PgMetadataStore, db, lock_from};

/// Whose agent tokens stopped working.
pub(crate) enum Ended<'a> {
    Token(&'a str),
    Account(&'a UserId),
    All,
    /// Any that no longer work, whatever ended them.
    Orphaned,
}

/// `Unauthenticated` for an agent token that has ended. The row locks, the account's before the token's, hold off every
/// way of ending it until `tx` is done, so its locks are released after what `tx` wrote or `tx` is refused.
pub(crate) async fn agent_works(
    tx: &mut PgConnection,
    who: &Claimant,
    now: Option<DateTime<Utc>>,
) -> Result<()> {
    let Some(agent) = who.agent_id() else {
        return Ok(());
    };
    let account = sqlx::query(
        "SELECT 1 FROM users WHERE id = (SELECT user_id FROM tokens WHERE id = $1) AND disabled_at IS NULL FOR SHARE",
    )
    .bind(&agent.0)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let token = sqlx::query(
        "SELECT 1 FROM tokens WHERE id = $1 AND agent_access IS NOT NULL AND revoked_at IS NULL
           AND (expires_at IS NULL OR expires_at > COALESCE($2, clock_timestamp())) FOR SHARE",
    )
    .bind(&agent.0)
    .bind(now)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    match (account, token) {
        (Some(_), Some(_)) => Ok(()),
        _ => Err(pyn_core::holder::agent_ended()),
    }
}

impl PgMetadataStore {
    /// Releases the live locks of the agent tokens `ended` names, queueing the event of each that `agents` builds, and
    /// returns how many. `tx` holds the row lock of what ends (token or account), so no write of theirs is in flight.
    pub(crate) async fn release_agent_locks(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        ended: Ended<'_>,
        now: DateTime<Utc>,
        agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<u64> {
        let (which, named) = match ended {
            Ended::Token(id) => ("token", id),
            Ended::Account(user) => ("account", user.as_str()),
            Ended::All => ("all", ""),
            Ended::Orphaned => ("orphaned", ""),
        };
        let rows = sqlx::query(
            "WITH ended AS MATERIALIZED (
                 SELECT repo, path FROM locks l
                 WHERE l.agent IS NOT NULL AND l.expires_at > COALESCE($3, clock_timestamp())
                   AND CASE $1
                         WHEN 'token' THEN l.agent = $2
                         WHEN 'account' THEN l.agent IN (SELECT id FROM tokens WHERE user_id = $2)
                         WHEN 'all' THEN true
                         ELSE NOT EXISTS (
                             SELECT 1 FROM tokens t JOIN users u ON u.id = t.user_id
                             WHERE t.id = l.agent AND t.revoked_at IS NULL AND u.disabled_at IS NULL
                               AND (t.expires_at IS NULL OR t.expires_at > COALESCE($3, clock_timestamp())))
                       END
                 ORDER BY repo, path FOR UPDATE OF l)
             DELETE FROM locks l USING ended e WHERE l.repo = e.repo AND l.path = e.path
             RETURNING l.repo, l.path, l.owner, l.acquired_at, l.expires_at, l.agent, l.agent_name,
                 (SELECT name FROM repositories r WHERE r.id = l.repo) AS repo_name,
                 (SELECT owner FROM repositories r WHERE r.id = l.repo) AS repo_owner,
                 (SELECT u.account_id FROM repositories r JOIN users u ON u.id = r.owner WHERE r.id = l.repo) AS owner_id",
        )
        .bind(which)
        .bind(named)
        .bind(self.bound_now(now))
        .fetch_all(&mut **tx)
        .await
        .map_err(db)?;
        let mut released = Vec::with_capacity(rows.len());
        for row in &rows {
            released.push((
                RepoId::new(row.get::<String, _>("repo")),
                lock_from(row)?,
                row,
            ));
        }
        released.sort_by(|a, b| (&a.0, &a.1.path).cmp(&(&b.0, &b.1.path)));
        let mut drafts: Vec<EventDraft> = Vec::new();
        for (repo_id, lock, row) in &released {
            let repo: Option<String> = row.get("repo_name");
            let owner: Option<String> = row.get("repo_owner");
            let owner_id: Option<String> = row.get("owner_id");
            if let (Some(build), Some(repo), Some(owner), Some(owner_id)) =
                (agents, repo, owner, owner_id)
            {
                drafts.push(build(AgentRelease {
                    lock,
                    repo_id,
                    repo: &repo,
                    owner: &UserId::new(owner),
                    owner_id: &AccountId::new(owner_id),
                })?);
            }
        }
        self.queue_events(tx, &drafts).await?;
        stored(i64::try_from(released.len()).unwrap_or(i64::MAX), "locks")
    }
}
