//! Administrator access sessions (decision #1024): an administrator acts as one account for at most an hour.
//! Start, end and each route reached are recorded in the server audit log and in the account's security log.

use super::*;
use crate::access_session::{
    ACCESS_SESSION_MAX_ROUTES, ACCESS_SESSION_NOTES_CHARS, session_length,
};

impl AccessService {
    /// Starts a session as `user`, bound to the administrator's web session `cookie`; `other` needs notes. Also
    /// returns the seconds that web session has left, the longest the credential cookie is worth keeping.
    pub async fn start_access_session(
        &self,
        actor: &Identity,
        cookie: Option<&str>,
        user: &UserId,
        reason: &str,
        notes: Option<&str>,
    ) -> Result<(AccessSessionRecord, String, i64)> {
        self.require_server_admin(actor).await?;
        let web = match (&actor.credential, cookie) {
            (Credential::Session, Some(cookie)) => self.find_session(cookie).await?,
            _ => None,
        };
        let web = web
            .filter(|s| s.user == actor.user)
            .ok_or(PynError::WebSessionRequired)?;
        let reason: AccessSessionReason = reason.parse()?;
        let notes = notes.map(str::trim).filter(|n| !n.is_empty());
        if reason == AccessSessionReason::Other && notes.is_none() {
            return Err(PynError::InvalidRequest(
                "the reason \"other\" needs notes".into(),
            ));
        }
        if notes.is_some_and(|n| n.chars().count() > ACCESS_SESSION_NOTES_CHARS) {
            return Err(PynError::InvalidRequest(format!(
                "notes are at most {ACCESS_SESSION_NOTES_CHARS} characters"
            )));
        }
        let admin = self.existing_account(&actor.user).await?;
        if &actor.user == user {
            return Err(PynError::InvalidRequest(
                "an access session acts as another account".into(),
            ));
        }
        let target = self.existing_account(user).await?;
        self.require_active(user).await?;
        let now = self.clock.now();
        let (id, full, secret_hash) = session_credential::generate()?;
        let record = AccessSessionRecord {
            id,
            secret_hash,
            admin_session: web.id_hash,
            admin_id: admin.id,
            admin: admin.user.clone(),
            account_id: target.id.clone(),
            user: target.user.clone(),
            reason,
            notes: notes.map(str::to_string),
            started_at: now,
            expires_at: now + session_length(),
            ended_at: None,
            end: None,
        };
        self.store.create_access_session(record.clone()).await?;
        let mut detail = format!(
            "{} started access session {} as {}: {reason}",
            record.admin, record.id, record.user
        );
        if let Some(n) = &record.notes {
            detail.push_str(&format!(" ({})", crate::audit::brief(n)));
        }
        let detail = AuditDetail::from(detail).time("expires_at", record.expires_at);
        self.record_session_event(&record, AuditAction::AccessSessionStarted, detail)
            .await?;
        let cookie_secs = (web.expires_at - now).num_seconds().max(0);
        Ok((record, full, cookie_secs))
    }

    /// Ends the session whose credential is presented, from the browser holding it; unknown or over changes nothing.
    pub async fn leave_access_session(&self, raw: &str) -> Result<()> {
        let Some(record) = self.access_session_of(raw).await? else {
            return Ok(());
        };
        self.finish_expired_access_sessions().await?;
        if self
            .store
            .end_access_session(&record.id, self.clock.now(), AccessSessionEnd::Ended)
            .await?
        {
            self.record_session_end(&record, AccessSessionEnd::Ended, "")
                .await?;
        }
        Ok(())
    }

    /// The stored session a credential string names, if its secret is right.
    async fn access_session_of(&self, raw: &str) -> Result<Option<AccessSessionRecord>> {
        let Some((id, secret)) = session_credential::parse(raw) else {
            return Ok(None);
        };
        let presented = token::hash_secret(secret);
        let record = self.store.get_access_session(&id).await?;
        // Same hashing and comparison work whether or not the id exists.
        let stored = record
            .as_ref()
            .map_or(presented.as_str(), |r| &r.secret_hash);
        let matches = token::hashes_match(stored, &presented);
        Ok(record.filter(|_| matches))
    }

    /// Ends a session now. Any server administrator may; ending one that already stopped changes nothing.
    pub async fn end_access_session(
        &self,
        actor: &Identity,
        id: &TokenId,
    ) -> Result<AccessSessionView> {
        self.require_server_admin(actor).await?;
        self.finish_expired_access_sessions().await?;
        let record = self.session_record(id).await?;
        let now = self.clock.now();
        if self
            .store
            .end_access_session(id, now, AccessSessionEnd::Ended)
            .await?
        {
            let by = if actor.user == record.admin {
                String::new()
            } else {
                format!(" by {}", actor.user)
            };
            self.record_session_end(&record, AccessSessionEnd::Ended, &by)
                .await?;
        }
        let record = self.session_record(id).await?;
        let mut views = self.views(vec![record]).await?;
        Ok(views.remove(0))
    }

