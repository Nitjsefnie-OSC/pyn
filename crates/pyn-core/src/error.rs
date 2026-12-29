use chrono::{DateTime, Utc};

use crate::access::{AccountStatus, GrantNeed, Permission, ServiceScope};
use crate::holder::Agent;
use crate::two_factor::SecondFactorMethod;
use crate::types::{RepoPath, RevisionId, UserId};

pub type Result<T, E = PynError> = std::result::Result<T, E>;

fn revision_text(r: &Option<RevisionId>) -> String {
    r.map_or("none".into(), |r| format!("r{r}"))
}

// Neither side has a number when both hold shared versions.
fn stale_text(expected: &Option<RevisionId>, actual: &Option<RevisionId>) -> String {
    match (expected, actual) {
        (None, None) => "your copy is not at the head version".into(),
        _ => format!(
            "you have {}, head is {}",
            revision_text(expected),
            revision_text(actual)
        ),
    }
}

/// A path an operation found locked, as its caller may know it: `agent` only for the account the agent belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldPath {
    pub path: RepoPath,
    pub owner: UserId,
    pub agent: Option<Agent>,
}

fn locked_by(owner: &UserId, agent: &Option<Agent>) -> String {
    agent
        .as_ref()
        .map_or_else(|| owner.to_string(), |a| format!("your agent {}", a.name))
}

