//! Agent tokens and their locks: whether a token still works inside a write's transaction, and the release of its locks
//! when it stops working.

use chrono::{DateTime, Utc};
use pyn_core::{
    AccountId, AgentRelease, AgentReleaseBuilder, AuditScope, Claimant, EventDraft, NewAuditEvent,
    RepoId, Result, UserId,
};
use sqlx::{PgConnection, Postgres, Row, Transaction};

use crate::num::stored;
use crate::{PgMetadataStore, db, lock_from};

/// Whose agent tokens stopped working.
pub(crate) enum Ended<'a> {
    Token(&'a str),
    Account(&'a UserId),
    All,
    /// The agents working in the repositories an organization owns.
    Org(&'a UserId),
    /// Any that no longer work, whatever ended them.
    Orphaned,
}

/// `AgentTokensBlocked` when the repository's organization turned agent tokens off, else `Unauthenticated` for an agent token that has ended. The row locks, the account's before the token's, hold off every
/// way of ending it until `tx` is done, so its locks are released after what `tx` wrote or `tx` is refused.
pub(crate) async fn agent_works(
    tx: &mut PgConnection,
    repo: &RepoId,
    who: &Claimant,
    now: Option<DateTime<Utc>>,
) -> Result<()> {
    let Some(agent) = who.agent_id() else {
        return Ok(());
    };
    // Always taken, so a setting changed after this check waits for this transaction.
    sqlx::query(
        "SELECT 1 FROM users u JOIN repositories r ON r.owner = u.id
         WHERE r.id = $1 AND u.kind = 'org' FOR SHARE OF u",
    )
    .bind(repo.as_str())
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let blocked = sqlx::query(
        "SELECT s.org FROM org_settings s JOIN repositories r ON r.owner = s.org
         WHERE r.id = $1 AND NOT s.agent_tokens",
    )
    .bind(repo.as_str())
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    if let Some(row) = blocked {
        return Err(pyn_core::PynError::AgentTokensBlocked(UserId::new(
            row.get::<String, _>("org"),
        )));
    }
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

/// Locks every row of `locks` of the account by repository and path bytewise, ahead of a change of the account that
/// reaches them through their key in no order. Its tokens come first, as whatever ends one locks it before its locks; they
/// are not ordered, as no other statement that takes several orders them.
pub(crate) async fn hold_account_locks(
    tx: &mut Transaction<'_, Postgres>,
    user: &UserId,
) -> Result<()> {
    for sql in [
        "SELECT 1 FROM tokens WHERE user_id = $1 FOR UPDATE",
        "SELECT 1 FROM locks WHERE owner = $1 ORDER BY repo COLLATE \"C\", path COLLATE \"C\" FOR UPDATE",
    ] {
        sqlx::query(sql)
            .bind(user.as_str())
            .execute(&mut **tx)
            .await
            .map_err(db)?;
    }
    Ok(())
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
            Ended::Org(org) => ("org", org.as_str()),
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
                         WHEN 'org' THEN l.repo IN (SELECT id FROM repositories WHERE owner = $2)
                         ELSE NOT EXISTS (
                             SELECT 1 FROM tokens t JOIN users u ON u.id = t.user_id
                             WHERE t.id = l.agent AND t.revoked_at IS NULL AND u.disabled_at IS NULL
                               AND (t.expires_at IS NULL OR t.expires_at > COALESCE($3, clock_timestamp())))
                       END
                 ORDER BY repo COLLATE \"C\", path COLLATE \"C\" FOR UPDATE OF l)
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
        let mut entries: Vec<(RepoId, NewAuditEvent)> = Vec::new();
        for (repo_id, lock, row) in &released {
            let repo: Option<String> = row.get("repo_name");
            let owner: Option<String> = row.get("repo_owner");
            let owner_id: Option<String> = row.get("owner_id");
            if let (Some(build), Some(repo), Some(owner), Some(owner_id)) =
                (agents, repo, owner, owner_id)
            {
                let made = build(AgentRelease {
                    lock,
                    repo_id,
                    repo: &repo,
                    owner: &UserId::new(owner),
                    owner_id: &AccountId::new(owner_id),
                })?;
                drafts.push(made.event);
                entries.extend(made.audit.map(|e| (repo_id.clone(), e)));
            }
        }
        self.queue_events(tx, &drafts).await?;
        for (repo, entry) in entries {
            crate::audit::append(tx, &AuditScope::Repo(repo), vec![entry]).await?;
        }
        stored(i64::try_from(released.len()).unwrap_or(i64::MAX), "locks")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use pyn_core::{AccessStore, AgentAccess, MetadataStore, OrgSettings, TokenRecord, fixtures};
    use std::sync::Arc;

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn a_setting_changed_after_an_agents_check_waits_for_its_write() {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = Arc::new(
            PgMetadataStore::connect_in_scratch_schema(&url)
                .await
                .unwrap(),
        );
        let t0 = Utc::now();
        let (alice, org) = (UserId::new("alice"), UserId::new("acme"));
        store.create_user(&alice, t0).await.unwrap();
        store.create_org(&org, &alice, t0).await.unwrap();
        let repo = pyn_core::RepoRecord {
            id: RepoId::new("r-lab"),
            owner: org.clone(),
            name: "lab".into(),
            visibility: pyn_core::Visibility::Private,
            settings: pyn_core::RepoSettings::default(),
            storage_cap: None,
            object_format: Default::default(),
            initial_policy: None,
            import_policy: None,
            created_at: t0,
            about: Default::default(),
            fork_of: None,
            restriction: None,
        };
        store.create_repo(repo.clone()).await.unwrap();
        let token = TokenRecord {
            agent: Some(AgentAccess::Granted),
            expires_at: Some(t0 + Duration::days(1)),
            ..fixtures::token_record("aaaaaaaaaaaa", "alice", &[], vec![repo.id.clone()], t0)
        };
        store.create_token(token.clone()).await.unwrap();
        let agent = Claimant::new(&alice, token.agent_view(), false);

        let mut writer = store.pool().begin().await.unwrap();
        agent_works(&mut writer, &repo.id, &agent, None)
            .await
            .unwrap();
        let off = OrgSettings {
            agent_tokens: false,
            ..OrgSettings::default()
        };
        let changer = {
            let (store, org) = (store.clone(), org.clone());
            tokio::spawn(async move {
                store
                    .set_org_settings(&org, off.into(), Utc::now(), None)
                    .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!changer.is_finished(), "the change waits for the writer");
        writer.commit().await.unwrap();
        changer.await.unwrap().unwrap();

        let mut later = store.pool().begin().await.unwrap();
        let err = agent_works(&mut later, &repo.id, &agent, None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, pyn_core::PynError::AgentTokensBlocked(_)),
            "{err}"
        );
        drop(later);

        let on = OrgSettings::default();
        store
            .set_org_settings(&org, on.into(), Utc::now(), None)
            .await
            .unwrap();
        let mut change = store.pool().begin().await.unwrap();
        sqlx::query("SELECT 1 FROM users WHERE id = 'acme' FOR UPDATE")
            .fetch_one(&mut *change)
            .await
            .unwrap();
        sqlx::query("UPDATE org_settings SET agent_tokens = false WHERE org = 'acme'")
            .execute(&mut *change)
            .await
            .unwrap();
        let waiting = {
            let (store, id) = (store.clone(), repo.id.clone());
            tokio::spawn(async move {
                let mut tx = store.pool().begin().await.unwrap();
                agent_works(&mut tx, &id, &agent, None).await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!waiting.is_finished(), "the writer waits for the change");
        change.commit().await.unwrap();
        let err = waiting.await.unwrap().unwrap_err();
        assert!(
            matches!(err, pyn_core::PynError::AgentTokensBlocked(_)),
            "{err}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn a_change_that_leaves_agents_out_keeps_what_another_just_set() {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = Arc::new(
            PgMetadataStore::connect_in_scratch_schema(&url)
                .await
                .unwrap(),
        );
        let t0 = Utc::now();
        let (alice, org) = (UserId::new("alice"), UserId::new("acme"));
        store.create_user(&alice, t0).await.unwrap();
        store.create_org(&org, &alice, t0).await.unwrap();

        let mut other = store.pool().begin().await.unwrap();
        sqlx::query("SELECT 1 FROM users WHERE id = 'acme' FOR UPDATE")
            .fetch_optional(&mut *other)
            .await
            .unwrap();
        let leaves_out = pyn_core::OrgSettingsChange {
            exclusive_read_only: Some(true),
            base_role: None,
            agent_tokens: None,
        };
        let change = {
            let (store, org) = (store.clone(), org.clone());
            tokio::spawn(async move { store.set_org_settings(&org, leaves_out, t0, None).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        sqlx::query("INSERT INTO org_settings (org, agent_tokens) VALUES ('acme', false)")
            .execute(&mut *other)
            .await
            .unwrap();
        other.commit().await.unwrap();
        let (old, new) = change.await.unwrap().unwrap();
        assert!(!old.agent_tokens && !new.agent_tokens, "{old:?} {new:?}");
        assert!(!store.org_settings(&org).await.unwrap().agent_tokens);
    }
}