    /// Sessions, newest first, optionally only those on `user`. Server administrators only.
    pub async fn list_access_sessions(
        &self,
        actor: &Identity,
        user: Option<&UserId>,
        limit: usize,
    ) -> Result<Vec<AccessSessionView>> {
        self.require_server_admin(actor).await?;
        self.finish_expired_access_sessions().await?;
        let account = match user {
            Some(u) => Some(self.existing_account(u).await?.id),
            None => None,
        };
        self.views(
            self.store
                .list_access_sessions(account.as_ref(), limit)
                .await?,
        )
        .await
    }

    /// The signed-in account's own sessions, newest first. There is nothing to turn off or dismiss: this is the
    /// notification, and it lists every session on the account.
    pub async fn my_access_sessions(
        &self,
        actor: &Identity,
        limit: usize,
    ) -> Result<Vec<AccessSessionView>> {
        actor.require_full_scope()?;
        self.finish_expired_access_sessions().await?;
        let account = self.existing_account(&actor.user).await?;
        self.views(
            self.store
                .list_access_sessions(Some(&account.id), limit)
                .await?,
        )
        .await
    }

    /// One step of checking the hashes and links of the signed-in account's security log.
    pub async fn verify_my_audit(
        &self,
        actor: &Identity,
        cursor: Option<&str>,
        budget: usize,
    ) -> Result<VerifyReport> {
        actor.require_full_scope()?;
        self.limit_verify(actor).await?;
        let account = self.existing_account(&actor.user).await?;
        self.verify_log(
            &AuditScope::Account(account.id),
            LogStart::Whole,
            cursor,
            budget,
        )
        .await
    }

    async fn views(&self, records: Vec<AccessSessionRecord>) -> Result<Vec<AccessSessionView>> {
        let mut views = Vec::with_capacity(records.len());
        for record in records {
            let reached = self.store.access_session_reach(&record.id).await?;
            let state = match record.end {
                Some(end) => end.as_str(),
                None if record.is_active(self.clock.now()) => "active",
                None => "expired",
            };
            views.push(AccessSessionView {
                record,
                reached,
                state,
            });
        }
        Ok(views)
    }

    async fn session_record(&self, id: &TokenId) -> Result<AccessSessionRecord> {
        self.store
            .get_access_session(id)
            .await?
            .ok_or_else(|| PynError::AccessSessionNotFound(id.to_string()))
    }

    /// Records, once each, the end of every session whose hour ran out (stamped with its expiry) or whose
    /// administrator's web session is gone.
    pub async fn finish_expired_access_sessions(&self) -> Result<usize> {
        let now = self.clock.now();
        let expired = self.store.expire_access_sessions(now).await?;
        for record in &expired {
            self.record_session_end(record, AccessSessionEnd::Expired, "")
                .await?;
        }
        let mut finished = expired.len();
        for record in self.store.open_access_sessions().await? {
            let web = self.store.get_session(&record.admin_session).await?;
            if web.is_some_and(|s| s.is_live(now)) {
                continue;
            }
            if self
                .store
                .end_access_session(&record.id, now, AccessSessionEnd::Ended)
                .await?
            {
                let why = " (the administrator's web session ended)";
                self.record_session_end(&record, AccessSessionEnd::Ended, why)
                    .await?;
                finished += 1;
            }
        }
        Ok(finished)
    }

    /// Names the account a browser acts as: its session cookie must be the live web session the credential is bound
    /// to. Over, unknown or out of its administrator's hands is `access_session_ended`.
    pub async fn authenticate_access_session(&self, raw: &str, cookie: &str) -> Result<Identity> {
        let (admin_who, web) = self.authenticate_session(cookie).await?;
        let record = self
            .access_session_of(raw)
            .await?
            .filter(|r| r.admin_session == web.id_hash)
            .ok_or(PynError::AccessSessionEnded)?;
        if record.ended_at.is_some() {
            return Err(PynError::AccessSessionEnded);
        }
        if record.expires_at <= self.clock.now() {
            self.finish_expired_access_sessions().await?;
            return Err(PynError::AccessSessionEnded);
        }
        let admin = self.store.account_by_id(&record.admin_id).await?;
        if !admin.is_some_and(|a| {
            a.user == admin_who.user && a.is_admin && a.status() == AccountStatus::Active
        }) {
            return Err(PynError::AccessSessionEnded);
        }
        let account = self
            .store
            .account_by_id(&record.account_id)
            .await?
            .ok_or(PynError::AccessSessionEnded)?;
        self.require_active(&account.user).await?;
        Ok(Identity {
            user: account.user,
            credential: Credential::AccessSession(record),
        })
    }

