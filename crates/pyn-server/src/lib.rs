//! HTTP API over `pyn_core::RepoService`. Handlers translate; they hold no policy.

use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::http::header::RETRY_AFTER;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use pyn_core::log_order::CommitCursor;
use pyn_core::repositories::OpenRepo;
use pyn_core::{
    AccessService, AuditAction, AuditQuery, AuthProvider, ChangeEntry, Claimant, Deletion,
    HistoryCursor, Identity, Keying, ObjectBackend, PathFilter, Permission, Principal, PynError,
    RepoPath, Repositories, RestoreSource, RevisionId, VERIFY_BUDGET,
};
use pyn_proto as api;
use serde::Deserialize;
use tower_http::catch_panic::CatchPanicLayer;
use utoipa::openapi::RefOr;
use utoipa::openapi::schema::{KnownFormat, ObjectBuilder, Schema, SchemaFormat, Type};
use utoipa::{IntoParams, OpenApi, PartialSchema, ToSchema};

use crate::caller::{RepoCaller, RepoReader};
use crate::extract::{Path, Query};
use crate::json::Json;

mod access_api;
mod access_session_api;
pub mod access_session_sweep;
pub mod account_deletion;
mod activity_api;
mod admin_api;
mod announcement_api;
mod archive_api;
pub mod auth;
pub mod backup_objects;
pub mod bootstrap;
mod branch_api;
mod caller;
pub mod certificate;
mod client;
mod content_type;
mod deletion_api;
mod diff_api;
pub mod email;
pub mod events;
mod extract;
mod freeze_api;
pub mod host_admin;
mod issues_api;
mod json;
pub mod known_settings;
mod lfs_api;
mod limits_api;
pub mod lock_stream_api;
pub mod lock_waiters;
mod merge_api;
pub mod metrics;
pub mod migrate_objects;
pub mod observe;
mod oidc_api;
mod org_api;
mod org_settings_api;
mod org_webhook_api;
pub mod origin;
mod outsiders;
mod owner_locks_api;
mod owner_path;
mod owners_api;
mod pack_api;
mod passkeys_api;
pub mod passwords;
mod profile_api;
mod pulls_api;
mod push_api;
pub mod ready;
pub mod removal_sweep;
mod repo_api;
mod repo_policy_api;
mod repo_webhook_api;
pub mod request_limits;
mod requirements_api;
mod resource_owner_api;
mod reviews_api;
pub mod routes;
mod self_service_api;
mod server_invitation_api;
mod session_api;
pub mod settings;
mod setup_api;
pub mod shutdown;
mod signatures;
pub mod storage;
mod tag_api;
mod team_api;
pub mod tls_listener;
pub mod tus_sweep;
mod two_factor_api;
pub mod update_check;
mod webhook_api;
pub mod webhook_delivery;

pub use client::TrustedProxies;

pub use routes::{Declaration, Reach, declarations, openapi};

/// The largest object one upload may carry.
pub(crate) const MAX_OBJECT_BYTES: u64 = 16 << 30;

#[derive(Clone)]
pub struct AppState {
    pub repos: Arc<Repositories>,
    pub objects: Arc<dyn ObjectBackend>,
    pub access: Arc<AccessService>,
    /// Authenticates bearer tokens.
    pub auth: Arc<dyn AuthProvider>,
    /// Accepts the `X-Pyn-User` header; present only when development auth is switched on.
    pub dev_auth: Option<Arc<dyn AuthProvider>>,
    /// The proxy addresses whose `X-Forwarded-*` headers are believed.
    pub trusted_proxies: TrustedProxies,
    /// The release lookup; `None` when `PYN_UPDATE_CHECK` is off.
    pub updates: Option<Arc<update_check::UpdateChecker>>,
    /// Which object store is in use and its last probe result.
    pub storage: Arc<storage::StorageReport>,
    /// What the last check of the public TLS certificate saw.
    pub certificate: Arc<certificate::CertificateReport>,
    /// The draining flag and the cached readiness check.
    pub ready: ready::Readiness,
}

/// The `{owner}` and `{name}` of every repository route.
#[derive(IntoParams)]
#[allow(dead_code)]
#[into_params(parameter_in = Path)]
struct RepoAddress {
    /// The namespace that owns the repository.
    owner: String,
    /// The repository's name within its owner; spaces (`%20`) read as `-` and case is ignored.
    name: String,
}

