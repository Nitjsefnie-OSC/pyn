use std::fmt;
use std::str::FromStr;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::error::{PynError, Result};
use crate::schemes::SealScheme;
use crate::types::{AccountId, RepoId, UserId};

/// Generates a random UUID for an event or delivery record.
pub fn event_id() -> Result<String> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| PynError::Storage(format!("no randomness: {e}")))?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let [t0, t1, t2, t3, m0, m1, v0, v1, r0, r1, node @ ..] = b;
    Ok(format!(
        "{}-{}-{}-{}-{}",
        hex::encode([t0, t1, t2, t3]),
        hex::encode([m0, m1]),
        hex::encode([v0, v1]),
        hex::encode([r0, r1]),
        hex::encode(node)
    ))
}

/// Attempts made before a delivery is marked failed.
pub const MAX_ATTEMPTS: u32 = 8;

/// Active secrets a subscription may hold at once, so one can be rotated in before the other retires.
pub const MAX_ACTIVE_SECRETS: usize = 2;

/// Days delivery and outbox rows are kept.
pub const RETENTION_DAYS: i64 = 30;

/// Spread applied to a delay: `1 - JITTER_SPREAD / 2` to `1 + JITTER_SPREAD / 2` of the base.
const JITTER_SPREAD: f64 = 0.2;

/// Base wait in seconds after the nth failed attempt; the 7 waits add up to about 22 hours.
const BACKOFF_SECONDS: [u32; 7] = [60, 300, 900, 3_600, 10_800, 21_600, 43_200];

/// Retention as a duration.
pub fn retention() -> Duration {
    Duration::days(RETENTION_DAYS)
}

/// A source of numbers in `[0, 1)`; injected so backoff is deterministic in tests.
pub trait Jitter: Send + Sync {
    fn unit(&self) -> f64;
}

/// Always returns the same value.
#[derive(Debug, Clone, Copy)]
pub struct FixedJitter(pub f64);

impl Jitter for FixedJitter {
    fn unit(&self) -> f64 {
        self.0
    }
}

/// Jitter from the operating system's randomness.
#[derive(Debug, Default, Clone, Copy)]
pub struct RandomJitter;

impl Jitter for RandomJitter {
    fn unit(&self) -> f64 {
        let mut buf = [0u8; 8];
        if getrandom::fill(&mut buf).is_err() {
            return 0.5;
        }
        (u64::from_le_bytes(buf) >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// The wait before the next try after `attempt` attempts have failed (1-based), or `None` once the attempts are spent.
pub fn retry_delay(attempt: u32, jitter: f64) -> Option<Duration> {
    if attempt == 0 || attempt >= MAX_ATTEMPTS {
        return None;
    }
    let base = *BACKOFF_SECONDS.get(usize::try_from(attempt).ok()?.checked_sub(1)?)?;
    let factor = 1.0 - JITTER_SPREAD / 2.0 + JITTER_SPREAD * jitter.clamp(0.0, 1.0);
    let wait = std::time::Duration::try_from_secs_f64(f64::from(base) * factor).ok()?;
    Some(Duration::milliseconds(
        i64::try_from(wait.as_millis()).ok()?,
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    Pending,
    Delivered,
    Failed,
}

impl DeliveryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Delivered => "delivered",
            Self::Failed => "failed",
        }
    }
}

impl fmt::Display for DeliveryStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DeliveryStatus {
    type Err = PynError;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "pending" => Ok(Self::Pending),
            "delivered" => Ok(Self::Delivered),
            "failed" => Ok(Self::Failed),
            other => Err(PynError::Storage(format!(
                "unknown delivery status {other}"
            ))),
        }
    }
}

/// True for the event types a repository's own subscriptions receive and a server subscription never does.
pub fn is_repository_event(event_type: &str) -> bool {
    [
        "lock.",
        "revision.",
        "policy.",
        "member.",
        "branch.",
        "pull.",
    ]
    .iter()
    .any(|p| event_type.starts_with(p))
}