    /// Counts a request of the session; only the first call to each route (or refusal) is written to the logs.
    pub async fn note_access_session_reach(
        &self,
        who: &Identity,
        method: &str,
        route: &str,
        target: &str,
        refused: bool,
    ) -> Result<()> {
        let Credential::AccessSession(record) = &who.credential else {
            return Ok(());
        };
        let at = self.clock.now();
        let reach = AccessSessionReach {
            method: method.to_string(),
            route: route.to_string(),
            target: target.to_string(),
            refused,
            count: 1,
            first_at: at,
            last_at: at,
        };
        let first = self
            .store
            .note_access_session_reach(&record.id, reach, ACCESS_SESSION_MAX_ROUTES)
            .await?;
        let detail = match first {
            ReachNote::Again => return Ok(()),
            ReachNote::Overflowed => format!(
                "session {}: more than {ACCESS_SESSION_MAX_ROUTES} routes, the rest are counted, not listed",
                record.id
            ),
            ReachNote::First => {
                let outcome = if refused { "refused" } else { "reached" };
                let on = if target.is_empty() {
                    String::new()
                } else {
                    format!(" on {target}")
                };
                format!("session {} {outcome}: {method} {route}{on}", record.id)
            }
        };
        self.record_session_event(record, AuditAction::AccessSessionReached, detail)
            .await
    }

    /// Ends every running session, `by` named in its record, and records those whose hour had run out as expired.
    /// One that fails is logged and the rest still end. Returns how many were still running.
    pub(super) async fn end_all_access_sessions(&self, by: &UserId) -> Result<u64> {
        let now = self.clock.now();
        let by = format!(" by {by}");
        let mut ended = 0;
        for record in self.store.open_access_sessions().await? {
            let (end, at, by) = if record.expires_at <= now {
                (AccessSessionEnd::Expired, record.expires_at, "")
            } else {
                (AccessSessionEnd::Ended, now, by.as_str())
            };
            let one = async {
                if !self.store.end_access_session(&record.id, at, end).await? {
                    return Result::<u64>::Ok(0);
                }
                self.record_session_end(&record, end, by).await?;
                Result::<u64>::Ok(u64::from(end == AccessSessionEnd::Ended))
            };
            match one.await {
                Ok(n) => ended += n,
                Err(error) => {
                    tracing::warn!(%error, session = %record.id, "could not end an access session");
                }
            }
        }
        Ok(ended)
    }

    async fn record_session_end(
        &self,
        record: &AccessSessionRecord,
        end: AccessSessionEnd,
        by: &str,
    ) -> Result<()> {
        let reached = self.store.access_session_reach(&record.id).await?;
        let requests: u64 = reached.iter().map(|r| r.count).sum();
        let detail = format!(
            "access session {} as {} {}{by}: {requests} requests over {} routes",
            record.id,
            record.user,
            match end {
                AccessSessionEnd::Ended => "ended",
                AccessSessionEnd::Expired => "expired",
            },
            reached.len()
        );
        let at = match end {
            AccessSessionEnd::Expired => record.expires_at,
            AccessSessionEnd::Ended => self.clock.now(),
        };
        self.record_session_event_at(record, AuditAction::AccessSessionEnded, detail, at)
            .await
    }

    async fn record_session_event(
        &self,
        record: &AccessSessionRecord,
        action: AuditAction,
        detail: impl Into<AuditDetail>,
    ) -> Result<()> {
        self.record_session_event_at(record, action, detail, self.clock.now())
            .await
    }

    /// Writes the event to the server log and to the security log of the account the session acts as.
    async fn record_session_event_at(
        &self,
        record: &AccessSessionRecord,
        action: AuditAction,
        detail: impl Into<AuditDetail>,
        at: DateTime<Utc>,
    ) -> Result<()> {
        let Some(store) = &self.audit else {
            return Ok(());
        };
        let detail = detail.into();
        for scope in [
            AuditScope::Server,
            AuditScope::Account(record.account_id.clone()),
        ] {
            let event = NewAuditEvent {
                at,
                actor: record.actor(),
                acting_admin: None,
                action,
                path: None,
                detail: detail.text.clone(),
                times: detail.times.clone(),
            };
            store.record(&scope, event).await?;
        }
        Ok(())
    }
}
