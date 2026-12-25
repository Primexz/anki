use super::{
    Schedule,
    provider::{Failure, Provider, Rejection, Usage},
    usage,
};
use crate::{
    App,
    error::{Error, Result},
};
use anki_application::AppError;
use axum::http::StatusCode;
use futures_util::FutureExt;
use serde_json::{Value, json};
use std::{panic::AssertUnwindSafe, time::Duration};
use tokio::{
    sync::{Mutex, Notify, Semaphore, watch},
    time::sleep,
};

pub struct Worker {
    provider: Option<Provider>,
    slots: Semaphore,
    assembly: Mutex<()>,
    cancel: watch::Sender<()>,
    pub wake: Notify,
}

impl Worker {
    pub fn new(schedule: &Schedule) -> Self {
        Self {
            provider: Provider::new(schedule),
            slots: Semaphore::new(schedule.limits.concurrency),
            assembly: Mutex::new(()),
            cancel: watch::channel(()).0,
            wake: Notify::new(),
        }
    }
}

pub async fn status(app: &App) -> Result<Value> {
    let config = &app.config.maintenance;
    let worker = &app.maintenance;
    let running = || worker.slots.available_permits() < config.limits.concurrency;
    let was_running = running();
    let mut result = app.service.maintenance_control("status").await?;
    let health = usage::health(app).await?;
    let (mut error, mut detail) = (health.error, health.detail);
    let state = if !config.enabled {
        "disabled"
    } else if result["paused"] == true {
        "paused"
    } else if worker.provider.is_none() {
        error = Some("provider_not_configured");
        detail = None;
        "unavailable"
    } else if was_running || running() {
        "running"
    } else if health.limited {
        "rate_limited"
    } else if health.retry.is_some() {
        "unavailable"
    } else {
        "idle"
    };
    if matches!(state, "disabled" | "paused") || worker.provider.is_none() {
        result["next_run_at"] = Value::Null;
    } else if let Some(retry) = health.retry
        && result["next_run_at"]
            .as_str()
            .is_none_or(|next| next < retry.as_str())
    {
        result["next_run_at"] = json!(retry);
    }
    let fields = json!({
        "state":state,"enabled":config.enabled,"provider_host":config.llm.host(),
        "model":(!config.llm.model.is_empty()).then_some(&config.llm.model),
        "context_window":config.llm.context_window,
        "requests_today":health.requests,"daily_requests":config.limits.daily_requests,
        "input_tokens":health.input,"output_tokens":health.output,
        "average_context_tokens":health.input.checked_div(health.requests).unwrap_or(0),
        "peak_context_tokens":health.peak,"last_error":error,
        "last_error_detail":detail,
    });
    result
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    Ok(result)
}

fn unavailable() -> Error {
    Error::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "maintenance_unavailable",
        "Maintenance provider unavailable",
    )
}

fn limited() -> Error {
    Error::new(
        StatusCode::TOO_MANY_REQUESTS,
        "rate_limited",
        "Maintenance request limit reached",
    )
}

async fn test(app: &App) -> Result<()> {
    let worker = &app.maintenance;
    let provider = worker.provider.as_ref().ok_or_else(unavailable)?;
    let _slot = worker
        .slots
        .try_acquire()
        .map_err(|_| Error::new(StatusCode::CONFLICT, "busy", "Maintenance is busy"))?;
    let Some(day) = usage::reserve(app, None).await? else {
        return Err(if usage::health(app).await?.limited {
            limited()
        } else {
            unavailable()
        });
    };
    let mut usage = Usage::default();
    let review = json!({"synthetic":true,"anchor":"example","memories":[
        {"id":"example","kind":"note","revision":1,"title":"Connection test","content":"Synthetic example."}
    ],"relations":[]});
    let result = provider
        .complete(&app.config.maintenance.llm, &review, true, &mut usage)
        .await;
    usage::record(app, &day, &usage, result.as_ref().err().copied(), None).await?;
    match result {
        Ok(_) => Ok(()),
        Err(Failure::RateLimited(_)) => Err(limited()),
        Err(_) => Err(unavailable()),
    }
}

pub async fn control(app: &App, action: &str) -> Result<Value> {
    if action == "test" {
        test(app).await?;
    } else {
        if matches!(action, "run" | "reorganize") {
            if !app.config.maintenance.enabled || app.maintenance.provider.is_none() {
                return Err(unavailable());
            }
            if app.service.maintenance_control("status").await?["paused"] == true {
                return Err(Error::new(
                    StatusCode::CONFLICT,
                    "paused",
                    "Maintenance is paused",
                ));
            }
            let health = usage::health(app).await?;
            if health.limited {
                return Err(limited());
            }
            if health.retry.is_some() {
                return Err(unavailable());
            }
        }
        app.service.maintenance_control(action).await?;
        if action == "pause" {
            app.maintenance.cancel.send_replace(());
        } else {
            app.maintenance.wake.notify_waiters();
            app.maintenance.wake.notify_one();
        }
    }
    Ok(json!({"ok":true}))
}

