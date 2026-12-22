use std::sync::Mutex;

use async_trait::async_trait;

use crate::error::Result;
use crate::sync::Locked;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailMessage {
    pub to: String,
    pub subject: String,
    pub body: String,
}

/// Which kind of sender is configured, as an administrator sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailerKind {
    None,
    Log,
    Smtp,
}

/// Delivers mail the server sends on its own behalf, such as address verification.
#[async_trait]
pub trait EmailSender: Send + Sync {
    async fn send(&self, message: EmailMessage) -> Result<()>;

    fn kind(&self) -> MailerKind {
        MailerKind::Smtp
    }

    /// False for senders that never reach a real inbox, so the server can warn about it.
    fn delivers(&self) -> bool {
        true
    }

    /// Reaches the mail service and signs in without sending anything; the error says what is wrong in plain words.
    async fn check(&self) -> std::result::Result<(), String> {
        Ok(())
    }
}

/// Drops every message.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullEmailSender;

#[async_trait]
impl EmailSender for NullEmailSender {
    async fn send(&self, _message: EmailMessage) -> Result<()> {
        Ok(())
    }

    fn kind(&self) -> MailerKind {
        MailerKind::None
    }

    fn delivers(&self) -> bool {
        false
    }
}

/// Keeps what was sent, for tests.
#[derive(Debug, Default)]
pub struct MemoryEmailSender {
    sent: Mutex<Vec<EmailMessage>>,
}

impl MemoryEmailSender {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sent(&self) -> Vec<EmailMessage> {
        self.sent.locked().clone()
    }
}

#[async_trait]
impl EmailSender for MemoryEmailSender {
    async fn send(&self, message: EmailMessage) -> Result<()> {
        self.sent.locked().push(message);
        Ok(())
    }

    fn kind(&self) -> MailerKind {
        MailerKind::Log
    }
}

/// The text of both the notice and the email about a newly linked identity.
pub(crate) fn identity_linked_detail(issuer: &str) -> String {
    format!(
        "An identity at {issuer} was linked and can now sign in to this account. Unlink it if that was not you."
    )
}

pub(crate) fn identity_linked_message(to: &str, user: &str, detail: &str) -> EmailMessage {
    EmailMessage {
        to: to.to_string(),
        subject: "A sign-in identity was linked to your PYN account".into(),
        body: format!("Hello {user},\n\n{detail}\n"),
    }
}

/// Sent instead of a confirmation link when the address already belongs to an account.
pub(crate) fn address_taken_message(to: &str) -> EmailMessage {
    EmailMessage {
        to: to.to_string(),
        subject: "Someone tried to sign up with your address".into(),
        body: "A sign-up was started with this email address, but it already belongs to an account on this server. \
               If that was you, sign in instead. Otherwise, ignore this message.\n"
            .into(),
    }
}

/// The link that finishes an open sign-up.
pub(crate) fn sign_up_confirmation_message(
    to: &str,
    user: &str,
    link: &str,
    expires_hours: i64,
) -> EmailMessage {
    EmailMessage {
        to: to.to_string(),
        subject: "Confirm your email address".into(),
        body: format!(
            "Finish creating the account {user} by opening this link:\n\n{link}\n\n\
             The link works once and expires in {}. If you did not sign up, ignore this message.\n",
            counted(expires_hours, "hour")
        ),
    }
}

/// The link that confirms an address added to an existing account.
pub(crate) fn address_confirmation_message(
    to: &str,
    user: &str,
    link: &str,
    expires_hours: i64,
) -> EmailMessage {
    EmailMessage {
        to: to.to_string(),
        subject: "Confirm your email address".into(),
        body: format!(
            "Confirm this address for the account {user} by opening this link:\n\n{link}\n\n\
             The link works once and expires in {}. If you did not ask for it, ignore this message.\n",
            counted(expires_hours, "hour")
        ),
    }
}

pub(crate) fn test_message(to: &str) -> EmailMessage {
    EmailMessage {
        to: to.to_string(),
        subject: "PYN test email".into(),
        body: "This message confirms that the PYN server can send email.\n".into(),
    }
}

/// The link that sets a new password.
pub(crate) fn password_reset_message(
    to: &str,
    user: &str,
    link: &str,
    expires_minutes: i64,
) -> EmailMessage {
    EmailMessage {
        to: to.to_string(),
        subject: "Reset your PYN password".into(),
        body: format!(
            "Someone asked to reset the password of the account {user}. To choose a new one, open this link:\n\n{link}\n\n\
             The link works once and expires in {}. If you did not ask for it, ignore this message: your password has not changed.\n",
            counted(expires_minutes, "minute")
        ),
    }
}

