//! Resetting a forgotten password with a single-use link sent to a verified address.

use super::*;
use crate::email::{password_reset_done_message, password_reset_message};

impl AccessService {
    /// Whether a reset can be asked for: switched on, a mailer that sends, and password sign-in for everyone.
    pub fn password_reset_available(&self) -> bool {
        self.config.password_reset
            && self.email.kind() != MailerKind::None
            && self.config.external.password_sign_in
    }

    /// Asks for a reset link and sends it; see `check_password_reset_request` and `send_password_reset`.
    pub async fn request_password_reset(&self, who: &str, client: Option<&str>) -> Result<()> {
        self.check_password_reset_request(who, client).await?;
        self.send_password_reset(who).await;
        Ok(())
    }

    /// The only part of asking for a link that may fail visibly: the off switch and the rate limits.
    pub async fn check_password_reset_request(
        &self,
        who: &str,
        client: Option<&str>,
    ) -> Result<()> {
        if !self.password_reset_available() {
            return Err(PynError::PasswordResetOff);
        }
        let key = bounded_key(&account::normalize_name(who).to_lowercase());
        let limits = &self.config.limits;
        if let Some(client) = client {
            self.count_limited(
                &format!("reset:client:{}", bounded_key(client)),
                limits.sign_in_per_client,
                SIGN_IN_WINDOW,
            )
            .await?;
        }
        self.count_limited(
            &format!("reset:account:{key}"),
            limits.sign_in_per_account,
            SIGN_IN_WINDOW,
        )
        .await
    }

    /// Mails a reset link to the verified address of the account `who` names (a user name or an address).
    /// Meant to run after the answer is sent; failures are logged, never returned.
    pub async fn send_password_reset(&self, who: &str) {
        if let Err(e) = self.try_send_password_reset(who).await {
            tracing::warn!(error = %e, "password reset request failed after the answer was sent");
        }
    }

    async fn try_send_password_reset(&self, who: &str) -> Result<()> {
        let Some((user, address)) = self.reset_target(who).await? else {
            return Ok(());
        };
        let mail_allowed = self
            .count_limited(
                &format!("mail:{}", bounded_key(&address)),
                self.config.limits.mail_per_email,
                MAIL_WINDOW,
            )
            .await
            .is_ok();
        if !mail_allowed {
            return Ok(());
        }
        let (raw, token_hash) = verification::generate()?;
        self.store
            .put_password_reset(VerificationRecord {
                token_hash,
                user: user.clone(),
                email: address.clone(),
                expires_at: self.clock.now() + self.config.password_reset_ttl,
            })
            .await?;
        let link = format!(
            "{}/reset-password?token={raw}",
            self.public_url().trim_end_matches('/')
        );
        let sent = self
            .deliver(password_reset_message(
                &address,
                user.as_str(),
                &link,
                self.config.password_reset_ttl.num_minutes(),
            ))
            .await;
        let detail = if sent {
            format!("a password reset link was sent to {address}")
        } else {
            format!("a password reset link could not be sent to {address}")
        };
        self.record_server((&user).into(), AuditAction::PasswordResetRequested, detail)
            .await
    }

    /// The active password account and its verified address that `who` names, if any.
    async fn reset_target(&self, who: &str) -> Result<Option<(UserId, String)>> {
        let user = if who.contains('@') {
            let Ok(address) = account::normalize_email(who) else {
                return Ok(None);
            };
            match self.store.verified_email_owner(&address).await? {
                Some(user) => user,
                None => return Ok(None),
            }
        } else {
            UserId::new(account::normalize_name(who))
        };
        let Some(record) = self.store.account(&user).await? else {
            return Ok(None);
        };
        if record.kind != AccountKind::User
            || record.status() != AccountStatus::Active
            || self.store.password_hash(&user).await?.is_none()
        {
            return Ok(None);
        }
        let emails = self.store.account_emails(&user).await?;
        let typed = who
            .contains('@')
            .then(|| account::normalize_email(who).ok())
            .flatten();
        let address = emails
            .iter()
            .filter(|e| e.verified_at.is_some())
            .find(|e| typed.as_deref().is_none_or(|t| e.address == t))
            .map(|e| e.address.clone());
        Ok(address.map(|a| (user, a)))
    }

    /// Sets a new password from the link's token and ends every session and sign-in token. Two-factor stays in
    /// force and no session is started: the person signs in again.
    pub async fn reset_password(
        &self,
        raw_token: &str,
        new: &str,
        client: Option<&str>,
    ) -> Result<()> {
        if !self.password_reset_available() {
            return Err(PynError::PasswordResetOff);
        }
        if let Some(client) = client {
            self.count_limited(
                &format!("reset-use:client:{}", bounded_key(client)),
                self.config.limits.sign_in_per_client,
                SIGN_IN_WINDOW,
            )
            .await?;
        }
        account::validate_password(new)?;
        let bad = |why: &str| PynError::InvalidPasswordReset(why.to_string());
        let record = self
            .store
            .password_reset(&verification::hash(raw_token))
            .await?
            .ok_or_else(|| bad("the link is not valid or has already been used"))?;
        if record.expires_at <= self.clock.now() {
            return Err(bad("the link has expired; ask for a new one"));
        }
        let user = record.user.clone();
        let usable = match self.store.account(&user).await? {
            Some(a) => a.kind == AccountKind::User && a.status() == AccountStatus::Active,
            None => false,
        };
        let still_verified = self
            .store
            .account_emails(&user)
            .await?
            .iter()
            .any(|e| e.address == record.email && e.verified_at.is_some());
        if !usable || !still_verified {
            return Err(bad("the link is not valid or has already been used"));
        }
        let hash = self.passwords.hash(new).await?;
        if !self
            .store
            .complete_password_reset(&record.token_hash, &hash, self.clock.now())
            .await?
        {
            return Err(bad("the link is not valid or has already been used"));
        }
        self.record_server(
            (&user).into(),
            AuditAction::PasswordReset,
            format!(
                "{user} reset the password with a link sent to {}",
                record.email
            ),
        )
        .await?;
        self.deliver(password_reset_done_message(&record.email, user.as_str()))
            .await;
        Ok(())
    }
}
