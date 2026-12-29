//! The server's sweep of lapsed resumable LFS uploads and the pieces they stored.

use std::sync::Arc;
use std::time::Duration;

use pyn_core::Repositories;
use tokio::task::JoinHandle;

use crate::metrics::Metrics;
use crate::shutdown::Drain;

/// Runs a sweep now and then every `every` until draining starts. Sessions live in the store, so a restart loses nothing.
pub fn spawn(
    repos: Arc<Repositories>,
    every: Duration,
    drain: Drain,
    metrics: Arc<Metrics>,
) -> JoinHandle<()> {
    metrics.job_started("upload_sweep");
    tokio::spawn(pyn_core::workload::background(async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        while drain.tick(&mut tick).await {
            let pass = async {
                let swept = repos.sweep_tus_sessions().await;
                metrics.job_run(
                    "upload_sweep",
                    swept.as_ref().is_ok_and(|pass| pass.failed == 0),
                );
                match swept {
                    Ok(pass) if pass.done > 0 => {
                        tracing::info!(count = pass.done, "dropped lapsed resumable uploads");
                    }
                    Ok(_) => {}
                    Err(e) => tracing::error!(error = %e, "resumable upload sweep failed"),
                }
            };
            crate::observe::job("upload_sweep", pass).await;
        }
    }))
}