/// Sent after a password reset, so an owner who did not do it learns of it.
pub(crate) fn password_reset_done_message(to: &str, user: &str) -> EmailMessage {
    EmailMessage {
        to: to.to_string(),
        subject: "Your PYN password was reset".into(),
        body: format!(
            "The password of the account {user} was just reset with a link sent to this address, and every sign-in was ended. \
             If that was not you, contact the administrator of this server.\n"
        ),
    }
}

fn counted(n: i64, unit: &str) -> String {
    let plural = if n == 1 { "" } else { "s" };
    format!("{n} {unit}{plural}")
}

/// The message sent when an account is created or its address confirmed. Plain text, no links that track.
pub fn welcome_message(
    to: &str,
    user: &str,
    public_url: &str,
    confirmed: bool,
    pending_approval: bool,
) -> EmailMessage {
    let url = public_url.trim_end_matches('/');
    let opening = if confirmed {
        "Your email address is confirmed."
    } else {
        "Your account is created."
    };
    let next = if pending_approval {
        "An administrator has to approve the account before you can sign in; you do not need to do anything until then."
    } else {
        "You can sign in now."
    };
    EmailMessage {
        to: to.to_string(),
        subject: "Welcome to PYN".into(),
        body: format!(
            "Hello {user},\n\n\
             {opening} PYN keeps your files' history and locks the ones that cannot be merged, \
             so two people never overwrite each other's work.\n\n\
             {next}\n\n\
             Security settings, including two-factor authentication and passkeys, are at {url}/_/settings/security. \
             If you need help, contact an administrator of this server.\n"
        ),
    }
}

/// The message that carries a server invitation to the person it is for.
pub fn invitation_message(
    to: &str,
    code: &str,
    public_url: &str,
    expires_days: i64,
) -> EmailMessage {
    let url = public_url.trim_end_matches('/');
    EmailMessage {
        to: to.to_string(),
        subject: "You are invited to PYN".into(),
        body: format!(
            "An administrator of {url} invited you to create an account.\n\n\
             Invitation code: {code}\n\n\
             Open {url} and enter the code when you sign up, or run:\n\n\
             pyn register <name> --invite {code} --server {url}\n\n\
             The code works once and expires in {}. If you did not expect this, ignore this message.\n",
            counted(expires_days, "day")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://pyn.example";

    fn every_message() -> Vec<EmailMessage> {
        let to = "alice@example.org";
        let link = format!("{URL}/verify-email?token=abc");
        let mut all = vec![
            identity_linked_message(to, "alice", &identity_linked_detail("https://id.example")),
            address_taken_message(to),
            sign_up_confirmation_message(to, "alice", &link, 24),
            address_confirmation_message(to, "alice", &link, 24),
            test_message(to),
            invitation_message(to, "code", URL, 7),
        ];
        for confirmed in [false, true] {
            for pending in [false, true] {
                all.push(welcome_message(to, "alice", URL, confirmed, pending));
            }
        }
        all
    }

    fn capitalised(text: &str) -> bool {
        text.chars().next().is_some_and(char::is_uppercase)
    }

    #[test]
    fn every_subject_and_sentence_starts_with_a_capital() {
        for message in every_message() {
            assert!(capitalised(&message.subject), "{}", message.subject);
            assert!(message.body.ends_with('\n'), "{}", message.body);
            // A paragraph that is a link or a command is not a sentence.
            let prose = message
                .body
                .trim_end()
                .split("\n\n")
                .filter(|p| !p.starts_with(URL) && !p.starts_with("pyn register "));
            for paragraph in prose {
                for sentence in paragraph.split(". ") {
                    assert!(capitalised(sentence), "{}: {sentence:?}", message.subject);
                }
                assert!(
                    paragraph.ends_with(['.', ':', ','])
                        || paragraph.starts_with("Invitation code: "),
                    "{}: {paragraph:?}",
                    message.subject
                );
            }
        }
    }

    #[test]
    fn a_single_day_or_hour_is_not_plural() {
        let to = "alice@example.org";
        assert!(
            invitation_message(to, "code", URL, 1)
                .body
                .contains("in 1 day.")
        );
        assert!(
            invitation_message(to, "code", URL, 2)
                .body
                .contains("in 2 days.")
        );
        assert!(
            address_confirmation_message(to, "alice", URL, 1)
                .body
                .contains("in 1 hour.")
        );
    }
}