fn locked_paths(held: &[HeldPath]) -> String {
    held.iter()
        .map(|h| format!("{} by {}", h.path, locked_by(&h.owner, &h.agent)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn users_list(users: &[UserId]) -> String {
    users
        .iter()
        .map(UserId::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

fn reason_suffix(reason: &Option<String>) -> String {
    reason.as_ref().map_or(String::new(), |r| format!(" ({r})"))
}

#[derive(Debug, thiserror::Error)]
pub enum PynError {
    #[error("invalid path: {0:?}")]
    InvalidPath(String),
    #[error(
        "invalid path {path:?}: the component {component:?} is reserved (git metadata or its Windows short name)"
    )]
    ReservedPathComponent { path: String, component: String },
    #[error("invalid path {path:?}: no client can write it ({reason})")]
    UnwritablePath { path: String, reason: String },
    #[error("invalid rules: {0}")]
    InvalidRules(String),
    #[error(
        "{path} is the same path as {existing}: they differ only in extension case or Unicode form, and their contents {}. Use the existing path.",
        if *.identical { "are identical (probably a duplicate)" } else { "differ" }
    )]
    PathCollision {
        path: RepoPath,
        existing: RepoPath,
        identical: bool,
    },
    #[error(
        "{path} is locked by {} until {expires_at}. Ask {owner} to unlock it, or wait for the lease to end.",
        locked_by(owner, agent)
    )]
    LockHeld {
        path: RepoPath,
        owner: UserId,
        /// Set only for the account the lock belongs to.
        agent: Option<Agent>,
        expires_at: DateTime<Utc>,
    },
    #[error(
        "lock limit reached: you already hold {limit} lock(s) in this repository; unlock one before locking another"
    )]
    LockLimitReached { limit: u32 },
    #[error(
        "{path} cannot be renewed past {until}, the longest this lock may be held; check it in or unlock it"
    )]
    LeaseLimitReached {
        path: RepoPath,
        until: DateTime<Utc>,
    },
    #[error(
        "repository limit reached: {owner} may own at most {limit} {} on this server",
        if *limit == 1 { "repository" } else { "repositories" }
    )]
    RepoLimitReached { owner: String, limit: u64 },
    #[error(
        "member limit reached: {org} may have at most {limit} members on this server{}",
        if *pending > 0 { " (pending invitations count)" } else { "" }
    )]
    MemberLimitReached {
        org: String,
        limit: u64,
        /// Pending invitations counted against the limit; 0 when only members were.
        pending: u64,
    },
    #[error(
        "owned organization limit reached: {user} may own at most {limit} {} on this server",
        if *limit == 1 { "organization" } else { "organizations" }
    )]
    OwnedOrgLimitReached { user: String, limit: u64 },
    #[error(
        "invitation limit reached: {user} may have at most {limit} open or used invitation codes"
    )]
    InviteLimitReached { user: String, limit: u64 },
    #[error(
        "storage limit reached: {owner} may store at most {limit} bytes on this server and uses {used}"
    )]
    StorageLimitReached {
        owner: String,
        limit: u64,
        used: u64,
    },
    #[error(
        "storage limit reached: the fork needs {needed} bytes, and {owner} uses {used} of the {limit} it may store on this server"
    )]
    ForkStorageLimitReached {
        owner: String,
        limit: u64,
        used: u64,
        needed: u64,
    },
    #[error(
        "leftover upload limit reached: failed uploads left {used} bytes in {repository}, which may hold {limit}; \
         an administrator frees them with `pyn-server reclaim-failed-uploads` after storage cleanup"
    )]
    LeftoverUploadLimitReached {
        repository: String,
        limit: u64,
        used: u64,
    },
    #[error("fork limit reached: {what} may have at most {limit} forks on this server")]
    ForkLimitReached { what: String, limit: u64 },
    #[error("forking {0} is not allowed: {1}")]
    ForkForbidden(String, String),
    #[error(
        "repository storage limit reached: {repository} may store at most {limit} bytes and uses {used}"
    )]
    RepoStorageLimitReached {
        repository: String,
        limit: u64,
        used: u64,
    },
    #[error("{owner} is frozen{}: reads continue, but writes are refused until an administrator unfreezes it", reason_suffix(.reason))]
    OwnerFrozen {
        owner: String,
        reason: Option<String>,
    },
    #[error("{repository} is disabled by an administrator: {reason}")]
    RepoDisabled { repository: String, reason: String },
    #[error(
        "{repository} is read-only by an administrator: {reason}; reads continue, writes are refused"
    )]
    RepoReadOnly { repository: String, reason: String },
    #[error("too many uploads are in progress for {scope}; retry shortly")]
    UploadsBusy { scope: &'static str },
    #[error("the server is busy; retry shortly")]
    ServerBusy,
    #[error("the object is larger than the {limit} byte limit")]
    ObjectTooLarge { limit: u64 },
    #[error("declared length {declared} but {actual} bytes were sent")]
    LengthMismatch { declared: u64, actual: u64 },
    #[error("the content hashes to {actual}, not the declared {expected}")]
    DigestMismatch { expected: String, actual: String },
    #[error("{0} is not locked by you")]
    NotLockHolder(RepoPath),
    #[error("{0} is exclusive: lock it before checking in")]
    LockRequired(RepoPath),
    #[error("{0} is not an exclusive path; there is nothing to lock")]
    NotExclusive(RepoPath),
    #[error("{0} is a folder, and locks are per file: lock the files inside it instead")]
    PathIsFolder(RepoPath),
    #[error("stale base for {path}: {}", stale_text(.expected, .actual))]
    StaleBase {
        path: RepoPath,
        expected: Option<RevisionId>,
        actual: Option<RevisionId>,
    },
    #[error("stale base for {0}: the change was not made from the content the branch has")]
    StaleEdit(RepoPath),
    #[error("content {0} is not in the object store")]
    ObjectMissing(String),
    #[error("the repository has no object {0}")]
    ObjectNotFound(String),
    #[error("{0} is not locked")]
    NotLocked(RepoPath),
    #[error("{path} has no revision {revision}")]
    RevisionNotFound { path: RepoPath, revision: String },
    #[error("the repository has no commit {0}")]
    CommitNotFound(String),
    #[error("{0} matches more than one commit; use more characters")]
    AmbiguousCommit(String),
    #[error("the repository has no branch {0}")]
    BranchNotFound(String),
    #[error("a branch named {0} already exists, or is a folder of one that does")]
    BranchExists(String),
    #[error(
        "invalid branch name {0:?}: use git's ref rules, with no spaces and none of ~ ^ : ? * [ \\ or .."
    )]
    InvalidBranchName(String),
    #[error("the repository has no tag {0}")]
    TagNotFound(String),
    #[error("{0} is not a branch, a tag or a commit of the repository")]
    RefNotFound(String),
    #[error("a tag named {0} already exists, or is a folder of one that does")]
    TagExists(String),
    #[error(
        "invalid tag name {0:?}: use git's ref rules, with no spaces and none of ~ ^ : ? * [ \\ or .."
    )]
    InvalidTagName(String),
    #[error(
        "the branch {0} is not fully merged into the default branch; delete it with force to discard it"
    )]
    BranchNotMerged(String),
    #[error("{}", default_branch_refusal(target, current, stale.as_deref()))]
    DefaultBranchPolicy {
        target: String,
        current: String,
        /// A third branch whose policy the change would alter; `None` when `target` itself differs.
        stale: Option<String>,
    },
    #[error("merge conflicts in {}; resolve them and send the resolutions", paths_list(.0))]
    MergeConflict(Vec<RepoPath>),
    #[error("merge conflicts in the submodules {}; merge the branches in a clone and push the merge commit", paths_list(.0))]
    SubmoduleConflict(Vec<RepoPath>),
    #[error("{0} moved since the merge was computed; merge again")]
    MergeStale(String),
    #[error("issue #{0} not found")]
    IssueNotFound(u64),
    /// Who may open issues and comments, or internal ones, excludes the caller.
    #[error("{0}")]
    IssuesRestricted(String),
    #[error("comment {0} not found")]
    IssueCommentNotFound(u64),
    #[error("milestone {0} not found")]
    MilestoneNotFound(u64),
    #[error("a milestone titled {0:?} already exists")]
    MilestoneExists(String),
    #[error("label {0} not found")]
    LabelNotFound(u64),
    #[error("a label named {0:?} already exists")]
    LabelExists(String),
    #[error("pull request !{0} not found")]
    PullRequestNotFound(u64),
    #[error("pull request !{0} already proposes these branches and is still open")]
    PullRequestExists(u64),
    #[error("pull request !{number} is {state}")]
    PullRequestNotOpen { number: u64, state: String },
    #[error("pull request !{0} is a draft; mark it ready before merging")]
    PullRequestDraft(u64),
    #[error(
        "exclusive paths the pull request changes are locked by others: {}; they must release the locks first",
        locked_paths(.0)
    )]
    PullLocksHeld(Vec<HeldPath>),
    #[error(
        "pull request !{number} has {approvals} of the {required} approvals the repository requires"
    )]
    PullApprovalsRequired {
        number: u64,
        approvals: u32,
        required: u32,
    },
    #[error(
        "{branch} takes changes only through a pull request with {required} approval(s); open one, or ask a repository administrator"
    )]
    ReviewRequired { branch: String, required: u32 },
    #[error(
        "the repository's policy or review state changed while this write was checked; send it again"
    )]
    PolicyChanged,
    #[error("the role changed while this edit was checked; read it and send it again")]
    RoleChanged,
    #[error("changes are requested on pull request !{number} by {}", users_list(.by))]
    PullChangesRequested { number: u64, by: Vec<UserId> },
    #[error("the head of pull request !{0} moved since that commit; reload it and try again")]
    PullHeadMoved(u64),
    #[error("review {0} not found")]
    ReviewNotFound(u64),
    #[error("review thread {0} not found")]
    ReviewThreadNotFound(u64),
    #[error("{0} cannot be fast-forwarded to the source; its history has diverged")]
    NotFastForward(String),
    #[error("the push is not valid: {0}")]
    PushInvalid(String),
    #[error("the push cannot be accepted: {0}")]
    PushUnsupported(String),
    #[error("the push is too large: {0}")]
    PushTooLarge(String),
    #[error("the archive is too large: {0}")]
    ArchiveTooLarge(String),
    #[error("restoring replaces the head; to confirm, pass {expected}")]
    ConfirmationRequired { expected: String },
    #[error("this server has not been set up yet; complete the first-run setup")]
    NotInitialised,
    #[error("this server has already been set up")]
    AlreadyInitialised,
    #[error("the setup token is not correct")]
    InvalidSetupToken,
    #[error("registration is closed on this server")]
    RegistrationClosed,
    #[error("{0} already exists")]
    UserExists(UserId),
    #[error("invalid invitation: {0}")]
    InvalidInvite(String),
    #[error("there is no server invitation {0}")]
    ServerInvitationNotFound(String),
    #[error("there is no announcement {0}")]
    AnnouncementNotFound(i64),
    #[error("that account's email address is already confirmed")]
    EmailAlreadyConfirmed,
    #[error("email verification is off on this server, so there is no confirmation to send")]
    EmailVerificationOff,
    #[error("too many attempts; try again in {retry_after_secs} seconds")]
    TooManyAttempts { retry_after_secs: i64 },
    #[error("{}", inactive_message(*.0))]
    AccountInactive(AccountStatus),
    #[error(
        "this account is scheduled for deletion on {purge_at}; sign in and restore it to keep it, nothing else is available until then"
    )]
    AccountPendingDeletion { purge_at: String },
    #[error("{0} is reserved and cannot be used as a name yet")]
    NameReserved(String),
    #[error("{0} is not disabled; only a disabled account can be deleted by an administrator")]
    AccountNotDisabled(String),
    #[error("{0} is frozen; unfreeze it before deleting the account")]
    AccountFrozen(String),
    #[error("{user} cannot be deleted yet: {}", blockers_message(.repos, .orgs))]
    AccountOwnsResources {
        user: String,
        repos: Vec<String>,
        orgs: Vec<String>,
    },
    #[error("invalid verification: {0}")]
    InvalidVerification(String),
    #[error("invalid password reset: {0}")]
    InvalidPasswordReset(String),
    #[error("password reset is turned off on this server")]
    PasswordResetOff,
    #[error("no account {0}")]
    UserNotFound(String),
    #[error("no user or organization {0}")]
    OwnerNotFound(String),
    #[error("no resource owner {0}")]
    ResourceOwnerNotFound(String),
    #[error("resource owner {0} already exists")]
    ResourceOwnerExists(String),
    #[error("resource owner {0} still has members; move them out first")]
    ResourceOwnerNotEmpty(String),
    #[error("that email address cannot be added")]
    EmailUnavailable,
    #[error("that address is not on this account")]
    EmailNotFound,
    #[error("{0}")]
    EmailRefused(String),
    #[error("{0}")]
    UnsupportedImage(String),
    #[error("{0} has no avatar")]
    AvatarNotFound(String),
    #[error("{0} has no icon")]
    IconNotFound(String),
    #[error("only a server administrator can do that")]
    ServerAdminRequired,
    #[error("the server must keep at least one active administrator")]
    LastServerAdmin,
    #[error("the service credential needs the {0} scope")]
    ServiceScopeRequired(ServiceScope),
    #[error("a service credential cannot be used for this")]
    ServiceCredentialNotAllowed,
    #[error("an access session cannot do that")]
    AccessSessionNotAllowed,
    #[error("an agent token cannot do this: the person it works for has to do it themselves")]
    AgentNotAllowed,
    #[error("the organization {0} does not allow agent tokens")]
    AgentTokensBlocked(UserId),
    #[error("this access session is over; leave it to return to your own session")]
    AccessSessionEnded,
    #[error("this needs a web session: start it from the web app")]
    WebSessionRequired,
    #[error("no access session {0}")]
    AccessSessionNotFound(String),
    #[error("no service credential {0}")]
    ServiceCredentialNotFound(String),
    #[error("there is already a service credential named {0}")]
    ServiceCredentialExists(String),
    #[error("you already have an agent token named {0}; revoke it or pick another name")]
    AgentTokenExists(String),
    #[error("no webhook {0}")]
    WebhookNotFound(i64),
    #[error("webhook limit reached: {what} may have at most {limit} webhooks")]
    WebhookLimitReached { what: String, limit: u64 },
    #[error("webhook {0} is turned off, so a test delivery would wait; enable it first")]
    WebhookDisabled(i64),
    #[error("webhook {webhook} has no delivery {delivery}")]
    WebhookDeliveryNotFound { webhook: i64, delivery: String },
    #[error("webhook {webhook} has no active secret {secret}")]
    WebhookSecretNotFound { webhook: i64, secret: i64 },
    #[error("a webhook has at most {0} active secrets; retire one first")]
    WebhookSecretLimit(usize),
    #[error("that is the webhook's only active secret; rotate in a new one before retiring it")]
    WebhookLastSecret,
    #[error("that key is already linked to an account")]
    KeyInUse,
    #[error("no key {0}")]
    KeyNotFound(String),
    #[error("this server has no external sign-in provider")]
    OidcNotConfigured,
    #[error("sign-in with the provider failed: {0}")]
    ExternalSignInFailed(String),
    #[error("the sign-in provider could not be reached: {0}")]
    ExternalProviderUnavailable(String),
    #[error("the email could not be delivered: {0}")]
    EmailDeliveryFailed(String),
    #[error(
        "no account is linked to that provider identity; sign in with your password and link it in your account settings"
    )]
    ExternalNotLinked,
    #[error("that provider identity is already linked to another account")]
    ExternalIdentityTaken,
    #[error("no session {0}")]
    SessionNotFound(String),
    #[error("no linked provider identity {0}")]
    ExternalIdentityNotFound(String),
    #[error(
        "that is the only way this account can sign in; set a password or link another identity first"
    )]
    LastSignInMethod,
    #[error("password sign-in is turned off on this server; sign in with the provider")]
    PasswordSignInDisabled,
    #[error("authentication failed: {0}")]
    Unauthenticated(String),
    #[error(
        "this account needs a second factor: send the code from your authenticator app or a recovery code"
    )]
    SecondFactorRequired {
        /// What the account can pass the step with; only ever built after a right password.
        methods: Vec<SecondFactorMethod>,
    },
    #[error("that code is not valid")]
    SecondFactorInvalid,
    #[error("confirm with a second factor first")]
    FreshCheckRequired,
    #[error("this account must set up two-factor authentication before it can continue")]
    TwoFactorEnrolmentRequired,
    #[error("change the one-time password before continuing")]
    PasswordChangeRequired,
    #[error("no such factor {0}")]
    FactorNotFound(String),
    #[error("no such passkey {0}")]
    PasskeyNotFound(String),
    #[error(
        "this server has no public address usable for passkeys; set PYN_PUBLIC_URL to an https:// address with a host name"
    )]
    PasskeysUnavailable,
    #[error(
        "this server has no PYN_SECRET_KEY, so it cannot store two-factor seeds or webhook secrets; ask the operator to set one"
    )]
    SecretKeyRequired,
    #[error("the passkey was not accepted: {detail}")]
    PasskeyInvalid {
        reason: PasskeyReason,
        detail: String,
    },
    #[error("no such notice {0}")]
    NoticeNotFound(String),
    #[error("the request is missing a valid CSRF token")]
    CsrfFailed,
    #[error("the request's origin is not allowed")]
    OriginNotAllowed,
    #[error("permission {0} is required")]
    Forbidden(Permission),
    #[error("permission {permission} is required in {place}")]
    GrantNotHeld {
        permission: Permission,
        place: String,
    },
    #[error("this needs a full sign-in, not a token with limited access; use `pyn login`")]
    FullSignInRequired,
    #[error("the token needs {} access to {}", .0.level.as_str(), .0.resource.as_str())]
    GrantRequired(GrantNeed),
    #[error("no token {0}")]
    TokenNotFound(String),
    #[error("{0}")]
    InvalidRequest(String),
    #[error("no file or folder {0}")]
    PathNotFound(String),
    #[error("{0} already exists")]
    RepoExists(String),
    #[error("no repository {0}")]
    RepoNotFound(String),
    #[error(
        "invalid repository name {0:?}: use 1 to 100 letters, digits, '-', '_' or '.' (spaces become '-', case is ignored), starting with a letter or digit"
    )]
    InvalidRepoName(String),
    #[error("only {0} can do that in their namespace")]
    NotNamespaceOwner(String),
    #[error("{0:?} is reserved and cannot be used as a name")]
    ReservedName(String),
    #[error("no organization {0}")]
    OrgNotFound(String),
    #[error("only an owner of {0} can do that")]
    NotOrgOwner(String),
    #[error("{0} still owns repositories; delete or transfer them first")]
    OrgNotEmpty(String),
    #[error("{0} is being deleted")]
    OrgDeleting(String),
    #[error("you are not a member of {0}")]
    NotOrgMember(String),
    #[error("{user} is not a member of {org}; add them to the organization first")]
    UserNotOrgMember { org: String, user: String },
    #[error("{user} is already a member of {org}")]
    AlreadyOrgMember { org: String, user: String },
    #[error("{user} already has a pending invitation to {org}")]
    AlreadyInvited { org: String, user: String },
    #[error("{org} has no pending invitation for {user}")]
    OrgInvitationNotFound { org: String, user: String },
    #[error("{user} is not a member of {org}")]
    OrgMemberNotFound { org: String, user: String },
    #[error("{0} must keep at least one owner")]
    LastOrgOwner(String),
    #[error("{0} is the owner of this repository and keeps the admin role")]
    LastAdmin(String),
    #[error("{org} has no team {team}")]
    TeamNotFound { org: String, team: String },
    #[error("{org} already has a team with the slug {team}")]
    TeamExists { org: String, team: String },
    #[error("{user} is not in team {team}")]
    TeamMemberNotFound { team: String, user: String },
    #[error("{0} is visible to you, but you hold no role in it")]
    NotRepoMember(String),
    #[error("{org} does not let you create {scope} repositories")]
    RepoCreateForbidden { org: String, scope: String },
    #[error("{org} has no repository-creation rule for {rule}")]
    CreationRuleNotFound { org: String, rule: String },
    #[error("{0} is not owned by an organization, so it has no teams")]
    NotOrgRepo(String),
    #[error("storage error: {0}")]
    Storage(String),
    #[error("history fails verification: {0}")]
    HistoryCorrupt(String),
}