#[derive(OpenApi)]
#[openapi(
    tags(
        (name = "Server", description = "Health, readiness, version and first-run setup."),
        (name = "Sign-in", description = "Registration, passwords, passkeys, web sessions and external identity providers."),
        (name = "Account", description = "Your own account: emails, preferences, sessions, activity and deletion."),
        (name = "Two-factor and passkeys", description = "Second factors, recovery codes and passkeys."),
        (name = "Tokens and SSH keys", description = "Access tokens, and the SSH keys linked to your account."),
        (name = "Users", description = "People, their profiles and avatars."),
        (name = "Organizations", description = "Organizations, their members, invitations, settings and policies."),
        (name = "Teams", description = "Teams within an organization."),
        (name = "Repositories", description = "Creating, finding, forking, starring, watching and managing repositories."),
        (name = "Organization webhooks", description = "Webhooks an organization's owners manage: events about the organization and its repositories, delivery log, redelivery, test pings and secret rotation."),
        (name = "Repository webhooks", description = "Webhooks a repository's administrators manage: lock and other repository events, delivery log, redelivery, test pings and secret rotation."),
        (name = "Repository access", description = "Who can do what in a repository: members, teams, roles and invitations."),
        (name = "Files and policy", description = "Browsing and downloading files, and the collaboration policy that governs each path."),
        (name = "Locks", description = "Leased exclusive locks: taking, renewing, releasing and following them."),
        (name = "Commits and history", description = "Checking in changes, reading history, comparing revisions and verifying integrity."),
        (name = "Branches and tags", description = "Branches, tags and merges."),
        (name = "Pull requests", description = "Pull requests, reviews and line comments."),
        (name = "Issues", description = "Issues, their comments and timeline, labels and milestones."),
        (name = "Data transfer", description = "Pushing, fetching and uploading content, as used by the command-line client."),
        (name = "Usage and limits", description = "Storage usage, limits and resource owners."),
        (name = "Webhooks", description = "Server webhooks and their deliveries: account, organization and repository lifecycle and limit events."),
        (name = "Administration", description = "Server administration: accounts, invitations, announcements, restrictions and audit."),
    ),
    paths(
        health,
        ready::readyz,
        capabilities,
        setup_api::setup_status,
        setup_api::complete_setup,
        access_api::registration,
        access_api::register,
        access_api::verify_email,
        access_api::resend_verification,
        access_api::request_password_reset,
        access_api::reset_password,
        access_api::login,
        session_api::sign_in,
        session_api::current,
        session_api::sign_out,
        session_api::list_mine,
        session_api::end_mine,
        session_api::end_all_mine,
        oidc_api::sign_in_options,
        oidc_api::authorize,
        oidc_api::link,
        oidc_api::callback,
        oidc_api::list_identities,
        oidc_api::unlink_identity,
        access_api::change_password,
        self_service_api::list_emails,
        self_service_api::add_email,
        self_service_api::resend_email,
        self_service_api::set_primary_email,
        self_service_api::delete_email,
        self_service_api::get_commit_email,
        self_service_api::set_commit_email,
        self_service_api::get_preferences,
        self_service_api::update_preferences,
        self_service_api::rename_account,
        two_factor_api::two_factor_status,
        two_factor_api::begin_totp,
        two_factor_api::confirm_totp,
        two_factor_api::remove_factor,
        two_factor_api::recovery_codes,
        two_factor_api::verify_second_factor,
        passkeys_api::list_passkeys,
        passkeys_api::begin_registration,
        passkeys_api::finish_registration,
        passkeys_api::rename_passkey,
        passkeys_api::remove_passkey,
        passkeys_api::begin_verify,
        passkeys_api::finish_verify,
        passkeys_api::begin_sign_in,
        passkeys_api::finish_sign_in,
        requirements_api::notices,
        requirements_api::dismiss_notice,
        requirements_api::get_server_requirement,
        requirements_api::set_server_requirement,
        requirements_api::reset_two_factor,
        session_api::revoke_all_sessions,
        requirements_api::get_org_requirement,
        requirements_api::set_org_requirement,
        access_api::add_key,
        access_api::list_keys,
        access_api::delete_key,
        access_api::me,
        profile_api::get_profile,
        profile_api::list_starred,
        repo_api::fork_repo,
        repo_api::list_forks,
        repo_api::get_star,
        repo_api::put_star,
        repo_api::delete_star,
        profile_api::list_people,
        profile_api::update_profile,
        profile_api::put_avatar,
        profile_api::delete_avatar,
        profile_api::get_avatar,
        profile_api::get_org_profile,
        profile_api::update_org_profile,
        profile_api::put_org_avatar,
        profile_api::delete_org_avatar,
        profile_api::get_org_avatar,
        repo_api::my_locks,
        repo_api::my_lock_summary,
        owners_api::get_owner,
        owner_locks_api::owner_locks,
        owner_locks_api::owner_force_unlock,
        activity_api::my_activity,
        admin_api::list_accounts,
        server_invitation_api::add_account,
        server_invitation_api::resend_confirmation,
        server_invitation_api::list_invitations,
        server_invitation_api::create_invitation,
        server_invitation_api::revoke_invitation,
        announcement_api::list_announcements,
        announcement_api::get_announcement,
        announcement_api::list_all_announcements,
        announcement_api::create_announcement,
        announcement_api::update_announcement,
        announcement_api::delete_announcement,
        admin_api::approve,
        admin_api::disable,
        admin_api::enable,
        deletion_api::admin_delete_account,
        deletion_api::account_deletion_status,
        deletion_api::schedule_account_deletion,
        deletion_api::restore_account_deletion,
        deletion_api::admin_settings,
        deletion_api::send_test_email,
        admin_api::update_status,
        admin_api::grant_admin,
        admin_api::set_access_mode,
        admin_api::registration_settings,
        admin_api::set_registration_mode,
        admin_api::revoke_admin,
        admin_api::audit,
        admin_api::verify_audit,
        admin_api::create_org,
        admin_api::delete_org,
        admin_api::create_service_credential,
        admin_api::list_service_credentials,
        admin_api::revoke_service_credential,
        access_session_api::start,
        access_session_api::leave,
        access_session_api::list,
        access_session_api::end,
        access_session_api::mine,
        access_session_api::verify_mine,
        limits_api::list_limits,
        limits_api::owner_limits,
        limits_api::set_owner_limits,
        limits_api::owner_usage,
        limits_api::repo_usage,
        limits_api::repo_usage_breakdown,
        limits_api::set_repo_storage_cap,
        resource_owner_api::create_resource_owner,
        resource_owner_api::list_resource_owners,
        resource_owner_api::get_resource_owner,
        resource_owner_api::delete_resource_owner,
        resource_owner_api::set_resource_owner_limits,
        resource_owner_api::add_resource_owner_member,
        resource_owner_api::remove_resource_owner_member,
        resource_owner_api::resource_owner_usage,
        freeze_api::owner_freeze,
        freeze_api::freeze_owner,
        freeze_api::unfreeze_owner,
        freeze_api::repo_restriction,
        freeze_api::restrict_repo,
        freeze_api::lift_repo_restriction,
        webhook_api::list_webhook_event_types,
        webhook_api::create_webhook,
        webhook_api::list_webhooks,
        webhook_api::get_webhook,
        webhook_api::update_webhook,
        webhook_api::delete_webhook,
        webhook_api::rotate_webhook_secret,
        webhook_api::retire_webhook_secret,
        webhook_api::list_webhook_deliveries,
        webhook_api::redeliver_webhook,
        org_webhook_api::list_org_webhook_event_types,
        org_webhook_api::list_org_webhooks,
        org_webhook_api::create_org_webhook,
        org_webhook_api::get_org_webhook,
        org_webhook_api::update_org_webhook,
        org_webhook_api::delete_org_webhook,
        org_webhook_api::rotate_org_webhook_secret,
        org_webhook_api::retire_org_webhook_secret,
        org_webhook_api::list_org_webhook_deliveries,
        org_webhook_api::redeliver_org_webhook,
        org_webhook_api::ping_org_webhook,
        repo_webhook_api::list_repo_webhook_event_types,
        repo_webhook_api::list_repo_webhooks,
        repo_webhook_api::create_repo_webhook,
        repo_webhook_api::get_repo_webhook,
        repo_webhook_api::update_repo_webhook,
        repo_webhook_api::delete_repo_webhook,
        repo_webhook_api::rotate_repo_webhook_secret,
        repo_webhook_api::retire_repo_webhook_secret,
        repo_webhook_api::list_repo_webhook_deliveries,
        repo_webhook_api::redeliver_repo_webhook,
        repo_webhook_api::ping_repo_webhook,
        access_api::create_token,
        access_api::list_tokens,
        access_api::revoke_token,
        org_api::create_org,
        org_api::list_orgs,
        org_api::get_org,
        org_api::delete_org,
        org_api::org_audit,
        org_api::verify_org_audit,
        org_api::my_orgs,
        org_api::list_members,
        org_api::add_member,
        org_api::list_invitations,
        org_api::cancel_invitation,
        org_api::my_invitations,
        org_api::accept_invitation,
        org_api::decline_invitation,
        org_api::set_member_role,
        org_api::remove_member,
        org_settings_api::get_org_settings,
        org_settings_api::set_org_settings,
        repo_policy_api::get_repo_policy,
        repo_policy_api::set_repo_policy,
        repo_policy_api::set_creation_rule,
        repo_policy_api::remove_creation_rule,
        team_api::list_teams,
        team_api::create_team,
        team_api::get_team,
        team_api::update_team,
        team_api::delete_team,
        team_api::add_team_member,
        team_api::remove_team_member,
        team_api::list_repo_teams,
        team_api::set_repo_team,
        team_api::remove_repo_team,
        team_api::get_base_role,
        team_api::set_base_role,
        repo_api::list_repos,
        repo_api::explore_repos,
        repo_api::create_repo,
        repo_api::get_repo,
        repo_api::update_repo,
        repo_api::delete_repo,
        repo_api::put_icon,
        repo_api::delete_icon,
        repo_api::get_icon,
        repo_api::get_watch,
        repo_api::put_watch,
        repo_api::delete_watch,
        repo_api::list_watching,
        repo_api::repo_me,
        repo_api::add_user,
        repo_api::create_invite,
        repo_api::list_invites,
        repo_api::revoke_invite,
        repo_api::list_roles,
        repo_api::set_role,
        repo_api::list_members,
        repo_api::set_member,
        repo_api::remove_repo_member,
        list_locks,
        lock_summary,
        lock_stream_api::lock_events,
        list_files,
        list_collisions,
        tree,
        summary,
        get_content,
        checkout,
        release,
        renew,
        checkin,
        changeset,
        restore,
        force_unlock,
        preview_policy,
        get_policy,
        admin_api::list_repositories,
        admin_api::list_organizations,
        audit,
        put_object,
        put_chunk,
        missing_objects,
        assemble_object,
        history,
        history_authors,
        verify,
        list_commits,
        commit_messages,
        get_commit,
        snapshot,
        branch_api::list_branches,
        branch_api::compare,
        diff_api::diff,
        diff_api::commit_diff,
        diff_api::file_lines,
        branch_api::get_branch,
        branch_api::create_branch,
        branch_api::delete_branch,
        branch_api::rename_branch,
        archive_api::download_archive,
        tag_api::list_tags,
        tag_api::get_tag,
        tag_api::create_tag,
        tag_api::delete_tag,
        merge_api::preview_merge,
        merge_api::merge,
        pulls_api::list_pulls,
        pulls_api::create_pull,
        pulls_api::get_pull,
        pulls_api::update_pull,
        pulls_api::pull_commits,
        pulls_api::pull_diff,
        pulls_api::pull_events,
        pulls_api::comment_pull,
        pulls_api::close_pull,
        pulls_api::reopen_pull,
        pulls_api::merge_pull,
        issues_api::list_issues,
        issues_api::create_issue,
        issues_api::get_issue,
        issues_api::update_issue,
        issues_api::close_issue,
        issues_api::reopen_issue,
        issues_api::list_issue_comments,
        issues_api::create_issue_comment,
        issues_api::update_issue_comment,
        issues_api::delete_issue_comment,
        issues_api::issue_events,
        issues_api::add_issue_label,
        issues_api::remove_issue_label,
        issues_api::add_issue_assignee,
        issues_api::remove_issue_assignee,
        issues_api::issue_assignee_candidates,
        issues_api::list_issue_labels,
        issues_api::create_issue_label,
        issues_api::update_issue_label,
        issues_api::delete_issue_label,
        issues_api::list_milestones,
        issues_api::get_milestone,
        issues_api::create_milestone,
        issues_api::update_milestone,
        issues_api::delete_milestone,
        issues_api::set_issue_milestone,
        issues_api::clear_issue_milestone,
        issues_api::get_issue_settings,
        issues_api::set_issue_settings,
        reviews_api::list_reviews,
        reviews_api::submit_review,
        reviews_api::dismiss_review,
        reviews_api::list_threads,
        reviews_api::create_thread,
        reviews_api::reply_thread,
        reviews_api::resolve_thread,
        reviews_api::unresolve_thread,
        reviews_api::reviewer_candidates,
        reviews_api::request_reviewers,
        reviews_api::remove_reviewer,
        reviews_api::get_review_rule,
        reviews_api::set_review_rule,
        push_api::push,
        push_api::fetch,
        pack_api::push_packed,
        pack_api::store_packed,
        pack_api::fetch_packed,
        push_api::get_object
    ),
    components(schemas(
        api::Lock,
        api::LockAgent,
        api::BlockingLock,
        api::AgentCredential,
        api::LockPage,
        api::Revision,
        api::HistoryPage,
        api::HistoryAuthors,
        api::VerifyReport,
        api::VerifyProblem,
        api::Commit,
        api::CommitMessage,
        api::SignatureVerification,
        api::VerificationState,
        api::UnverifiedReason,
        api::CommitPage,
        api::Branch,
        api::BranchPage,
        api::BranchComparison,
        api::CompareChange,
        api::IssueState,
        api::IssueCloseReason,
        api::IssueOpeners,
        api::IssueSettings,
        api::IssueLabel,
        api::Milestone,
        api::CreateMilestone,
        api::UpdateMilestone,
        api::IssueMilestone,
        api::MilestonePage,
        api::CreateIssueLabel,
        api::UpdateIssueLabel,
        api::IssueSummary,
        api::Issue,
        api::IssuePage,
        api::CreateIssue,
        api::UpdateIssue,
        api::CloseIssue,
        api::IssueComment,
        api::IssueCommentPage,
        api::CreateIssueComment,
        api::UpdateIssueComment,
        api::IssueEvent,
        api::IssueEventPage,
        api::PullRequestState,
        api::PullRequestSummary,
        api::PullRequestPage,
        api::PullConflict,
        api::PullRequest,
        api::PullCommit,
        api::PullEventKind,
        api::PullEvent,
        api::CreatePullRequest,
        api::UpdatePullRequest,
        api::MergePullRequest,
        api::CommentPullRequest,
        api::PullReviewState,
        api::DiffSide,
        api::PullReviewDismissal,
        api::PullReview,
        api::PullLineComment,
        api::SubmitPullReview,
        api::DismissPullReview,
        api::PullThreadComment,
        api::PullThread,
        api::CreatePullThread,
        api::ReplyPullThread,
        api::RequestPullReviewers,
        api::PullReviewRequest,
        api::PullReviewerTeam,
        api::PullReviewerCandidates,
        api::PullReviewRule,
        api::PullReviewer,
        api::PullReviewBlock,
        api::PullReviewStatus,
        api::RepoDiff,
        api::CommitDiff,
        api::DiffFile,
        api::DiffHunk,
        api::DiffLine,
        api::DiffLineKind,
        api::DiffFileStatus,
        api::FileLines,
        api::CompareChangeKind,
        api::CompareStatus,
        api::CreateBranchRequest,
        api::Tag,
        api::CreateTagRequest,
        api::RenameBranchRequest,
        api::MergeFastForward,
        api::PushObject,
        api::PushRequest,
        api::PushResponse,
        api::PushedPath,
        api::PushCounts,
        api::PushRevisions,
        api::FetchRequest,
        api::FetchRef,
        api::FetchCommit,
        api::FetchResponse,
        api::PackedFetchRequest,
        api::PackedFetchMeta,
        api::PackedFetchFiles,
        api::MergeRequest,
        api::MergeResolution,
        api::MergeOutcome,
        api::MergeConflictKind,
        api::MergeSide,
        api::MergeInputs,
        api::MergeChange,
        api::MergeConflict,
        api::MergeReport,
        api::MergeConversion,
        api::StrandedVersion,
        api::LockableDisagreement,
        api::LockableDisagreementKind,
        api::SnapshotEntry,
        api::SnapshotPage,
        api::CheckoutRequest,
        api::ReleaseRequest,
        api::RenewRequest,
        api::RenewResponse,
        api::RestoreRequest,
        api::ForceUnlockRequest,
        api::PolicyPreviewRequest,
        api::MissingObjectsRequest,
        api::MissingObjectsResponse,
        api::AssembleObjectRequest,
        api::PolicyPreview,
        api::ActivePolicy,
        api::Role,
        api::OrgRole,
        api::AdminRepoEntry,
        api::AdminRepoPage,
        api::AdminOrgEntry,
        api::AdminOrgPage,
        api::PolicyRule,
        api::PolicyMode,
        api::PolicySource,
        api::PolicyPath,
        api::PolicyPathRule,
        api::AuditEntry,
        api::AuditPage,
        api::ActivityKind,
        api::ActivityPull,
        api::RecentActivity,
        api::RecentActivityPage,
        api::CheckinRequest,
        api::ChangesetEntry,
        api::ChangesetDeletion,
        api::ChangesetRequest,
        api::ChangesetResponse,
        api::PutObjectResponse,
        api::ErrorBody,
        api::FileEntry,
        api::FilePage,
        api::CollisionGroup,
        api::CollisionPage,
        api::ReadRef,
        api::RefKind,
        api::RepoPage,
        api::PeoplePage,
        api::PersonEntry,
        api::TreeEntryKind,
        api::TreeMode,
        api::TreeEntry,
        api::TreeListing,
        api::ActivityEntry,
        api::RepoSummary,
        api::Mode,
        api::FileMode,
        api::Person,
        api::SetupStatus,
        api::ServerAccess,
        api::AccessMode,
        api::ServerRegistration,
        api::SetupRequest,
        api::SetupCompleted,
        api::RegistrationInfo,
        api::ServerCapabilities,
        api::PackedPushMeta,
        api::RegisterRequest,
        api::Registered,
        api::VerifyEmailRequest,
        api::ResendVerificationRequest,
        api::PasswordResetRequest,
        api::PasswordResetConfirm,
        api::AccountInfo,
        api::DisableAccountRequest,
        api::LoginRequest,
        api::SessionInfo,
        api::SignInOptions,
        api::ExternalProviderInfo,
        api::ExternalIdentityInfo,
        api::WebSession,
        api::CallingCredential,
        api::CredentialKind,
        api::OidcLink,
        api::ChangePasswordRequest,
        api::AccountEmail,
        api::AddEmailRequest,
        api::CommitEmail,
        api::SetCommitEmailRequest,
        api::CommentOrder,
        api::Preferences,
        api::UpdatePreferencesRequest,
        api::TwoFactorFactor,
        api::Passkey,
        api::BeginPasskeyRequest,
        api::PasskeyDescriptor,
        api::PasskeyRp,
        api::PasskeyUser,
        api::PasskeyParam,
        api::PasskeySelection,
        api::PasskeyCreationOptions,
        api::PasskeyRegistrationBegun,
        api::PasskeyRequestOptions,
        api::PasskeyAuthenticationBegun,
        api::PasskeyAttestationResponse,
        api::PasskeyAttestationCredential,
        api::RegisterPasskeyRequest,
        api::PasskeyAssertionResponse,
        api::PasskeyAssertionCredential,
        api::PasskeyAssertionRequest,
        api::BeginPasskeySignInRequest,
        api::RenamePasskeyRequest,
        api::PasskeyRegistered,
        api::TwoFactorStatus,
        api::TwoFactorRequired,
        api::TwoFactorSetting,
        api::SetTwoFactorRequest,
        api::Notice,
        api::BeginTotpRequest,
        api::TotpEnrolment,
        api::CodeRequest,
        api::TotpConfirmed,
        api::RecoveryCodes,
        api::FreshCheck,
        api::RenameRequest,
        api::Renamed,
        api::AddUserRequest,
        api::CreateInviteRequest,
        api::InviteInfo,
        api::CreatedInvite,
        api::AddKeyRequest,
        api::SshKeyInfo,
        api::Account,
        api::Profile,
        api::UpdateProfileRequest,
        api::OrgProfile,
        api::UpdateOrgProfileRequest,
        api::ProfileVisibility,
        api::PublicProfile,
        api::PublicOwner,
        api::MyLock,
        api::OwnerLock,
        api::OwnerLockPage,
        api::OwnerForceUnlockRequest,
        api::OwnerLockRefusal,
        api::OwnerForceUnlockResult,
        api::MyLockPage,
        api::Me,
        api::OrgInfo,
        api::OrgInvitation,
        api::CreateOrgRequest,
        api::AdminCreateOrgRequest,
        api::CreateServiceCredentialRequest,
        api::ServiceCredentialInfo,
        api::CreatedServiceCredential,
        api::AccessSessionReason,
        api::StartAccessSessionRequest,
        api::AccessSessionReach,
        api::AccessSessionInfo,
        api::ActiveAccessSession,
        api::StartedAccessSession,
        api::Visibility,
        api::RepoInfo,
        api::RepoLink,
        api::RepoRef,
        api::ForkRepoRequest,
        api::StarState,
        api::StarredRepo,
        api::StarredRepoPage,
        api::WatchLevel,
        api::WatchState,
        api::SetWatchRequest,
        api::WatchedRepo,
        api::WatchedRepoPage,
        api::CreateRepoRequest,
        api::UpdateRepoRequest,
        api::CreateTokenRequest,
        api::TokenInfo,
        api::TokenPermission,
        api::RepositoryAccess,
        api::CreatedToken,
        api::RoleGrant,
        api::SetRoleRequest,
        api::Member,
        api::MemberPage,
        api::OrgMemberPage,
        api::SetMemberRequest,
        api::OrgSettingsInfo,
        api::SetOrgSettingsRequest,
        api::RepoBaseRole,
        api::SetBaseRoleRequest,
        api::ReadOnlySource,
        api::RepoPolicyInfo,
        api::CreationRuleInfo,
        api::SetRepoPolicyRequest,
        api::SetCreationRuleRequest,
        api::TeamInfo,
        api::TeamRepo,
        api::CreateTeamRequest,
        api::UpdateTeamRequest,
        api::RepoTeam,
        api::SetTeamRoleRequest,
        api::OwnerKind,
        api::Limits,
        api::OwnerLimits,
        api::OwnerLimitsEntry,
        api::OwnerFreeze,
        api::FreezeRequest,
        api::RepoRestriction,
        api::RepoRestrictionMode,
        api::RepoRestrictionState,
        api::RestrictRepoRequest,
        api::LimitsListing,
        api::ResourceOwner,
        api::CreateResourceOwnerRequest,
        api::ResourceOwnerMember,
        api::ResourceOwnerDetail,
        api::ResourceOwnerListing,
        api::SetResourceOwnerLimitsRequest,
        api::ResourceOwnerMemberUsage,
        api::ResourceOwnerUsage,
        api::SetLimitsRequest,
        api::Usage,
        api::RepoUsage,
        api::FolderUsage,
        api::PathUsage,
        api::RepoUsageBreakdown,
        api::SetRepoStorageCapRequest,
        api::RepoStorageCap,
        api::OwnerUsage,
        api::Event,
        api::LockStreamEvent,
        api::LockStreamPage,
        api::LimitKind,
        api::AccountCreatedData,
        api::AccountApprovedData,
        api::AccountDisabledData,
        api::AccountEnabledData,
        api::DeleteOwnAccountRequest,
        api::AccountDeletionStatus,
        api::AdminDeleteAccountRequest,
        api::AdminDeleteAccountResult,
        api::DeletionBlockers,
        api::SecondFactorMethod,
        api::AccountDeletionSettings,
        api::AdminSettings,
        api::EmailSettings,
        api::EmailCheck,
        api::TestEmailResult,
        api::MailerKind,
        api::ServerInvitationGrant,
        api::CreateServerInvitationRequest,
        api::ServerInvitationStatus,
        api::ServerInvitationInfo,
        api::CreatedServerInvitation,
        api::Announcement,
        api::AnnouncementPage,
        api::CreateAnnouncementRequest,
        api::UpdateAnnouncementRequest,
        api::AddAccountRequest,
        api::UpdateStatus,
        api::AdministratorSummary,
        api::StorageSettings,
        api::StorageKind,
        api::StorageStatus,
        api::CertificateSettings,
        api::CertificateState,
        api::ReadinessReport,
        api::ReadinessStatus,
        api::ReadinessCheck,
        api::ReadinessCheckStatus,
        api::AccountDeletionScheduledData,
        api::AccountDeletionRestoredData,
        api::AccountDeletedData,
        api::AccountRenamedData,
        api::OrganizationCreatedData,
        api::OrganizationDeletedData,
        api::RepositoryCreatedData,
        api::RepositoryRenamedData,
        api::RepositoryDeletedData,
        api::OwnerLimitsChangedData,
        api::RepositoryStorageCapChangedData,
        api::OwnerFrozenData,
        api::OwnerUnfrozenData,
        api::OwnerLimitReachedData,
        api::LockAcquiredData,
        api::LockReleasedData,
        api::LockExpiringData,
        api::LockExpiredData,
        api::LockForcedData,
        api::Webhook,
        api::WebhookSecretInfo,
        api::CreateWebhookRequest,
        api::UpdateWebhookRequest,
        api::CreatedWebhook,
        api::RotatedWebhookSecret,
        api::WebhookDelivery,
        api::WebhookEventTypeInfo,
        api::WebhookEventType,
        api::WebhookDeliveryStatus,
        api::WebhookDeliveryPage
    ))
)]
pub struct ApiDoc;

pub fn router(state: AppState) -> Router {
    router_with(state, request_limits::RequestLimits::default())
}

pub fn router_with(state: AppState, limits: request_limits::RequestLimits) -> Router {
    router_with_log(state, limits, observe::LogConfig::default())
}

