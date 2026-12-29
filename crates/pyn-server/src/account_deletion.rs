//! The server's deletion task: purges accounts whose recovery window ended or that were disabled too long.

use std::sync::Arc;
use std::time::Duration;

use pyn_core::AccessService;
use tokio::task::JoinHandle;

use crate::metrics::Metrics;
use crate::shutdown::Drain;

/// One pass: runs the sweep and logs what it did. True when the sweep ran.
pub async fn run_once(access: &AccessService) -> bool {
    match access.run_deletion_sweep().await {
        Ok(sweep) => {
            for user in &sweep.purged {
                tracing::info!(%user, "account deleted");
            }
            for (user, why) in &sweep.blocked {
                tracing::warn!(%user, %why, "account deletion held back");
            }
            for user in &sweep.dropped {
                tracing::info!(%user, "dropped a deletion schedule for an account that is no longer disabled");
            }
            if sweep.names_released > 0 {
                tracing::info!(count = sweep.names_released, "released name reservations");
            }
        }
        Err(e) => {
            tracing::error!(error = %e, "account deletion pass failed");
            return false;
        }
    }
    true
}

/// Runs a pass now and then every `every` until draining starts. State lives in the store, so a restart loses nothing.
pub fn spawn(
    access: Arc<AccessService>,
    every: Duration,
    drain: Drain,
    metrics: Arc<Metrics>,
) -> JoinHandle<()> {
    metrics.job_started("account_deletion");
    tokio::spawn(pyn_core::workload::background(async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        while drain.tick(&mut tick).await {
            let ok = crate::observe::job("account_deletion", run_once(&access)).await;
            metrics.job_run("account_deletion", ok);
        }
    }))
}
