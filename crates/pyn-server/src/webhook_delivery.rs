//! Delivery of queued webhook events: claims due rows, signs and sends them, and records the outcome.

use std::sync::Arc;
use std::time::Duration as StdDuration;

use crate::metrics::Metrics;
use chrono::{DateTime, Duration, Utc};
use futures_util::StreamExt;
use pyn_core::correlation::is_opaque;
use pyn_core::{
    AccessService, Clock, DueDelivery, Jitter, PynError, Result, SecretKey, WebhookStore,
    reveal_secret,
};
use tracing::Instrument;

mod addresses;
mod sender;
mod signing;

pub use addresses::is_blocked;
pub use sender::{HttpSender, OutgoingRequest, SafeSender};
pub use signing::signature_header;

/// Claimed rows per send slot: a pass takes at most this many attempts in turn, well within the lease.
const CLAIMS_PER_SLOT: usize = 4;

/// Largest error text kept on a delivery.
const MAX_ERROR_CHARS: usize = 200;

#[derive(Debug, Clone)]
pub struct WorkerConfig {
    /// Most deliveries claimed per pass; fewer at low concurrency.
    pub batch: u32,
    /// Sends in flight at once in this process.
    pub concurrency: usize,
    /// How long a claim holds a delivery; longer than a send can take.
    pub lease: Duration,
    /// Pause between passes when nothing is due.
    pub poll: StdDuration,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            batch: 64,
            concurrency: 16,
            lease: Duration::minutes(2),
            poll: StdDuration::from_secs(5),
        }
    }
}

impl WorkerConfig {
    /// Rows one pass claims.
    fn claim_size(&self) -> u32 {
        let slots = self.concurrency.max(1).saturating_mul(CLAIMS_PER_SLOT);
        self.batch.min(u32::try_from(slots).unwrap_or(u32::MAX))
    }
}

/// The ids an event body carries, kept only in a shape that may be sent on.
#[derive(Debug, Default, serde::Deserialize)]
struct EventIds {
    request_id: Option<String>,
    operation_id: Option<String>,
}

impl EventIds {
    fn of(payload: &str) -> Self {
        let mut ids: Self = serde_json::from_str(payload).unwrap_or_default();
        ids.request_id = ids.request_id.filter(|id| is_opaque(id));
        ids.operation_id = ids.operation_id.filter(|id| is_opaque(id));
        ids
    }
}

/// What one pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunStats {
    pub claimed: usize,
    pub delivered: usize,
    pub failed: usize,
}

pub struct DeliveryWorker {
    store: Arc<dyn WebhookStore>,
    clock: Arc<dyn Clock>,
    sender: Arc<dyn HttpSender>,
    jitter: Arc<dyn Jitter>,
    key: Option<SecretKey>,
    server: String,
    access: Option<Arc<AccessService>>,
    metrics: Arc<Metrics>,
    config: WorkerConfig,
}

impl DeliveryWorker {
    /// `server` is the public base URL sent as `Pyn-Server`.
    pub fn new(
        store: Arc<dyn WebhookStore>,
        clock: Arc<dyn Clock>,
        sender: Arc<dyn HttpSender>,
        jitter: Arc<dyn Jitter>,
        key: Option<SecretKey>,
        server: String,
        config: WorkerConfig,
    ) -> Self {
        Self {
            store,
            clock,
            sender,
            jitter,
            key,
            server,
            access: None,
            metrics: Arc::default(),
            config,
        }
    }

    /// Counts attempts and passes into `metrics`.
    pub fn with_metrics(mut self, metrics: Arc<Metrics>) -> Self {
        self.metrics = metrics;
        self
    }

    /// Sends the address `access` gives at each delivery, so one recorded at setup applies without a restart.
    pub fn following(mut self, access: Arc<AccessService>) -> Self {
        self.access = Some(access);
        self
    }

    /// One pass: claims due deliveries and attempts each, recording success or failure.
    pub async fn run_once(&self) -> Result<RunStats> {
        let due = self
            .store
            .claim_due(
                self.config.claim_size(),
                self.config.lease,
                self.clock.now(),
            )
            .await?;
        let claimed = due.len();
        let outcomes: Vec<bool> = futures_util::stream::iter(due)
            .map(|d| self.attempt(d))
            .buffer_unordered(self.config.concurrency.max(1))
            .collect()
            .await;
        let delivered = outcomes.iter().filter(|ok| **ok).count();
        self.metrics
            .deliveries(delivered, claimed.saturating_sub(delivered));
        Ok(RunStats {
            claimed,
            delivered,
            failed: claimed.saturating_sub(delivered),
        })
    }