pub fn router_with_log(
    state: AppState,
    limits: request_limits::RequestLimits,
    log: observe::LogConfig,
) -> Router {
    let drain = state.ready.drain.clone();
    let app = request_limits::apply(routes(state.clone()), limits).layer(catch_panics());
    let app = observe::layer(app, state, log)
        .layer(axum::middleware::from_fn_with_state(drain, shutdown::track))
        .layer(axum::middleware::map_response(
            content_type::baseline_headers,
        ));
    Router::new().fallback_service(
        tower::ServiceBuilder::new()
            .map_request(owner_path::canonicalize)
            .service(app),
    )
}

fn routes(state: AppState) -> Router {
    routes::routes(&state)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            self_service_api::moved_to_header,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            session_api::csrf_guard,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            setup_api::guard,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            session_api::trusted_cookies,
        ))
        .layer(axum::middleware::from_fn(log_internal))
        // Inside `route_info`, so a panicking handler's 500 keeps its route.
        .layer(catch_panics())
        .layer(axum::middleware::from_fn(observe::route_info))
        .with_state(state)
}

pub(crate) struct ApiError(pub(crate) PynError);

/// The detail kept out of an internal error's response body, carried to the logging layer.
#[derive(Clone)]
pub(crate) struct InternalDetail(pub(crate) String);

async fn log_internal(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let method = request.method().clone();
    let path = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map_or_else(|| "unmatched".into(), |m| m.as_str().to_string());
    let response = next.run(request).await;
    if let Some(InternalDetail(detail)) = response.extensions().get::<InternalDetail>() {
        tracing::error!(%method, %path, status = response.status().as_u16(), %detail, "request failed");
    }
    response
}

type PanicHandler = fn(Box<dyn std::any::Any + Send>) -> Response;

fn catch_panics() -> CatchPanicLayer<PanicHandler> {
    CatchPanicLayer::custom(panicked as PanicHandler)
}

fn panicked(payload: Box<dyn std::any::Any + Send>) -> Response {
    let detail = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or("no message");
    tracing::error!(%detail, "request handler panicked");
    let body = api::ErrorBody {
        code: "internal".into(),
        message: INTERNAL_MESSAGE.into(),
        blockers: None,
        pull_request: None,
        reason: None,
        methods: None,
        lock: None,
        request_id: observe::request_id(),
    };
    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
}

impl From<PynError> for ApiError {
    fn from(e: PynError) -> Self {
        Self(e)
    }
}

/// The HTTP status a domain error maps to.
fn status_for(e: &PynError) -> StatusCode {
    match e {
        PynError::LockHeld { .. }
        | PynError::AgentTokenExists(_)
        | PynError::PathCollision { .. }
        | PynError::LockLimitReached { .. }
        | PynError::LeaseLimitReached { .. }
        | PynError::RepoLimitReached { .. }
        | PynError::MemberLimitReached { .. }
        | PynError::OwnedOrgLimitReached { .. }
        | PynError::InviteLimitReached { .. }
        | PynError::StorageLimitReached { .. }
        | PynError::ForkStorageLimitReached { .. }
        | PynError::ForkLimitReached { .. }
        | PynError::LeftoverUploadLimitReached { .. }
        | PynError::RepoStorageLimitReached { .. }
        | PynError::StaleBase { .. }
        | PynError::StaleEdit(_)
        | PynError::LockRequired(_)
        | PynError::NotLocked(_)
        | PynError::UserExists(_)
        | PynError::ResourceOwnerExists(_)
        | PynError::ResourceOwnerNotEmpty(_)
        | PynError::EmailAlreadyConfirmed
        | PynError::EmailVerificationOff
        | PynError::EmailUnavailable
        | PynError::EmailRefused(_)
        | PynError::RepoExists(_)
        | PynError::OrgNotEmpty(_)
        | PynError::OrgDeleting(_)
        | PynError::UserNotOrgMember { .. }
        | PynError::AlreadyOrgMember { .. }
        | PynError::AlreadyInvited { .. }
        | PynError::TeamExists { .. }
        | PynError::LastOrgOwner(_)
        | PynError::LastAdmin(_)
        | PynError::LastServerAdmin
        | PynError::NameReserved(_)
        | PynError::AccountNotDisabled(_)
        | PynError::AccountFrozen(_)
        | PynError::AccountOwnsResources { .. }
        | PynError::KeyInUse
        | PynError::ExternalIdentityTaken
        | PynError::LastSignInMethod
        | PynError::AlreadyInitialised
        | PynError::ServiceCredentialExists(_)
        | PynError::WebhookSecretLimit(_)
        | PynError::WebhookLastSecret
        | PynError::WebhookLimitReached { .. }
        | PynError::WebhookDisabled(_)
        | PynError::BranchExists(_)
        | PynError::TagExists(_)
        | PynError::BranchNotMerged(_)
        | PynError::DefaultBranchPolicy { .. }
        | PynError::MergeConflict(_)
        | PynError::SubmoduleConflict(_)
        | PynError::MergeStale(_)
        | PynError::PullRequestExists(_)
        | PynError::LabelExists(_)
        | PynError::MilestoneExists(_)
        | PynError::PullRequestNotOpen { .. }
        | PynError::PullRequestDraft(_)
        | PynError::PullLocksHeld(_)
        | PynError::PullApprovalsRequired { .. }
        | PynError::PullChangesRequested { .. }
        | PynError::ReviewRequired { .. }
        | PynError::PolicyChanged
        | PynError::RoleChanged
        | PynError::PullHeadMoved(_)
        | PynError::NotFastForward(_)
        | PynError::ConfirmationRequired { .. } => StatusCode::CONFLICT,
        PynError::NotLockHolder(_)
        | PynError::OwnerFrozen { .. }
        | PynError::RepoDisabled { .. }
        | PynError::RepoReadOnly { .. }
        | PynError::Forbidden(_)
        | PynError::IssuesRestricted(_)
        | PynError::GrantNotHeld { .. }
        | PynError::FullSignInRequired
        | PynError::GrantRequired(_)
        | PynError::RegistrationClosed
        | PynError::InvalidSetupToken
        | PynError::AccountInactive(_)
        | PynError::AccountPendingDeletion { .. }
        | PynError::ServerAdminRequired
        | PynError::ServiceScopeRequired(_)
        | PynError::ServiceCredentialNotAllowed
        | PynError::AccessSessionNotAllowed
        | PynError::AgentNotAllowed
        | PynError::AgentTokensBlocked(_)
        | PynError::AccessSessionEnded
        | PynError::WebSessionRequired
        | PynError::NotNamespaceOwner(_)
        | PynError::NotOrgOwner(_)
        | PynError::NotOrgMember(_)
        | PynError::RepoCreateForbidden { .. }
        | PynError::ForkForbidden(..)
        | PynError::NotRepoMember(_)
        | PynError::ExternalNotLinked
        | PynError::PasswordSignInDisabled
        | PynError::FreshCheckRequired
        | PynError::TwoFactorEnrolmentRequired
        | PynError::PasswordChangeRequired
        | PynError::CsrfFailed
        | PynError::OriginNotAllowed => StatusCode::FORBIDDEN,
        PynError::PushUnsupported(_) | PynError::DigestMismatch { .. } => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        PynError::TooManyAttempts { .. } | PynError::UploadsBusy { .. } => {
            StatusCode::TOO_MANY_REQUESTS
        }
        PynError::ObjectTooLarge { .. }
        | PynError::PushTooLarge(_)
        | PynError::ArchiveTooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
        PynError::UnsupportedImage(_) => StatusCode::UNSUPPORTED_MEDIA_TYPE,
        PynError::PasskeysUnavailable | PynError::SecretKeyRequired => StatusCode::NOT_IMPLEMENTED,
        PynError::NotInitialised | PynError::ServerBusy => StatusCode::SERVICE_UNAVAILABLE,
        PynError::Unauthenticated(_)
        | PynError::SecondFactorRequired { .. }
        | PynError::SecondFactorInvalid
        | PynError::PasskeyInvalid { .. }
        | PynError::ExternalSignInFailed(_) => StatusCode::UNAUTHORIZED,
        PynError::ExternalProviderUnavailable(_) | PynError::EmailDeliveryFailed(_) => {
            StatusCode::BAD_GATEWAY
        }
        PynError::TokenNotFound(_)
        | PynError::ServiceCredentialNotFound(_)
        | PynError::AccessSessionNotFound(_)
        | PynError::WebhookNotFound(_)
        | PynError::PullRequestNotFound(_)
        | PynError::IssueNotFound(_)
        | PynError::IssueCommentNotFound(_)
        | PynError::LabelNotFound(_)
        | PynError::MilestoneNotFound(_)
        | PynError::ReviewNotFound(_)
        | PynError::ReviewThreadNotFound(_)
        | PynError::ServerInvitationNotFound(_)
        | PynError::AnnouncementNotFound(_)
        | PynError::WebhookSecretNotFound { .. }
        | PynError::WebhookDeliveryNotFound { .. }
        | PynError::UserNotFound(_)
        | PynError::ResourceOwnerNotFound(_)
        | PynError::OwnerNotFound(_)
        | PynError::EmailNotFound
        | PynError::AvatarNotFound(_)
        | PynError::IconNotFound(_)
        | PynError::KeyNotFound(_)
        | PynError::FactorNotFound(_)
        | PynError::PasskeyNotFound(_)
        | PynError::NoticeNotFound(_)
        | PynError::OidcNotConfigured
        | PynError::ExternalIdentityNotFound(_)
        | PynError::SessionNotFound(_)
        | PynError::PasswordResetOff
        | PynError::RepoNotFound(_)
        | PynError::OrgNotFound(_)
        | PynError::OrgMemberNotFound { .. }
        | PynError::OrgInvitationNotFound { .. }
        | PynError::TeamNotFound { .. }
        | PynError::TeamMemberNotFound { .. }
        | PynError::CreationRuleNotFound { .. }
        | PynError::ObjectNotFound(_)
        | PynError::PathNotFound(_) => StatusCode::NOT_FOUND,
        PynError::RevisionNotFound { .. }
        | PynError::CommitNotFound(_)
        | PynError::BranchNotFound(_)
        | PynError::TagNotFound(_)
        | PynError::RefNotFound(_) => StatusCode::NOT_FOUND,
        PynError::InvalidPath(_)
        | PynError::ReservedPathComponent { .. }
        | PynError::UnwritablePath { .. }
        | PynError::InvalidRules(_)
        | PynError::InvalidRequest(_)
        | PynError::PushInvalid(_)
        | PynError::AmbiguousCommit(_)
        | PynError::InvalidBranchName(_)
        | PynError::InvalidTagName(_)
        | PynError::InvalidInvite(_)
        | PynError::InvalidVerification(_)
        | PynError::InvalidPasswordReset(_)
        | PynError::InvalidRepoName(_)
        | PynError::ReservedName(_)
        | PynError::NotOrgRepo(_)
        | PynError::NotExclusive(_)
        | PynError::PathIsFolder(_)
        | PynError::LengthMismatch { .. }
        | PynError::ObjectMissing(_) => StatusCode::BAD_REQUEST,
        PynError::Storage(_) | PynError::HistoryCorrupt(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn second_factor_method(m: pyn_core::SecondFactorMethod) -> api::SecondFactorMethod {
    match m {
        pyn_core::SecondFactorMethod::Totp => api::SecondFactorMethod::Totp,
        pyn_core::SecondFactorMethod::Passkey => api::SecondFactorMethod::Passkey,
        pyn_core::SecondFactorMethod::Recovery => api::SecondFactorMethod::Recovery,
    }
}

const INTERNAL_MESSAGE: &str = "an internal error occurred; the server log has the details";

/// The message a client sees; an internal error's detail stays in the log.
fn public_message(e: &PynError) -> String {
    if is_internal(e) {
        INTERNAL_MESSAGE.to_string()
    } else {
        e.to_string()
    }
}

fn is_internal(e: &PynError) -> bool {
    matches!(e, PynError::Storage(_) | PynError::HistoryCorrupt(_))
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = status_for(&self.0);
        let internal = is_internal(&self.0);
        let body = api::ErrorBody {
            code: self.0.code().to_string(),
            message: public_message(&self.0),
            blockers: match &self.0 {
                PynError::AccountOwnsResources { repos, orgs, .. } => Some(api::DeletionBlockers {
                    repositories: repos.clone(),
                    organizations: orgs.clone(),
                }),
                _ => None,
            },
            pull_request: match self.0 {
                PynError::PullRequestExists(n) => Some(n),
                _ => None,
            },
            reason: match &self.0 {
                PynError::RepoDisabled { reason, .. } | PynError::RepoReadOnly { reason, .. } => {
                    Some(reason.clone())
                }
                _ => None,
            },
            methods: match &self.0 {
                PynError::SecondFactorRequired { methods } => {
                    Some(methods.iter().map(|m| second_factor_method(*m)).collect())
                }
                _ => None,
            },
            lock: match &self.0 {
                PynError::LockHeld {
                    path,
                    owner,
                    agent,
                    expires_at,
                } => Some(api::BlockingLock {
                    path: path.to_string(),
                    owner: owner.to_string(),
                    expires_at: *expires_at,
                    agent: agent.as_ref().map(agent_dto),
                }),
                _ => None,
            },
            request_id: observe::request_id(),
        };
        let mut res = (status, Json(body)).into_response();
        if internal {
            res.extensions_mut()
                .insert(InternalDetail(self.0.to_string()));
        }
        if let PynError::TooManyAttempts { retry_after_secs } = self.0 {
            res.headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from(retry_after_secs));
        }
        if matches!(self.0, PynError::UploadsBusy { .. }) {
            res.headers_mut().insert(RETRY_AFTER, HeaderValue::from(5));
        }
        if matches!(self.0, PynError::ServerBusy) {
            res.headers_mut().insert(RETRY_AFTER, HeaderValue::from(1));
        }
        res
    }
}

pub(crate) type ApiResult<T> = Result<T, ApiError>;

/// Finds a repository the caller may know about and what they may do there. Anyone with no part in a private
/// repository is told it does not exist.
pub(crate) async fn open_visible(
    state: &AppState,
    who: Option<&Identity>,
    owner: &str,
    name: &str,
) -> ApiResult<(OpenRepo, Principal)> {
    Ok(state.repos.open_visible(owner, name, who).await?)
}

fn read_ref_dto(at: &pyn_core::ReadAt) -> api::ReadRef {
    api::ReadRef {
        kind: match at.kind {
            pyn_core::RefKind::Branch => api::RefKind::Branch,
            pyn_core::RefKind::Tag => api::RefKind::Tag,
            pyn_core::RefKind::Commit => api::RefKind::Commit,
        },
        name: at.name.clone(),
        commit: at.commit.map(|c| c.to_hex()),
    }
}

pub(crate) fn agent_dto(agent: &pyn_core::Agent) -> api::LockAgent {
    api::LockAgent {
        id: agent.id.to_string(),
        name: agent.name.clone(),
    }
}

/// `l` as `viewer` may see it; every response that carries a lock is built here.
fn lock_dto(l: pyn_core::Lock, viewer: &Claimant) -> api::Lock {
    api::Lock {
        yours: viewer.yours(&l),
        agent: viewer.agent_of(&l).map(agent_dto),
        path: l.path.to_string(),
        owner: Some(l.holder.account().to_string()),
        identity: None,
        acquired_at: Some(l.acquired_at),
        expires_at: Some(l.expires_at),
        unmerged_changes: Vec::new(),
    }
}

/// What a listing of revisions shows of the commits `ids` name, once each.
async fn commit_subjects(
    service: &pyn_core::RepoService,
    ids: impl Iterator<Item = pyn_core::ObjectId>,
) -> Result<Vec<api::CommitSubject>, ApiError> {
    Ok(service
        .commit_subjects(ids)
        .await?
        .into_iter()
        .map(|c| api::CommitSubject {
            id: c.id.to_hex(),
            subject: c.subject,
            subject_truncated: c.subject_truncated,
            has_body: c.has_body,
            author: person_dto(c.author),
            created_at: c.created_at,
        })
        .collect())
}

fn revision_dto(r: pyn_core::Revision) -> api::Revision {
    let numbered = r.numbered();
    let created_at = r.own_time().filter(|_| numbered);
    api::Revision {
        id: numbered.then_some(r.id.0),
        path: r.path.to_string(),
        content: r.content.to_hex(),
        legacy_content: r.legacy_content,
        author: r.author.to_string(),
        author_current: None,
        author_public: None,
        author_identity: r.person.map(person_dto),
        hash_version: numbered.then_some(r.hash_version),
        message: r.legacy_message.map(|m| m.to_string()),
        created_at,
        written_at: r.created_at,
        restored_from: r.restored_from.map(|r| r.0),
        mode: r.mode.map(mode_dto),
        file_mode: file_mode_dto(r.file_mode),
        deleted: r.deleted,
        changeset: r.changeset,
        commit: r.commit.to_hex(),
        hash: numbered.then(|| r.hash.to_string()),
        previous: r.previous.map(|h| h.to_string()),
        base: r.base.map(|b| b.0),
        stranded: Vec::new(),
        verification: None,
    }
}

pub(crate) fn stranded_dto(v: pyn_core::StrandedVersion) -> api::StrandedVersion {
    api::StrandedVersion {
        path: v.path.to_string(),
        branch: v.branch,
        branch_owner: v.branch_owner.to_string(),
        revision: v.revision.map(|r| r.0),
        commit: v.commit.to_hex(),
        author: v.author.to_string(),
        author_current: None,
        author_public: None,
        created_at: v.created_at,
        conversion: v.conversion.map(|c| c.0),
    }
}

fn recorded_dto(r: pyn_core::Recorded) -> api::Revision {
    let mut dto = revision_dto(r.revision);
    dto.stranded = r.stranded.into_iter().map(stranded_dto).collect();
    dto
}

pub(crate) fn audit_entry_dto(e: pyn_core::AuditEvent, with_path: bool) -> api::AuditEntry {
    api::AuditEntry {
        id: e.id,
        at: e.at,
        actor: e.actor.to_string(),
        actor_current: None,
        actor_public: None,
        acting_admin: e.acting_admin.map(|a| a.to_string()),
        action: e.action.to_string(),
        path: e.path.filter(|_| with_path).map(|p| p.to_string()),
        detail: e.detail,
        times: e.times,
        hash: e.hash,
        previous: e.previous,
        request_id: e.request_id,
        operation_id: e.operation_id,
    }
}

fn person_dto(p: pyn_core::Person) -> api::Person {
    api::Person {
        name: p.name.to_string(),
        email: p.email.to_string(),
        offset_minutes: p.offset_minutes,
    }
}

fn file_mode_dto(m: pyn_core::FileMode) -> api::FileMode {
    match m {
        pyn_core::FileMode::Executable => api::FileMode::Executable,
        pyn_core::FileMode::Symlink => api::FileMode::Symlink,
        _ => api::FileMode::Regular,
    }
}

pub(crate) fn link_dto(c: pyn_core::LinkChange) -> api::SubmoduleChange {
    api::SubmoduleChange {
        path: c.path.to_string(),
        old: c.old.as_ref().map(pyn_core::link_hex),
        new: c.new.as_ref().map(pyn_core::link_hex),
    }
}

fn file_mode_from(m: Option<api::FileMode>) -> pyn_core::FileMode {
    match m.unwrap_or_default() {
        api::FileMode::Regular => pyn_core::FileMode::Regular,
        api::FileMode::Executable => pyn_core::FileMode::Executable,
        api::FileMode::Symlink => pyn_core::FileMode::Symlink,
    }
}

/// A listed version; a shared one has no number, hash or hash version.
fn version_dto(v: pyn_core::HistoryEntry) -> api::Revision {
    let v = match v {
        pyn_core::HistoryEntry::Numbered(r) => return revision_dto(*r),
        pyn_core::HistoryEntry::Shared(v) => v,
    };
    api::Revision {
        id: None,
        path: v.path.to_string(),
        content: v.content.to_hex(),
        legacy_content: None,
        author: v.author.to_string(),
        author_current: None,
        author_public: None,
        author_identity: None,
        hash_version: None,
        message: None,
        created_at: None,
        written_at: v.created_at,
        restored_from: v.restored_from.map(|r| r.0),
        mode: Some(mode_dto(pyn_core::Mode::Shared)),
        file_mode: file_mode_dto(v.file_mode),
        deleted: v.deleted,
        changeset: v.changeset,
        commit: v.commit.to_hex(),
        hash: None,
        previous: None,
        base: None,
        stranded: Vec::new(),
        verification: None,
    }
}

/// The commit with its signature's verification, which its revisions share.
fn commit_dto(
    c: pyn_core::Commit,
    versions: Vec<pyn_core::HistoryEntry>,
    verification: api::SignatureVerification,
) -> api::Commit {
    let mut revisions: Vec<_> = versions.into_iter().map(version_dto).collect();
    for r in &mut revisions {
        r.verification = Some(verification.clone());
    }
    api::Commit {
        id: c.id.to_hex(),
        parents: c.parents.iter().map(|p| p.to_hex()).collect(),
        tree: c.tree.to_hex(),
        author: person_dto(c.author),
        author_current: None,
        author_public: None,
        committer: person_dto(c.committer),
        created_at: c.created_at,
        authored_at: Some(c.authored_at),
        message: c.message,
        signature: c.signature,
        verification: Some(verification),
        changeset: c.changeset,
        revisions,
    }
}

#[utoipa::path(get, tag = "Server", summary = "Check that the server is up", path = "/healthz", responses((status = 200, body = String)))]
async fn health(State(s): State<AppState>) -> ([(&'static str, &'static str); 1], &'static str) {
    let dev = if s.dev_auth.is_some() { "on" } else { "off" };
    ([(DEV_AUTH_HEADER, dev)], "ok")
}

/// `/healthz` response header that states whether development auth is on.
pub const DEV_AUTH_HEADER: &str = "x-pyn-dev-auth";

#[utoipa::path(get, tag = "Server", summary = "Get the server's version and supported features", path = "/v1/capabilities", responses((status = 200, body = api::ServerCapabilities)))]
async fn capabilities(State(s): State<AppState>) -> Json<api::ServerCapabilities> {
    Json(api::ServerCapabilities {
        local_commits: true,
        passkeys: s.access.passkeys_available(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        revision: option_env!("PYN_REVISION")
            .filter(|r| !r.is_empty())
            .map(str::to_string),
        packed_transfer: true,
        push_restores: true,
        push_side_commits: true,
        agent_tokens: true,
        push_import: true,
        push_edited_from: true,
        push_empty_commits: true,
        submodules: true,
    })
}

/// A page size from a `limit` parameter: 50 when omitted, at least 1 and at most 200.
pub(crate) fn page_size(limit: Option<usize>) -> usize {
    limit.unwrap_or(50).clamp(1, 200)
}

#[derive(Deserialize)]
struct LockListQuery {
    filter: Option<String>,
    path: Option<String>,
    after: Option<String>,
    limit: Option<usize>,
}

/// List a repository's locks
///
/// Readable without credentials when the repository is public; otherwise 404 unless the caller has a role. A caller
/// with no role sees only the locked paths.
#[utoipa::path(get, tag = "Locks", path = "/v1/repos/{owner}/{name}/locks",
    params(RepoAddress,
           ("filter" = Option<String>, Query, description = "`mine`: only the caller's locks, those of their agent tokens included (an agent token: only its own; none without a sign-in); `expiring`: only leases ending within the server's `lock.expiring` lead (30 minutes by default); `stale`: leases that ran out and are not yet swept, instead of live locks; every live lock if omitted"),
           ("path" = Option<String>, Query, description = "only the lock on this path: a page of at most one lock"),
           ("after" = Option<String>, Query, description = "return locks after this path"),
           ("limit" = Option<usize>, Query, description = "page size, default 50, max 200")),
    responses((status = 200, body = api::LockPage, description = "live locks ordered by path"),
              (status = 400, body = api::ErrorBody, description = "invalid_request for an unknown filter, or invalid_path for a malformed `path` or `after`")))]