fn blockers_message(repos: &[String], orgs: &[String]) -> String {
    let mut parts = Vec::new();
    if !repos.is_empty() {
        parts.push(format!("it owns repositories ({})", repos.join(", ")));
    }
    if !orgs.is_empty() {
        parts.push(format!(
            "it is the only owner of organizations ({})",
            orgs.join(", ")
        ));
    }
    format!("{}; transfer or delete them first", parts.join(" and "))
}

fn default_branch_refusal(target: &str, current: &str, stale: Option<&str>) -> String {
    let (why, fix) = match stale {
        None => (
            format!("its .pyn/pyn.toml is not the revision {current} has"),
            format!(
                "merge {current} into {target}, and if {target} changed the file itself, merge it into {current} as well"
            ),
        ),
        Some(other) => (
            format!("branch {other} would then read another policy"),
            format!("merge {current} into {other} or delete it"),
        ),
    };
    format!(
        "cannot make {target} the default branch: {why}, and changing the default branch never changes policy; {fix}, then try again"
    )
}

fn paths_list(paths: &[RepoPath]) -> String {
    paths
        .iter()
        .map(RepoPath::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

fn inactive_message(status: AccountStatus) -> &'static str {
    match status {
        AccountStatus::PendingVerification => {
            "this account's email address is not verified yet; follow the link in the verification email"
        }
        AccountStatus::PendingApproval => {
            "this account is waiting for an administrator to approve it"
        }
        AccountStatus::Disabled => "this account is disabled",
        AccountStatus::Active => "this account is active",
    }
}

/// Why a passkey ceremony was refused; each cause has its own stable API code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasskeyReason {
    /// Malformed or unsupported data, or anything without a more specific cause.
    Other,
    CeremonyExpired,
    NotRegistered,
    UserHandleMismatch,
    OriginNotAllowed,
    RpIdMismatch,
    ChallengeMismatch,
    UserVerificationRequired,
    SignatureInvalid,
    CounterRegressed,
    Replayed,
    AlreadyRegistered,
}