/// The type of a test delivery, sent to one subscription only.
pub const PING_EVENT: &str = "ping";

/// Whose events a subscription receives: the server's own, one organization's or one repository's.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum WebhookScope {
    Server,
    /// Keyed by the organization's account id, which is never issued again.
    Organization(AccountId),
    Repository(RepoId),
}

impl WebhookScope {
    pub fn repo_id(&self) -> Option<&RepoId> {
        match self {
            Self::Server | Self::Organization(_) => None,
            Self::Repository(id) => Some(id),
        }
    }

    pub fn org_id(&self) -> Option<&AccountId> {
        match self {
            Self::Server | Self::Repository(_) => None,
            Self::Organization(id) => Some(id),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscription {
    pub id: i64,
    pub scope: WebhookScope,
    pub name: String,
    pub url: String,
    /// Event types delivered; empty means every type.
    pub event_types: Vec<String>,
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub created_by: UserId,
}

impl Subscription {
    pub fn wants(&self, event_type: &str) -> bool {
        self.enabled
            && (self.event_types.is_empty() || self.event_types.iter().any(|t| t == event_type))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSubscription {
    pub scope: WebhookScope,
    pub name: String,
    pub url: String,
    pub event_types: Vec<String>,
    pub enabled: bool,
    pub created_by: UserId,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubscriptionUpdate {
    pub name: Option<String>,
    pub url: Option<String>,
    pub event_types: Option<Vec<String>>,
    pub enabled: Option<bool>,
}

/// A signing secret as stored: plaintext, or ciphertext when `encrypted`.
#[derive(Clone, PartialEq, Eq)]
pub struct WebhookSecret {
    pub id: i64,
    pub subscription_id: i64,
    pub secret: Vec<u8>,
    pub encrypted: bool,
    pub key_id: Option<String>,
    /// How it was encrypted; unset for a plaintext row.
    pub seal_scheme: Option<SealScheme>,
    pub created_at: DateTime<Utc>,
    pub retired_at: Option<DateTime<Utc>>,
}

impl fmt::Debug for WebhookSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebhookSecret")
            .field("id", &self.id)
            .field("subscription_id", &self.subscription_id)
            .field("encrypted", &self.encrypted)
            .field("key_id", &self.key_id)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct NewSecret {
    secret: Vec<u8>,
    key_id: Option<String>,
}

impl NewSecret {
    /// A value already encrypted under the key `key_id` names.
    pub fn sealed(secret: Vec<u8>, key_id: String) -> Self {
        Self {
            secret,
            key_id: Some(key_id),
        }
    }

    /// An unencrypted row as earlier releases stored it, for tests only.
    #[cfg(any(test, feature = "contract"))]
    pub fn plaintext(secret: Vec<u8>) -> Self {
        Self {
            secret,
            key_id: None,
        }
    }

    pub fn secret(&self) -> &[u8] {
        &self.secret
    }

    pub fn encrypted(&self) -> bool {
        self.key_id.is_some()
    }

    pub fn key_id(&self) -> Option<&str> {
        self.key_id.as_deref()
    }

    /// The scheme an encrypted value was sealed under.
    pub fn scheme(&self) -> Option<SealScheme> {
        self.encrypted().then_some(SealScheme::CURRENT)
    }

    /// The columns a store keeps: the bytes, whether they are encrypted and under which key.
    pub fn into_parts(self) -> (Vec<u8>, bool, Option<String>) {
        let encrypted = self.encrypted();
        (self.secret, encrypted, self.key_id)
    }
}

impl fmt::Debug for NewSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewSecret")
            .field("encrypted", &self.encrypted())
            .field("key_id", &self.key_id)
            .finish_non_exhaustive()
    }
}

/// An event as queued. `event_type` is an open string and `payload` is JSON text, both opaque here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxEvent {
    pub id: i64,
    pub event_type: String,
    pub payload: String,
    pub created_at: DateTime<Utc>,
}

/// An event ready to queue: a store writes it to the outbox in the transaction of the change that raised it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventDraft {
    pub event_type: String,
    /// The serialized envelope.
    pub payload: String,
    pub at: DateTime<Utc>,
    /// The repository a lock or repository event belongs to, so a stream can read one repository's events and watchers hear them.
    pub repo_id: Option<String>,
    /// The account an organization's webhooks would receive this about; unset for events they never get.
    pub owner_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    /// A UUID, stable across retries.
    pub id: String,
    pub subscription_id: i64,
    pub event_id: i64,
    pub attempt_count: u32,
    pub next_attempt_at: DateTime<Utc>,
    pub claimed_until: Option<DateTime<Utc>>,
    pub status: DeliveryStatus,
    pub last_status_code: Option<i32>,
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub delivered_at: Option<DateTime<Utc>>,
    pub failed_at: Option<DateTime<Utc>>,
}

/// A claimed delivery with what a sender needs to attempt it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueDelivery {
    pub delivery: Delivery,
    pub event: OutboxEvent,
    pub subscription: Subscription,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeliveryQuery {
    pub status: Option<DeliveryStatus>,
    /// Only deliveries of events with an id below this.
    pub before_event: Option<i64>,
    pub limit: u32,
}

/// A limit a new subscription is held to.
#[derive(Debug, Clone)]
pub struct SubscriptionCap {
    /// Who is at the limit, as `WebhookLimitReached` names it.
    pub what: String,
    pub limit: u64,
    pub counted: Counted,
}

/// The subscriptions a cap counts.
#[derive(Debug, Clone)]
pub enum Counted {
    /// Those of the new subscription's scope.
    Scope,
    Repositories(Vec<RepoId>),
}

/// Subscriptions, signing secrets, the event outbox and per-subscription deliveries.
///
/// `now` comes from the caller's `Clock`; a store backed by a shared database may ignore it and use the database clock.
#[async_trait]
pub trait WebhookStore: Send + Sync {
    async fn create_subscription(
        &self,
        new: NewSubscription,
        now: DateTime<Utc>,
    ) -> Result<Subscription>;

    /// `create_subscription` unless a cap is met (`WebhookLimitReached`, the first one); the counts and the insert are
    /// one step, so concurrent creates cannot pass a cap together.
    async fn create_capped_subscription(
        &self,
        new: NewSubscription,
        caps: &[SubscriptionCap],
        now: DateTime<Utc>,
    ) -> Result<Subscription>;

    async fn get_subscription(&self, id: i64) -> Result<Option<Subscription>>;

    /// The subscriptions of one scope, oldest first.
    async fn list_subscriptions(&self, scope: &WebhookScope) -> Result<Vec<Subscription>>;

    /// How many subscriptions the scope has.
    async fn count_subscriptions(&self, scope: &WebhookScope) -> Result<u64>;

    /// Subscriptions of all the listed repositories together.
    async fn count_subscriptions_in(&self, repos: &[RepoId]) -> Result<u64>;

    /// `None` when the subscription does not exist.
    async fn update_subscription(
        &self,
        id: i64,
        update: SubscriptionUpdate,
        now: DateTime<Utc>,
    ) -> Result<Option<Subscription>>;

    /// Removes the subscription with its secrets and deliveries; false when it does not exist.
    async fn delete_subscription(&self, id: i64) -> Result<bool>;

    /// `None` when the subscription does not exist; fails when it already has `MAX_ACTIVE_SECRETS` active secrets.
    async fn add_secret(
        &self,
        subscription_id: i64,
        secret: NewSecret,
        now: DateTime<Utc>,
    ) -> Result<Option<WebhookSecret>>;

    /// False when the secret is not an active one of that subscription.
    async fn retire_secret(
        &self,
        subscription_id: i64,
        secret_id: i64,
        now: DateTime<Utc>,
    ) -> Result<bool>;

    /// Active secrets, oldest first.
    async fn list_active_secrets(&self, subscription_id: i64) -> Result<Vec<WebhookSecret>>;

    /// Replaces every stored secret, retired ones included, with what `reseal` returns for it, all or nothing:
    /// an error from `reseal` leaves every secret as it was. Returns how many were replaced.
    async fn reseal_secrets(
        &self,
        reseal: &(dyn for<'a> Fn(&'a WebhookSecret) -> Result<NewSecret> + Send + Sync),
    ) -> Result<u64>;

    /// Queues the event and one pending delivery per enabled subscription whose filter matches, atomically.
    /// A repository event (`is_repository_event`) goes to the subscriptions of its repository only, every other to
    /// the server's, and to an organization's when the event names it as its owner.
    async fn append_event(
        &self,
        event_type: &str,
        payload: &str,
        now: DateTime<Utc>,
    ) -> Result<OutboxEvent>;

    /// Queues the event with one pending delivery for this subscription alone, whatever its filter.
    /// `None` when the subscription does not exist.
    async fn append_direct_event(
        &self,
        subscription_id: i64,
        event_type: &str,
        payload: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<(OutboxEvent, Delivery)>>;

    /// Lock events of the repository with an id above `after`, oldest first. A reader that resumes from the last id it
    /// saw misses none: lock events become visible in id order.
    async fn lock_events_after(
        &self,
        repo_id: &str,
        after: i64,
        limit: u32,
    ) -> Result<Vec<OutboxEvent>>;

    /// The id of the newest lock event, 0 when there is none: the cursor of a stream that starts now.
    async fn lock_events_head(&self) -> Result<i64>;

    /// Atomically admits and queues `owner.limit_reached` for this owner and limit at most once an hour.
    /// Returns `None` when suppressed, without extending the window; the store chooses the clock.
    async fn append_limit_reached(
        &self,
        owner: &UserId,
        owner_id: &AccountId,
        limit: &str,
        payload: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<OutboxEvent>>;

    /// Takes up to `limit` pending deliveries that are due, unleased and of enabled subscriptions, leasing them for
    /// `lease`. No row goes to two concurrent claimers; a lapsed lease makes the row claimable again.
    async fn claim_due(
        &self,
        limit: u32,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> Result<Vec<DueDelivery>>;

    /// Pending deliveries of enabled subscriptions, leased or not.
    async fn delivery_backlog(&self) -> Result<u64>;

    /// Records a delivered attempt. `None` when the delivery does not exist; a delivery no longer pending is returned unchanged.
    async fn mark_delivered(
        &self,
        delivery_id: &str,
        status_code: Option<i32>,
        now: DateTime<Utc>,
    ) -> Result<Option<Delivery>>;

    /// Records a failed attempt and schedules the next with `retry_delay`, or marks the delivery failed once spent.
    async fn record_failure(
        &self,
        delivery_id: &str,
        status_code: Option<i32>,
        error: &str,
        now: DateTime<Utc>,
        jitter: &dyn Jitter,
    ) -> Result<Option<Delivery>>;

    /// Newest event first.
    async fn list_deliveries(
        &self,
        subscription_id: i64,
        query: &DeliveryQuery,
    ) -> Result<Vec<Delivery>>;

    async fn get_delivery(&self, delivery_id: &str) -> Result<Option<Delivery>>;

    /// Resets a delivery to pending with no attempts, due now. `None` when it does not exist.
    async fn redeliver(&self, delivery_id: &str, now: DateTime<Utc>) -> Result<Option<Delivery>>;

    /// Removes events older than `retention` with their deliveries; returns the events removed.
    async fn purge(&self, retention: Duration, now: DateTime<Utc>) -> Result<u64>;
}