async fn list_locks(
    State(s): State<AppState>,
    RepoReader {
        repo,
        principal,
        identity,
    }: RepoReader,
    Query(q): Query<LockListQuery>,
) -> ApiResult<Json<api::LockPage>> {
    let view = match q.filter.as_deref() {
        None => pyn_core::LockView::All,
        Some("mine") if identity.is_some() => {
            pyn_core::LockView::HeldBy(principal.claimant().holder().clone())
        }
        Some("mine") => {
            return Ok(Json(api::LockPage {
                locks: Vec::new(),
                next_after: None,
            }));
        }
        Some("expiring") => pyn_core::LockView::ExpiringWithin(s.repos.lock_expiring_lead()),
        Some("stale") => pyn_core::LockView::Stale,
        Some(other) => {
            return Err(PynError::InvalidRequest(format!(
                "filter is not mine, expiring or stale: {other:?}"
            ))
            .into());
        }
    };
    let path = q.path.map(RepoPath::new).transpose()?;
    let after = q.after.map(RepoPath::new).transpose()?;
    let (found, next_after) = repo
        .service
        .lock_page(&view, path.as_ref(), after.as_ref(), page_size(q.limit))
        .await?;
    let viewer = principal.claimant();
    let mut locks: Vec<_> = found.into_iter().map(|l| lock_dto(l, &viewer)).collect();
    self_service_api::annotate_held(&s, &principal, locks.iter_mut()).await?;
    Ok(Json(api::LockPage { locks, next_after }))
}

/// Count a repository's locks
///
/// Readable without credentials when the repository is public; otherwise 404 unless the caller has a role.
#[utoipa::path(get, tag = "Locks", path = "/v1/repos/{owner}/{name}/locks/summary",
    params(RepoAddress),
    responses((status = 200, body = api::RepoLockSummary, description = "the repository's live lock count, without the list")))]
async fn lock_summary(
    RepoReader { repo, .. }: RepoReader,
) -> ApiResult<Json<api::RepoLockSummary>> {
    Ok(Json(api::RepoLockSummary {
        live: repo.service.lock_count().await?,
    }))
}

#[utoipa::path(post, tag = "Locks", path = "/v1/repos/{owner}/{name}/checkout", params(RepoAddress), request_body = api::CheckoutRequest, responses(
    (status = 200, body = api::Lock, description = "The lock; `unmerged_changes` names other branches with a revision of the path the locking branch lacks"),
    (status = 409, body = api::ErrorBody, description = "lock_held, lock_limit_reached or stale_base; with lock_held, `lock` names the holder"),
    (status = 400, body = api::ErrorBody, description = "not_exclusive (under the branch's effective policy), path_is_folder (the path is a folder on the branch), invalid_path, ambiguous_commit, or invalid_request for an empty or non-hex base_commit"),
    (status = 403, body = api::ErrorBody, description = "forbidden: a base_commit also needs contents read"),
    (status = 404, body = api::ErrorBody, description = "branch_not_found, or commit_not_found for an unknown base_commit"),
))]
/// Lock an exclusive path for the caller
async fn checkout(
    caller: RepoCaller,
    Json(req): Json<api::CheckoutRequest>,
) -> ApiResult<Json<api::Lock>> {
    let path = RepoPath::new(req.path)?;
    let branch = &caller
        .repo
        .service
        .branch_or_default(req.branch.as_deref())
        .await?;
    let taking = match req.take_over {
        true => pyn_core::Taking::Over,
        false => pyn_core::Taking::Free,
    };
    let lock = match req.base_commit.as_deref() {
        Some(spec) => {
            caller.require(pyn_core::GrantNeed::new(
                pyn_core::TokenResource::Contents,
                pyn_core::GrantLevel::Read,
            ))?;
            caller
                .repo
                .service
                .checkout_from_as(branch, &path, &caller.principal, spec, taking)
                .await?
        }
        None => {
            let folders = match caller.may_read_contents() {
                true => pyn_core::Folders::Refuse,
                false => pyn_core::Folders::Ignore,
            };
            caller
                .repo
                .service
                .checkout_with(
                    branch,
                    &path,
                    &caller.principal,
                    req.base_revision.map(RevisionId),
                    taking,
                    folders,
                )
                .await?
        }
    };
    let mut dto = lock_dto(lock, &caller.principal.claimant());
    // The lock is already held, so a failed lookup must not turn the grant into an error.
    let unmerged = caller.repo.service.unmerged_changes(branch, &path).await;
    dto.unmerged_changes = unmerged
        .unwrap_or_default()
        .into_iter()
        .map(|c| api::UnmergedChange {
            branch: c.branch,
            revision: c.revision.map(|r| r.0),
            commit: Some(c.commit.to_hex()),
            author: c.author.to_string(),
            at: c.at,
        })
        .collect();
    Ok(Json(dto))
}

#[utoipa::path(post, tag = "Locks", path = "/v1/repos/{owner}/{name}/release", params(RepoAddress), request_body = api::ReleaseRequest, responses(
    (status = 204),
    (status = 403, body = api::ErrorBody, description = "not_lock_holder"),
))]
/// Unlock a path the caller, or one of their own agent tokens, holds
async fn release(
    RepoCaller {
        repo,
        principal: who,
        ..
    }: RepoCaller,
    Json(req): Json<api::ReleaseRequest>,
) -> ApiResult<StatusCode> {
    repo.service
        .release(&RepoPath::from_stored(req.path)?, &who)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(post, tag = "Locks", path = "/v1/repos/{owner}/{name}/renew", params(RepoAddress), request_body = api::RenewRequest, responses(
    (status = 200, body = api::RenewResponse),
    (status = 403, body = api::ErrorBody, description = "not_lock_holder: a named path has no live lock of the caller; nothing is renewed"),
    (status = 409, body = api::ErrorBody, description = "lease_limit_reached: a named lock already ends at the policy's max_lease_hours; nothing is renewed"),
    (status = 400, body = api::ErrorBody, description = "invalid_path, or invalid_request for more than 10000 paths"),
))]
/// Renew the locks you hold
///
/// Extend the leases of locks the caller holds, every one in the repository when no paths are named. Takes no new slot.
async fn renew(
    RepoCaller {
        repo,
        principal: who,
        ..
    }: RepoCaller,
    Json(req): Json<api::RenewRequest>,
) -> ApiResult<Json<api::RenewResponse>> {
    let paths = req
        .paths
        .into_iter()
        .map(RepoPath::from_stored)
        .collect::<Result<Vec<_>, _>>()?;
    let renewal = repo.service.renew(&paths, &who).await?;
    let viewer = who.claimant();
    let shown = |locks: Vec<_>| locks.into_iter().map(|l| lock_dto(l, &viewer)).collect();
    Ok(Json(api::RenewResponse {
        renewed: shown(renewal.renewed),
        at_limit: shown(renewal.at_limit),
    }))
}

