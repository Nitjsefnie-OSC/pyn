//! Ending every credential on the server at once, after a suspected compromise (#1552).

use super::*;

/// What one revocation of everything does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevokeAll {
    pub now: DateTime<Utc>,
    /// Also revoke created tokens and service credentials.
    pub include_tokens: bool,
    /// Replaces the value device proofs are authenticated with.
    pub device_generation: String,
    /// The notice left for every user account.
    pub notice: String,
}

/// The outcome of creating a credential at the request of another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialInsert {
    Created,
    NameTaken,
    /// The credential that asked no longer works.
    CreatorEnded,
}

/// How many of each were ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Revoked {
    pub web_sessions: u64,
    pub sign_in_tokens: u64,
    pub tokens: u64,
    pub service_credentials: u64,
    pub access_sessions: u64,
    pub invitations: u64,
    pub verification_links: u64,
}

impl AccessService {
    /// Ends every session and sign-in token, the caller's included. Server administrators only.
    pub async fn revoke_all_sessions(
        &self,
        actor: &Identity,
        cookie: Option<&str>,
        include_tokens: bool,
    ) -> Result<Revoked> {
        self.require_server_admin(actor).await?;
        self.require_fresh(actor, cookie).await?;
        self.revoke_everything(actor.into(), include_tokens).await
    }

    /// The same from the server host, with no administrator signed in.
    pub async fn revoke_all_sessions_from_host(&self, include_tokens: bool) -> Result<Revoked> {
        let host = UserId::new(HOST_RECOVERY_ACTOR);
        self.revoke_everything((&host).into(), include_tokens).await
    }

    async fn revoke_everything(&self, by: Actor<'_>, include_tokens: bool) -> Result<Revoked> {
        let tokens = match include_tokens {
            true => " Access tokens and service credentials were revoked too.",
            false => "",
        };
        let now = self.clock.now();
        let sessions = self.store.open_access_sessions().await?;
        let running = sessions.iter().filter(|s| s.is_active(now)).count();
        let revoke = RevokeAll {
            now,
            include_tokens,
            device_generation: token::random_hex(32)?,
            notice: format!(
                "An administrator ended every session and sign-in on this server.{tokens} \
                 If you did not expect this, change your password and review your account."
            ),
        };
        let mut done = self
            .store
            .revoke_all_with_events(&revoke, Some(&self.agent_release_event()))
            .await?;
        // Written before anything else can fail; each access session's end is recorded on its own.
        let recorded = self
            .record_server(
                by,
                AuditAction::AllSessionsRevoked,
                format!(
                    "ended {} web sessions, {} sign-in tokens, {} access tokens, {} service credentials, \
                     {} invitations and {} verification links; {running} access sessions to end",
                    done.web_sessions,
                    done.sign_in_tokens,
                    done.tokens,
                    done.service_credentials,
                    done.invitations,
                    done.verification_links,
                ),
            )
            .await;
        done.access_sessions = self.end_all_access_sessions(by.user).await?;
        recorded?;
        Ok(done)
    }
}