pub(super) async fn run(app: &App, mut shutdown: watch::Receiver<bool>) {
    let Some(provider) = app
        .maintenance
        .provider
        .as_ref()
        .filter(|_| app.config.maintenance.enabled)
    else {
        let _ = shutdown.changed().await;
        return;
    };
    while !*shutdown.borrow() {
        let wake = app.maintenance.wake.notified();
        let wait = match AssertUnwindSafe(step(app, provider, shutdown.clone()))
            .catch_unwind()
            .await
        {
            Ok(Ok(seconds)) => seconds,
            Ok(Err(error)) => {
                tracing::warn!(code=%error.code,"background maintenance deferred");
                10
            }
            Err(_) => {
                tracing::error!("background maintenance panicked");
                30
            }
        };
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            _=shutdown.changed()=>break,
            _=sleep(Duration::from_secs(wait))=>{},
            _=wake=>{},
        }
    }
}

async fn step(
    app: &App,
    provider: &Provider,
    mut shutdown: watch::Receiver<bool>,
) -> std::result::Result<u64, AppError> {
    let worker = &app.maintenance;
    let mut cancel = worker.cancel.subscribe();
    // Only one task should discover and build the next cluster at a time.
    // Once leased, another task can assemble disjoint work in parallel with
    // this HTTP call. Do not spend resources assembling while a probe is busy.
    let assembly = worker.assembly.lock().await;
    if *shutdown.borrow() || worker.slots.available_permits() == 0 {
        return Ok(1);
    }
    let health = usage::health(app).await?;
    if health.retry.is_some() {
        return Ok(10);
    }
    let Some(review) = app
        .service
        .maintenance_next_for(
            app.config.maintenance.llm.input_budget(),
            &provider.config_id,
        )
        .await?
    else {
        return Ok(15);
    };
    let Some(id) = review["review_id"].as_str() else {
        tracing::error!("application returned a review without a lease ID");
        return Ok(30);
    };
    let Ok(_slot) = worker.slots.try_acquire() else {
        app.service.maintenance_defer(id, 1).await?;
        return Ok(1);
    };
    if cancel.has_changed().unwrap_or(true) || *shutdown.borrow() {
        app.service.maintenance_defer(id, 0).await?;
        return Ok(1);
    }
    let day = match usage::reserve(app, Some(id)).await {
        Ok(Some(day)) => day,
        other => {
            app.service.maintenance_defer(id, 0).await?;
            other?;
            return Ok(10);
        }
    };
    drop(assembly);
    let mut usage = Usage::default();
    let result = tokio::select! {
        biased;
        _=shutdown.changed()=>None,
        _=cancel.changed()=>None,
        result=provider.complete(&app.config.maintenance.llm,&review,false,&mut usage)=>Some(result),
    };
    let failure = match result {
        None => {
            app.service.maintenance_defer(id, 0).await?;
            return Ok(1);
        }
        Some(Ok(proposal)) => match app.service.maintenance_finish(id, proposal).await {
            Ok(_) => None,
            Err(error) if matches!(error.status, 404 | 412 | 500..=599) => {
                // A concurrent edit, pause or reindex is not a provider failure.
                let recorded = usage::record(app, &day, &usage, None, None).await;
                app.service.maintenance_defer(id, 5).await?;
                recorded?;
                return Ok(5);
            }
            Err(error) => Some(Failure::Rejected(Rejection::classify(
                &error.code,
                error.status,
            ))),
        },
        Some(Err(error)) => Some(error),
    };
    let overflow = (failure == Some(Failure::Overflow)).then(|| usage::Overflow {
        review_id: id,
        config_id: &provider.config_id,
        estimated_tokens: review.to_string().len().div_ceil(3),
        indivisible: review["memories"]
            .as_array()
            .is_some_and(|items| items.len() == 1)
            && review["revisions"].as_array().is_none_or(Vec::is_empty),
    });
    let recorded = usage::record(app, &day, &usage, failure, overflow).await;
    if let Some(error) = failure {
        tracing::warn!(code = error.code(), "maintenance review deferred");
        app.service
            .maintenance_defer(
                id,
                recorded.as_ref().copied().unwrap_or(usage::JOB_COOLDOWN),
            )
            .await?;
    }
    let delay = recorded?;
    Ok(match failure {
        Some(Failure::Rejected(_)) => 0,
        Some(Failure::Overflow) => delay.min(1),
        _ => delay.min(15),
    })
}
