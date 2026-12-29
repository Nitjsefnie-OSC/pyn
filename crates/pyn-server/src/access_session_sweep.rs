//! The access-session expiry pass, which also sweeps what unauthenticated traffic leaves in the store.

use std::sync::Arc;
use std::time::Duration;

use pyn_core::AccessService;
use tokio::task::JoinHandle;

use crate::metrics::Metrics;
use crate::shutdown::Drain;

/// One pass: records each expiry once and sweeps expired limits, sign-ups and challenges. True when it all worked.
pub async fn run_once(access: &AccessService) -> bool {
    let mut ok = true;
    if let Err(e) = access.sweep_expired().await {
        tracing::error!(error = %e, "expired access state sweep failed");
        ok = false;
    }
    match access.finish_expired_access_sessions().await {
        Ok(0) => {}
        Ok(n) => tracing::info!(count = n, "recorded the end of expired access sessions"),
        Err(e) => {
            tracing::error!(error = %e, "access session expiry pass failed");
            ok = false;
        }
    }
    ok
}

/// Runs a pass now and then every `every` until draining starts. State lives in the store, so a restart loses nothing.
pub fn spawn(
    access: Arc<AccessService>,
    every: Duration,
    drain: Drain,
    metrics: Arc<Metrics>,
) -> JoinHandle<()> {
    metrics.job_started("access_session");
    tokio::spawn(pyn_core::workload::background(async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        while drain.tick(&mut tick).await {
            let ok = crate::observe::job("access_session", run_once(&access)).await;
            metrics.job_run("access_session", ok);
        }
    }))
}
