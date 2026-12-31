//! Batches across every tenant, for the dashboard: the list with progress,
//! one batch, and cancelling one. Callers manage their own batches through
//! the OpenAI-shaped `/v1/batches` on the proxy port; this is the operator's
//! view of all of them.

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::Json;
use chrono::{DateTime, Utc};
use obleth_config::serving::full_names;
use obleth_store::batches::{new_batch_id, AdminBatchFilter, AdminBatchRow, BatchRecord, Retried};
use obleth_store::JobOwner;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::error::AdminError;
use crate::usage::{
    self, UsageModelAgg, UsageQuery, UsageSeriesQuery, UsageTimePoint, UsageTotals,
};

type Result<T> = std::result::Result<T, AdminError>;
use crate::AdminState;

const STATUSES: &[&str] = &[
    "validating",
    "failed",
    "in_progress",
    "finalizing",
    "completed",
    "expired",
    "cancelling",
    "cancelled",
];

/// The statuses in which a runner can still hold requests of a batch.
const UNFINISHED: &[&str] = &["in_progress", "finalizing", "cancelling"];

#[derive(Debug, Deserialize, IntoParams)]
pub struct BatchListQuery {
    /// One status, or `active` for every unfinished one.
    pub status: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub model: Option<String>,
    /// The last batch id of the previous page.
    pub after: Option<String>,
    /// Up to 200; default 50.
    pub limit: Option<i64>,
}