#[utoipa::path(post, tag = "Commits and history", summary = "Check in one file", path = "/v1/repos/{owner}/{name}/checkin", params(RepoAddress), request_body = api::CheckinRequest, responses(
    (status = 200, body = api::Revision),
    (status = 409, body = api::ErrorBody, description = "path_collision when the write adds another spelling of a path the branch has; lock_required, lock_held or stale_base; review_required when the default branch needs approvals and the caller is not a repository administrator; policy_changed when a policy commit or a review rule change landed while the write was checked (send it again)"),
    (status = 400, body = api::ErrorBody, description = "object_missing, invalid_path (also for a path no client can write), invalid_rules for a malformed .pyn/pyn.toml, ambiguous_commit, or invalid_request for an empty or non-hex base_commit"),
    (status = 403, body = api::ErrorBody, description = "checking in .pyn/pyn.toml needs the edit_policy permission"),
    (status = 404, body = api::ErrorBody, description = "branch_not_found, or commit_not_found for an unknown base_commit"),
))]
async fn checkin(
    State(s): State<AppState>,
    RepoCaller {
        repo,
        principal: who,
        ..
    }: RepoCaller,
    Json(req): Json<api::CheckinRequest>,
) -> ApiResult<Json<api::Revision>> {
    let base = match req.base_commit {
        Some(commit) => pyn_core::Base::Commit(commit),
        None => pyn_core::Base::Revision(req.base_revision.map(RevisionId)),
    };
    let recorded = repo
        .service
        .checkin_based(
            &repo
                .service
                .branch_or_default(req.branch.as_deref())
                .await?,
            &who,
            &RepoPath::new(req.path)?,
            parse_object_id(repo.service.algorithm(), &req.content)?,
            file_mode_from(req.file_mode),
            &base,
            req.message,
        )
        .await?;
    let mut revision = [recorded_dto(recorded)];
    self_service_api::annotate_revisions(&s, &mut revision).await?;
    let [revision] = revision;
    Ok(Json(revision))
}

#[utoipa::path(post, tag = "Commits and history", path = "/v1/repos/{owner}/{name}/changesets", params(RepoAddress), request_body = api::ChangesetRequest, responses(
    (status = 200, body = api::ChangesetResponse),
    (status = 409, body = api::ErrorBody, description = "path_collision when the write adds another spelling of a path the branch has; lock_required, lock_held or stale_base; review_required when the default branch needs approvals and the caller is not a repository administrator; policy_changed when a policy commit or a review rule change landed while the write was checked (send it again); nothing was checked in"),
    (status = 400, body = api::ErrorBody, description = "object_missing, invalid_path (also for a path no client can write; removing one is allowed), or ambiguous_commit, or invalid_request for an empty changeset, a repeated path, .pyn/pyn.toml or a non-hex base_commit"),
    (status = 404, body = api::ErrorBody, description = "branch_not_found, commit_not_found for an unknown base_commit, or path_not_found for a deletion of a path the branch does not have"),
))]
/// Check several paths in and remove others atomically as one commit with one message
async fn changeset(
    State(s): State<AppState>,
    RepoCaller {
        repo,
        principal: who,
        ..
    }: RepoCaller,
    Json(req): Json<api::ChangesetRequest>,
) -> ApiResult<Json<api::ChangesetResponse>> {
    let mut commits = std::collections::BTreeMap::new();
    let entries = req
        .entries
        .into_iter()
        .map(|e| {
            let path = RepoPath::new(e.path)?;
            if let Some(commit) = e.base_commit {
                commits.insert(path.clone(), commit);
            }
            Ok(ChangeEntry {
                path,
                content: parse_object_id(repo.service.algorithm(), &e.content)?,
                file_mode: file_mode_from(e.file_mode),
                base: e.base_revision.map(RevisionId),
            })
        })
        .collect::<Result<Vec<_>, PynError>>()?;
    let deletions = req
        .deletions
        .into_iter()
        .map(|d| {
            let path = RepoPath::from_stored(d.path)?;
            if let Some(commit) = d.base_commit {
                commits.insert(path.clone(), commit);
            }
            Ok(Deletion {
                path,
                base: d.base_revision.map(RevisionId),
            })
        })
        .collect::<Result<Vec<_>, PynError>>()?;
    let revs = repo
        .service
        .checkin_changes_from(
            &repo
                .service
                .branch_or_default(req.branch.as_deref())
                .await?,
            &who,
            entries,
            deletions,
            &commits,
            req.message,
        )
        .await?;
    let changeset = revs
        .first()
        .and_then(|r| r.changeset.clone())
        .unwrap_or_default();
    let mut revisions: Vec<_> = revs.into_iter().map(revision_dto).collect();
    self_service_api::annotate_revisions(&s, &mut revisions).await?;
    Ok(Json(api::ChangesetResponse {
        changeset,
        revisions,
    }))
}

#[utoipa::path(post, tag = "Commits and history", summary = "Restore an earlier revision of a file", path = "/v1/repos/{owner}/{name}/restore", params(RepoAddress), request_body = api::RestoreRequest, responses(
    (status = 200, body = api::Revision),
    (status = 403, body = api::ErrorBody, description = "needs the restore permission"),
    (status = 404, body = api::ErrorBody, description = "branch_not_found"),
    (status = 409, body = api::ErrorBody, description = "path_collision when the write adds another spelling of a path the branch has; lock_required, lock_held, stale_base or confirmation_required; review_required when the default branch needs approvals and the caller is not a repository administrator; policy_changed when a policy commit or a review rule change landed while the write was checked (send it again)"),
    (status = 400, body = api::ErrorBody, description = "invalid_path for a path no client can write"),
))]
async fn restore(
    State(s): State<AppState>,
    RepoCaller {
        repo,
        principal: who,
        ..
    }: RepoCaller,
    Json(req): Json<api::RestoreRequest>,
) -> ApiResult<Json<api::Revision>> {
    let source = match (req.commit, req.revision) {
        (Some(commit), _) => RestoreSource::Commit(commit),
        (None, Some(id)) => RestoreSource::Revision(RevisionId(id)),
        (None, None) => {
            return Err(PynError::InvalidRequest("name a `revision` or a `commit`".into()).into());
        }
    };
    let recorded = repo
        .service
        .restore_recorded(
            &repo
                .service
                .branch_or_default(req.branch.as_deref())
                .await?,
            &who,
            &RepoPath::new(req.path)?,
            source,
            RevisionId(req.base_revision),
            &req.confirm,
            req.message,
        )
        .await?;
    let mut revision = [recorded_dto(recorded)];
    self_service_api::annotate_revisions(&s, &mut revision).await?;
    let [revision] = revision;
    Ok(Json(revision))
}

/// The request body as a reader, with the length its `Content-Length` header (or an exact body size) declares.
pub(crate) fn upload(
    headers: &HeaderMap,
    body: axum::body::Body,
) -> Result<(pyn_core::ObjectReader, u64), PynError> {
    use axum::body::HttpBody;
    use futures_util::TryStreamExt;
    let declared = headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .or_else(|| body.size_hint().exact())
        .ok_or_else(|| {
            PynError::InvalidRequest(
                "a Content-Length header declaring the size is required".into(),
            )
        })?;
    let reader =
        tokio_util::io::StreamReader::new(body.into_data_stream().map_err(std::io::Error::other));
    Ok((Box::pin(reader), declared))
}

#[utoipa::path(put, tag = "Data transfer", summary = "Upload a file object", path = "/v1/repos/{owner}/{name}/objects", params(RepoAddress), request_body(content = Vec<u8>, content_type = "application/octet-stream", description = "the content; its `Content-Length` is the declared length that the blob id's header covers"),
    responses((status = 200, body = api::PutObjectResponse, description = "the content's git blob id"),
              (status = 400, body = api::ErrorBody, description = "invalid_request without a `Content-Length`; length_mismatch when the body is not that long"),
              (status = 413, body = api::ErrorBody, description = "object_too_large: the upload exceeds the server's per-object limit"),
              (status = 429, body = api::ErrorBody, description = "uploads_busy: too many uploads by this user or on the server; Retry-After says how many seconds to wait")))]
async fn put_object(
    State(s): State<AppState>,
    headers: HeaderMap,
    RepoCaller {
        repo: open,
        principal: who,
        ..
    }: RepoCaller,
    body: axum::body::Body,
) -> ApiResult<Json<api::PutObjectResponse>> {
    let _permit = s.repos.upload_permit(&who.user)?;
    let (reader, len) = upload(&headers, body)?;
    let id = open
        .service
        .upload(reader, Keying::Blob { len }, Some(MAX_OBJECT_BYTES), len)
        .await?;
    Ok(Json(api::PutObjectResponse {
        content: id.to_hex(),
    }))
}

#[utoipa::path(put, tag = "Data transfer", summary = "Upload a chunk of a large file", path = "/v1/repos/{owner}/{name}/objects/chunk", params(RepoAddress), request_body(content = Vec<u8>, content_type = "application/octet-stream", description = "one chunk, at most 4 MiB"),
    responses((status = 200, body = api::PutObjectResponse, description = "the chunk's key: the SHA-256 hex of its bytes"),
              (status = 400, body = api::ErrorBody, description = "invalid_request for a chunk over 4 MiB"),
              (status = 413, body = api::ErrorBody, description = "object_too_large"),
              (status = 429, body = api::ErrorBody, description = "uploads_busy: too many uploads by this user or on the server; Retry-After says how many seconds to wait")))]
async fn put_chunk(
    State(s): State<AppState>,
    RepoCaller {
        repo: open,
        principal: who,
        ..
    }: RepoCaller,
    body: axum::body::Body,
) -> ApiResult<Json<api::PutObjectResponse>> {
    let _permit = s.repos.upload_permit(&who.user)?;
    use futures_util::TryStreamExt;
    let reader =
        tokio_util::io::StreamReader::new(body.into_data_stream().map_err(std::io::Error::other));
    let key = open
        .service
        .upload(
            Box::pin(reader),
            Keying::Raw,
            Some(pyn_chunk::MAX_CHUNK as u64),
            pyn_chunk::MAX_CHUNK as u64,
        )
        .await
        .map_err(|e| match e {
            PynError::ObjectTooLarge { limit } => {
                PynError::InvalidRequest(format!("a chunk is at most {limit} bytes"))
            }
            other => other,
        })?;
    Ok(Json(api::PutObjectResponse {
        content: key.to_hex(),
    }))
}

const MAX_HASHES_PER_REQUEST: usize = 10_000;

fn parse_object_id(
    algorithm: pyn_core::Algorithm,
    text: &str,
) -> Result<pyn_core::ObjectId, PynError> {
    let lowercase = !text.bytes().any(|b| b.is_ascii_uppercase());
    pyn_core::ObjectId::from_hex(algorithm, text)
        .ok()
        .filter(|_| lowercase)
        .ok_or_else(|| {
            let hash = match algorithm {
                pyn_core::Algorithm::Sha1 => "SHA-1",
                pyn_core::Algorithm::Sha256 => "SHA-256",
            };
            PynError::InvalidRequest(format!("{text:?} is not a {hash} hex id"))
        })
}

#[utoipa::path(post, tag = "Data transfer", summary = "Find which objects the server lacks", path = "/v1/repos/{owner}/{name}/objects/missing", params(RepoAddress), request_body = api::MissingObjectsRequest, responses(
    (status = 200, body = api::MissingObjectsResponse, description = "the requested hashes this repository cannot reference yet: not uploaded through it and not named by one of its revisions"),
    (status = 400, body = api::ErrorBody, description = "invalid_request for a malformed hash or more than 10000 hashes"),
))]
async fn missing_objects(
    RepoCaller { repo: open, .. }: RepoCaller,
    Json(req): Json<api::MissingObjectsRequest>,
) -> ApiResult<Json<api::MissingObjectsResponse>> {
    if req.hashes.len() > MAX_HASHES_PER_REQUEST {
        return Err(PynError::InvalidRequest(format!(
            "ask about at most {MAX_HASHES_PER_REQUEST} hashes at a time"
        ))
        .into());
    }
    let ids = req
        .hashes
        .iter()
        .map(|t| parse_object_id(open.service.algorithm(), t))
        .collect::<Result<Vec<_>, _>>()?;
    let missing = open.service.missing_objects(&ids).await?;
    Ok(Json(api::MissingObjectsResponse {
        missing: missing.iter().map(|id| id.to_hex()).collect(),
    }))
}

#[utoipa::path(post, tag = "Data transfer", summary = "Assemble a large file from uploaded chunks", path = "/v1/repos/{owner}/{name}/objects/assemble", params(RepoAddress), request_body = api::AssembleObjectRequest, responses(
    (status = 200, body = api::PutObjectResponse, description = "the blob id of the chunks' concatenation, ready to check in"),
    (status = 400, body = api::ErrorBody, description = "invalid_request for an empty list, a malformed hash, an oversized chunk or too many chunks; object_missing when a chunk was not uploaded"),
    (status = 413, body = api::ErrorBody, description = "object_too_large"),
))]
async fn assemble_object(
    RepoCaller { repo: open, .. }: RepoCaller,
    Json(req): Json<api::AssembleObjectRequest>,
) -> ApiResult<Json<api::PutObjectResponse>> {
    if u64::try_from(req.chunks.len()).unwrap_or(u64::MAX) > MAX_ASSEMBLY_CHUNKS {
        return Err(PynError::InvalidRequest("too many chunks".into()).into());
    }
    let chunks = req
        .chunks
        .iter()
        .map(|c| parse_object_id(open.service.algorithm(), c))
        .collect::<Result<Vec<_>, _>>()?;
    let hash = open
        .service
        .assemble(&chunks, Some(MAX_OBJECT_BYTES))
        .await?;
    Ok(Json(api::PutObjectResponse {
        content: hash.to_hex(),
    }))
}

struct HistoryQuery {
    branch: Option<String>,
    reference: Option<String>,
    path: Option<String>,
    filter: Option<String>,
    before: Option<String>,
    limit: Option<usize>,
    since: Option<String>,
    until: Option<String>,
    order: Option<String>,
}

impl HistoryQuery {
    /// Reads the pairs by hand because the repeatable `author` parameter does not fit a typed query.
    fn from_pairs(raw: &[(String, String)]) -> Result<Self, PynError> {
        let one = |key: &str| raw.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
        Ok(Self {
            branch: one("branch"),
            reference: one("ref"),
            path: one("path"),
            filter: one("filter"),
            before: one("before"),
            limit: one("limit")
                .map(|v| {
                    v.parse().map_err(|_| {
                        PynError::InvalidRequest(format!("limit is not a number: {v:?}"))
                    })
                })
                .transpose()?,
            since: one("since"),
            until: one("until"),
            order: one("order"),
        })
    }
}

fn authors_param(raw: &[(String, String)]) -> Vec<String> {
    raw.iter()
        .filter(|(k, _)| k == "author")
        .map(|(_, v)| v.clone())
        .collect()
}

