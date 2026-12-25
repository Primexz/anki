mod provider;
mod usage;
mod worker;

pub(crate) use usage::preserve_usage;
pub use worker::{Worker, control, status};

use crate::App;
use anyhow::{Result, ensure};
use futures_util::FutureExt;
use serde::Deserialize;
use std::{panic::AssertUnwindSafe, time::Duration};
use tokio::{sync::oneshot, time};

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Schedule {
    pub enabled: bool,
    llm: provider::Llm,
    limits: Limits,
    pub interval_minutes: u64,
    pub daily_hours: u64,
    pub weekly_days: u64,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Limits {
    daily_requests: i64,
    concurrency: usize,
    request_timeout_seconds: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            daily_requests: 100,
            concurrency: 1,
            request_timeout_seconds: 180,
        }
    }
}

impl Default for Schedule {
    fn default() -> Self {
        Self {
            enabled: false,
            llm: provider::Llm::default(),
            limits: Limits::default(),
            interval_minutes: 15,
            daily_hours: 24,
            weekly_days: 7,
        }
    }
}

impl Schedule {
    #[cfg(unix)]
    pub(super) fn has_api_key(&self) -> bool {
        self.llm.has_api_key()
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=1440).contains(&self.interval_minutes),
            "maintenance.interval_minutes must be 1–1440"
        );
        ensure!(
            (1..=168).contains(&self.daily_hours),
            "maintenance.daily_hours must be 1–168"
        );
        ensure!(
            (1..=365).contains(&self.weekly_days),
            "maintenance.weekly_days must be 1–365"
        );
        ensure!(
            (1..=1_000_000).contains(&self.limits.daily_requests),
            "maintenance.limits.daily_requests must be 1–1000000"
        );
        ensure!(
            (1..=16).contains(&self.limits.concurrency),
            "maintenance.limits.concurrency must be 1–16"
        );
        // Finish within the application's ten-minute lease.
        ensure!(
            (1..=540).contains(&self.limits.request_timeout_seconds),
            "maintenance.limits.request_timeout_seconds must be 1–540"
        );
        self.llm.validate()
    }
}

async fn tick(app: &App) -> bool {
    // Serialize with both scheduled and on-demand snapshots. The application
    // owns the durable schedule and the transaction for each due job.
    let _guard = app.backup_lock.lock().await;
    let schedule = &app.config.maintenance;
    match app
        .service
        .maintenance_tick_with(
            schedule.interval_minutes,
            schedule.daily_hours,
            schedule.weekly_days,
        )
        .await
    {
        Ok(backlog) => backlog,
        Err(error) => {
            tracing::warn!(code = %error.code, "maintenance tick failed");
            false
        }
    }
}

pub async fn periodic(app: App, stop: oneshot::Receiver<()>) {
    // Run immediately, then yield between pages without holding a lock.
    // Cancellation also drops a pending lock or in-flight transaction.
    let run = async {
        loop {
            let backlog = AssertUnwindSafe(tick(&app))
                .catch_unwind()
                .await
                .unwrap_or_else(|_| {
                    tracing::error!("maintenance tick panicked");
                    false
                });
            time::sleep(Duration::from_secs(if backlog { 1 } else { 60 })).await;
        }
    };
    // Local checks never wait for the provider. On shutdown cancel network
    // calls and allow a short grace period for releasing outstanding leases.
    let (shutdown, rx) = tokio::sync::watch::channel(false);
    let background = futures_util::future::join_all(
        (0..app.config.maintenance.limits.concurrency).map(|_| worker::run(&app, rx.clone())),
    );
    tokio::pin!(background);
    tokio::select! {
        biased;
        _ = stop => {},
        _ = run => {},
        _ = &mut background => return,
    }
    shutdown.send_replace(true);
    let _ = time::timeout(Duration::from_secs(1), background).await;
}