/// A batch as the dashboard shows it.
#[derive(Debug, Serialize, ToSchema)]
pub struct AdminBatchView {
    pub id: String,
    pub tenant_id: Uuid,
    pub tenant_name: Option<String>,
    pub key_id: Uuid,
    pub key_name: Option<String>,
    pub model: String,
    pub endpoint: String,
    pub status: String,
    /// Requests in the batch.
    pub total: i32,
    /// Requests that succeeded.
    pub completed: i32,
    /// Requests that failed or expired.
    pub failed: i32,
    /// Requests running now: sent to the model and not yet finished.
    pub running: i64,
    pub completion_window: String,
    pub created_at: DateTime<Utc>,
    pub in_progress_at: Option<DateTime<Utc>>,
    pub deadline_at: DateTime<Utc>,
    /// When a request of the batch last finished.
    pub last_progress_at: Option<DateTime<Utc>>,
    /// When the batch reached its final status.
    pub finished_at: Option<DateTime<Utc>>,
    /// In progress with requests left, none finished for two minutes, and
    /// background requests waiting for a slot of its model: the model is
    /// full.
    pub waiting: bool,
    /// The batch whose failed requests this one runs again.
    pub retry_of: Option<String>,
    /// The batch that runs this one's failed requests again.
    pub retried_as: Option<String>,
    #[schema(value_type = Option<Object>)]
    pub metadata: Option<serde_json::Value>,
    /// Validation errors of a failed batch.
    #[schema(value_type = Option<Object>)]
    pub errors: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct AdminBatchList {
    pub data: Vec<AdminBatchView>,
    pub has_more: bool,
    /// Batches by status across every tenant, regardless of the filters.
    pub counts: BTreeMap<String, i64>,
}

/// The names a batch may have been created with whose model has background
/// requests waiting for a slot, on any replica.
async fn full_models(state: &AdminState) -> HashSet<String> {
    let waiting = state
        .fairshare
        .background_waiting()
        .await
        .unwrap_or_default();
    if waiting.is_empty() {
        return HashSet::new();
    }
    let (Ok(models), Ok(families)) = (
        state.store.all_resolved_models().await,
        state.store.list_model_families().await,
    ) else {
        return waiting.into_keys().collect();
    };
    full_names(models.iter().map(|(_, m)| m), &families, Utc::now(), |m| {
        waiting.contains_key(m)
    })
}

fn view(
    b: BatchRecord,
    tenant_name: Option<String>,
    key_name: Option<String>,
    full: &HashSet<String>,
    running: i64,
) -> AdminBatchView {
    let now = Utc::now();
    let json = |t: &Option<String>| {
        t.as_deref()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
    };
    AdminBatchView {
        waiting: b.waiting_for_capacity(now, full.contains(&b.model)),
        finished_at: b.finished_at(),
        metadata: json(&b.metadata),
        errors: json(&b.errors),
        retry_of: b.retry_of,
        retried_as: b.retried_as,
        id: b.id,
        tenant_id: b.tenant_id,
        tenant_name,
        key_id: b.key_id,
        key_name,
        model: b.model,
        endpoint: b.endpoint,
        status: b.status,
        total: b.total,
        completed: b.completed,
        failed: b.failed,
        running,
        completion_window: b.completion_window,
        created_at: b.created_at,
        in_progress_at: b.in_progress_at,
        deadline_at: b.deadline_at,
        last_progress_at: b.last_progress_at,
    }
}

fn row_view(
    r: AdminBatchRow,
    full: &HashSet<String>,
    running: &HashMap<String, i64>,
) -> AdminBatchView {
    let n = running.get(&r.batch.id).copied().unwrap_or(0);
    view(r.batch, r.tenant_name, r.key_name, full, n)
}

/// Requests running now in each of the given batches. Only an unfinished
/// batch can have any, so finished ones are not asked about.
async fn running_items(
    state: &AdminState,
    batches: &[&BatchRecord],
) -> Result<HashMap<String, i64>> {
    let ids: Vec<String> = batches
        .iter()
        .filter(|b| UNFINISHED.contains(&b.status.as_str()))
        .map(|b| b.id.clone())
        .collect();
    Ok(state
        .store
        .running_batch_items(&ids)
        .await?
        .into_iter()
        .collect())
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[utoipa::path(
    get, path = "/api/v1/batches", tag = "batches",
    params(BatchListQuery),
    responses((status = 200, body = AdminBatchList))
)]
pub async fn list_batches(
    State(state): State<AdminState>,
    Query(q): Query<BatchListQuery>,
) -> Result<Json<AdminBatchList>> {
    let status = q.status.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if let Some(s) = status {
        if s != "active" && !STATUSES.contains(&s) {
            return Err(AdminError::BadRequest(format!(
                "status must be active or one of {}",
                STATUSES.join(", ")
            )));
        }
    }
    if let Some(a) = q.after.as_deref() {
        if !valid_id(a) {
            return Err(AdminError::BadRequest("after must be a batch id".into()));
        }
    }
    let model = q.model.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let filter = AdminBatchFilter {
        status,
        tenant_id: q.tenant_id,
        model,
    };
    let mut rows = state
        .store
        .list_all_batches(&filter, q.after.as_deref(), limit + 1)
        .await?;
    let has_more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    let counts = state
        .store
        .batch_status_counts()
        .await?
        .into_iter()
        .collect();
    let full = full_models(&state).await;
    let running = running_items(&state, &rows.iter().map(|r| &r.batch).collect::<Vec<_>>()).await?;
    Ok(Json(AdminBatchList {
        data: rows
            .into_iter()
            .map(|r| row_view(r, &full, &running))
            .collect(),
        has_more,
        counts,
    }))
}

async fn named(state: &AdminState, b: BatchRecord) -> AdminBatchView {
    let full = full_models(state).await;
    let running = running_items(state, &[&b])
        .await
        .ok()
        .and_then(|m| m.get(&b.id).copied())
        .unwrap_or(0);
    match state.store.resolved_key_by_id(b.key_id).await {
        Ok(Some(k)) => view(b, Some(k.tenant_name), Some(k.key_name), &full, running),
        _ => {
            let tenant = state
                .store
                .get_tenant(b.tenant_id)
                .await
                .ok()
                .map(|t| t.name);
            view(b, tenant, None, &full, running)
        }
    }
}

#[utoipa::path(
    get, path = "/api/v1/batches/{id}", tag = "batches",
    params(("id" = String, Path, description = "Batch id")),
    responses((status = 200, body = AdminBatchView), (status = 404))
)]
pub async fn get_batch(
    State(state): State<AdminState>,
    Path(id): Path<String>,
) -> Result<Json<AdminBatchView>> {
    if !valid_id(&id) {
        return Err(AdminError::NotFound);
    }
    let b = state
        .store
        .get_batch_any(&id)
        .await?
        .ok_or(AdminError::NotFound)?;
    Ok(Json(named(&state, b).await))
}