/// List the history of a repository or path
///
/// Readable without credentials when the repository is public; otherwise 404 unless the caller has a role.
#[utoipa::path(get, tag = "Commits and history", path = "/v1/repos/{owner}/{name}/history",
    params(RepoAddress,
           ("branch" = Option<String>, Query, description = "the branch to read; the default branch if omitted"),
           ("ref" = Option<String>, Query, description = "a branch, tag or commit id (or unique abbreviation) to read at, tried in that order; excludes branch"),
           ("path" = Option<String>, Query, description = "one path's revisions, newest first, paged; excludes filter"),
           ("order" = Option<String>, Query, description = "`newest`, the only order of one path's revisions; with path only"),
           ("filter" = Option<String>, Query, description = "glob over paths for repository history; no slash matches at any depth"),
           ("before" = Option<String>, Query, description = "the previous page's next_cursor, for repository history and for path; a filtered or long page may be empty and still give one"),
           ("limit" = Option<usize>, Query, description = "page size, default 50, max 200"),
           ("author" = Option<Vec<String>>, Query, description = "keep revisions written by this account name (as in the revision's `author`); repeatable, any of them matches; repository history only"),
           ("since" = Option<String>, Query, description = "keep revisions made at or after this RFC 3339 instant; repository history only"),
           ("until" = Option<String>, Query, description = "keep revisions made at or before this RFC 3339 instant; repository history only")),
    responses((status = 200, body = api::HistoryPage),
              (status = 404, body = api::ErrorBody, description = "branch_not_found, or ref_not_found when ref names no branch, tag or commit"),
              (status = 400, body = api::ErrorBody, description = "invalid_request for a bad filter, cursor, order or timestamp, order without path, path combined with filter, path combined with author, since or until, or ref with branch; ambiguous_commit for a ref abbreviating several commits")))]
async fn history(
    State(s): State<AppState>,
    RepoReader { repo, .. }: RepoReader,
    Query(raw): Query<Vec<(String, String)>>,
) -> ApiResult<Json<api::HistoryPage>> {
    let q = HistoryQuery::from_pairs(&raw)?;
    let at = repo
        .service
        .read_at(q.branch.as_deref(), q.reference.as_deref())
        .await?;
    let mut by = pyn_core::HistoryBy {
        path: None,
        authors: authors_param(&raw),
        since: q
            .since
            .as_deref()
            .map(|t| rfc3339("since", t))
            .transpose()?,
        until: q
            .until
            .as_deref()
            .map(|t| rfc3339("until", t))
            .transpose()?,
    };
    if let Some(order) = q.order.as_deref()
        && order != "newest"
    {
        return Err(PynError::InvalidRequest(format!("order is newest, not {order:?}")).into());
    }
    if q.order.is_some() && q.path.is_none() {
        return Err(PynError::InvalidRequest("order needs path".into()).into());
    }
    let before = q.before.as_deref().map(HistoryCursor::decode).transpose()?;
    let page = if let Some(path) = q.path {
        if by.has_who_or_when() {
            return Err(PynError::InvalidRequest(
                "path cannot be combined with author, since or until".into(),
            )
            .into());
        }
        if q.filter.is_some() {
            return Err(
                PynError::InvalidRequest("path cannot be combined with filter".into()).into(),
            );
        }
        let path = RepoPath::from_stored(path)?;
        repo.service
            .path_log_at(&at, &path, before.as_ref(), q.limit)
            .await?
    } else {
        by.path = q.filter.as_deref().map(PathFilter::new).transpose()?;
        repo.service
            .repo_history_by_at(&at, &by, before.as_ref(), q.limit)
            .await?
    };
    let commits = commit_subjects(&repo.service, page.revisions.iter().map(|v| v.commit())).await?;
    let mut revisions: Vec<_> = page.revisions.into_iter().map(version_dto).collect();
    self_service_api::annotate_revisions(&s, &mut revisions).await?;
    signatures::annotate_revisions(&s, &repo.service, &mut revisions).await?;
    Ok(Json(api::HistoryPage {
        revisions,
        commits,
        next_cursor: page.next.map(|c| c.encode()),
        at: read_ref_dto(&at),
    }))
}

#[derive(Deserialize)]
struct AuthorsQuery {
    branch: Option<String>,
    #[serde(rename = "ref")]
    reference: Option<String>,
}

/// List the authors in the history
///
/// Readable without credentials when the repository is public; otherwise 404 unless the caller has a role.
#[utoipa::path(get, tag = "Commits and history", path = "/v1/repos/{owner}/{name}/history/authors",
    params(RepoAddress,
           ("branch" = Option<String>, Query, description = "the branch to read; the default branch if omitted"),
           ("ref" = Option<String>, Query, description = "a branch, tag or commit id (or unique abbreviation) to read at, tried in that order; excludes branch")),
    responses((status = 200, body = api::HistoryAuthors),
              (status = 404, body = api::ErrorBody, description = "branch_not_found, or ref_not_found when ref names no branch, tag or commit"),
              (status = 400, body = api::ErrorBody, description = "invalid_request for ref with branch, ambiguous_commit for an abbreviation of several commits")))]
async fn history_authors(
    RepoReader { repo, .. }: RepoReader,
    Query(q): Query<AuthorsQuery>,
) -> ApiResult<Json<api::HistoryAuthors>> {
    let at = repo
        .service
        .read_at(q.branch.as_deref(), q.reference.as_deref())
        .await?;
    let authors = repo.service.history_authors_at(&at).await?;
    Ok(Json(api::HistoryAuthors {
        authors,
        at: read_ref_dto(&at),
    }))
}

#[derive(Deserialize)]
struct VerifyQuery {
    path: Option<String>,
    cursor: Option<String>,
    paged: Option<bool>,
}

/// Verify the integrity of stored history
///
/// Needs `read`; the audit log is also checked for callers with `view_audit`. Without `path` the caller must be signed in.
#[utoipa::path(get, tag = "Commits and history", path = "/v1/repos/{owner}/{name}/verify",
    params(RepoAddress,
           ("path" = Option<String>, Query, description = "check only this path; the audit log is then not checked"),
           ("cursor" = Option<String>, Query, description = "the previous step's next_cursor; omit for the first step"),
           ("paged" = Option<bool>, Query, description = "true to accept a partial report with next_cursor; otherwise a repository that needs more than one step is invalid_request")),
    responses((status = 200, body = api::VerifyReport),
              (status = 400, body = api::ErrorBody, description = "invalid_request for a bad cursor, or when the check needs more than one step and paged is not set"),
              (status = 401, body = api::ErrorBody, description = "unauthenticated for a whole-repository check without credentials"),
              (status = 404, body = api::ErrorBody, description = "path_not_found for a path with no revisions that no branch head holds")))]
async fn verify(
    RepoReader {
        identity: who,
        repo,
        principal,
        ..
    }: RepoReader,
    Query(q): Query<VerifyQuery>,
) -> ApiResult<Json<api::VerifyReport>> {
    if q.path.is_none() && who.is_none() {
        return Err(PynError::Unauthenticated(
            "checking the whole repository needs a signed-in caller".into(),
        )
        .into());
    }
    let path = q.path.map(RepoPath::from_stored).transpose()?;
    let report = repo
        .service
        .verify_step(
            path.as_ref(),
            principal.has(Permission::ViewAudit),
            q.cursor.as_deref(),
            VERIFY_BUDGET,
        )
        .await?;
    verify_response(report, q.paged)
}

/// The wire form of a step; a partial one is refused unless the client asked for steps.
pub(crate) fn verify_response(
    report: pyn_core::VerifyReport,
    paged: Option<bool>,
) -> ApiResult<Json<api::VerifyReport>> {
    if report.next.is_some() && paged != Some(true) {
        return Err(PynError::InvalidRequest(
            "this check takes more than one request; ask for it in steps with paged=true".into(),
        )
        .into());
    }
    Ok(Json(api::VerifyReport {
        next_cursor: report.next,
        paths: report.paths,
        revisions: report.revisions,
        commits: report.commits,
        audit_events: report.audit_events,
        problems: report
            .problems
            .into_iter()
            .map(|p| api::VerifyProblem {
                kind: p.kind.as_str().to_string(),
                path: p.path.map(|p| p.to_string()),
                revision: p.revision.map(|r| r.0),
                event: p.event,
                commit: p.commit.map(|c| c.to_hex()),
            })
            .collect(),
    }))
}

#[derive(Deserialize)]
struct CommitsQuery {
    branch: Option<String>,
    before: Option<String>,
    limit: Option<usize>,
    author: Option<String>,
    since: Option<String>,
    until: Option<String>,
    grep: Option<String>,
    path: Option<String>,
    from: Option<String>,
    to: Option<String>,
}

fn rfc3339(name: &str, text: &str) -> Result<chrono::DateTime<chrono::Utc>, PynError> {
    chrono::DateTime::parse_from_rfc3339(text)
        .map(|t| t.with_timezone(&chrono::Utc))
        .map_err(|_| {
            PynError::InvalidRequest(format!("{name} is not an RFC 3339 timestamp: {text:?}"))
        })
}

async fn revision_param(
    service: &pyn_core::RepoService,
    name: &str,
    spec: &str,
) -> Result<pyn_core::ObjectId, PynError> {
    service.resolve_commit(spec).await.map_err(|e| match e {
        PynError::CommitNotFound(_) | PynError::AmbiguousCommit(_) => PynError::InvalidRequest(
            format!("{name} is not a known commit or a unique abbreviation: {spec:?}"),
        ),
        e => e,
    })
}

/// List commits
///
/// Readable without credentials when the repository is public; otherwise 404 unless the caller has a role.
#[utoipa::path(get, tag = "Commits and history", path = "/v1/repos/{owner}/{name}/commits",
    params(RepoAddress,
           ("branch" = Option<String>, Query, description = "list the commits this branch contains; the default branch if omitted"),
           ("before" = Option<String>, Query, description = "the previous page's `next_before`, with the same filters, or a commit (an id or unique abbreviation) to list what follows it"),
           ("limit" = Option<usize>, Query, description = "page size, default 50, max 200"),
           ("author" = Option<String>, Query, description = "keep commits whose author name or email contains this text, ignoring case"),
           ("since" = Option<String>, Query, description = "keep commits authored at or after this RFC 3339 instant"),
           ("until" = Option<String>, Query, description = "keep commits authored at or before this RFC 3339 instant"),
           ("grep" = Option<String>, Query, description = "keep commits whose message contains this text, ignoring case"),
           ("path" = Option<String>, Query, description = "keep commits that changed this path or a path under it, as `git log -- <path>` shows them, and commits that made an exclusive revision of it"),
           ("from" = Option<String>, Query, description = "list the commits reachable from this commit (an id or unique abbreviation) instead of a branch; not with `branch`"),
           ("to" = Option<String>, Query, description = "leave out this commit and its ancestors (an id or unique abbreviation), like git's `to..from`")),
    responses((status = 200, body = api::CommitPage),
              (status = 400, body = api::ErrorBody, description = "invalid_request: a bad timestamp, path or revision, or `from` with `branch`"),
              (status = 404, body = api::ErrorBody, description = "branch_not_found")))]
async fn list_commits(
    State(s): State<AppState>,
    RepoReader { repo, .. }: RepoReader,
    Query(q): Query<CommitsQuery>,
) -> ApiResult<Json<api::CommitPage>> {
    let before = match q.before {
        Some(spec) => Some(match CommitCursor::decode_waiting(&spec) {
            Some(cursor) => cursor?,
            None => CommitCursor::After(repo.service.resolve_commit(&spec).await?),
        }),
        None => None,
    };
    if q.from.is_some() && q.branch.is_some() {
        return Err(PynError::InvalidRequest("from and branch are exclusive".into()).into());
    }
    let from = match &q.from {
        Some(spec) => Some(revision_param(&repo.service, "from", spec).await?),
        None => None,
    };
    let exclude = match &q.to {
        Some(spec) => Some(revision_param(&repo.service, "to", spec).await?),
        None => None,
    };
    let filter = pyn_core::CommitFilter {
        author: q.author,
        since: q
            .since
            .as_deref()
            .map(|t| rfc3339("since", t))
            .transpose()?,
        until: q
            .until
            .as_deref()
            .map(|t| rfc3339("until", t))
            .transpose()?,
        grep: q.grep,
        path: q.path.as_deref().map(RepoPath::new).transpose()?,
        exclude,
    };
    let page = repo
        .service
        .commits_filtered(
            &repo.service.branch_or_default(q.branch.as_deref()).await?,
            from.as_ref(),
            &filter,
            before.as_ref(),
            q.limit,
        )
        .await?;
    let checks = signatures::verify_commits(&s, &page.commits).await?;
    let versions = repo.service.commit_versions(&page.commits).await?;
    let mut commits: Vec<_> = page
        .commits
        .into_iter()
        .zip(versions)
        .zip(checks)
        .map(|((c, versions), check)| commit_dto(c, versions, check))
        .collect();
    self_service_api::annotate_commits(&s, &mut commits).await?;
    Ok(Json(api::CommitPage {
        commits,
        next_before: page.next.map(|c| c.encode()),
    }))
}

const MAX_MESSAGES_PER_REQUEST: usize = 100;

#[derive(Deserialize)]
struct MessagesQuery {
    ids: String,
}

/// Get whole commit messages
///
/// The message of each commit `ids` names that the repository holds, in the order first named; other ids are left
/// out. Readable without credentials when the repository is public; otherwise 404 unless the caller has a role.
#[utoipa::path(get, tag = "Commits and history", path = "/v1/repos/{owner}/{name}/commits/messages",
    params(RepoAddress, ("ids" = String, Query, description = "full commit ids separated by commas, at most 100")),
    responses((status = 200, body = Vec<api::CommitMessage>),
              (status = 400, body = api::ErrorBody, description = "invalid_request: a malformed id or more than 100")))]
async fn commit_messages(
    RepoReader { repo, .. }: RepoReader,
    Query(q): Query<MessagesQuery>,
) -> ApiResult<Json<Vec<api::CommitMessage>>> {
    let named: Vec<&str> = q.ids.split(',').filter(|i| !i.is_empty()).collect();
    if named.len() > MAX_MESSAGES_PER_REQUEST {
        return Err(PynError::InvalidRequest(format!(
            "at most {MAX_MESSAGES_PER_REQUEST} ids per request, got {}",
            named.len()
        ))
        .into());
    }
    let ids = named
        .into_iter()
        .map(|i| parse_object_id(repo.service.algorithm(), i))
        .collect::<Result<Vec<_>, _>>()?;
    let found = repo.service.commit_messages(ids).await?;
    Ok(Json(
        found
            .into_iter()
            .map(|(id, message)| api::CommitMessage {
                id: id.to_hex(),
                message,
            })
            .collect(),
    ))
}

/// Get a commit
///
/// Readable without credentials when the repository is public; otherwise 404 unless the caller has a role.
#[utoipa::path(get, tag = "Commits and history", path = "/v1/repos/{owner}/{name}/commits/{commit}",
    params(RepoAddress, ("commit" = String, Path, description = "commit id, or a unique abbreviation of at least 4 hex digits")),
    responses((status = 200, body = api::Commit),
              (status = 404, body = api::ErrorBody, description = "commit_not_found"),
              (status = 400, body = api::ErrorBody, description = "ambiguous_commit")))]
async fn get_commit(
    State(s): State<AppState>,
    RepoReader { repo, .. }: RepoReader,
    Path((_, _, commit)): Path<(String, String, String)>,
) -> ApiResult<Json<api::Commit>> {
    let id = repo.service.resolve_commit(&commit).await?;
    let found = repo.service.get_commit(&id).await?;
    let check = signatures::verify_commit(&s, &found).await?;
    let versions = repo
        .service
        .commit_versions(std::slice::from_ref(&found))
        .await?;
    let versions = versions.into_iter().next().unwrap_or_default();
    let mut commit = [commit_dto(found, versions, check)];
    self_service_api::annotate_commits(&s, &mut commit).await?;
    let [commit] = commit;
    Ok(Json(commit))
}

