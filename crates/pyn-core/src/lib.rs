//! Domain model and policy. No database, HTTP or filesystem dependency; infrastructure sits behind traits.

pub mod access;
pub mod access_service;
pub mod access_session;
pub mod account_self;
pub mod activity;
pub mod announcement;
pub mod audit;
pub mod auth;
pub mod branch;
pub mod chunking;
pub mod clean_image;
pub mod clock;
pub mod collision;
pub mod commit_record;
#[cfg(feature = "contract")]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    reason = "test support behind a feature, never in a runtime build"
)]
pub mod contract;
pub mod correlation;
pub mod deletion;
pub mod device_proof;
pub mod email;
pub mod enforce;
pub mod error;
pub mod freeze;
pub mod gate;
pub mod history;
pub mod holder;
pub mod integrity;
pub mod issue;
pub mod languages;
pub mod limit_events;
pub mod limits;
pub mod log_order;
pub mod memory;
pub mod merge;
pub mod object;
pub mod object_space;
pub mod oidc;
pub mod org_settings;
pub mod paging;
pub mod passwords;
pub mod path_map;
pub mod preferences;
pub mod profile;
pub mod profiles;
pub mod pull;
pub mod range_walk;
pub mod ratelimit;
pub mod read_at;
pub mod relying_party;
pub mod repo;
pub mod repo_policy;
pub mod repositories;
pub mod resource_owner;
pub mod review;
pub mod rules;
pub mod schemes;
pub mod service;
pub mod signing;
pub mod source_range;
pub mod store;
pub mod stranded;
pub mod sync;
pub mod tag;
pub mod totp;
pub mod tree;
pub mod tree_index;
pub mod two_factor;
pub mod types;
pub mod watch;
pub mod webhook;
pub mod webhook_secret;
pub mod webhook_url;
pub mod workload;