#[utoipa::path(
    post, path = "/api/v1/batches/{id}/cancel", tag = "batches",
    params(("id" = String, Path, description = "Batch id")),
    responses((status = 200, body = AdminBatchView), (status = 404))
)]
pub async fn cancel_batch(
    State(state): State<AdminState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<AdminBatchView>> {
    if !valid_id(&id) {
        return Err(AdminError::NotFound);
    }
    let b = state
        .store
        .get_batch_any(&id)
        .await?
        .ok_or(AdminError::NotFound)?;
    let before = b.status.clone();
    let b = state
        .store
        .cancel_batch(&id, JobOwner::key(b.tenant_id, b.key_id))
        .await?
        .ok_or(AdminError::NotFound)?;
    if b.status != before {
        state
            .audit(
                &headers,
                "cancel_batch",
                "batch",
                &b.id,
                serde_json::json!({
                    "tenant_id": b.tenant_id, "key_id": b.key_id, "model": b.model,
                    "total": b.total, "completed": b.completed, "failed": b.failed,
                }),
            )
            .await?;
    }
    Ok(Json(named(&state, b).await))
}

#[utoipa::path(
    post, path = "/api/v1/batches/{id}/retry", tag = "batches",
    params(("id" = String, Path, description = "Batch id")),
    responses((status = 200, body = AdminBatchView), (status = 404), (status = 409))
)]
/// Run a batch's failed requests again. A batch in progress takes them back in
/// its queue and is returned; one that ended stays as it is, and the new batch
/// they run as is returned, with `retry_of` naming it.
pub async fn retry_batch(
    State(state): State<AdminState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<AdminBatchView>> {
    if !valid_id(&id) {
        return Err(AdminError::NotFound);
    }
    let b = state
        .store
        .get_batch_any(&id)
        .await?
        .ok_or(AdminError::NotFound)?;
    let owner = JobOwner::key(b.tenant_id, b.key_id);
    let refused = |why: String| Err(AdminError::Conflict(why));
    let (b, retried) = match state
        .store
        .retry_batch(&id, owner, &new_batch_id(), 0)
        .await?
        .ok_or(AdminError::NotFound)?
    {
        Retried::Requeued(b, n) => (b, n),
        Retried::New(b) => {
            let n = b.total as u64;
            (b, n)
        }
        Retried::Stopping => return refused("the batch is stopping; retry it once it has".into()),
        Retried::NothingFailed => return refused("no request of the batch failed".into()),
        Retried::Already(retry) => {
            return refused(format!("its failed requests were retried as {retry}"))
        }
        Retried::InputGone => return refused("the batch's input file is no longer stored".into()),
        // No limit was given.
        Retried::TooManyLines { .. } => return refused("the key has too many requests".into()),
    };
    if retried > 0 {
        state
            .audit(
                &headers,
                "retry_batch",
                "batch",
                &id,
                serde_json::json!({
                    "tenant_id": b.tenant_id, "key_id": b.key_id, "model": b.model,
                    "retried": retried, "retry": (b.id != id).then_some(&b.id),
                }),
            )
            .await?;
    }
    Ok(Json(named(&state, *b).await))
}

/// Default width of the usage series buckets: one (UTC) day.
const USAGE_BUCKET_MS: i64 = 86_400_000;
/// Narrowest usage series bucket: one hour.
const USAGE_BUCKET_MIN_MS: i64 = 3_600_000;
/// Most keys and models the usage read returns, busiest first.
const USAGE_ROWS: u64 = 100;

#[derive(Debug, Deserialize, IntoParams)]
pub struct BatchUsageQuery {
    /// Inclusive start, unix epoch millis. Defaults to the first batch
    /// request still in the usage ledger.
    pub since_ms: Option<i64>,
    /// Exclusive end, unix epoch millis. Defaults to now.
    pub until_ms: Option<i64>,
    /// Width of the series buckets: default one day, at least one hour.
    pub bucket_ms: Option<i64>,
}

/// One key's batch usage in the window.
#[derive(Debug, Serialize, ToSchema)]
pub struct BatchKeyUsage {
    pub key_id: Uuid,
    /// `null` once the key is deleted.
    pub key_name: Option<String>,
    pub tenant_id: Uuid,
    /// `null` once the tenant is deleted.
    pub tenant_name: Option<String>,
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    /// Sum of each request's frozen `cost_usd`.
    pub cost_usd: f64,
}

/// What batch requests used in a window: the usage ledger's rows with
/// `request_type` `batch`, which outlive the batches themselves.
#[derive(Debug, Serialize, ToSchema)]
pub struct BatchUsageView {
    pub since_ms: i64,
    pub until_ms: i64,
    pub bucket_ms: i64,
    /// When the oldest batch request still in the ledger ran; `null` when
    /// there is none.
    pub first_ms: Option<i64>,
    pub totals: UsageTotals,
    /// One point per bucket with batch requests, oldest first.
    pub series: Vec<UsageTimePoint>,
    /// Busiest (most tokens) first.
    pub models: Vec<UsageModelAgg>,
    /// Busiest (most tokens) first.
    pub keys: Vec<BatchKeyUsage>,
}

#[utoipa::path(
    get, path = "/api/v1/batches/usage", tag = "batches",
    params(BatchUsageQuery),
    responses((status = 200, body = BatchUsageView))
)]
pub async fn batch_usage(
    State(state): State<AdminState>,
    Query(q): Query<BatchUsageQuery>,
) -> Result<Json<BatchUsageView>> {
    let kind = obleth_config::BATCH_REQUEST_TYPE;
    let ch = &state.clickhouse;
    let first_ms = usage::first_use_ms(ch, kind).await?;
    let until = q.until_ms.unwrap_or_else(usage::now_ms);
    let since = q.since_ms.or(first_ms).unwrap_or(until);
    // The bucket the series read will use, widened to fit its bucket cap.
    let bucket_ms = usage::series_bucket_ms(
        since,
        Some(q.bucket_ms.unwrap_or(USAGE_BUCKET_MS)),
        USAGE_BUCKET_MIN_MS,
        until,
    );
    let window = || UsageQuery {
        request_type: Some(kind.to_string()),
        since_ms: Some(since),
        until_ms: Some(until),
        limit: Some(USAGE_ROWS),
        ..Default::default()
    };
    let totals_q = window();
    let (totals, series, models, keys) = tokio::try_join!(
        usage::query_usage_totals(ch, &totals_q),
        usage::query_usage_series(
            ch,
            UsageSeriesQuery {
                request_type: Some(kind.to_string()),
                since_ms: Some(since),
                until_ms: Some(until),
                bucket_ms: Some(bucket_ms),
                ..Default::default()
            },
        ),
        usage::query_usage_by_model(ch, window()),
        usage::query_usage_by_key(ch, window()),
    )?;
    let names = crate::names::resolve_names(
        &state,
        keys.iter().map(|k| k.tenant_id),
        keys.iter().map(|k| k.key_id),
    )
    .await?;
    let keys = keys
        .into_iter()
        .map(|k| BatchKeyUsage {
            key_name: names.key_name(&k.key_id).map(str::to_owned),
            tenant_name: names.tenant_name(&k.tenant_id).map(str::to_owned),
            key_id: k.key_id,
            tenant_id: k.tenant_id,
            requests: k.requests,
            input_tokens: k.input_tokens,
            output_tokens: k.output_tokens,
            total_tokens: k.total_tokens,
            cost_usd: k.cost_usd,
        })
        .collect();
    Ok(Json(BatchUsageView {
        since_ms: since,
        until_ms: until,
        bucket_ms,
        first_ms,
        totals,
        series,
        models,
        keys,
    }))
}