#[derive(Deserialize)]
struct SnapshotQuery {
    branch: Option<String>,
    commit: Option<String>,
    after: Option<String>,
    limit: Option<usize>,
}

/// List the files at a commit
///
/// Readable without credentials when the repository is public; otherwise 404 unless the caller has a role.
#[utoipa::path(get, tag = "Files and policy", path = "/v1/repos/{owner}/{name}/snapshot",
    params(RepoAddress,
           ("commit" = Option<String>, Query, description = "commit id or unique abbreviation; excludes branch"),
           ("branch" = Option<String>, Query, description = "the branch whose head is shown; the default branch if neither commit nor branch is given"),
           ("after" = Option<String>, Query, description = "return paths after this one"),
           ("limit" = Option<usize>, Query, description = "page size, default 200, max 1000")),
    responses((status = 200, body = api::SnapshotPage),
              (status = 404, body = api::ErrorBody, description = "commit_not_found or branch_not_found"),
              (status = 400, body = api::ErrorBody, description = "ambiguous_commit")))]
async fn snapshot(
    RepoReader { repo, .. }: RepoReader,
    Query(q): Query<SnapshotQuery>,
) -> ApiResult<Json<api::SnapshotPage>> {
    let limit = q.limit.unwrap_or(200).clamp(1, 1000);
    let after = q.after.map(RepoPath::from_stored).transpose()?;
    let at = match (q.commit, q.branch) {
        (Some(_), Some(_)) => {
            return Err(
                PynError::InvalidRequest("commit and branch exclude each other".into()).into(),
            );
        }
        (Some(spec), None) => Some(repo.service.resolve_commit(&spec).await?),
        (None, branch) => repo.service.read_at(branch.as_deref(), None).await?.commit,
    };
    let snap = repo
        .service
        .snapshot_page(at, after.as_ref(), limit + 1)
        .await?;
    let mut entries: Vec<_> = snap
        .entries
        .into_iter()
        .filter(|e| after.as_ref().is_none_or(|a| &e.path > a))
        .take(limit + 1)
        .map(|e| api::SnapshotEntry {
            path: e.path.to_string(),
            mode: mode_dto(e.mode),
            revision: e.revision.map(|r| r.id.0),
            content: e.content.to_string(),
            file_mode: file_mode_dto(e.file_mode),
        })
        .collect();
    let next_after = if entries.len() > limit {
        entries.truncate(limit);
        entries.last().map(|e| e.path.clone())
    } else {
        None
    };
    Ok(Json(api::SnapshotPage {
        commit: snap.commit.map(|c| c.to_hex()),
        entries,
        next_after,
    }))
}

#[derive(Deserialize)]
struct FilesQuery {
    branch: Option<String>,
    #[serde(rename = "ref")]
    reference: Option<String>,
    after: Option<String>,
    limit: Option<usize>,
}

/// The most chunks one assembly may name: a largest object cut into smallest chunks.
pub(crate) const MAX_ASSEMBLY_CHUNKS: u64 = MAX_OBJECT_BYTES / pyn_chunk::MIN_CHUNK as u64 + 1;

pub(crate) fn file_entry_dto(f: pyn_core::FileEntry, viewer: &Claimant) -> api::FileEntry {
    api::FileEntry {
        path: f.path.to_string(),
        mode: mode_dto(f.mode),
        revision: f.revision.map(|r| r.0),
        content: f.content.map(|c| c.to_hex()),
        file_mode: file_mode_dto(f.file_mode),
        lock: f.lock.map(|l| lock_dto(l, viewer)),
    }
}

pub(crate) fn mode_dto(mode: pyn_core::Mode) -> api::Mode {
    match mode {
        pyn_core::Mode::Shared => api::Mode::Shared,
        pyn_core::Mode::Exclusive => api::Mode::Exclusive,
    }
}

/// List files
///
/// Readable without credentials when the repository is public; otherwise 404 unless the caller has a role.
#[utoipa::path(get, tag = "Files and policy", path = "/v1/repos/{owner}/{name}/files",
    params(RepoAddress, ("branch" = Option<String>, Query, description = "the branch to read; the default branch if omitted"),
           ("ref" = Option<String>, Query, description = "a branch, tag or commit id (or unique abbreviation) to read at, tried in that order; excludes branch"),
           ("after" = Option<String>, Query, description = "return paths after this one"),
           ("limit" = Option<usize>, Query, description = "page size, default 200, max 1000")),
    responses((status = 200, body = api::FilePage),
              (status = 404, body = api::ErrorBody, description = "branch_not_found, or ref_not_found when ref names no branch, tag or commit"),
              (status = 400, body = api::ErrorBody, description = "invalid_request for ref with branch, ambiguous_commit for an abbreviation of several commits")))]
async fn list_files(
    State(s): State<AppState>,
    RepoReader {
        repo, principal, ..
    }: RepoReader,
    Query(q): Query<FilesQuery>,
) -> ApiResult<Json<api::FilePage>> {
    let limit = q.limit.unwrap_or(200).clamp(1, 1000);
    let after = q.after.map(RepoPath::from_stored).transpose()?;
    let at = repo
        .service
        .read_at(q.branch.as_deref(), q.reference.as_deref())
        .await?;
    let mut files = repo
        .service
        .files_at(&at, after.as_ref(), limit + 1)
        .await?;
    let next_after = if files.len() > limit {
        files.truncate(limit);
        files.last().map(|e| e.path.to_string())
    } else {
        None
    };
    let viewer = principal.claimant();
    let mut entries: Vec<_> = files
        .into_iter()
        .map(|f| file_entry_dto(f, &viewer))
        .collect();
    self_service_api::annotate_held(
        &s,
        &principal,
        entries.iter_mut().filter_map(|e| e.lock.as_mut()),
    )
    .await?;
    Ok(Json(api::FilePage {
        entries,
        next_after,
        at: read_ref_dto(&at),
    }))
}

/// List paths that differ only in case or Unicode form
///
/// The groups of live paths that are one file where case or Unicode form is ignored. Readable like the file list.
#[utoipa::path(get, tag = "Files and policy", path = "/v1/repos/{owner}/{name}/collisions",
    params(RepoAddress, ("branch" = Option<String>, Query, description = "the branch to read; the default branch if omitted"),
           ("ref" = Option<String>, Query, description = "a branch, tag or commit id (or unique abbreviation) to read at, tried in that order; excludes branch"),
           ("after" = Option<String>, Query, description = "return groups whose key is after this one"),
           ("limit" = Option<usize>, Query, description = "groups per page, default 200, max 1000")),
    responses((status = 200, body = api::CollisionPage),
              (status = 404, body = api::ErrorBody, description = "branch_not_found, or ref_not_found when ref names no branch, tag or commit"),
              (status = 400, body = api::ErrorBody, description = "invalid_request for ref with branch or for too many files, ambiguous_commit for an abbreviation of several commits")))]
async fn list_collisions(
    RepoReader { repo, .. }: RepoReader,
    Query(q): Query<FilesQuery>,
) -> ApiResult<Json<api::CollisionPage>> {
    let limit = q.limit.unwrap_or(200).clamp(1, 1000);
    let at = repo
        .service
        .read_at(q.branch.as_deref(), q.reference.as_deref())
        .await?;
    let (groups, next_after) = repo
        .service
        .collision_page(&at, q.after.as_deref(), limit)
        .await?;
    Ok(Json(api::CollisionPage {
        groups: groups
            .into_iter()
            .map(|g| api::CollisionGroup {
                key: g.key,
                names: g.names,
            })
            .collect(),
        next_after,
        at: read_ref_dto(&at),
    }))
}

#[derive(Deserialize)]
struct TreeQuery {
    branch: Option<String>,
    #[serde(rename = "ref")]
    reference: Option<String>,
    path: Option<String>,
}

/// List one directory
///
/// Readable without credentials when the repository is public; otherwise 404 unless the caller has a role.
#[utoipa::path(get, tag = "Files and policy", path = "/v1/repos/{owner}/{name}/tree",
    params(RepoAddress, ("branch" = Option<String>, Query, description = "the branch to read; the default branch if omitted"),
           ("ref" = Option<String>, Query, description = "a branch, tag or commit id (or unique abbreviation) to read at, tried in that order; excludes branch"),
           ("path" = Option<String>, Query, description = "folder to list; the root if omitted or empty")),
    responses((status = 200, body = api::TreeListing),
              (status = 400, body = api::ErrorBody, description = "invalid_path, the path is a file, ref with branch, or ambiguous_commit for a ref abbreviating several commits"),
              (status = 404, body = api::ErrorBody, description = "path_not_found, branch_not_found or ref_not_found")))]
async fn tree(
    State(s): State<AppState>,
    RepoReader {
        repo, principal, ..
    }: RepoReader,
    Query(q): Query<TreeQuery>,
) -> ApiResult<Json<api::TreeListing>> {
    let raw = q.path.unwrap_or_default();
    let trimmed = raw.trim_end_matches('/');
    let dir = (!trimmed.is_empty())
        .then(|| RepoPath::from_stored(trimmed))
        .transpose()?;
    let at = repo
        .service
        .read_at(q.branch.as_deref(), q.reference.as_deref())
        .await?;
    let entries = repo.service.tree_at(&at, dir.as_ref()).await?;
    let links = repo.service.tree_links(&at, dir.as_ref()).await?;
    let viewer = principal.claimant();
    let commits = commit_subjects(
        &repo.service,
        entries
            .iter()
            .flat_map(|e| {
                let revision = e.last_change.as_ref().map(|r| r.commit);
                revision.into_iter().chain(e.last_commit)
            })
            .chain(links.iter().filter_map(|l| l.last_commit)),
    )
    .await?;
    let mut entries: Vec<_> = entries
        .into_iter()
        .map(|e| tree_entry_dto(e, &viewer))
        .collect();
    self_service_api::annotate_tree(&s, &principal, &mut entries).await?;
    signatures::annotate_revisions(
        &s,
        &repo.service,
        entries.iter_mut().filter_map(|e| e.last_change.as_mut()),
    )
    .await?;
    Ok(Json(api::TreeListing {
        path: trimmed.to_string(),
        entries,
        commits,
        at: read_ref_dto(&at),
        submodules: links
            .into_iter()
            .map(|l| api::TreeSubmodule {
                name: l.name,
                path: l.path.to_string(),
                commit: pyn_core::link_hex(&l.commit),
                last_commit: l.last_commit.map(|c| c.to_hex()),
            })
            .collect(),
    }))
}

fn tree_entry_dto(e: pyn_core::TreeEntry, viewer: &Claimant) -> api::TreeEntry {
    api::TreeEntry {
        name: e.name,
        path: e.path.to_string(),
        kind: match e.kind {
            pyn_core::EntryKind::File => api::TreeEntryKind::File,
            pyn_core::EntryKind::Folder => api::TreeEntryKind::Folder,
        },
        mode: match e.mode {
            pyn_core::EntryMode::Shared => api::TreeMode::Shared,
            pyn_core::EntryMode::Exclusive => api::TreeMode::Exclusive,
            pyn_core::EntryMode::Mixed => api::TreeMode::Mixed,
        },
        file_mode: e.file_mode.map(file_mode_dto),
        last_change: e.last_change.map(revision_dto),
        last_commit: e.last_commit.map(|c| c.to_hex()),
        lock: e.lock.map(|l| lock_dto(l, viewer)),
        locked_count: e.locked_count,
    }
}

#[derive(Deserialize)]
struct SummaryQuery {
    activity: Option<usize>,
    branch: Option<String>,
    #[serde(rename = "ref")]
    reference: Option<String>,
}

/// Get a repository overview
///
/// Readable without credentials when the repository is public; otherwise 404 unless the caller has a role.
#[utoipa::path(get, tag = "Files and policy", path = "/v1/repos/{owner}/{name}/summary",
    params(RepoAddress, ("activity" = Option<usize>, Query, description = "recent activity entries, default 10, max 100"),
           ("branch" = Option<String>, Query, description = "the branch the file counts and time describe; the default branch if omitted"),
           ("ref" = Option<String>, Query, description = "a branch, tag or commit id (or unique abbreviation) to read at, tried in that order; excludes branch")),
    responses((status = 200, body = api::RepoSummary),
              (status = 404, body = api::ErrorBody, description = "branch_not_found, or ref_not_found when ref names no branch, tag or commit"),
              (status = 400, body = api::ErrorBody, description = "invalid_request for ref with branch, ambiguous_commit for an abbreviation of several commits")))]
async fn summary(
    State(s): State<AppState>,
    RepoReader {
        repo, principal, ..
    }: RepoReader,
    Query(q): Query<SummaryQuery>,
) -> ApiResult<Json<api::RepoSummary>> {
    let at = repo
        .service
        .read_at(q.branch.as_deref(), q.reference.as_deref())
        .await?;
    let summary = repo
        .service
        .summary_at(&at, q.activity.unwrap_or(10).clamp(1, 100))
        .await?;
    let viewer = principal.claimant();
    let mut summary = api::RepoSummary {
        default_branch: summary.default_branch,
        branch_count: summary.branch_count,
        files: summary.files,
        exclusive_files: summary.exclusive_files,
        shared_files: summary.shared_files,
        updated_at: summary.updated_at,
        locks: summary
            .locks
            .into_iter()
            .map(|l| lock_dto(l, &viewer))
            .collect(),
        activity: summary
            .activity
            .into_iter()
            .map(|e| api::ActivityEntry {
                id: e.id,
                at: e.at,
                actor: Some(e.actor.to_string()),
                actor_current: None,
                actor_public: None,
                action: e.action.to_string(),
                path: e.path.map(|p| p.to_string()),
            })
            .collect(),
        at: read_ref_dto(&at),
    };
    self_service_api::annotate_activity(&s, &principal, &mut summary.activity).await?;
    self_service_api::annotate_held(&s, &principal, summary.locks.iter_mut()).await?;
    Ok(Json(summary))
}

/// The raw bytes of a file revision.
struct FileContent;

impl PartialSchema for FileContent {
    fn schema() -> RefOr<Schema> {
        ObjectBuilder::new()
            .schema_type(Type::String)
            .format(Some(SchemaFormat::KnownFormat(KnownFormat::Binary)))
            .into()
    }
}

impl ToSchema for FileContent {}

#[derive(Deserialize)]
struct ContentQuery {
    branch: Option<String>,
    #[serde(rename = "ref")]
    reference: Option<String>,
    path: String,
    revision: Option<u64>,
    download: Option<String>,
}

