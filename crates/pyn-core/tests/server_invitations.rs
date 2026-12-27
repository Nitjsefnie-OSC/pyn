//! Server invitations, accounts an administrator adds, the welcome message and resending a confirmation.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{Duration, TimeZone, Utc};
use pyn_core::memory::{MemoryAccessStore, MemoryAuditStore};
use pyn_core::{
    AccessConfig, AccessService, AccessStore, AccountStatus, AuditAction, AuditQuery, AuditScope,
    AuditStore, Credential, EmailMessage, EmailSender, Identity, InvitationGrant, LimitsChange,
    ManualClock, MemoryEmailSender, NewServerInvitation, NullEmailSender, OrgRole, PynError,
    Registration, RegistrationMode, RepoId, Role, SignupStage, UserId,
};

const PASSWORD: &str = "correct horse battery";

struct World {
    svc: AccessService,
    store: Arc<MemoryAccessStore>,
    clock: Arc<ManualClock>,
    mail: Arc<MemoryEmailSender>,
    audit: Arc<MemoryAuditStore>,
}

fn world_with(mode: RegistrationMode, config: impl FnOnce(&mut AccessConfig)) -> World {
    let clock = Arc::new(ManualClock::new(
        Utc.with_ymd_and_hms(2026, 10, 8, 9, 0, 0).unwrap(),
    ));
    let store = Arc::new(MemoryAccessStore::new());
    let mail = Arc::new(MemoryEmailSender::new());
    let audit = Arc::new(MemoryAuditStore::new());
    let mut cfg = AccessConfig {
        registration: mode,
        public_url: "https://pyn.example/".into(),
        require_email_verification: false,
        ..AccessConfig::default()
    };
    config(&mut cfg);
    let svc = AccessService::new(
        store.clone(),
        clock.clone(),
        Arc::new(pyn_core::MemoryLimitEvents::new()),
    )
    .with_config(cfg)
    .with_email(mail.clone())
    .with_audit(audit.clone());
    World {
        svc,
        store,
        clock,
        mail,
        audit,
    }
}

fn invite_only() -> World {
    world_with(RegistrationMode::InviteOnly, |_| {})
}

fn identity(user: &str) -> Identity {
    Identity {
        user: UserId::new(user),
        credential: Credential::Session,
    }
}

async fn admin(w: &World) -> Identity {
    w.svc.admin_for_tests(&UserId::new("root")).await.unwrap();
    identity("root")
}

async fn server_actions(w: &World) -> Vec<AuditAction> {
    let mut events = w
        .audit
        .list(
            &AuditScope::Server,
            &AuditQuery {
                limit: 50,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    events.reverse();
    events
        .into_iter()
        .map(|e| e.action.known().unwrap())
        .collect()
}

fn code_in(body: &str) -> String {
    let (_, rest) = body.split_once("Invitation code: ").expect("a code");
    rest.split_whitespace().next().unwrap().to_string()
}

#[tokio::test]
async fn an_invitation_registers_one_account_once() {
    let w = invite_only();
    let root = admin(&w).await;
    let made = w
        .svc
        .create_server_invitation(&root, NewServerInvitation::default())
        .await
        .unwrap();
    assert!(made.code.starts_with("pynv_"));
    assert!(!made.emailed);
    assert_eq!(
        made.invitation.expires_at - made.invitation.created_at,
        Duration::days(7)
    );

    let up = w
        .svc
        .register(Registration::new("alice", PASSWORD).invite(&made.code))
        .await
        .unwrap();
    assert_eq!(up.status, AccountStatus::Active);

    let again = w
        .svc
        .register(Registration::new("bob", PASSWORD).invite(&made.code))
        .await
        .unwrap_err();
    assert!(matches!(again, PynError::InvalidInvite(m) if m.contains("already been used")));

    let listed = w.svc.list_server_invitations(&root).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].used_by, Some(UserId::new("alice")));
    assert_eq!(
        server_actions(&w).await,
        [
            AuditAction::ServerInvitationCreated,
            AuditAction::ServerInvitationUsed
        ]
    );
}