impl PasskeyReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::Other => "passkey_invalid",
            Self::CeremonyExpired => "passkey_ceremony_expired",
            Self::NotRegistered => "passkey_not_registered",
            Self::UserHandleMismatch => "passkey_user_handle_mismatch",
            Self::OriginNotAllowed => "passkey_origin_not_allowed",
            Self::RpIdMismatch => "passkey_rp_id_mismatch",
            Self::ChallengeMismatch => "passkey_challenge_mismatch",
            Self::UserVerificationRequired => "passkey_user_verification_required",
            Self::SignatureInvalid => "passkey_signature_invalid",
            Self::CounterRegressed => "passkey_counter_regressed",
            Self::Replayed => "passkey_replayed",
            Self::AlreadyRegistered => "passkey_already_registered",
        }
    }
}

impl PynError {
    /// Stable machine-readable code sent to API clients.
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidPath(_)
            | Self::ReservedPathComponent { .. }
            | Self::UnwritablePath { .. } => "invalid_path",
            Self::InvalidRules(_) => "invalid_rules",
            Self::PathCollision { .. } => "path_collision",
            Self::LockHeld { .. } => "lock_held",
            Self::LockLimitReached { .. } => "lock_limit_reached",
            Self::LeaseLimitReached { .. } => "lease_limit_reached",
            Self::RepoLimitReached { .. } => "repo_limit_reached",
            Self::MemberLimitReached { .. } => "member_limit_reached",
            Self::OwnedOrgLimitReached { .. } => "owned_org_limit_reached",
            Self::InviteLimitReached { .. } => "invite_limit_reached",
            Self::StorageLimitReached { .. } | Self::ForkStorageLimitReached { .. } => {
                "storage_limit_reached"
            }
            Self::LeftoverUploadLimitReached { .. } => "leftover_upload_limit_reached",
            Self::ForkLimitReached { .. } => "fork_limit_reached",
            Self::ForkForbidden(..) => "fork_forbidden",
            Self::RepoStorageLimitReached { .. } => "repo_storage_limit_reached",
            Self::OwnerFrozen { .. } => "owner_frozen",
            Self::RepoDisabled { .. } => "repo_disabled",
            Self::RepoReadOnly { .. } => "repo_read_only",
            Self::UploadsBusy { .. } => "uploads_busy",
            Self::ServerBusy => "server_busy",
            Self::ObjectTooLarge { .. } => "object_too_large",
            Self::LengthMismatch { .. } => "length_mismatch",
            Self::DigestMismatch { .. } => "digest_mismatch",
            Self::NotLockHolder(_) => "not_lock_holder",
            Self::LockRequired(_) => "lock_required",
            Self::NotExclusive(_) => "not_exclusive",
            Self::PathIsFolder(_) => "path_is_folder",
            Self::StaleBase { .. } | Self::StaleEdit(_) => "stale_base",
            Self::ObjectMissing(_) => "object_missing",
            Self::ObjectNotFound(_) => "object_not_found",
            Self::RevisionNotFound { .. } => "revision_not_found",
            Self::CommitNotFound(_) => "commit_not_found",
            Self::AmbiguousCommit(_) => "ambiguous_commit",
            Self::BranchNotFound(_) => "branch_not_found",
            Self::BranchExists(_) => "branch_exists",
            Self::InvalidBranchName(_) => "invalid_branch_name",
            Self::TagNotFound(_) => "tag_not_found",
            Self::RefNotFound(_) => "ref_not_found",
            Self::TagExists(_) => "tag_exists",
            Self::InvalidTagName(_) => "invalid_tag_name",
            Self::BranchNotMerged(_) => "branch_not_merged",
            Self::DefaultBranchPolicy { .. } => "default_branch_policy_differs",
            Self::MergeConflict(_) | Self::SubmoduleConflict(_) => "merge_conflict",
            Self::MergeStale(_) => "merge_stale",
            Self::IssueNotFound(_) => "issue_not_found",
            Self::IssuesRestricted(_) => "issues_restricted",
            Self::IssueCommentNotFound(_) => "issue_comment_not_found",
            Self::MilestoneNotFound(_) => "milestone_not_found",
            Self::MilestoneExists(_) => "milestone_exists",
            Self::LabelNotFound(_) => "label_not_found",
            Self::LabelExists(_) => "label_exists",
            Self::PullRequestNotFound(_) => "pull_request_not_found",
            Self::PullRequestExists(_) => "pull_request_exists",
            Self::PullRequestNotOpen { .. } => "pull_request_not_open",
            Self::PullRequestDraft(_) => "pull_request_draft",
            Self::PullLocksHeld(_) => "pull_locks_held",
            Self::PullApprovalsRequired { .. } => "pull_approvals_required",
            Self::PullChangesRequested { .. } => "pull_changes_requested",
            Self::ReviewRequired { .. } => "review_required",
            Self::PolicyChanged => "policy_changed",
            Self::RoleChanged => "role_changed",
            Self::PullHeadMoved(_) => "pull_head_moved",
            Self::ReviewNotFound(_) => "review_not_found",
            Self::ReviewThreadNotFound(_) => "review_thread_not_found",
            Self::NotFastForward(_) => "not_fast_forward",
            Self::PushInvalid(_) => "push_invalid",
            Self::PushUnsupported(_) => "push_unsupported",
            Self::PushTooLarge(_) => "push_too_large",
            Self::ArchiveTooLarge(_) => "archive_too_large",
            Self::ConfirmationRequired { .. } => "confirmation_required",
            Self::NotInitialised => "not_initialised",
            Self::AlreadyInitialised => "already_initialised",
            Self::InvalidSetupToken => "invalid_setup_token",
            Self::RegistrationClosed => "registration_closed",
            Self::UserExists(_) => "user_exists",
            Self::InvalidInvite(_) => "invalid_invite",
            Self::ServerInvitationNotFound(_) => "server_invitation_not_found",
            Self::AnnouncementNotFound(_) => "announcement_not_found",
            Self::EmailAlreadyConfirmed => "email_already_confirmed",
            Self::EmailVerificationOff => "email_verification_off",
            Self::TooManyAttempts { .. } => "too_many_attempts",
            Self::AccountInactive(status) => match status {
                AccountStatus::PendingVerification => "email_not_verified",
                AccountStatus::PendingApproval => "approval_pending",
                AccountStatus::Disabled => "account_disabled",
                AccountStatus::Active => "account_active",
            },
            Self::AccountPendingDeletion { .. } => "account_pending_deletion",
            Self::NameReserved(_) => "name_reserved",
            Self::AccountNotDisabled(_) => "account_not_disabled",
            Self::AccountFrozen(_) => "account_frozen",
            Self::AccountOwnsResources { .. } => "account_owns_resources",
            Self::InvalidVerification(_) => "invalid_verification",
            Self::InvalidPasswordReset(_) => "invalid_password_reset",
            Self::PasswordResetOff => "password_reset_off",
            Self::UserNotFound(_) => "user_not_found",
            Self::OwnerNotFound(_) => "owner_not_found",
            Self::ResourceOwnerNotFound(_) => "resource_owner_not_found",
            Self::ResourceOwnerExists(_) => "resource_owner_exists",
            Self::ResourceOwnerNotEmpty(_) => "resource_owner_not_empty",
            Self::UnsupportedImage(_) => "unsupported_image",
            Self::AvatarNotFound(_) => "avatar_not_found",
            Self::IconNotFound(_) => "icon_not_found",
            Self::ServerAdminRequired => "server_admin_required",
            Self::LastServerAdmin => "last_server_admin",
            Self::EmailUnavailable => "email_unavailable",
            Self::EmailNotFound => "email_not_found",
            Self::EmailRefused(_) => "email_refused",
            Self::ServiceScopeRequired(_) => "service_scope_required",
            Self::ServiceCredentialNotAllowed => "service_credential_not_allowed",
            Self::ServiceCredentialNotFound(_) => "service_credential_not_found",
            Self::AccessSessionNotAllowed => "access_session_not_allowed",
            Self::AgentNotAllowed => "agent_not_allowed",
            Self::AgentTokensBlocked(_) => "agent_tokens_blocked",
            Self::AccessSessionEnded => "access_session_ended",
            Self::WebSessionRequired => "web_session_required",
            Self::AccessSessionNotFound(_) => "access_session_not_found",
            Self::AgentTokenExists(_) => "agent_token_exists",
            Self::ServiceCredentialExists(_) => "service_credential_exists",
            Self::WebhookNotFound(_) => "webhook_not_found",
            Self::WebhookDeliveryNotFound { .. } => "webhook_delivery_not_found",
            Self::WebhookSecretNotFound { .. } => "webhook_secret_not_found",
            Self::WebhookSecretLimit(_) => "webhook_secret_limit",
            Self::WebhookLastSecret => "webhook_last_secret",
            Self::WebhookLimitReached { .. } => "webhook_limit_reached",
            Self::WebhookDisabled(_) => "webhook_disabled",
            Self::KeyInUse => "key_in_use",
            Self::KeyNotFound(_) => "key_not_found",
            Self::OidcNotConfigured => "oidc_not_configured",
            Self::ExternalSignInFailed(_) => "external_sign_in_failed",
            Self::ExternalProviderUnavailable(_) => "external_provider_unavailable",
            Self::EmailDeliveryFailed(_) => "email_delivery_failed",
            Self::ExternalNotLinked => "external_account_not_linked",
            Self::ExternalIdentityTaken => "external_identity_taken",
            Self::ExternalIdentityNotFound(_) => "external_identity_not_found",
            Self::SessionNotFound(_) => "session_not_found",
            Self::LastSignInMethod => "last_sign_in_method",
            Self::PasswordSignInDisabled => "password_sign_in_disabled",
            Self::Unauthenticated(_) => "unauthenticated",
            Self::SecondFactorRequired { .. } => "second_factor_required",
            Self::SecondFactorInvalid => "second_factor_invalid",
            Self::FreshCheckRequired => "fresh_check_required",
            Self::TwoFactorEnrolmentRequired => "two_factor_enrolment_required",
            Self::PasswordChangeRequired => "password_change_required",
            Self::FactorNotFound(_) => "factor_not_found",
            Self::PasskeyNotFound(_) => "passkey_not_found",
            Self::PasskeysUnavailable => "passkeys_unavailable",
            Self::SecretKeyRequired => "secret_key_required",
            Self::PasskeyInvalid { reason, .. } => reason.code(),
            Self::NoticeNotFound(_) => "notice_not_found",
            Self::CsrfFailed => "csrf_failed",
            Self::OriginNotAllowed => "origin_not_allowed",
            Self::Forbidden(_)
            | Self::GrantNotHeld { .. }
            | Self::FullSignInRequired
            | Self::GrantRequired(_) => "forbidden",
            Self::TokenNotFound(_) => "token_not_found",
            Self::InvalidRequest(_) => "invalid_request",
            Self::NotLocked(_) => "not_locked",
            Self::PathNotFound(_) => "path_not_found",
            Self::RepoExists(_) => "repo_exists",
            Self::RepoNotFound(_) => "repo_not_found",
            Self::InvalidRepoName(_) => "invalid_repo_name",
            Self::NotNamespaceOwner(_) => "not_namespace_owner",
            Self::ReservedName(_) => "reserved_name",
            Self::OrgNotFound(_) => "org_not_found",
            Self::NotOrgOwner(_) => "not_org_owner",
            Self::OrgNotEmpty(_) => "org_not_empty",
            Self::OrgDeleting(_) => "org_deleting",
            Self::NotOrgMember(_) => "not_org_member",
            Self::UserNotOrgMember { .. } => "user_not_org_member",
            Self::AlreadyOrgMember { .. } => "already_org_member",
            Self::AlreadyInvited { .. } => "already_invited",
            Self::OrgInvitationNotFound { .. } => "org_invitation_not_found",
            Self::OrgMemberNotFound { .. } => "org_member_not_found",
            Self::LastOrgOwner(_) => "last_org_owner",
            Self::LastAdmin(_) => "last_admin",
            Self::TeamNotFound { .. } => "team_not_found",
            Self::TeamExists { .. } => "team_exists",
            Self::TeamMemberNotFound { .. } => "team_member_not_found",
            Self::NotRepoMember(_) => "not_repo_member",
            Self::RepoCreateForbidden { .. } => "repo_create_forbidden",
            Self::CreationRuleNotFound { .. } => "creation_rule_not_found",
            Self::NotOrgRepo(_) => "not_org_repo",
            Self::Storage(_) => "storage",
            Self::HistoryCorrupt(_) => "history_corrupt",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stale_base_names_revisions_in_plain_words() {
        let err = PynError::StaleBase {
            path: RepoPath::new("a.txt").unwrap(),
            expected: Some(RevisionId(2)),
            actual: None,
        };
        assert_eq!(
            err.to_string(),
            "stale base for a.txt: you have r2, head is none"
        );
    }
}