    async fn attempt(&self, due: DueDelivery) -> bool {
        let ids = EventIds::of(&due.event.payload);
        let span = tracing::info_span!(
            "delivery",
            delivery = %due.delivery.id,
            request_id = ids.request_id.as_deref(),
            operation_id = ids.operation_id.as_deref(),
        );
        self.attempt_in_span(due).instrument(span).await
    }

    async fn attempt_in_span(&self, due: DueDelivery) -> bool {
        let id = due.delivery.id.clone();
        let result = match self.build(&due).await {
            Ok(request) => self.sender.send(request).await,
            Err(e) => Err(e.to_string()),
        };
        let now = self.clock.now();
        tracing::info!(
            status = result.as_ref().ok().copied(),
            delivered = matches!(result, Ok(status) if (200..300).contains(&status)),
            "webhook delivery attempted"
        );
        let recorded = match result {
            Ok(status) if (200..300).contains(&status) => self
                .store
                .mark_delivered(&id, Some(i32::from(status)), now)
                .await
                .map(|_| true),
            Ok(status) => self
                .fail(
                    &id,
                    Some(status),
                    format!("the receiver answered {status}"),
                    now,
                )
                .await
                .map(|_| false),
            Err(error) => self.fail(&id, None, error, now).await.map(|_| false),
        };
        match recorded {
            Ok(delivered) => delivered,
            Err(error) => {
                tracing::warn!(delivery = %id, %error, "could not record a webhook delivery outcome");
                false
            }
        }
    }

    async fn fail(
        &self,
        id: &str,
        status: Option<u16>,
        error: String,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let error: String = error.chars().take(MAX_ERROR_CHARS).collect();
        self.store
            .record_failure(id, status.map(i32::from), &error, now, self.jitter.as_ref())
            .await?;
        Ok(())
    }

    /// The signed request for this attempt; the timestamp is fresh each time and the delivery id stays.
    async fn build(&self, due: &DueDelivery) -> Result<OutgoingRequest> {
        let stored = self.store.list_active_secrets(due.subscription.id).await?;
        let keys = stored
            .iter()
            .map(|s| reveal_secret(self.key.as_ref(), s))
            .collect::<Result<Vec<_>>>()?;
        if keys.is_empty() {
            return Err(PynError::Storage(
                "the subscription has no active signing secret".into(),
            ));
        }
        let body = due.event.payload.clone().into_bytes();
        let signature = signature_header(&keys, self.clock.now().timestamp(), &body);
        let ids = EventIds::of(&due.event.payload);
        let ids = [
            ("Pyn-Request-Id", ids.request_id),
            ("Pyn-Operation-Id", ids.operation_id),
        ];
        let mut request = OutgoingRequest {
            url: due.subscription.url.clone(),
            headers: vec![
                ("Pyn-Signature", signature),
                ("Pyn-Delivery", due.delivery.id.clone()),
                ("Pyn-Event", due.event.event_type.clone()),
                (
                    "Pyn-Server",
                    self.access
                        .as_ref()
                        .map_or_else(|| self.server.clone(), |a| a.public_url()),
                ),
            ],
            body,
        };
        request
            .headers
            .extend(ids.into_iter().filter_map(|(name, id)| Some((name, id?))));
        Ok(request)
    }

    /// Runs passes on this process until draining starts. Several server copies may each run one: claims are exclusive.
    pub fn spawn(self: Arc<Self>, drain: crate::shutdown::Drain) -> tokio::task::JoinHandle<()> {
        self.metrics.job_started("webhook_delivery");
        self.metrics.job_started("webhook_purge");
        tokio::spawn(pyn_core::workload::background(async move {
            let mut next_purge = self.clock.now();
            while !drain.is_draining() {
                let now = self.clock.now();
                let mut busy = false;
                let pass = self.run_once().await;
                self.metrics.job_run("webhook_delivery", pass.is_ok());
                match pass {
                    Ok(stats) => busy = stats.claimed >= self.config.claim_size() as usize,
                    Err(error) => tracing::warn!(%error, "webhook delivery pass failed"),
                }
                if now >= next_purge {
                    let purged = self.store.purge(pyn_core::webhook::retention(), now).await;
                    self.metrics.job_run("webhook_purge", purged.is_ok());
                    if let Err(error) = purged {
                        tracing::warn!(%error, "webhook retention purge failed");
                    }
                    next_purge = pyn_core::clock::saturating_add(now, Duration::hours(1));
                }
                if !busy && !drain.sleep(self.config.poll).await {
                    break;
                }
            }
        }))
    }
}