/// Download a file's content
///
/// Readable without credentials when the repository is public; otherwise 404 unless the caller has a role.
#[utoipa::path(get, tag = "Files and policy", path = "/v1/repos/{owner}/{name}/content",
    params(RepoAddress, ("path" = String, Query, description = "repo-relative path"),
           ("revision" = Option<u64>, Query, description = "revision number; the path's revision on the branch if omitted"),
           ("branch" = Option<String>, Query, description = "the branch whose revision is read when no revision is given; the default branch if omitted"),
           ("ref" = Option<String>, Query, description = "a branch, tag or commit id (or unique abbreviation) whose revision is read when no revision is given, tried in that order; excludes branch"),
           ("download" = Option<String>, Query, description = "when present (any value, `download=1` by convention), the response carries `Content-Disposition: attachment` with the file's name")),
    responses((status = 200, content_type = "application/octet-stream", body = inline(FileContent), description = "the type is guessed from the path (docs/concepts/browsing.md): `text/plain; charset=utf-8` for text, markup and source, an image, audio, video or PDF type for those, `application/octet-stream` otherwise; never an active type such as HTML or SVG. Sent with `X-Content-Type-Options: nosniff` and a sandboxing `Content-Security-Policy`"),
              (status = 206, content_type = "application/octet-stream", body = inline(FileContent), description = "the part named by a single-range `Range: bytes=` header, typed as for 200"),
              (status = 416, description = "the range lies outside the content; `Content-Range: bytes */<length>`"),
              (status = 400, body = api::ErrorBody, description = "invalid_request for ref with branch, ambiguous_commit for a ref abbreviating several commits"),
              (status = 404, body = api::ErrorBody, description = "revision_not_found, branch_not_found or ref_not_found")))]
async fn get_content(
    headers: HeaderMap,
    RepoReader { repo, .. }: RepoReader,
    Query(q): Query<ContentQuery>,
) -> ApiResult<Response> {
    let path = RepoPath::from_stored(q.path)?;
    let media = content_type::for_path(path.as_str());
    let at = repo
        .service
        .read_at(q.branch.as_deref(), q.reference.as_deref())
        .await?;
    let revision = q.revision.map(RevisionId);
    let wanted = headers
        .get(axum::http::header::RANGE)
        .and_then(|v| v.to_str().ok());
    let range = match wanted {
        Some(text) => {
            let (_, found) = repo
                .service
                .read_stream_at(&at, &path, revision, Some(0..0))
                .await?;
            match parse_range(text, found.total) {
                Some(r) => Some(r),
                None => return Ok(range_not_satisfiable(found.total)),
            }
        }
        None => None,
    };
    let (rev, found) = repo
        .service
        .read_stream_at(&at, &path, revision, range.clone())
        .await?;
    let mut res = Response::new(axum::body::Body::from_stream(
        tokio_util::io::ReaderStream::new(found.reader),
    ));
    if range.is_some() {
        *res.status_mut() = StatusCode::PARTIAL_CONTENT;
    }
    let h = res.headers_mut();
    h.insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static(media),
    );
    content_type::harden(h);
    if q.download.is_some() {
        h.insert(
            axum::http::header::CONTENT_DISPOSITION,
            content_type::attachment(path.as_str()),
        );
    }
    if let Some(number) = rev.number() {
        h.insert(
            axum::http::HeaderName::from_static(api::REVISION_HEADER),
            HeaderValue::from(number.0),
        );
    }
    h.insert(
        axum::http::HeaderName::from_static(api::CONTENT_HASH_HEADER),
        content_type::ascii_header(&rev.content.to_hex()),
    );
    h.insert(
        axum::http::HeaderName::from_static(api::REF_KIND_HEADER),
        HeaderValue::from_static(at.kind.as_str()),
    );
    if let Some(commit) = at.commit {
        h.insert(
            axum::http::HeaderName::from_static(api::REF_COMMIT_HEADER),
            content_type::ascii_header(&commit.to_hex()),
        );
    }
    h.insert(
        axum::http::header::ACCEPT_RANGES,
        HeaderValue::from_static("bytes"),
    );
    h.insert(
        axum::http::header::CONTENT_LENGTH,
        HeaderValue::from(found.range.end.saturating_sub(found.range.start)),
    );
    if range.is_some() {
        let content_range = format!(
            "bytes {}-{}/{}",
            found.range.start,
            found.range.end.saturating_sub(1),
            found.total
        );
        h.insert(
            axum::http::header::CONTENT_RANGE,
            content_type::ascii_header(&content_range),
        );
    }
    Ok(res)
}

pub(crate) fn range_not_satisfiable(total: u64) -> Response {
    let mut res = Response::new(axum::body::Body::empty());
    *res.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
    res.headers_mut().insert(
        axum::http::header::CONTENT_RANGE,
        content_type::ascii_header(&format!("bytes */{total}")),
    );
    res
}

/// One `bytes=` range over an object of `total` bytes, as a half-open range; `None` if unsatisfiable.
pub(crate) fn parse_range(header: &str, total: u64) -> Option<std::ops::Range<u64>> {
    let spec = header.strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (start, end) = spec.split_once('-')?;
    let range = match (start.trim(), end.trim()) {
        ("", n) => {
            let n: u64 = n.parse().ok()?;
            total.saturating_sub(n)..total
        }
        (s, "") => s.parse().ok()?..total,
        (s, e) => s.parse().ok()?..e.parse::<u64>().ok()?.checked_add(1)?.min(total),
    };
    (range.start < total && range.start < range.end).then_some(range)
}

#[cfg(test)]
mod range_tests {
    use super::parse_range;

    #[test]
    fn parses_single_ranges() {
        assert_eq!(parse_range("bytes=0-3", 10), Some(0..4));
        assert_eq!(parse_range("bytes=4-", 10), Some(4..10));
        assert_eq!(parse_range("bytes=-3", 10), Some(7..10));
        assert_eq!(parse_range("bytes=8-100", 10), Some(8..10));
    }

    #[test]
    fn refuses_what_cannot_be_served() {
        assert_eq!(parse_range("bytes=10-12", 10), None);
        assert_eq!(parse_range("bytes=5-2", 10), None);
        assert_eq!(parse_range("bytes=0-1,4-5", 10), None);
        assert_eq!(parse_range("items=0-1", 10), None);
        assert_eq!(parse_range("bytes=-0", 10), None);
    }
}

#[utoipa::path(post, tag = "Locks", summary = "Force-unlock a path", path = "/v1/repos/{owner}/{name}/force-unlock", params(RepoAddress), request_body = api::ForceUnlockRequest, responses(
    (status = 200, body = api::Lock, description = "the lock that was removed"),
    (status = 403, body = api::ErrorBody, description = "needs the force_unlock permission"),
    (status = 409, body = api::ErrorBody, description = "not_locked"),
))]
async fn force_unlock(
    RepoCaller {
        repo,
        principal: who,
        ..
    }: RepoCaller,
    Json(req): Json<api::ForceUnlockRequest>,
) -> ApiResult<Json<api::Lock>> {
    let lock = repo
        .service
        .force_unlock(&RepoPath::from_stored(req.path)?, &who, &req.reason)
        .await?;
    Ok(Json(lock_dto(lock, &who.claimant())))
}

#[utoipa::path(post, tag = "Files and policy", summary = "Preview the effect of a policy change", path = "/v1/repos/{owner}/{name}/policy/preview", params(RepoAddress), request_body = api::PolicyPreviewRequest, responses(
    (status = 200, body = api::PolicyPreview),
    (status = 400, body = api::ErrorBody, description = "invalid_rules: the proposed policy does not parse"),
    (status = 403, body = api::ErrorBody, description = "needs the edit_policy permission"),
))]
async fn preview_policy(
    State(s): State<AppState>,
    RepoCaller {
        repo,
        principal: who,
        ..
    }: RepoCaller,
    Json(req): Json<api::PolicyPreviewRequest>,
) -> ApiResult<Json<api::PolicyPreview>> {
    let found = repo.service.preview_policy(&who, &req.content).await?;
    let mut stranded: Vec<_> = found.stranded.into_iter().map(stranded_dto).collect();
    self_service_api::annotate(&s, &mut stranded).await?;
    let viewer = who.claimant();
    Ok(Json(api::PolicyPreview {
        to_shared: found.to_shared.iter().map(ToString::to_string).collect(),
        to_exclusive: found.to_exclusive.iter().map(ToString::to_string).collect(),
        released_locks: found
            .released_locks
            .into_iter()
            .map(|l| lock_dto(l, &viewer))
            .collect(),
        stranded,
        disagreements: found
            .disagreements
            .into_iter()
            .map(|(path, kind)| api::LockableDisagreement {
                path: path.to_string(),
                kind: match kind {
                    pyn_core::Disagreement::LockableShared => {
                        api::LockableDisagreementKind::LockableShared
                    }
                    pyn_core::Disagreement::ExclusiveNotLockable => {
                        api::LockableDisagreementKind::ExclusiveNotLockable
                    }
                },
            })
            .collect(),
    }))
}

/// The most `path` parameters one policy read answers for.
const POLICY_PATHS_MAX: usize = 20;

fn policy_mode(mode: pyn_core::Mode) -> api::PolicyMode {
    match mode {
        pyn_core::Mode::Shared => api::PolicyMode::Shared,
        pyn_core::Mode::Exclusive => api::PolicyMode::Exclusive,
    }
}

/// Get the collaboration policy in force
///
/// Readable without credentials when the repository is public; otherwise 404 unless the caller has a role.
#[utoipa::path(get, tag = "Files and policy", path = "/v1/repos/{owner}/{name}/policy",
    params(RepoAddress, ("path" = Option<Vec<String>>, Query, description = "a path to report the mode and deciding rule for; repeatable, at most 20")),
    responses((status = 200, body = api::ActivePolicy),
              (status = 400, body = api::ErrorBody, description = "invalid_path, or invalid_request for more than 20 paths")))]
async fn get_policy(
    RepoReader { repo, .. }: RepoReader,
    Query(query): Query<Vec<(String, String)>>,
) -> ApiResult<Json<api::ActivePolicy>> {
    let asked: Vec<&str> = query
        .iter()
        .filter(|(k, _)| k == "path")
        .map(|(_, v)| v.as_str())
        .collect();
    if asked.len() > POLICY_PATHS_MAX {
        return Err(PynError::InvalidRequest(format!(
            "at most {POLICY_PATHS_MAX} paths per request"
        ))
        .into());
    }
    let paths = asked
        .into_iter()
        .map(|raw| RepoPath::from_stored(raw.to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    let active = repo.service.active_policy().await?;
    let rules = &active.rules;
    let entries = rules.entries();
    Ok(Json(api::ActivePolicy {
        default_mode: policy_mode(rules.default_mode()),
        rules: entries
            .iter()
            .map(|e| api::PolicyRule {
                pattern: e.pattern.clone(),
                mode: policy_mode(e.mode),
            })
            .collect(),
        source: if active.from_file {
            api::PolicySource::File
        } else {
            api::PolicySource::Initial
        },
        commit: active.commit.map(|c| c.to_string()),
        warning: active.warning,
        paths: paths
            .into_iter()
            .map(|path| {
                let found = rules.matching(&path);
                api::PolicyPath {
                    path: path.to_string(),
                    mode: policy_mode(found.mode),
                    rule: found.rule.and_then(|i| {
                        Some(api::PolicyPathRule {
                            index: u32::try_from(i).ok()?,
                            pattern: entries.get(i)?.pattern.clone(),
                        })
                    }),
                }
            })
            .collect(),
    }))
}

/// An id to filter an audit log by; only a well formed one can match.
pub(crate) fn id_filter(name: &str, id: Option<String>) -> Result<Option<String>, PynError> {
    match id {
        Some(id) if !observe::well_formed(&id) => Err(PynError::InvalidRequest(format!(
            "{name} is 1 to 128 visible ASCII characters"
        ))),
        id => Ok(id),
    }
}

#[derive(Deserialize)]
struct AuditQueryParams {
    path: Option<String>,
    actor: Option<String>,
    action: Option<String>,
    request_id: Option<String>,
    operation_id: Option<String>,
    before: Option<i64>,
    limit: Option<usize>,
}

#[utoipa::path(get, tag = "Repositories", summary = "List a repository's audit log", path = "/v1/repos/{owner}/{name}/audit", operation_id = "repo_audit",
    params(RepoAddress, ("path" = Option<String>, Query, description = "only events for this path"),
           ("actor" = Option<String>, Query, description = "only events by this user"),
           ("action" = Option<String>, Query, description = "checkout, release, checkin, delete, restore, force_unlock, member_added, member_removed, role_changed, role_permissions_changed, team_access_set, team_access_removed, token_created, token_revoked, repo_created, repo_updated, repo_storage_cap_changed, repo_deleted, invite_created, invite_revoked, policy_changed, mode_converted or version_stranded"),
           ("request_id" = Option<String>, Query, description = "only events this request caused"),
           ("operation_id" = Option<String>, Query, description = "only events of this user action"),
           ("before" = Option<i64>, Query, description = "events older than this id"),
           ("limit" = Option<usize>, Query, description = "page size, default 50, max 500")),
    responses((status = 200, body = api::AuditPage), (status = 403, body = api::ErrorBody, description = "needs view_audit")))]
async fn audit(
    State(s): State<AppState>,
    RepoCaller { repo, .. }: RepoCaller,
    Query(q): Query<AuditQueryParams>,
) -> ApiResult<Json<api::AuditPage>> {
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    let query = AuditQuery {
        path: q.path.map(RepoPath::from_stored).transpose()?,
        actor: q.actor.map(pyn_core::UserId::new),
        action: q.action.map(|a| a.parse::<AuditAction>()).transpose()?,
        request_id: id_filter("request_id", q.request_id)?,
        operation_id: id_filter("operation_id", q.operation_id)?,
        before: q.before,
        limit: limit + 1,
        ..AuditQuery::default()
    };
    let mut events = repo.service.audit(&query).await?;
    let next_before = if events.len() > limit {
        events.truncate(limit);
        events.last().map(|e| e.id)
    } else {
        None
    };
    let mut entries: Vec<_> = events
        .into_iter()
        .map(|e| audit_entry_dto(e, true))
        .collect();
    self_service_api::annotate(&s, &mut entries).await?;
    Ok(Json(api::AuditPage {
        entries,
        next_before,
    }))
}

/// The line printed after the setup token block; the web app shows its setup screen at the root address.
pub fn setup_hint(configured_public_url: Option<&str>) -> String {
    match configured_public_url {
        Some(url) => format!(
            "finish setup in the browser at {}, or run: pyn setup <username>",
            url.trim_end_matches('/')
        ),
        None => "finish setup with the CLI: pyn setup <username>".into(),
    }
}

/// Whether a listen address is an IP loopback address or `localhost`.
pub fn is_loopback_addr(addr: &str) -> bool {
    match addr.parse::<std::net::SocketAddr>() {
        Ok(a) => a.ip().is_loopback(),
        Err(_) => addr
            .rsplit_once(':')
            .is_some_and(|(host, _)| host.eq_ignore_ascii_case("localhost")),
    }
}

/// Development auth on a non-loopback listener is refused unless `acknowledged`.
pub fn check_dev_auth_bind(addr: &str, dev_auth: bool, acknowledged: bool) -> Result<(), String> {
    if !dev_auth || acknowledged || is_loopback_addr(addr) {
        return Ok(());
    }
    Err(format!(
        "PYN_DEV_AUTH=true with PYN_ADDR={addr}: any client that can reach this address can act as any user. \
         Bind a loopback address, or set PYN_DEV_AUTH_ALLOW_NON_LOOPBACK=true to accept the risk"
    ))
}

/// A warning when session cookies would not be Secure on a server reachable beyond this machine.
pub fn insecure_cookie_warning(addr: &str, public_url: &str) -> Option<&'static str> {
    if public_url.to_ascii_lowercase().starts_with("https://") {
        return None;
    }
    (!is_loopback_addr(addr)).then_some(
        "PYN_PUBLIC_URL is not https and the server is bound beyond loopback: session cookies are not marked Secure unless a proxy sends X-Forwarded-Proto: https",
    )
}