#[cfg(any(feature = "contract", feature = "test-support"))]
pub use access::fixtures;
pub use access::{
    AccessMode, AccountKind, AccountRecord, AccountStatus, AgentAccess, AgentTarget, Credential,
    GrantLevel, GrantNeed, GrantScope, Identity, InvitationAccept, InvitationCreate,
    InvitationGrant, InviteId, InviteRecord, LAST_USED_RESOLUTION, MaybeKnown, NewAccount,
    ORG_DELETE_MARK_SECONDS, OrgCreation, OrgInvitation, OrgMemberAdd, OrgRole, Permission,
    Principal, RegistrationMode, RepoAccess, Role, RoleDefinitions, RoleSource, SESSION_IDLE,
    ServerInvitation, ServerSettings, ServiceCredentialRecord, ServiceScope, SessionRecord,
    SessionView, SignupStage, SshKeyRecord, TeamRecord, TokenId, TokenRecord, TokenResource,
    VerificationRecord, account, invite, last_use_is_stale, permissions_of, server_invite,
    service_credential, session, ssh, team, token, verification,
};
pub use access_service::{
    ACCOUNT_DELETION_ACTOR, AccessConfig, AccessService, AccessStore, AccountDisable, AdminRevoke,
    CommitEmail, CreatedServerInvitation, CredentialInsert, DEFAULT_SERVER_INVITE_DAYS,
    DEFAULT_TOKEN_DAYS, EmailStatus, ExternalPolicy, ExternalSignIn, MAX_INVITE_HOURS,
    MAX_SERVER_INVITE_DAYS, MailCheck, MailFailure, NewServerInvitation, NewToken, OidcBegin,
    OidcFinish, OidcStart, OrgAdd, OrgDeleteMark, OrgMemberChange, OwnerFreezeState, OwnerLimits,
    PasskeyAssertion, PasskeyAttestation, PasskeyCreation, PasskeyRegistered, PasskeyRequest,
    RateLimits, Registration, RepoMember, RevokeAll, Revoked, RoleReplace, SERVER_AUDIT_ID,
    ServiceCredentialLimits, SetupRequest, SetupStatus, SignUp, TeamDetail, TestEmail, TokenExpiry,
    generate_setup_token,
};
pub use access_service::{
    AdminRecovery, CreateWebhook, DEFAULT_MAX_WEBHOOKS_PER_ORG, DEFAULT_MAX_WEBHOOKS_PER_OWNER,
    DEFAULT_MAX_WEBHOOKS_PER_REPO, DeliveryPage, HOST_RECOVERY_ACTOR, IssuedSecret,
    MembershipEvent, TotpConfirmed, TotpEnrolment, TwoFactorStatus, WebhookDetail,
    WebhookSecretInfo, WebhookSettings,
};
pub use access_service::{
    BOOTSTRAP_ACTOR, Bootstrap, BootstrapAdministrator, BootstrapCredential, BootstrapReport,
    BootstrapServer, PasswordSource, Sensitive,
};
pub use access_service::{ReviewerCandidates, ReviewerSearch, RoleFacts, SocialFacts};
pub use access_session::{
    ACCESS_SESSION_MAX_ROUTES, ACCESS_SESSION_MINUTES, ACCESS_SESSION_NOTES_CHARS,
    AccessSessionEnd, AccessSessionReach, AccessSessionReason, AccessSessionRecord,
    AccessSessionView, OVERFLOW_ROUTE, ReachNote, session_credential,
};
pub use account_self::{
    AccountEmail, CommitEmailChange, CommitEmailChoice, EmailAdd, EmailRemove, NameSpan,
    PrimaryChange, RenameOutcome, noreply_domain, private_commit_address,
};
pub use activity::{Activity, ActivityEvent, ActivityKind, ActivityQuery};
pub use announcement::{
    ANNOUNCEMENT_BODY_BYTES, ANNOUNCEMENT_DEFAULT_HOURS, ANNOUNCEMENT_EXCERPT_CHARS,
    ANNOUNCEMENT_MAX_HOURS, ANNOUNCEMENT_TITLE_CHARS, Announcement, AnnouncementChange,
    AnnouncementDraft, AnnouncementEdit, NewAnnouncement,
};
pub use audit::{
    Actor, AuditAction, AuditDetail, AuditEvent, AuditQuery, AuditScope, AuditStore, LockAudit,
    LockAuditChange, NewAuditEvent, StoredAction,
};
pub use auth::AuthProvider;
pub use branch::{Branch, DEFAULT_BRANCH, validate_branch_name};
pub use chunking::{ChunkedBackend, ChunkedStore};
pub use clock::{Clock, ManualClock, ScaledClock, SystemClock};
pub use deletion::{
    AVATAR_GRACE_HOURS, AccountDeletion, AccountPurge, DeletionSchedule, DeletionSweep,
    NAME_RESERVATION_DAYS, NameReservation, PurgeBlockers, QueuedRemoval, REMOVAL_SETTLE_HOURS,
    Removal, RemovalSweep, SweepPass,
};
pub use email::{
    EmailMessage, EmailSender, MailerKind, MemoryEmailSender, NullEmailSender, invitation_message,
    welcome_message,
};
pub use enforce::{
    PolicyStamp, PullReviews, ReviewStamp, WriteGuard, WritePath, check_writable_path,
};
pub use error::{HeldPath, PasskeyReason, PynError, Result};
pub use freeze::{FREEZE_REASON_BYTES, MemoryOwnerWrites, OwnerWrites};
pub use history::{
    HISTORY_DEFAULT_LIMIT, HISTORY_MAX_LIMIT, HISTORY_SCAN_BUDGET, HistoryBy, HistoryCommit,
    HistoryCursor, HistoryEntry, HistoryPage, PathHistoryPage, PathSeek, SharedVersion,
};
pub use holder::{Agent, AgentCaller, AgentView, Claimant, Holder};
pub use integrity::{BreakKind, Problem, VerifyReport};
pub use languages::LanguageShare;
pub use limit_events::{
    AgentRelease, AgentReleaseBuilder, AgentReleased, BranchAction, BranchEvent, BranchMove,
    DomainEvent, LimitEvents, LimitKind, LimitReached, LimitsEvent, LockChange, LockEventBuilder,
    MemoryLimitEvents, PolicyMove, PullAction, RevisionKind,
};
pub use limits::{
    BREAKDOWN_PATHS, FolderUsage, GroupCap, Limits, LimitsChange, MAX_LIMIT_VALUE, PathUsage,
    RepoBreakdown, RepoUsage, StorageCap, StorageCaps, Usage, top_folder,
};
pub use merge::{
    Change, Conflict, ConflictKind, FastForward, MergeOutcome, MergeReport, MergeRequest,
    Resolution,
};
pub use object::{
    KeyHasher, KeyPage, Keying, ObjectRead, ObjectReader, ObjectStore, REPO_ALGORITHM, Stored,
    StoredKey, StoredKind, page_of_keys,
};
pub use object_space::{
    Area, FLAT_LAYOUT_REFUSAL, HASH_BODY, HASH_RECORD, LAYOUT_BODY, LAYOUT_MARKER, Layout,
    Location, MappedBackend, ObjectBackend, RepoScope, Space, SpacePage, UploadId, ensure_layout,
    layout_of, require_layout,
};
pub use oidc::{
    AuthorizationRequest, CodeExchange, ExternalClaims, ExternalCreate, ExternalIdentity,
    IdentityLink, IdentityUnlink, NewExternalAccount, OidcFlow, OidcProvider, pkce_challenge,
};
pub use org_settings::{OrgSettings, OrgSettingsChange, ReadOnlyDefault, ReadOnlySource};
pub use passwords::{InlinePasswords, PasswordWorker};
pub use preferences::{CommentOrder, Preferences, PreferencesUpdate};
pub use profile::{
    Avatar, ImageKind, OrgProfile, OrgProfileFields, OwnerProfile, Profile, ProfileFields,
    ProfileVisibility,
};
pub use profiles::{Profiles, PublicProfile};
pub use pyn_gitattr::lockable::Disagreement;
pub use pyn_object::{Algorithm, FileMode, ObjectId, link_hex};
pub use ratelimit::{NoPause, Pause, RateLimitStore, RateState};
pub use read_at::{ReadAt, RefKind};
pub use repo::{
    DEFAULT_MAX_FORKS_PER_OWNER, DEFAULT_MAX_FORKS_PER_REPOSITORY, DEFAULT_MAX_LOCKS_PER_USER,
    ForkCopy, ForkLimits, MAX_LOCKS_PER_USER_CEILING, ObjectFormat, RepoAbout, RepoLink,
    RepoRecord, RepoRestriction, RepoSettings, RepoUpdate, RestrictionMode, Visibility, blob_ids,
    subtree_ids, validate_max_locks,
};
pub use repo_policy::{
    CreationEffect, CreationRule, CreationScope, CreationSubject, MemberCreation, RepoPolicy,
    Standing, SubjectKind,
};
pub use repositories::{
    CodeFacts, DEFAULT_BRANCH_STALE_DAYS, DEFAULT_LOCK_EXPIRING_MINUTES, ExpiringWithin,
    ForcedReleases, LockCounts, OwnerLock, OwnerLockFilter, OwnerLockRefusal, RepoFacts,
    Repositories, StarState,
};
pub use resource_owner::{
    MAX_RESOURCE_OWNER_NAME, ResourceOwner, ResourceOwnerDelete, ResourceOwnerMove,
    validate_resource_owner_name,
};
pub use rules::{Mode, PathFilter, PathMatch, RuleEntry, Rules};
pub use schemes::{HashScheme, SealScheme, TotpAlgorithm};
pub use service::{
    ARCHIVE_PAGE, ActivePolicy, ArchiveLimits, ArchiveSize, Base, BranchStatus, BranchView,
    COMPARE_MAX_COMMITS, COMPARE_MAX_PATHS, ChangeEntry, ChangeKind, CommitDiff, CommitListing,
    CommitPage, Comparison, DEFAULT_ARCHIVE_MAX_BYTES, DEFAULT_ARCHIVE_MAX_FILES,
    DIFF_DEFAULT_CONTEXT, DIFF_MAX_CONTEXT, DIFF_MAX_FILE_BYTES, Deletion, Diff, DiffHunk,
    DiffLine, DiffLineKind, DiffOptions, DiffStatus, EditedFrom, FETCH_DEFAULT_LIMIT,
    FETCH_MAX_EXAMINED, FETCH_MAX_HAVES, FETCH_MAX_LIMIT, FetchPage, FetchQuery, FetchedCommit,
    FileDiff, FileEntry, FileLines, Folders, LINES_MAX, LockLimit, LockView, POLICY_UPGRADE_ACTOR,
    PathChange, PolicyPreview, PushObjects, Pushed, Recorded, RepoService, RepoServiceContext,
    RestoreSource, ServiceConfig, Snapshot, SnapshotEntry, TUS_APPEND_LEASE_MINUTES,
    TUS_MAX_SESSIONS_PER_USER, TUS_REMOVAL_HOLD_SECS, TUS_REMOVAL_RETRY_SECS,
    TUS_SESSION_TTL_HOURS, Taking, TusAppended, TusError, TusStatus, UnmergedChange, VERIFY_BUDGET,
    is_lfs_oid,
};
pub use signing::{SignatureCheck, UnverifiedReason, Verification};
pub use store::{
    LeaseRenewal, LockBase, LockGrant, MetadataStore, PushWritten, Referenced, RemovedPolicies,
    RemovedPolicy, UploadReservation, hold_reached, lease_end, renewed_expiry,
};
pub use stranded::{ConversionNote, StrandedVersion};
pub use tag::{Tag, validate_tag_name};
pub use tree::{EntryKind, EntryMode, HeadCounts, RepoSummary, TREE_MAX_PATHS, TreeEntry};
pub use two_factor::{
    ChallengePurpose, ChallengeRecord, FactorKind, FactorRecord, FactorRemoval, MAX_GRACE_DAYS,
    MAX_PASSKEYS, NOTICE_PASSKEY_CLONE_SUSPECTED, NOTICE_TWO_FACTOR_RESET, NoticeRecord,
    PasskeyRecord, RequiredBy, Requirement, SecondFactorMethod, TwoFactorPolicy, rotate_seed_key,
};
pub use types::{
    AccountId, ChangesetItem, Commit, CommitFilter, CommitSubject, ExpectedHead, FileVersion,
    HeadFile, LfsObject, LinkChange, Lock, MAX_CHANGESET_ITEMS, MAX_COMMIT_CHANGES,
    MAX_LABEL_BYTES, MAX_PATH_BYTES, MAX_PATH_COMPONENT_BYTES, MAX_PUSH_CHANGES, MAX_PUSH_COMMITS,
    MAX_PUSH_MERGES, MAX_SUBJECT_BYTES, MAX_TREE_ENTRIES, NewRevision, Person, PushedCommit,
    RepoId, RepoPath, RepoStorage, Revision, RevisionHash, RevisionId, SubmoduleEntry, TeamId,
    TusCancel, TusClaim, TusSession, UserId,
};
pub use watch::{Notification, WatchLevel, WatchState};
pub use webhook::{
    Counted, Delivery, DeliveryQuery, DeliveryStatus, DueDelivery, EventDraft, FixedJitter, Jitter,
    MAX_ACTIVE_SECRETS, MAX_ATTEMPTS, NewSecret, NewSubscription, OutboxEvent, PING_EVENT,
    RETENTION_DAYS, RandomJitter, Subscription, SubscriptionCap, SubscriptionUpdate, WebhookScope,
    WebhookSecret, WebhookStore, is_repository_event, retry_delay,
};
pub use webhook_secret::{
    KeyRotation, PlaintextSecrets, SECRET_PREFIX, SecretKey, count_plaintext_secrets,
    encrypt_plaintext_secrets, generate_secret, reveal_secret, rotate_keys, rotate_secret_key,
};