#[tokio::test]
async fn expired_revoked_and_unknown_codes_are_refused() {
    let w = invite_only();
    let root = admin(&w).await;
    let make = |days| {
        w.svc.create_server_invitation(
            &root,
            NewServerInvitation {
                days: Some(days),
                ..Default::default()
            },
        )
    };
    let short = make(1).await.unwrap();
    let revoked = make(30).await.unwrap();
    w.svc
        .revoke_server_invitation(&root, &revoked.invitation.id)
        .await
        .unwrap();
    w.clock.advance(Duration::days(2));

    for (code, why) in [
        (short.code.as_str(), "expired"),
        (revoked.code.as_str(), "revoked"),
        ("pynv_000000000000_nope", "not valid"),
        ("pyni_000000000000_nope", "not valid"),
    ] {
        let err = w
            .svc
            .register(Registration::new("alice", PASSWORD).invite(code))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, PynError::InvalidInvite(m) if m.contains(why)),
            "{code}: {err}"
        );
    }
    let err = w
        .svc
        .register(Registration::new("alice", PASSWORD))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::InvalidInvite(_)));
    assert!(!w.store.user_exists(&UserId::new("alice")).await.unwrap());
}

#[tokio::test]
async fn expiry_is_bounded_and_only_an_administrator_manages_invitations() {
    let w = invite_only();
    let root = admin(&w).await;
    for days in [0, 91, -1] {
        let err = w
            .svc
            .create_server_invitation(
                &root,
                NewServerInvitation {
                    days: Some(days),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, PynError::InvalidRequest(_)), "{days}");
    }
    let made = w
        .svc
        .create_server_invitation(
            &root,
            NewServerInvitation {
                days: Some(90),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let nobody = identity("nobody");
    assert!(matches!(
        w.svc
            .create_server_invitation(&nobody, NewServerInvitation::default())
            .await,
        Err(PynError::ServerAdminRequired)
    ));
    assert!(matches!(
        w.svc.list_server_invitations(&nobody).await,
        Err(PynError::ServerAdminRequired)
    ));
    assert!(matches!(
        w.svc
            .revoke_server_invitation(&nobody, &made.invitation.id)
            .await,
        Err(PynError::ServerAdminRequired)
    ));
    let missing = pyn_core::InviteId("ffffffffffff".into());
    assert!(matches!(
        w.svc.revoke_server_invitation(&root, &missing).await,
        Err(PynError::ServerInvitationNotFound(_))
    ));
}

#[tokio::test]
async fn a_used_invitation_cannot_be_revoked() {
    let w = invite_only();
    let root = admin(&w).await;
    let made = w
        .svc
        .create_server_invitation(&root, NewServerInvitation::default())
        .await
        .unwrap();
    w.svc
        .register(Registration::new("alice", PASSWORD).invite(&made.code))
        .await
        .unwrap();
    assert!(matches!(
        w.svc
            .revoke_server_invitation(&root, &made.invitation.id)
            .await,
        Err(PynError::InvalidRequest(_))
    ));
}

#[tokio::test]
async fn a_repository_or_organization_role_is_given_at_registration() {
    let w = invite_only();
    let root = admin(&w).await;
    let game = RepoId::new("game");
    let org = w.svc.create_org(&root, "studio").await.unwrap().user;

    let repo = w
        .svc
        .create_server_invitation(
            &root,
            NewServerInvitation {
                grant: Some(InvitationGrant::Repository {
                    repo: game.clone(),
                    role: Role::Writer,
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let org_invite = w
        .svc
        .create_server_invitation(
            &root,
            NewServerInvitation {
                grant: Some(InvitationGrant::Organization {
                    org: org.clone(),
                    role: OrgRole::Member,
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    w.svc
        .register(Registration::new("alice", PASSWORD).invite(&repo.code))
        .await
        .unwrap();
    w.svc
        .register(Registration::new("bob", PASSWORD).invite(&org_invite.code))
        .await
        .unwrap();
    assert_eq!(
        w.svc.role_in(&game, &UserId::new("alice")).await.unwrap(),
        Some(Role::Writer)
    );
    assert_eq!(
        w.store.org_role(&org, &UserId::new("bob")).await.unwrap(),
        Some(OrgRole::Member)
    );

    let missing_org = w
        .svc
        .create_server_invitation(
            &root,
            NewServerInvitation {
                grant: Some(InvitationGrant::Organization {
                    org: UserId::new("ghost"),
                    role: OrgRole::Member,
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(missing_org, PynError::OrgNotFound(_)));
}

#[tokio::test]
async fn the_code_is_emailed_only_when_an_address_and_a_mailer_exist() {
    let w = invite_only();
    let root = admin(&w).await;
    let made = w
        .svc
        .create_server_invitation(
            &root,
            NewServerInvitation {
                email: Some("Dana@Example.org".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(made.emailed);
    let sent = w.mail.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].to, "dana@example.org");
    assert_eq!(code_in(&sent[0].body), made.code);
    assert!(sent[0].body.contains("pyn register <name> --invite"));
    let listed = w.svc.list_server_invitations(&root).await.unwrap();
    assert_eq!(listed[0].email.as_deref(), Some("dana@example.org"));

    let none = w
        .svc
        .create_server_invitation(&root, NewServerInvitation::default())
        .await
        .unwrap();
    assert!(!none.emailed);
    assert_eq!(w.mail.sent().len(), 1);

    let bad = w
        .svc
        .create_server_invitation(
            &root,
            NewServerInvitation {
                email: Some("not-an-address".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(bad, PynError::InvalidRequest(_)));

    let quiet = world_with(RegistrationMode::InviteOnly, |_| {});
    let quiet_svc = AccessService::new(
        quiet.store.clone(),
        quiet.clock.clone(),
        Arc::new(pyn_core::MemoryLimitEvents::new()),
    )
    .with_config(AccessConfig {
        registration: RegistrationMode::InviteOnly,
        require_email_verification: false,
        ..AccessConfig::default()
    })
    .with_email(Arc::new(NullEmailSender));
    quiet_svc
        .admin_for_tests(&UserId::new("root"))
        .await
        .unwrap();
    let r = quiet_svc
        .create_server_invitation(
            &identity("root"),
            NewServerInvitation {
                email: Some("dana@example.org".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(!r.emailed, "no mailer, nothing sent");
}

#[tokio::test]
async fn an_added_account_has_a_one_time_password_until_it_changes_it() {
    let w = invite_only();
    let root = admin(&w).await;
    let account = w
        .svc
        .admin_add_account(&root, "erin", "one-time password")
        .await
        .unwrap();
    assert_eq!(account.signup, SignupStage::Complete);
    let erin = UserId::new("erin");
    assert!(w.svc.password_change_required(&erin).await.unwrap());
    assert!(!w.svc.password_change_required(&root.user).await.unwrap());

    let (session, cookie) = w
        .svc
        .start_session_with("erin", "one-time password", None, false, None)
        .await
        .unwrap();
    assert_eq!(session.user, erin);
    w.svc
        .change_password(
            &identity("erin"),
            Some("one-time password"),
            "a better password",
            Some(&cookie),
        )
        .await
        .unwrap();
    assert!(!w.svc.password_change_required(&erin).await.unwrap());

    assert!(matches!(
        w.svc
            .admin_add_account(&root, "erin", "another password")
            .await,
        Err(PynError::UserExists(_))
    ));
    assert!(matches!(
        w.svc.admin_add_account(&root, "frank", "short").await,
        Err(PynError::InvalidRequest(_))
    ));
    assert!(matches!(
        w.svc
            .admin_add_account(&identity("erin"), "gina", "one-time password")
            .await,
        Err(PynError::ServerAdminRequired)
    ));
    assert!(
        server_actions(&w)
            .await
            .contains(&AuditAction::AccountAddedByAdmin)
    );
}

#[tokio::test]
async fn a_welcome_message_follows_confirmation_and_never_blocks_it() {
    let w = world_with(RegistrationMode::Open, |c| {
        c.require_email_verification = true
    });
    w.svc
        .register(Registration::new("alice", PASSWORD).email("alice@example.org"))
        .await
        .unwrap();
    let link = w.mail.sent()[0].body.clone();
    let token = link
        .split_once("verify-email?token=")
        .unwrap()
        .1
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    let up = w.svc.verify_email(&token).await.unwrap();
    assert_eq!(up.status, AccountStatus::Active);
    let sent = w.mail.sent();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1].to, "alice@example.org");
    assert_eq!(sent[1].subject, "Welcome to PYN");
    assert!(
        sent[1]
            .body
            .contains("https://pyn.example/_/settings/security")
    );
    assert!(sent[1].body.contains("administrator"));
    assert!(!sent[1].body.contains("http://"));

    struct Failing;
    #[async_trait]
    impl EmailSender for Failing {
        async fn send(&self, message: EmailMessage) -> pyn_core::Result<()> {
            if message.subject == "Welcome to PYN" {
                Err(PynError::EmailDeliveryFailed("down".into()))
            } else {
                Ok(())
            }
        }
    }
    let clock = Arc::new(ManualClock::new(
        Utc.with_ymd_and_hms(2026, 10, 8, 9, 0, 0).unwrap(),
    ));
    let mail = Arc::new(MemoryEmailSender::new());
    struct Tee(Arc<MemoryEmailSender>);
    #[async_trait]
    impl EmailSender for Tee {
        async fn send(&self, message: EmailMessage) -> pyn_core::Result<()> {
            self.0.send(message.clone()).await?;
            Failing.send(message).await
        }
    }
    let svc = AccessService::new(
        Arc::new(MemoryAccessStore::new()),
        clock,
        Arc::new(pyn_core::MemoryLimitEvents::new()),
    )
    .with_config(AccessConfig {
        registration: RegistrationMode::Open,
        public_url: "https://pyn.example".into(),
        ..AccessConfig::default()
    })
    .with_email(Arc::new(Tee(mail.clone())));
    svc.register(Registration::new("bob", PASSWORD).email("bob@example.org"))
        .await
        .unwrap();
    let token = mail.sent()[0]
        .body
        .split_once("verify-email?token=")
        .unwrap()
        .1
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    let up = svc.verify_email(&token).await.unwrap();
    assert_eq!(
        up.status,
        AccountStatus::Active,
        "a failed welcome is only logged"
    );
}

#[tokio::test]
async fn an_account_waiting_for_approval_is_told_so() {
    let w = world_with(RegistrationMode::Open, |c| {
        c.require_email_verification = true;
        c.require_approval = true;
    });
    w.svc
        .register(Registration::new("alice", PASSWORD).email("alice@example.org"))
        .await
        .unwrap();
    let token = w.mail.sent()[0]
        .body
        .split_once("verify-email?token=")
        .unwrap()
        .1
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    w.svc.verify_email(&token).await.unwrap();
    assert!(w.mail.sent()[1].body.contains("approve"));
}

#[tokio::test]
async fn an_administrator_can_resend_a_confirmation_within_the_rate_limit() {
    let w = world_with(RegistrationMode::Open, |c| {
        c.require_email_verification = true
    });
    let root = admin(&w).await;
    w.svc
        .register(Registration::new("alice", PASSWORD).email("alice@example.org"))
        .await
        .unwrap();
    let alice = UserId::new("alice");

    w.svc
        .admin_resend_confirmation(&root, &alice)
        .await
        .unwrap();
    assert_eq!(w.mail.sent().len(), 2);
    assert!(w.mail.sent()[1].body.contains("verify-email?token="));
    w.svc
        .admin_resend_confirmation(&root, &alice)
        .await
        .unwrap();
    let limited = w
        .svc
        .admin_resend_confirmation(&root, &alice)
        .await
        .unwrap_err();
    assert!(matches!(limited, PynError::TooManyAttempts { .. }));
    assert_eq!(w.mail.sent().len(), 3);

    assert!(matches!(
        w.svc
            .admin_resend_confirmation(&identity("alice"), &alice)
            .await,
        Err(PynError::ServerAdminRequired)
    ));
    assert!(matches!(
        w.svc
            .admin_resend_confirmation(&root, &UserId::new("ghost"))
            .await,
        Err(PynError::UserNotFound(_))
    ));
    assert!(
        server_actions(&w)
            .await
            .iter()
            .filter(|a| **a == AuditAction::AccountConfirmationResent)
            .count()
            == 2
    );

    let token = w.mail.sent()[2]
        .body
        .split_once("verify-email?token=")
        .unwrap()
        .1
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    w.svc.verify_email(&token).await.unwrap();
    assert!(matches!(
        w.svc.admin_resend_confirmation(&root, &alice).await,
        Err(PynError::EmailAlreadyConfirmed)
    ));
}

#[tokio::test]
async fn resending_is_refused_when_verification_is_off_and_status_names_the_mailer() {
    let w = world_with(RegistrationMode::Open, |c| {
        c.require_email_verification = false
    });
    let root = admin(&w).await;
    w.svc
        .register(Registration::new("alice", PASSWORD))
        .await
        .unwrap();
    assert!(matches!(
        w.svc
            .admin_resend_confirmation(&root, &UserId::new("alice"))
            .await,
        Err(PynError::EmailVerificationOff)
    ));
    let status = w.svc.email_status();
    assert_eq!(status.mailer, pyn_core::MailerKind::Log);
    assert!(!status.verification);
}

#[tokio::test]
async fn a_grant_into_a_frozen_organization_is_refused_when_made_and_when_used() {
    let w = invite_only();
    let root = admin(&w).await;
    let org = w.svc.create_org(&root, "studio").await.unwrap().user;
    let grant = NewServerInvitation {
        grant: Some(InvitationGrant::Organization {
            org: org.clone(),
            role: OrgRole::Member,
        }),
        ..Default::default()
    };
    let made = w
        .svc
        .create_server_invitation(&root, grant.clone())
        .await
        .unwrap();
    w.svc.freeze_owner(&root, &org, "audit").await.unwrap();
    assert!(matches!(
        w.svc.create_server_invitation(&root, grant).await,
        Err(PynError::OwnerFrozen { .. })
    ));
    let err = w
        .svc
        .register(Registration::new("alice", PASSWORD).invite(&made.code))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::OwnerFrozen { .. }), "{err}");
    assert!(!w.store.user_exists(&UserId::new("alice")).await.unwrap());
}

#[tokio::test]
async fn an_owner_grant_past_the_owned_organization_limit_leaves_registration_untouched() {
    let w = world_with(RegistrationMode::InviteOnly, |c| {
        c.default_limits.owned_orgs = Some(0);
    });
    let root = admin(&w).await;
    let org = w.svc.create_org(&root, "studio").await.unwrap().user;
    let made = w
        .svc
        .create_server_invitation(
            &root,
            NewServerInvitation {
                grant: Some(InvitationGrant::Organization {
                    org: org.clone(),
                    role: OrgRole::Owner,
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let err = w
        .svc
        .register(Registration::new("alice", PASSWORD).invite(&made.code))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "owned_org_limit_reached", "{err}");
    assert!(!w.store.user_exists(&UserId::new("alice")).await.unwrap());
    let used = server_actions(&w).await;
    assert!(
        !used.contains(&AuditAction::ServerInvitationUsed),
        "{used:?}"
    );

    let member = w
        .svc
        .create_server_invitation(
            &root,
            NewServerInvitation {
                grant: Some(InvitationGrant::Organization {
                    org,
                    role: OrgRole::Member,
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    w.svc
        .register(Registration::new("alice", PASSWORD).invite(&member.code))
        .await
        .unwrap();
}

/// Runs a step the moment the event of a new account is drafted: after the code is used, before the role is given.
struct AtAccountCreated {
    inner: pyn_core::MemoryLimitEvents,
    store: Arc<MemoryAccessStore>,
    gone: RepoId,
}

#[async_trait]
impl pyn_core::LimitEvents for AtAccountCreated {
    async fn record(
        &self,
        event: pyn_core::LimitReached,
        now: chrono::DateTime<Utc>,
    ) -> pyn_core::Result<()> {
        self.inner.record(event, now).await
    }

    fn draft(
        &self,
        event: pyn_core::DomainEvent,
        now: chrono::DateTime<Utc>,
    ) -> pyn_core::Result<pyn_core::EventDraft> {
        if matches!(event, pyn_core::DomainEvent::AccountCreated { .. }) {
            let mut delete = self.store.delete_repo_access(&self.gone);
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(delete.as_mut().poll(&mut context).is_ready());
        }
        self.inner.draft(event, now)
    }
}

/// `invite_only`, with the repository `game` deleted while an account is being created.
fn deleting_game() -> World {
    let mut w = invite_only();
    let events = AtAccountCreated {
        inner: pyn_core::MemoryLimitEvents::new(),
        store: w.store.clone(),
        gone: RepoId::new("game"),
    };
    w.svc = AccessService::new(w.store.clone(), w.clock.clone(), Arc::new(events))
        .with_config(AccessConfig {
            registration: RegistrationMode::InviteOnly,
            require_email_verification: false,
            ..AccessConfig::default()
        })
        .with_audit(w.audit.clone());
    w
}

async fn last_server_event(w: &World) -> (AuditAction, String) {
    let events = w
        .audit
        .list(
            &AuditScope::Server,
            &AuditQuery {
                limit: 1,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    (
        events[0].action.known().unwrap(),
        events[0].detail.to_string(),
    )
}

fn repo_grant(repo: &RepoId) -> NewServerInvitation {
    NewServerInvitation {
        grant: Some(InvitationGrant::Repository {
            repo: repo.clone(),
            role: Role::Writer,
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn an_invitation_to_a_deleted_repository_registers_without_its_role() {
    let game = RepoId::new("game");
    let alice = UserId::new("alice");
    // Deleted before the code is used, and between the check and the grant.
    for (w, before) in [(invite_only(), true), (deleting_game(), false)] {
        let root = admin(&w).await;
        let made = w
            .svc
            .create_server_invitation(&root, repo_grant(&game))
            .await
            .unwrap();
        if before {
            w.store.delete_repo_access(&game).await.unwrap();
        }
        let up = w
            .svc
            .register(Registration::new("alice", PASSWORD).invite(&made.code))
            .await
            .unwrap();
        assert_eq!(up.status, AccountStatus::Active);
        assert_eq!(w.store.role_of(&game, &alice).await.unwrap(), None);
        let (action, detail) = last_server_event(&w).await;
        assert_eq!(action, AuditAction::ServerInvitationUsed);
        assert!(
            detail.contains("role writer in repository game skipped"),
            "{detail}"
        );
    }
}

#[tokio::test]
async fn a_repository_deleted_while_its_invitation_is_used_leaves_the_account() {
    let w = deleting_game();
    let game = RepoId::new("game");
    let root = admin(&w).await;
    w.store
        .set_role(&game, &root.user, Role::Admin)
        .await
        .unwrap();
    let (_, code) = w
        .svc
        .create_invite(&root, &game, Role::Writer, Duration::hours(5))
        .await
        .unwrap();
    w.svc
        .register(Registration::new("alice", PASSWORD).invite(&code))
        .await
        .unwrap();
    let alice = UserId::new("alice");
    assert!(w.store.user_exists(&alice).await.unwrap());
    assert_eq!(w.store.role_of(&game, &alice).await.unwrap(), None);
    let (action, detail) = last_server_event(&w).await;
    assert_eq!(action, AuditAction::ServerInvitationUsed);
    assert!(
        detail.contains("role writer in repository game skipped"),
        "{detail}"
    );
}

#[tokio::test]
async fn a_repository_deleted_while_a_person_is_added_to_it_leaves_the_account() {
    let w = deleting_game();
    let game = RepoId::new("game");
    let root = admin(&w).await;
    w.store
        .set_role(&game, &root.user, Role::Admin)
        .await
        .unwrap();
    let alice = w
        .svc
        .add_user(&root, &game, "alice", PASSWORD, Role::Writer)
        .await
        .unwrap();
    assert!(w.store.user_exists(&alice).await.unwrap());
    let (action, detail) = last_server_event(&w).await;
    assert_eq!(action, AuditAction::AccountAddedByAdmin);
    assert!(
        detail.contains("role writer in repository game skipped"),
        "{detail}"
    );
}

#[tokio::test]
async fn an_invitation_to_a_deleted_organization_registers_without_its_role() {
    let w = invite_only();
    let root = admin(&w).await;
    let org = w.svc.create_org(&root, "studio").await.unwrap().user;
    let grant = InvitationGrant::Organization {
        org: org.clone(),
        role: OrgRole::Member,
    };
    let made = w
        .svc
        .create_server_invitation(
            &root,
            NewServerInvitation {
                grant: Some(grant),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    w.svc.delete_org(&root, &org).await.unwrap();
    w.svc
        .register(Registration::new("bob", PASSWORD).invite(&made.code))
        .await
        .unwrap();
    let role = w.store.org_role(&org, &UserId::new("bob")).await.unwrap();
    assert_eq!(role, None);
    let (action, detail) = last_server_event(&w).await;
    assert_eq!(action, AuditAction::ServerInvitationUsed);
    assert!(
        detail.contains("role member in organization studio skipped"),
        "{detail}"
    );
}

#[tokio::test]
async fn an_invitation_never_joins_a_new_organization_of_the_same_name() {
    let w = invite_only();
    let root = admin(&w).await;
    let org = w.svc.create_org(&root, "studio").await.unwrap().user;
    let request = NewServerInvitation {
        grant: Some(InvitationGrant::Organization {
            org: org.clone(),
            role: OrgRole::Owner,
        }),
        ..Default::default()
    };
    let made = w
        .svc
        .create_server_invitation(&root, request)
        .await
        .unwrap();
    w.svc.delete_org(&root, &org).await.unwrap();
    w.clock.advance(Duration::minutes(1));
    w.svc.create_org(&root, "studio").await.unwrap();
    w.svc
        .register(Registration::new("bob", PASSWORD).invite(&made.code))
        .await
        .unwrap();
    let role = w.store.org_role(&org, &UserId::new("bob")).await.unwrap();
    assert_eq!(role, None);
    let (action, detail) = last_server_event(&w).await;
    assert_eq!(action, AuditAction::ServerInvitationUsed);
    assert!(
        detail.contains("role owner in organization studio skipped"),
        "{detail}"
    );
}

#[tokio::test]
async fn an_invitation_to_a_full_organization_is_refused_before_the_code_is_used() {
    let (w, root, org) = studio(2).await;
    let made = w
        .svc
        .create_server_invitation(&root, org_grant(&org))
        .await
        .unwrap();
    let change = LimitsChange {
        members: Some(Some(1)),
        ..Default::default()
    };
    w.svc.set_owner_limits(&root, &org, change).await.unwrap();
    let err = w
        .svc
        .register(Registration::new("bob", PASSWORD).invite(&made.code))
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::MemberLimitReached { limit: 1, .. }),
        "{err}"
    );
    assert!(!w.store.user_exists(&UserId::new("bob")).await.unwrap());
    let listed = w.svc.list_server_invitations(&root).await.unwrap();
    assert_eq!(listed[0].used_at, None);
}

fn org_grant(org: &UserId) -> NewServerInvitation {
    NewServerInvitation {
        grant: Some(InvitationGrant::Organization {
            org: org.clone(),
            role: OrgRole::Member,
        }),
        ..Default::default()
    }
}

/// `invite_only`, with the organization `studio` of at most `limit` members; root is its only one.
async fn studio(limit: u64) -> (World, Identity, UserId) {
    let w = world_with(RegistrationMode::InviteOnly, |c| {
        c.default_limits.members = Some(limit);
    });
    let root = admin(&w).await;
    let org = w.svc.create_org(&root, "studio").await.unwrap().user;
    (w, root, org)
}

async fn account(w: &World, root: &Identity, name: &str) -> UserId {
    w.svc
        .admin_add_account(root, name, PASSWORD)
        .await
        .unwrap()
        .user
}

#[track_caller]
fn assert_full<T: std::fmt::Debug>(result: pyn_core::Result<T>, invitations: u64) {
    assert!(
        matches!(&result, Err(PynError::MemberLimitReached { pending, .. }) if *pending == invitations),
        "{result:?}"
    );
}

#[tokio::test]
async fn a_server_invitation_into_a_full_organization_is_refused_when_made() {
    let (w, root, org) = studio(1).await;
    let request = NewServerInvitation {
        email: Some("dana@example.org".into()),
        ..org_grant(&org)
    };
    assert_full(w.svc.create_server_invitation(&root, request).await, 0);
    let listed = w.svc.list_server_invitations(&root).await.unwrap();
    assert!(listed.is_empty(), "{listed:?}");
    assert!(w.mail.sent().is_empty());
    let logged = server_actions(&w).await;
    assert!(
        !logged.contains(&AuditAction::ServerInvitationCreated),
        "{logged:?}"
    );
}

#[tokio::test]
async fn pending_invitations_of_both_kinds_fill_an_organization() {
    let (w, root, org) = studio(3).await;
    let bob = account(&w, &root, "bob").await;
    let carol = account(&w, &root, "carol").await;
    w.svc
        .add_org_member(&root, &org, &bob, OrgRole::Member)
        .await
        .unwrap();
    w.svc
        .create_server_invitation(&root, org_grant(&org))
        .await
        .unwrap();
    let server = w.svc.create_server_invitation(&root, org_grant(&org)).await;
    assert_full(server, 2);
    let organization = w
        .svc
        .add_org_member(&root, &org, &carol, OrgRole::Member)
        .await;
    assert_full(organization, 2);
}

#[tokio::test]
async fn a_server_invitation_holds_its_seat_until_it_is_revoked_or_expires() {
    let (w, root, org) = studio(2).await;
    let bob = account(&w, &root, "bob").await;
    let invite_bob = || w.svc.add_org_member(&root, &org, &bob, OrgRole::Member);
    let made = w
        .svc
        .create_server_invitation(&root, org_grant(&org))
        .await
        .unwrap();
    assert_full(invite_bob().await, 1);
    w.svc
        .revoke_server_invitation(&root, &made.invitation.id)
        .await
        .unwrap();
    w.svc
        .create_server_invitation(&root, org_grant(&org))
        .await
        .unwrap();
    assert_full(invite_bob().await, 1);
    w.clock.advance(Duration::days(7));
    invite_bob().await.unwrap();
}

#[tokio::test]
async fn a_used_server_invitation_is_counted_once_as_the_member_it_became() {
    let (w, root, org) = studio(2).await;
    let made = w
        .svc
        .create_server_invitation(&root, org_grant(&org))
        .await
        .unwrap();
    w.svc
        .register(Registration::new("alice", PASSWORD).invite(&made.code))
        .await
        .unwrap();
    let next = || w.svc.create_server_invitation(&root, org_grant(&org));
    assert_full(next().await, 0);
    let change = LimitsChange {
        members: Some(Some(3)),
        ..Default::default()
    };
    w.svc.set_owner_limits(&root, &org, change).await.unwrap();
    next().await.unwrap();
}
