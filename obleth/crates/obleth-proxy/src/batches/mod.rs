//! Batches: the OpenAI Files and Batches APIs, and the runner that works
//! through them.
//!
//! ```text
//! POST   /v1/files                  upload a JSONL input file (purpose=batch)
//! GET    /v1/files                  list files
//! GET    /v1/files/{id}             file object
//! GET    /v1/files/{id}/content     input bytes, or a batch's output or error lines
//! DELETE /v1/files/{id}             delete a file
//! POST   /v1/batches                create a batch from an input file
//! GET    /v1/batches                list batches
//! GET    /v1/batches/{id}           batch object
//! POST   /v1/batches/{id}/cancel    cancel a batch
//! POST   /v1/batches/{id}/retry     retry a running batch's failed requests (obleth extension)
//! GET    /v1/batches/{id}/results   results so far (obleth extension)
//! DELETE /v1/batches/{id}           delete a stopped batch (obleth extension)
//! ```
//!
//! Batches need the gateway's object store (`OBLETH_S3_BUCKET`, see
//! [`crate::object_store`]); without one these routes are not served. The
//! bytes live there under `batches/`: an uploaded file as 4 MiB chunk
//! objects, written as the upload arrives, and each answer as one object.
//! Postgres keeps only state.
//!
//! A batch is checked line by line when it is created; each line becomes an
//! item in Postgres that records where the request is in the input file. The
//! runner, in every gateway replica, claims items with a lease, reads each
//! request from the bucket and sends it through the ordinary pipeline in process, as
//! the batch's owner, admitted to the model's background pool: it runs only
//! while no interactive request waits for the model, and fills at most
//! `OBLETH_BATCH_MAX_SHARE` of its slots (see `obleth_fairshare::PoolKey`),
//! an item holding one slot (or one per `OBLETH_BACKGROUND_SLOT_TOKENS` of
//! prompt, when that is set). The runner has no limit of its own: it starts
//! every item the model has room for.
//! Routing, guardrails, boons, budgets and the usage ledger apply as for any
//! request; ledger rows carry `request_type = "batch"`.
//!
//! An input file is deleted as soon as every batch reading it has ended, and
//! a batch with its answers once it has been over for
//! `OBLETH_BATCH_RETENTION` (default 24h); a file no batch reads goes after
//! the same time.
//!
//! Extensions to the OpenAI shape are optional: `completion_window` accepts
//! any `<n>h` or `<n>d` within the configured bounds, and batch objects carry
//! an `obleth` object a standard client ignores.

// Handlers answer `Result<Response, Response>`: the error is the response.
#![allow(clippy::result_large_err)]

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, Method, Request, Response, StatusCode};
use axum::response::IntoResponse;
use chrono::{DateTime, Utc};
use futures_util::{StreamExt, TryStreamExt};
use obleth_config::{parse_window, BatchSettings, JobScope, ResolvedKey};
use obleth_store::batches::{
    BatchFile, BatchOutput, BatchRecord, ClaimedItem, NewBatch, NewBatchFile, NewBatchItem,
    OutputRow, RunnableBatch, PURPOSE_BATCH, PURPOSE_BATCH_ERROR, PURPOSE_BATCH_OUTPUT,
};
use obleth_store::JobOwner;
use uuid::Uuid;

use crate::object_store::{ObjectError, ObjectStore};
use crate::proxy::{error_json, invalid_request, BackgroundShare, PipelineInput};
use crate::state::AppState;

/// Endpoints a batch may target. Each runs down the pipeline unchanged.
pub(crate) const BATCH_ENDPOINTS: &[&str] =
    &["/v1/chat/completions", "/v1/completions", "/v1/embeddings"];

/// Errors reported for a batch that fails validation; the rest are counted.
const MAX_REPORTED_ERRORS: usize = 100;

/// Largest answer the runner keeps for one item.
const ITEM_RESPONSE_MAX: usize = 32 * 1024 * 1024;

/// Items stored per insert while creating a batch.
const ITEM_RUN: usize = 1000;

/// Bytes per chunk object of an uploaded file.
const CHUNK_BYTES: usize = 4 * 1024 * 1024;

/// Object reads at once while streaming an output file.
const FETCH_CONCURRENCY: usize = 16;

/// Object deletes at once while removing a file or a batch.
const DELETE_CONCURRENCY: usize = 32;

/// How often a replica deletes files and batches that are due.
const CLEANUP: Duration = Duration::from_secs(60);

/// Files, and batches, a replica takes per cleanup pass.
const CLEANUP_RUN: i64 = 20;

/// How long an upload may go unfinished before its objects are deleted.
const STALE_UPLOAD_SECS: i64 = 3600;

/// How long an item waits before it is tried again while the bucket cannot
/// be read or written.
const STORAGE_PAUSE_SECS: f64 = 30.0;

/// Lines per page when streaming an output or error file.
const OUTPUT_PAGE: i64 = 500;

/// Bytes of stored answers one page reads at most (a page always has at
/// least one line), so a batch of large answers, such as embeddings, streams
/// in more, smaller pages instead of holding 500 of them at once.
const OUTPUT_PAGE_BYTES: i64 = 8 << 20;

/// How long the runner's claim on an item lasts without renewal. Leases are
/// renewed every [`HOUSEKEEPING`], so a live runner has several chances; a
/// dead one's items return to the queue this long after it stopped.
const LEASE_SECS: i64 = 60;

/// Longest a stopping runner waits for its running items before handing
/// back the rest.
const STOP_WAIT: Duration = Duration::from_secs(30);

/// How often the runner renews its leases and sweeps lapsed ones.
const HOUSEKEEPING: Duration = Duration::from_secs(15);

/// How often finished batches are given their final status.
const ADVANCE: Duration = Duration::from_secs(3);

/// Items per batch owner (API key) and model that the runner keeps waiting
/// for a background slot on this replica, beyond those running. It is the
/// runner's only limit: each item given a slot makes room for the next, so a
/// model with room is filled, and a full one holds this many. Every owner
/// with work has items waiting, so fairshare chooses between owners by
/// weight; and the runner claims no more, so items it cannot start soon stay
/// pending, where another replica may take them and a cancel still reaches
/// them.
const QUEUE_BUFFER: usize = 8;

/// How long a resolved batch owner is reused before it is read again.
const OWNER_TTL: Duration = Duration::from_secs(30);

/// How long an item waits before it is tried again while its owner may not
/// send requests (disabled key, inactive tenant, outside its hours).
const OWNER_PAUSE_SECS: f64 = 60.0;

/// Most an item may wait for a background slot before its turn is given
/// back; it is retried at once, so this only bounds a single wait. Also the
/// longest a background key's request waits for a slot.
pub(crate) const MAX_ADMISSION_WAIT: Duration = Duration::from_secs(3600);

/// How long a batch request may run once admitted, answer read included,
/// before the runner gives up on it and the item runs again (or fails, out
/// of tries). The runner renews the leases of everything it holds, so
/// without a limit a request that never ends would hold its item forever.
const ITEM_RUN_LIMIT: Duration = Duration::from_secs(2 * 3600);

/// Batch settings (`Config::batches`) and this process's name in item leases.
#[derive(Debug, Clone)]
pub struct BatchConfig {
    settings: BatchSettings,
    /// This process's name in item leases, unique per process.
    pub instance: String,
}

impl std::ops::Deref for BatchConfig {
    type Target = BatchSettings;
    fn deref(&self) -> &BatchSettings {
        &self.settings
    }
}

static SETTINGS: std::sync::OnceLock<BatchSettings> = std::sync::OnceLock::new();

/// Use the gateway's batch and background settings (`Config::batches`).
/// Called once at start, before any request is served.
pub(crate) fn install(settings: BatchSettings) {
    if SETTINGS.set(settings).is_err() {
        tracing::warn!("batch settings were already in use; keeping them");
    }
}

/// The installed settings; the defaults when none were (a test).
fn settings() -> &'static BatchSettings {
    SETTINGS.get_or_init(BatchSettings::default)
}

/// The share a background key's requests may fill: the batch runner's, so
/// both kinds of background work stop at the same line.
pub(crate) fn background_share() -> f64 {
    settings().share
}

/// Prompt tokens per slot a background request holds in its model's pool,
/// for batch items and background keys alike (see
/// `obleth_fairshare::background_slots`). 0 holds one slot per request
/// whatever its prompt.
pub(crate) fn background_slot_tokens() -> u32 {
    settings().slot_tokens
}

/// The batch store, bucket and settings the data plane carries when
/// batches are on.
#[derive(Clone)]
pub struct Batches {
    store: obleth_store::Store,
    bucket: ObjectStore,
    cfg: Arc<BatchConfig>,
}

/// The object holding chunk `seq` of uploaded file `file_id`.
fn chunk_key(file_id: &str, seq: u64) -> String {
    format!("batches/files/{file_id}/{seq:05}")
}

/// Chunk objects a file of `bytes` is stored in.
fn chunk_count(bytes: i64) -> u64 {
    (bytes.max(0) as u64).div_ceil(CHUNK_BYTES as u64)
}

/// The object holding the answer attempt `attempt` of line `line` got. The
/// attempt is part of the name so a runner whose lease lapsed cannot
/// overwrite the answer the item was finished with.
fn result_key(batch_id: &str, line: i32, attempt: i32) -> String {
    format!("batches/results/{batch_id}/{line}.{attempt}")
}

impl Batches {
    /// Batches keeping their bytes in `bucket`, with the installed settings.
    pub(crate) fn new(store: obleth_store::Store, bucket: ObjectStore) -> Self {
        Batches {
            store,
            bucket,
            cfg: Arc::new(BatchConfig {
                settings: settings().clone(),
                // The host name plus a random suffix, as for shared slots: a
                // process that restarts under the same name must not take
                // over (and keep renewing) the leases of the one before it.
                instance: crate::replicas::instance_id(),
            }),
        }
    }

    /// Delete `keys`, a few at a time. Every key is tried; the first error,
    /// if any, is returned.
    async fn delete_objects(&self, keys: Vec<String>) -> Result<(), ObjectError> {
        let errors: Vec<ObjectError> = futures_util::stream::iter(keys)
            .map(|key| {
                let bucket = self.bucket.clone();
                async move { bucket.delete(&key).await }
            })
            .buffer_unordered(DELETE_CONCURRENCY)
            .filter_map(|r| async move { r.err() })
            .collect()
            .await;
        match errors.into_iter().next() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Delete an uploaded file: its chunk objects, then its row. For an
    /// upload that never finished, one chunk past `bytes` may exist too.
    async fn delete_input_file(&self, id: &str, bytes: i64, uploading: bool) -> Result<(), String> {
        let chunks = chunk_count(bytes) + u64::from(uploading);
        self.delete_objects((0..chunks).map(|seq| chunk_key(id, seq)).collect())
            .await
            .map_err(|e| e.to_string())?;
        self.store
            .delete_batch_file_row(id)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Delete a batch that has ended: its answers' objects, then its rows
    /// (items, output and error files). Its input file is separate.
    async fn delete_batch_data(&self, id: &str) -> Result<(), String> {
        let answers = self
            .store
            .batch_result_objects(id)
            .await
            .map_err(|e| e.to_string())?;
        self.delete_objects(
            answers
                .into_iter()
                .map(|(line, attempt)| result_key(id, line, attempt))
                .collect(),
        )
        .await
        .map_err(|e| e.to_string())?;
        self.store
            .delete_batch_rows(id)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn config(&self) -> &BatchConfig {
        &self.cfg
    }

    /// Items ready to run that no runner has claimed, per batch model name
    /// (see [`crate::backlog`]).
    pub(crate) async fn ready_items_by_model(
        &self,
    ) -> Result<Vec<(String, i64)>, obleth_store::StoreError> {
        self.store.ready_batch_items_by_model().await
    }

    fn owner_of(&self, resolved: &ResolvedKey) -> JobOwner {
        match self.cfg.scope {
            JobScope::Key => JobOwner::key(resolved.tenant_id, resolved.key_id),
            JobScope::Tenant => JobOwner::tenant(resolved.tenant_id),
        }
    }
}

// ---- routing --------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route<'a> {
    FileUpload,
    FileList,
    FileGet(&'a str),
    FileContent(&'a str),
    FileDelete(&'a str),
    BatchCreate,
    BatchList,
    BatchGet(&'a str),
    BatchCancel(&'a str),
    /// obleth extension: put a running batch's failed requests back in its
    /// queue.
    BatchRetry(&'a str),
    /// obleth extension: the results so far of a batch, finished or not.
    BatchResults(&'a str),
    /// obleth extension: delete a stopped batch with its answers and files.
    BatchDelete(&'a str),
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The batch endpoint `method` and `path` name, if any.
pub(crate) fn route<'a>(method: &Method, path: &'a str) -> Option<Route<'a>> {
    let path = path.trim_end_matches('/');
    if let Some(rest) = path.strip_prefix("/v1/files") {
        let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
        return match (method.as_str(), parts.as_slice()) {
            ("POST", []) => Some(Route::FileUpload),
            ("GET", []) => Some(Route::FileList),
            ("GET", [id]) if valid_id(id) => Some(Route::FileGet(id)),
            ("GET", [id, "content"]) if valid_id(id) => Some(Route::FileContent(id)),
            ("DELETE", [id]) if valid_id(id) => Some(Route::FileDelete(id)),
            _ => None,
        };
    }
    if let Some(rest) = path.strip_prefix("/v1/batches") {
        let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
        return match (method.as_str(), parts.as_slice()) {
            ("POST", []) => Some(Route::BatchCreate),
            ("GET", []) => Some(Route::BatchList),
            ("GET", [id]) if valid_id(id) => Some(Route::BatchGet(id)),
            ("POST", [id, "cancel"]) if valid_id(id) => Some(Route::BatchCancel(id)),
            ("POST", [id, "retry"]) if valid_id(id) => Some(Route::BatchRetry(id)),
            ("GET", [id, "results"]) if valid_id(id) => Some(Route::BatchResults(id)),
            ("DELETE", [id]) if valid_id(id) => Some(Route::BatchDelete(id)),
            _ => None,
        };
    }
    None
}

/// Serve a batch endpoint for an authenticated caller.
pub(crate) async fn handle(
    state: &AppState,
    batches: &Batches,
    resolved: &ResolvedKey,
    route: Route<'_>,
    query: &str,
    headers: &HeaderMap,
    body: Body,
) -> Response<Body> {
    let owner = batches.owner_of(resolved);
    let q = parse_query(query);
    let result = match route {
        Route::FileUpload => upload(batches, resolved, headers, body).await,
        Route::FileList => list_files(batches, owner, &q).await,
        Route::FileGet(id) => get_file(batches, owner, id).await,
        Route::FileContent(id) => file_content(batches, owner, id).await,
        Route::FileDelete(id) => delete_file(batches, owner, id).await,
        Route::BatchCreate => create(state, batches, resolved, body).await,
        Route::BatchList => list_batches(state, batches, owner, &q).await,
        Route::BatchGet(id) => get_batch(state, batches, owner, id).await,
        Route::BatchCancel(id) => cancel(state, batches, owner, id).await,
        Route::BatchRetry(id) => retry_failed(state, batches, owner, id).await,
        Route::BatchResults(id) => results(batches, owner, id, &q).await,
        Route::BatchDelete(id) => delete_batch(batches, owner, id).await,
    };
    result.unwrap_or_else(|e| e)
}

type Handled = Result<Response<Body>, Response<Body>>;

fn store_error(e: obleth_store::StoreError) -> Response<Body> {
    tracing::warn!(error = %e, "batch store call failed");
    error_json(StatusCode::SERVICE_UNAVAILABLE, "batch storage unavailable")
}

fn invalid(msg: &str) -> Response<Body> {
    invalid_request(StatusCode::BAD_REQUEST, msg, None, None)
}

fn not_found(what: &str, id: &str) -> Response<Body> {
    invalid_request(
        StatusCode::NOT_FOUND,
        &format!("No such {what}: '{id}'"),
        Some("id"),
        None,
    )
}

fn json(value: serde_json::Value) -> Response<Body> {
    (StatusCode::OK, axum::Json(value)).into_response()
}

fn parse_query(query: &str) -> HashMap<String, String> {
    let query = query.strip_prefix('?').unwrap_or(query);
    form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect()
}

fn limit_from(q: &HashMap<String, String>, default: i64, max: i64) -> i64 {
    q.get("limit")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(default)
        .clamp(1, max)
}

fn new_file_id() -> String {
    format!("file-{}", Uuid::new_v4().simple())
}

fn new_batch_id() -> String {
    format!("batch_{}", Uuid::new_v4().simple())
}

// ---- files ----------------------------------------------------------------

fn file_object(f: &BatchFile) -> serde_json::Value {
    serde_json::json!({
        "id": f.id,
        "object": "file",
        "bytes": f.bytes,
        "created_at": f.created_at.timestamp(),
        "filename": f.filename,
        "purpose": f.purpose,
        "status": "processed",
        "expires_at": null,
        "status_details": null,
    })
}

/// Counts non-blank lines across chunk boundaries.
#[derive(Default)]
struct LineCounter {
    lines: usize,
    in_line: bool,
}

impl LineCounter {
    fn feed(&mut self, data: &[u8]) {
        for b in data {
            if *b == b'\n' {
                self.lines += usize::from(self.in_line);
                self.in_line = false;
            } else if !b.is_ascii_whitespace() {
                self.in_line = true;
            }
        }
    }

    fn total(&self) -> usize {
        self.lines + usize::from(self.in_line)
    }
}

fn too_large(max: usize) -> Response<Body> {
    invalid_request(
        StatusCode::PAYLOAD_TOO_LARGE,
        &format!("the file is larger than the {max} bytes allowed"),
        Some("file"),
        None,
    )
}

fn is_size_error(e: &multer::Error) -> bool {
    matches!(
        e,
        multer::Error::FieldSizeExceeded { .. } | multer::Error::StreamSizeExceeded { .. }
    )
}

fn storage_error(e: &ObjectError) -> Response<Body> {
    tracing::warn!(error = %e, "object store request failed");
    error_json(
        StatusCode::SERVICE_UNAVAILABLE,
        "batch storage is unavailable; try again shortly",
    )
}

/// An upload being stored: a chunk object whenever [`CHUNK_BYTES`] have
/// arrived, and the row told how far it got, so an upload abandoned by a
/// crash can still be found and deleted.
struct Upload<'a> {
    batches: &'a Batches,
    id: String,
    seq: u64,
    buf: Vec<u8>,
    stored: i64,
}

impl Upload<'_> {
    async fn write(&mut self, mut data: &[u8]) -> Result<(), Response<Body>> {
        while !data.is_empty() {
            let take = (CHUNK_BYTES - self.buf.len()).min(data.len());
            self.buf.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.buf.len() == CHUNK_BYTES {
                self.flush().await?;
            }
        }
        Ok(())
    }

    async fn flush(&mut self) -> Result<(), Response<Body>> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = Bytes::from(std::mem::take(&mut self.buf));
        let len = chunk.len() as i64;
        self.batches
            .bucket
            .put(&chunk_key(&self.id, self.seq), chunk)
            .await
            .map_err(|e| storage_error(&e))?;
        self.seq += 1;
        self.stored += len;
        self.batches
            .store
            .note_batch_file_progress(&self.id, self.stored)
            .await
            .map_err(store_error)?;
        self.buf = Vec::with_capacity(CHUNK_BYTES.min(1 << 20));
        Ok(())
    }

    /// Bytes received so far.
    fn bytes(&self) -> i64 {
        self.stored + self.buf.len() as i64
    }

    async fn finish(mut self) -> Result<BatchFile, Response<Body>> {
        self.flush().await?;
        self.batches
            .store
            .finish_batch_file(&self.id, self.stored)
            .await
            .map_err(store_error)
    }
}

/// Upload an input file. Its bytes are stored as they arrive, a chunk at a
/// time, so memory use does not grow with the file; the file appears only
/// once the upload is complete and checked. A failed upload's objects and
/// row are deleted at once.
async fn upload(
    batches: &Batches,
    resolved: &ResolvedKey,
    headers: &HeaderMap,
    body: Body,
) -> Handled {
    let id = new_file_id();
    let mut started = false;
    let result = receive(batches, resolved, headers, body, &id, &mut started).await;
    if result.is_err() && started {
        let batches = batches.clone();
        tokio::spawn(async move {
            let deleted = match batches.store.abandon_batch_file(&id).await {
                Ok(Some(bytes)) => batches.delete_input_file(&id, bytes, true).await,
                Ok(None) => Ok(()),
                Err(e) => Err(e.to_string()),
            };
            if let Err(e) = deleted {
                tracing::warn!(error = %e, file = %id, "could not delete a failed upload; the cleanup retries it");
            }
        });
    }
    result
}

async fn receive(
    batches: &Batches,
    resolved: &ResolvedKey,
    headers: &HeaderMap,
    body: Body,
    id: &str,
    started: &mut bool,
) -> Handled {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let boundary = multer::parse_boundary(ct).map_err(|_| {
        invalid("upload a file as multipart/form-data with fields `file` and `purpose`")
    })?;
    let max = batches.cfg.max_file_bytes;
    let constraints = multer::Constraints::new().size_limit(
        multer::SizeLimit::new()
            .whole_stream(max as u64 + 64 * 1024)
            .for_field("file", max as u64)
            .for_field("purpose", 1024),
    );
    let mut form =
        multer::Multipart::with_constraints(body.into_data_stream(), boundary, constraints);
    let mut purpose: Option<String> = None;
    let mut upload = None;
    let mut counter = LineCounter::default();
    loop {
        let mut field = match form.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) if is_size_error(&e) => return Err(too_large(max)),
            Err(_) => return Err(invalid("the upload is not valid multipart/form-data")),
        };
        match field.name() {
            Some("purpose") => {
                purpose = Some(
                    field
                        .text()
                        .await
                        .map_err(|_| invalid("unreadable `purpose`"))?,
                );
            }
            Some("file") if upload.is_none() => {
                let filename: String = field
                    .file_name()
                    .unwrap_or("input.jsonl")
                    .chars()
                    .take(255)
                    .collect();
                batches
                    .store
                    .begin_batch_file(&NewBatchFile {
                        id,
                        tenant_id: resolved.tenant_id,
                        key_id: resolved.key_id,
                        purpose: PURPOSE_BATCH,
                        filename: &filename,
                        bytes: 0,
                        batch_id: None,
                    })
                    .await
                    .map_err(store_error)?;
                *started = true;
                let mut w = Upload {
                    batches,
                    id: id.to_string(),
                    seq: 0,
                    buf: Vec::with_capacity(CHUNK_BYTES.min(1 << 20)),
                    stored: 0,
                };
                loop {
                    match field.chunk().await {
                        Ok(Some(data)) => {
                            counter.feed(&data);
                            if counter.total() > batches.cfg.max_lines {
                                return Err(invalid(&format!(
                                    "the file has more than {} requests, the most a batch may have",
                                    batches.cfg.max_lines
                                )));
                            }
                            w.write(&data).await?;
                        }
                        Ok(None) => break,
                        Err(e) if is_size_error(&e) => return Err(too_large(max)),
                        Err(_) => {
                            return Err(invalid("the upload ended before the file was complete"))
                        }
                    }
                }
                upload = Some(w);
            }
            _ => {}
        }
    }
    match purpose.as_deref().map(str::trim) {
        Some(PURPOSE_BATCH) => {}
        Some(other) => {
            return Err(invalid(&format!(
                "purpose `{other}` is not supported here; this gateway accepts files with purpose `batch`"
            )))
        }
        None => return Err(invalid("missing `purpose`")),
    }
    let Some(upload) = upload else {
        return Err(invalid("missing `file`"));
    };
    if upload.bytes() == 0 {
        return Err(invalid("the file is empty"));
    }
    let stored = upload.finish().await?;
    Ok(json(file_object(&stored)))
}

async fn list_files(batches: &Batches, owner: JobOwner, q: &HashMap<String, String>) -> Handled {
    let limit = limit_from(q, 100, 10_000);
    let mut files = batches
        .store
        .list_batch_files(
            owner,
            q.get("purpose").map(String::as_str),
            q.get("after").map(String::as_str),
            limit + 1,
        )
        .await
        .map_err(store_error)?;
    let has_more = files.len() as i64 > limit;
    files.truncate(limit as usize);
    Ok(json(list_object(
        files.iter().map(file_object).collect(),
        has_more,
    )))
}

fn list_object(data: Vec<serde_json::Value>, has_more: bool) -> serde_json::Value {
    let first = data.first().and_then(|d| d.get("id")).cloned();
    let last = data.last().and_then(|d| d.get("id")).cloned();
    serde_json::json!({
        "object": "list",
        "data": data,
        "first_id": first,
        "last_id": last,
        "has_more": has_more,
    })
}

async fn get_file(batches: &Batches, owner: JobOwner, id: &str) -> Handled {
    match batches
        .store
        .get_batch_file(id, owner)
        .await
        .map_err(store_error)?
    {
        Some(f) => Ok(json(file_object(&f))),
        None => Err(not_found("file", id)),
    }
}

async fn delete_file(batches: &Batches, owner: JobOwner, id: &str) -> Handled {
    let Some(file) = batches
        .store
        .get_batch_file(id, owner)
        .await
        .map_err(store_error)?
    else {
        return Err(not_found("file", id));
    };
    if file.purpose == PURPOSE_BATCH {
        if batches
            .store
            .batch_file_in_use(id)
            .await
            .map_err(store_error)?
        {
            return Err(invalid_request(
                StatusCode::CONFLICT,
                &format!(
                    "File '{id}' is the input of a batch that is still running; it is deleted when the batch ends."
                ),
                Some("id"),
                Some("file_in_use"),
            ));
        }
        batches
            .delete_input_file(id, file.bytes, false)
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, file = %id, "could not delete a batch file");
                error_json(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "batch storage is unavailable; try again shortly",
                )
            })?;
    } else {
        // An output or error file: its content is the batch's, which goes
        // with the batch.
        batches
            .store
            .delete_batch_file_row(id)
            .await
            .map_err(store_error)?;
    }
    Ok(json(
        serde_json::json!({ "id": id, "object": "file", "deleted": true }),
    ))
}

async fn file_content(batches: &Batches, owner: JobOwner, id: &str) -> Handled {
    let Some(file) = batches
        .store
        .get_batch_file(id, owner)
        .await
        .map_err(store_error)?
    else {
        return Err(not_found("file", id));
    };
    let which = match file.purpose.as_str() {
        PURPOSE_BATCH_OUTPUT => BatchOutput::Output,
        PURPOSE_BATCH_ERROR => BatchOutput::Error,
        _ => {
            // An uploaded file: its chunk objects, in order, as the client reads.
            let bucket = batches.bucket.clone();
            let file_id = file.id.clone();
            let stream = futures_util::stream::iter(0..chunk_count(file.bytes)).then(move |seq| {
                let (bucket, key) = (bucket.clone(), chunk_key(&file_id, seq));
                async move {
                    bucket.get(&key).await.map_err(|e| {
                        tracing::warn!(error = %e, key = %key, "reading a batch file failed");
                        std::io::Error::other("batch storage unavailable")
                    })
                }
            });
            return Ok(jsonl_response(Body::from_stream(stream), &file.filename));
        }
    };
    let Some(batch_id) = file.batch_id.clone() else {
        return Err(not_found("file", id));
    };
    Ok(jsonl_response(
        output_body(batches, batch_id, which),
        &file.filename,
    ))
}

/// The lines of a batch's output or error file, read from its requests in
/// pages as the client reads them, each answer from its object.
fn output_body(batches: &Batches, batch_id: String, which: BatchOutput) -> Body {
    let (store, bucket) = (batches.store.clone(), batches.bucket.clone());
    let stream = futures_util::stream::unfold(Some(-1i32), move |after| {
        let (store, bucket, batch_id) = (store.clone(), bucket.clone(), batch_id.clone());
        async move {
            let after = after?;
            let page = output_page(&store, &bucket, &batch_id, which, after).await;
            match page {
                Ok(None) => None,
                Ok(Some((bytes, next))) => Some((Ok::<_, std::io::Error>(bytes), next)),
                Err(e) => {
                    tracing::warn!(error = %e, batch = %batch_id, "reading a batch file failed");
                    Some((
                        Err(std::io::Error::other("batch storage unavailable")),
                        None,
                    ))
                }
            }
        }
    });
    Body::from_stream(stream)
}

/// One page of an output or error file after line `after`, and the line to
/// continue after; `None` past the end.
async fn output_page(
    store: &obleth_store::Store,
    bucket: &ObjectStore,
    batch_id: &str,
    which: BatchOutput,
    after: i32,
) -> Result<Option<(Bytes, Option<i32>)>, String> {
    let mut rows = store
        .batch_output_rows(batch_id, which, after, OUTPUT_PAGE)
        .await
        .map_err(|e| e.to_string())?;
    if rows.is_empty() {
        return Ok(None);
    }
    let full = rows.len() as i64 == OUTPUT_PAGE;
    let fits = rows_within(&rows, OUTPUT_PAGE_BYTES);
    let cut = fits < rows.len();
    rows.truncate(fits);
    let keys: Vec<Option<String>> = rows
        .iter()
        .map(|r| {
            r.response_bytes
                .map(|_| result_key(batch_id, r.line, r.attempts))
        })
        .collect();
    let answers: Vec<Option<Bytes>> = futures_util::stream::iter(keys)
        .map(|key| {
            let bucket = bucket.clone();
            async move {
                let Some(key) = key else {
                    return Ok(None);
                };
                match bucket.get(&key).await {
                    Ok(b) => Ok(Some(b)),
                    Err(ObjectError::NotFound) => {
                        tracing::warn!(key = %key, "a batch answer's object is missing");
                        Ok(None)
                    }
                    Err(e) => Err(e.to_string()),
                }
            }
        })
        .buffered(FETCH_CONCURRENCY)
        .try_collect()
        .await?;
    let next = (full || cut).then(|| rows.last().map(|r| r.line)).flatten();
    let size: usize = answers.iter().flatten().map(Bytes::len).sum();
    let mut out = Vec::with_capacity(size + rows.len() * 160);
    for (row, answer) in rows.iter().zip(&answers) {
        write_output_line(&mut out, batch_id, row, answer.as_deref());
    }
    Ok(Some((Bytes::from(out), next)))
}

/// How many of `rows`, from the first, a page holds: their stored answers
/// total at most `max_bytes`, and there is always at least one.
fn rows_within(rows: &[OutputRow], max_bytes: i64) -> usize {
    let mut total = 0i64;
    for (k, row) in rows.iter().enumerate() {
        total += i64::from(row.response_bytes.unwrap_or(0).max(0));
        if k > 0 && total > max_bytes {
            return k;
        }
    }
    rows.len()
}

/// obleth extension: `GET /v1/batches/{id}/results` streams the lines of the
/// output file so far (`?errors=true`: of the error file), while the batch is
/// still running as well as after, in the same format.
async fn results(
    batches: &Batches,
    owner: JobOwner,
    id: &str,
    q: &HashMap<String, String>,
) -> Handled {
    let Some(b) = batches
        .store
        .get_batch(id, owner)
        .await
        .map_err(store_error)?
    else {
        return Err(not_found("batch", id));
    };
    let errors = q
        .get("errors")
        .is_some_and(|v| matches!(v.as_str(), "true" | "1"));
    let (which, name) = if errors {
        (BatchOutput::Error, format!("{}_errors.jsonl", b.id))
    } else {
        (BatchOutput::Output, format!("{}_output.jsonl", b.id))
    };
    Ok(jsonl_response(output_body(batches, b.id, which), &name))
}

fn jsonl_response(body: Body, filename: &str) -> Response<Body> {
    let mut resp = Response::new(body);
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/jsonl"),
    );
    let safe: String = filename
        .chars()
        .filter(|c| c.is_ascii_graphic() && *c != '"' && *c != '\\')
        .collect();
    if let Ok(v) = header::HeaderValue::from_str(&format!("attachment; filename=\"{safe}\"")) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    resp
}

/// One line of an output or error file, in the OpenAI shape, with the
/// item's stored answer when it has one; the fields in the order they always
/// had (alphabetical).
#[derive(serde::Serialize)]
struct OutputLine<'a> {
    custom_id: &'a str,
    error: serde_json::Value,
    id: String,
    response: Option<OutputResponse<'a>>,
}

#[derive(serde::Serialize)]
struct OutputResponse<'a> {
    body: AnswerBody<'a>,
    /// obleth extension: the headers the answer was given that say how it
    /// was served ([`RECORDED_HEADERS`]); left out when it was given none.
    #[serde(skip_serializing_if = "Option::is_none")]
    headers: Option<serde_json::Value>,
    request_id: Option<String>,
    status_code: i32,
}

/// A stored answer as it goes into its line.
#[derive(serde::Serialize)]
#[serde(untagged)]
enum AnswerBody<'a> {
    /// The answer's bytes as the backend sent them, unparsed.
    Stored(&'a serde_json::value::RawValue),
    /// Anything else: re-written, or as a string when it is not JSON.
    Value(serde_json::Value),
}

impl<'a> AnswerBody<'a> {
    fn of(answer: Option<&'a [u8]>) -> Self {
        let Some(b) = answer else {
            return Self::Value(serde_json::Value::Null);
        };
        // A line of JSONL is one line, so only an answer without line breaks
        // goes in as stored (JSON has them only as whitespace, which
        // re-writing drops). Checking it is JSON builds nothing.
        if !b.contains(&b'\n') && !b.contains(&b'\r') {
            if let Ok(raw) = serde_json::from_slice::<&serde_json::value::RawValue>(b) {
                return Self::Stored(raw);
            }
        }
        Self::Value(
            serde_json::from_slice(b)
                .unwrap_or_else(|_| serde_json::Value::String(String::from_utf8_lossy(b).into())),
        )
    }
}

/// Append one line of an output or error file, with its newline, to `out`.
pub(crate) fn write_output_line(
    out: &mut Vec<u8>,
    batch_id: &str,
    row: &OutputRow,
    answer: Option<&[u8]>,
) {
    let response = row.response_status.map(|status_code| OutputResponse {
        body: AnswerBody::of(answer),
        headers: row
            .response_headers
            .as_deref()
            .and_then(|h| serde_json::from_str(h).ok()),
        request_id: row.request_id.map(|r| r.to_string()),
        status_code,
    });
    let error = if response.is_some() {
        serde_json::Value::Null
    } else {
        row.error
            .as_deref()
            .and_then(|e| serde_json::from_str(e).ok())
            .unwrap_or_else(|| serde_json::json!({ "code": row.status, "message": row.status }))
    };
    let line = OutputLine {
        custom_id: &row.custom_id,
        error,
        id: format!(
            "batch_req_{}_{}",
            batch_id.trim_start_matches("batch_"),
            row.line
        ),
        response,
    };
    // Writing to a Vec cannot fail, and every part is serializable.
    serde_json::to_writer(&mut *out, &line).expect("an output line serializes");
    out.push(b'\n');
}

// ---- batches --------------------------------------------------------------

/// The names a batch may have been created with (a model's name, alias or
/// variant, or a family) whose model has background requests waiting for a
/// slot, on any replica: a batch with one of them that makes no progress is
/// waiting for capacity.
pub(crate) type FullModels = std::collections::HashSet<String>;

async fn full_models(state: &AppState) -> FullModels {
    let waiting = state
        .fairshare
        .background_waiting()
        .await
        .unwrap_or_default();
    if waiting.is_empty() {
        return FullModels::new();
    }
    let families = state.families.all();
    obleth_config::serving::full_names(
        state.model_registry.load().iter().map(|c| c.model.as_ref()),
        families.iter().map(|f| f.as_ref()),
        Utc::now(),
        |model| waiting.contains_key(model),
    )
}

/// A batch in the OpenAI shape, with obleth's extension fields under
/// `obleth`.
pub(crate) fn batch_object(b: &BatchRecord, full: &FullModels) -> serde_json::Value {
    let ts = |t: Option<DateTime<Utc>>| t.map(|t| t.timestamp());
    let errors = b
        .errors
        .as_deref()
        .and_then(|e| serde_json::from_str::<serde_json::Value>(e).ok())
        .map(|data| serde_json::json!({ "object": "list", "data": data }));
    let metadata = b
        .metadata
        .as_deref()
        .and_then(|m| serde_json::from_str::<serde_json::Value>(m).ok());
    let expires = (b.status == "in_progress").then(|| b.deadline_at.timestamp());
    let waiting = b.waiting_for_capacity(Utc::now(), full.contains(&b.model));
    serde_json::json!({
        "id": b.id,
        "object": "batch",
        "endpoint": b.endpoint,
        "errors": errors,
        "input_file_id": b.input_file_id,
        "completion_window": b.completion_window,
        "status": b.status,
        "output_file_id": b.output_file_id,
        "error_file_id": b.error_file_id,
        "created_at": b.created_at.timestamp(),
        "in_progress_at": ts(b.in_progress_at),
        "expires_at": expires,
        "finalizing_at": ts(b.finalizing_at),
        "completed_at": ts(b.completed_at),
        "failed_at": ts(b.failed_at),
        "expired_at": ts(b.expired_at),
        "cancelling_at": ts(b.cancelling_at),
        "cancelled_at": ts(b.cancelled_at),
        "request_counts": {
            "total": b.total,
            "completed": b.completed,
            "failed": b.failed,
        },
        "metadata": metadata,
        "obleth": {
            "model": b.model,
            "deadline_at": b.deadline_at.timestamp(),
            "last_progress_at": ts(b.last_progress_at),
            "waiting": waiting.then_some("capacity"),
        },
    })
}

/// What a valid input file holds: its model and items.
#[cfg(test)]
#[derive(Debug, PartialEq)]
pub(crate) struct ParsedInput {
    pub model: String,
    pub items: Vec<NewBatchItem>,
}

/// Checks an input file line by line against the batch's endpoint, as the
/// OpenAI Batch API does, keeping only what it needs to (the custom ids seen,
/// the model, the first errors), so a file of any size is checked in
/// constant memory apart from the ids.
pub(crate) struct InputCheck<'a> {
    endpoint: &'a str,
    max_lines: usize,
    line: usize,
    items: usize,
    seen: HashSet<String>,
    model: Option<String>,
    errors: Vec<serde_json::Value>,
    more: usize,
}

impl<'a> InputCheck<'a> {
    pub(crate) fn new(endpoint: &'a str, max_lines: usize) -> Self {
        InputCheck {
            endpoint,
            max_lines,
            line: 0,
            items: 0,
            seen: HashSet::new(),
            model: None,
            errors: Vec::new(),
            more: 0,
        }
    }

    fn err(&mut self, line: usize, code: &str, message: String, param: Option<&str>) {
        if self.errors.len() < MAX_REPORTED_ERRORS {
            self.errors.push(serde_json::json!({
                "code": code, "message": message, "param": param, "line": line,
            }));
        } else {
            self.more += 1;
        }
    }

    /// The next line of the file (without its newline), found at byte
    /// `offset`. Returns the item it holds, if it is valid: its place in the
    /// file, from which the runner reads it (see [`request_body`]).
    pub(crate) fn line(&mut self, offset: i64, raw: &[u8]) -> Option<NewBatchItem> {
        self.line += 1;
        let line = self.line;
        let length = raw.len() as i32;
        let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
        if raw.trim_ascii().is_empty() {
            return None;
        }
        let Ok(text) = std::str::from_utf8(raw) else {
            self.err(
                line,
                "invalid_json_line",
                "this line is not UTF-8 text".into(),
                None,
            );
            return None;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
            self.err(
                line,
                "invalid_json_line",
                "this line is not valid JSON".into(),
                None,
            );
            return None;
        };
        let custom_id = match v.get("custom_id").and_then(|c| c.as_str()) {
            Some(c) if !c.is_empty() && c.len() <= 512 => c.to_string(),
            _ => {
                self.err(
                    line,
                    "missing_required_parameter",
                    "missing or invalid `custom_id`".into(),
                    Some("custom_id"),
                );
                return None;
            }
        };
        if self.seen.contains(&custom_id) {
            self.err(
                line,
                "duplicate_custom_id",
                format!("`custom_id` {custom_id:?} appears more than once"),
                Some("custom_id"),
            );
            return None;
        }
        if v.get("method").and_then(|m| m.as_str()) != Some("POST") {
            self.err(
                line,
                "invalid_method",
                "`method` must be POST".into(),
                Some("method"),
            );
            return None;
        }
        if v.get("url").and_then(|u| u.as_str()) != Some(self.endpoint) {
            let msg = format!("`url` must be the batch's endpoint, {}", self.endpoint);
            self.err(line, "mismatched_endpoint", msg, Some("url"));
            return None;
        }
        let Some(body) = v.get("body").filter(|b| b.is_object()) else {
            self.err(
                line,
                "missing_required_parameter",
                "missing `body` object".into(),
                Some("body"),
            );
            return None;
        };
        let Some(m) = body
            .get("model")
            .and_then(|m| m.as_str())
            .filter(|m| !m.is_empty())
        else {
            self.err(
                line,
                "missing_required_parameter",
                "`body.model` is required".into(),
                Some("body.model"),
            );
            return None;
        };
        match &self.model {
            None => self.model = Some(m.to_string()),
            Some(first) if first != m => {
                let msg = format!(
                    "every request in a batch must use the same model; the first request uses {first:?}"
                );
                self.err(line, "mismatched_model", msg, Some("body.model"));
                return None;
            }
            Some(_) => {}
        }
        self.seen.insert(custom_id.clone());
        let item = NewBatchItem {
            line: self.items as i32,
            custom_id,
            input_offset: offset,
            input_length: length,
        };
        self.items += 1;
        Some(item)
    }

    /// The batch's model, or every error found (at most
    /// [`MAX_REPORTED_ERRORS`], with a count of the rest).
    pub(crate) fn finish(mut self) -> Result<String, Vec<serde_json::Value>> {
        if self.items > self.max_lines {
            let msg = format!("a batch may have at most {} requests", self.max_lines);
            self.err(0, "too_many_requests", msg, None);
        }
        if self.errors.is_empty() && self.items == 0 {
            self.err(0, "empty_file", "the file has no requests".into(), None);
        }
        if self.more > 0 {
            self.errors.push(serde_json::json!({
                "code": "more_errors", "message": format!("{} more lines have errors", self.more),
                "param": null, "line": null,
            }));
        }
        if !self.errors.is_empty() {
            return Err(self.errors);
        }
        Ok(self.model.unwrap_or_default())
    }
}

/// The request a line of an input file holds, as the runner sends it:
/// never a stream. `None` when the line is not a request (every line was
/// checked when its batch was created, so only damage gets here).
pub(crate) fn request_body(raw: &[u8]) -> Option<serde_json::Value> {
    let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
    let mut line: serde_json::Value = serde_json::from_slice(raw).ok()?;
    let mut body = line.get_mut("body")?.take();
    let obj = body.as_object_mut()?;
    obj.insert("stream".into(), serde_json::Value::Bool(false));
    obj.remove("stream_options");
    Some(body)
}

/// Check a whole input file held in memory (see [`InputCheck`]).
#[cfg(test)]
pub(crate) fn parse_input(
    content: &[u8],
    endpoint: &str,
    max_lines: usize,
) -> Result<ParsedInput, Vec<serde_json::Value>> {
    let mut check = InputCheck::new(endpoint, max_lines);
    let mut items = Vec::new();
    let body = content.strip_suffix(b"\n").unwrap_or(content);
    let mut offset = 0i64;
    for raw in body.split(|b| *b == b'\n') {
        items.extend(check.line(offset, raw));
        offset += raw.len() as i64 + 1;
    }
    let model = check.finish()?;
    Ok(ParsedInput { model, items })
}

/// Reads an uploaded file line by line from its chunk objects, holding one
/// chunk and a partial line at a time.
struct LineReader {
    bucket: ObjectStore,
    file_id: String,
    chunks: u64,
    seq: u64,
    buf: Vec<u8>,
    start: usize,
    /// The file offset of `buf[0]`.
    buf_offset: i64,
}

impl LineReader {
    fn new(bucket: ObjectStore, file: &BatchFile) -> Self {
        LineReader {
            bucket,
            file_id: file.id.clone(),
            chunks: chunk_count(file.bytes),
            seq: 0,
            buf: Vec::new(),
            start: 0,
            buf_offset: 0,
        }
    }

    /// The next line without its newline, with its byte offset in the file;
    /// `None` at the end of the file.
    async fn next_line(&mut self) -> Result<Option<(i64, Vec<u8>)>, ObjectError> {
        loop {
            let offset = self.buf_offset + self.start as i64;
            if let Some(pos) = self.buf[self.start..].iter().position(|b| *b == b'\n') {
                let line = self.buf[self.start..self.start + pos].to_vec();
                self.start += pos + 1;
                return Ok(Some((offset, line)));
            }
            if self.seq == self.chunks {
                if self.start < self.buf.len() {
                    let line = self.buf[self.start..].to_vec();
                    self.start = self.buf.len();
                    return Ok(Some((offset, line)));
                }
                return Ok(None);
            }
            self.buf.drain(..self.start);
            self.buf_offset += self.start as i64;
            self.start = 0;
            let chunk = self.bucket.get(&chunk_key(&self.file_id, self.seq)).await?;
            self.buf.extend_from_slice(&chunk);
            self.seq += 1;
        }
    }
}

/// The request at `offset` (`length` bytes) of an uploaded file, read from
/// the chunk objects it falls in.
async fn read_request(
    bucket: &ObjectStore,
    file_id: &str,
    offset: i64,
    length: i32,
) -> Result<Vec<u8>, ObjectError> {
    let chunk = CHUNK_BYTES as u64;
    let (mut pos, end) = (offset as u64, offset as u64 + length.max(0) as u64);
    let mut out = Vec::with_capacity(length.max(0) as usize);
    while pos < end {
        let within = pos % chunk;
        let take = (chunk - within).min(end - pos);
        let part = bucket
            .get_range(&chunk_key(file_id, pos / chunk), within, take)
            .await?;
        out.extend_from_slice(&part);
        pos += take;
    }
    Ok(out)
}

/// The most a `POST /v1/batches` body may hold. The requests are in the input
/// file; the body is a few names and the metadata, which at its limits comes
/// to well under this however it is escaped.
const CREATE_BODY_MAX: usize = 256 * 1024;

/// OpenAI's limits on a batch's metadata: keys, characters in a key, and
/// characters in a value.
const METADATA_KEYS: usize = 16;
const METADATA_KEY_CHARS: usize = 64;
const METADATA_VALUE_CHARS: usize = 512;

/// A batch's metadata as the JSON text to store. A value need not be a
/// string; one that is not counts by its JSON text.
fn batch_metadata(metadata: Option<&serde_json::Value>) -> Result<Option<String>, String> {
    let map = match metadata {
        None | Some(serde_json::Value::Null) => return Ok(None),
        Some(serde_json::Value::Object(map)) if map.len() <= METADATA_KEYS => map,
        Some(_) => {
            return Err(format!(
                "`metadata` must be an object of at most {METADATA_KEYS} keys"
            ))
        }
    };
    for (key, value) in map {
        if key.chars().count() > METADATA_KEY_CHARS {
            return Err(format!(
                "a `metadata` key may have at most {METADATA_KEY_CHARS} characters"
            ));
        }
        let chars = match value {
            serde_json::Value::String(s) => s.chars().count(),
            other => other.to_string().chars().count(),
        };
        if chars > METADATA_VALUE_CHARS {
            return Err(format!(
                "the `metadata` value of {key:?} is over {METADATA_VALUE_CHARS} characters"
            ));
        }
    }
    Ok(Some(serde_json::Value::Object(map.clone()).to_string()))
}

async fn create(
    state: &AppState,
    batches: &Batches,
    resolved: &ResolvedKey,
    body: Body,
) -> Handled {
    let bytes = axum::body::to_bytes(body, CREATE_BODY_MAX)
        .await
        .map_err(|_| {
            error_json(
                StatusCode::PAYLOAD_TOO_LARGE,
                &format!(
                    "the request body is over the {} KiB a batch may be created with; its requests belong in the input file",
                    CREATE_BODY_MAX / 1024
                ),
            )
        })?;
    let req: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| invalid("the request body is not JSON"))?;
    let input_file_id = req
        .get("input_file_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| invalid("missing `input_file_id`"))?;
    let endpoint = req
        .get("endpoint")
        .and_then(|v| v.as_str())
        .ok_or_else(|| invalid("missing `endpoint`"))?;
    if !BATCH_ENDPOINTS.contains(&endpoint) {
        return Err(invalid(&format!(
            "`endpoint` must be one of {}",
            BATCH_ENDPOINTS.join(", ")
        )));
    }
    let window_raw = req
        .get("completion_window")
        .and_then(|v| v.as_str())
        .ok_or_else(|| invalid("missing `completion_window`"))?;
    let cfg = &batches.cfg;
    let window = parse_window(window_raw)
        .filter(|w| *w >= cfg.window_min && *w <= cfg.window_max)
        .ok_or_else(|| {
            invalid(&format!(
                "`completion_window` must be a duration like 24h or 2d, from {}h to {}h",
                cfg.window_min.as_secs() / 3600,
                cfg.window_max.as_secs() / 3600
            ))
        })?;
    let metadata = batch_metadata(req.get("metadata")).map_err(|msg| invalid(&msg))?;
    if cfg.max_active_per_key > 0 {
        let active = batches
            .store
            .active_batch_count(resolved.tenant_id, resolved.key_id)
            .await
            .map_err(store_error)?;
        if active >= cfg.max_active_per_key {
            return Err(error_json(
                StatusCode::TOO_MANY_REQUESTS,
                &format!(
                    "this key already has {active} batches in progress; the most allowed is {}",
                    cfg.max_active_per_key
                ),
            ));
        }
    }
    let owner = batches.owner_of(resolved);
    let file = batches
        .store
        .get_batch_file(input_file_id, owner)
        .await
        .map_err(store_error)?
        .ok_or_else(|| not_found("file", input_file_id))?;
    if file.purpose != PURPOSE_BATCH {
        return Err(invalid(
            "`input_file_id` must name a file uploaded with purpose `batch`",
        ));
    }
    // Check every line, keeping each valid one's place in the file (a few
    // dozen bytes per request).
    let mut check = InputCheck::new(endpoint, cfg.max_lines);
    let mut reader = LineReader::new(batches.bucket.clone(), &file);
    let mut items = Vec::new();
    while let Some((offset, line)) = reader.next_line().await.map_err(|e| storage_error(&e))? {
        items.extend(check.line(offset, &line));
    }
    let checked = check.finish();

    let id = new_batch_id();
    let deadline = Utc::now()
        + chrono::Duration::from_std(window).unwrap_or_else(|_| chrono::Duration::hours(24));
    let model_name = checked.as_ref().cloned().unwrap_or_default();
    let new = NewBatch {
        id: &id,
        tenant_id: resolved.tenant_id,
        key_id: resolved.key_id,
        model: &model_name,
        endpoint,
        input_file_id,
        completion_window: window_raw,
        deadline_at: deadline,
        metadata: metadata.as_deref(),
    };
    if let Err(errors) = checked {
        return fail_batch(batches, &new, errors).await;
    }
    // The model must exist and be open to the caller now; each request is
    // checked again by the pipeline when it runs.
    if let Err(refused) = model_callable(state, resolved, &model_name).await {
        let (code, message) = match refused {
            NotCallable::Unavailable => (
                "model_not_found",
                format!("model {model_name:?} does not exist or is not available to this key"),
            ),
            NotCallable::Retired(message) => (crate::lifecycle::RETIRED_CODE, message),
        };
        return fail_batch(
            batches,
            &new,
            vec![serde_json::json!({
                "code": code,
                "message": message,
                "param": "body.model",
                "line": 1,
            })],
        )
        .await;
    }
    // Every line is valid: store the items a run at a time, in one
    // transaction, so the batch appears complete or not at all.
    let mut writer = batches.store.begin_batch(&new).await.map_err(store_error)?;
    for run in items.chunks(ITEM_RUN) {
        writer.add_items(run).await.map_err(store_error)?;
    }
    let b = writer.finish().await.map_err(store_error)?;
    tracing::info!(batch = %b.id, model = %b.model, total = b.total, tenant = %resolved.tenant_name, "batch created");
    Ok(json(batch_object(&b, &FullModels::new())))
}

/// Why no request from a key could name a model.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum NotCallable {
    /// Unknown, disabled, or not open to the key; which one is not said.
    Unavailable,
    /// Retired, with the sentence a single request is refused with.
    Retired(String),
}

/// Whether a request from this key could name `model`, by the pipeline's own
/// rule: an alias or a variant resolves like a request would, a retired model
/// is refused or stands aside for its replacement before the key's access is
/// checked, and a family is callable when the key may use any of its members,
/// called as the family. Which member answers depends on each request's
/// reasoning effort, so the pipeline checks that one when the request runs.
pub(crate) async fn model_callable(
    state: &AppState,
    resolved: &ResolvedKey,
    model: &str,
) -> Result<(), NotCallable> {
    if let Some(route) = crate::proxy::resolve_model(state, model).await {
        let variant = crate::proxy::variant_called(&route, model).map(str::to_string);
        return route_callable(state, resolved, route, variant.as_deref()).await;
    }
    let Some(family) = state.families.get(model) else {
        return Err(NotCallable::Unavailable);
    };
    let mut refused = NotCallable::Unavailable;
    for level in obleth_config::ReasoningLevel::ALL {
        let (_, member) = family.member_for(Some(level));
        if let Some(route) = crate::proxy::resolve_model(state, member).await {
            match route_callable(state, resolved, route, Some(&family.name)).await {
                Ok(()) => return Ok(()),
                Err(why) => refused = why,
            }
        }
    }
    Err(refused)
}

/// [`model_callable`] for the route a name resolved to.
async fn route_callable(
    state: &AppState,
    resolved: &ResolvedKey,
    route: Arc<obleth_config::ResolvedModel>,
    variant: Option<&str>,
) -> Result<(), NotCallable> {
    let (route, variant) = match crate::lifecycle::gate(state, &route, Utc::now()).await {
        crate::lifecycle::Gate::Serve(_) => (route, variant),
        crate::lifecycle::Gate::Redirect(next, _) => (next, None),
        crate::lifecycle::Gate::Refuse(_, message) => {
            // Said only to a key that could use the model.
            return Err(
                if crate::proxy::model_permitted(resolved, &route, variant) {
                    NotCallable::Retired(message)
                } else {
                    NotCallable::Unavailable
                },
            );
        }
    };
    if route.enabled && crate::proxy::model_permitted(resolved, &route, variant) {
        Ok(())
    } else {
        Err(NotCallable::Unavailable)
    }
}

/// Record a batch that failed validation and answer with it.
async fn fail_batch(
    batches: &Batches,
    new: &NewBatch<'_>,
    errors: Vec<serde_json::Value>,
) -> Handled {
    let errors = serde_json::Value::Array(errors).to_string();
    let b = batches
        .store
        .create_failed_batch(new, &errors)
        .await
        .map_err(store_error)?;
    Ok(json(batch_object(&b, &FullModels::new())))
}

async fn list_batches(
    state: &AppState,
    batches: &Batches,
    owner: JobOwner,
    q: &HashMap<String, String>,
) -> Handled {
    let limit = limit_from(q, 20, 100);
    let mut rows = batches
        .store
        .list_batches(owner, q.get("after").map(String::as_str), limit + 1)
        .await
        .map_err(store_error)?;
    let has_more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    let full = full_models(state).await;
    Ok(json(list_object(
        rows.iter().map(|b| batch_object(b, &full)).collect(),
        has_more,
    )))
}

async fn get_batch(state: &AppState, batches: &Batches, owner: JobOwner, id: &str) -> Handled {
    match batches
        .store
        .get_batch(id, owner)
        .await
        .map_err(store_error)?
    {
        Some(b) => Ok(json(batch_object(&b, &full_models(state).await))),
        None => Err(not_found("batch", id)),
    }
}

async fn cancel(state: &AppState, batches: &Batches, owner: JobOwner, id: &str) -> Handled {
    match batches
        .store
        .cancel_batch(id, owner)
        .await
        .map_err(store_error)?
    {
        Some(b) => Ok(json(batch_object(&b, &full_models(state).await))),
        None => Err(not_found("batch", id)),
    }
}

/// Put a running batch's failed requests back in its queue. A batch that
/// has ended is refused: its input file is deleted when it ends.
async fn retry_failed(state: &AppState, batches: &Batches, owner: JobOwner, id: &str) -> Handled {
    let Some((b, retried)) = batches
        .store
        .retry_failed_batch_items(id, owner)
        .await
        .map_err(store_error)?
    else {
        return Err(not_found("batch", id));
    };
    if b.status != "in_progress" {
        return Err(error_json(
            StatusCode::CONFLICT,
            "only a batch in progress can retry its failed requests; submit them as a new batch",
        ));
    }
    if retried > 0 {
        tracing::info!(batch = %b.id, requests = retried, "failed batch requests were put back in the queue");
    }
    let mut object = batch_object(&b, &full_models(state).await);
    object["obleth"]["retried"] = serde_json::json!(retried);
    Ok(json(object))
}

async fn delete_batch(batches: &Batches, owner: JobOwner, id: &str) -> Handled {
    let Some(b) = batches
        .store
        .get_batch(id, owner)
        .await
        .map_err(store_error)?
    else {
        return Err(not_found("batch", id));
    };
    if b.finished_at().is_none() {
        return Err(invalid_request(
            StatusCode::CONFLICT,
            &format!(
                "Batch '{id}' is still running. Cancel it, then delete it once it has stopped."
            ),
            Some("id"),
            Some("batch_running"),
        ));
    }
    let unavailable = |e: String| {
        tracing::warn!(error = %e, batch = %id, "could not delete a batch");
        error_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "batch storage is unavailable; try again shortly",
        )
    };
    batches.delete_batch_data(id).await.map_err(unavailable)?;
    // Its input file too, unless a batch still running reads it.
    if let Some(input) = batches
        .store
        .get_batch_file(&b.input_file_id, owner)
        .await
        .map_err(store_error)?
    {
        if !batches
            .store
            .batch_file_in_use(&input.id)
            .await
            .map_err(store_error)?
        {
            batches
                .delete_input_file(&input.id, input.bytes, false)
                .await
                .map_err(unavailable)?;
        }
    }
    Ok(json(
        serde_json::json!({ "id": id, "object": "batch", "deleted": true }),
    ))
}

// ---- runner ---------------------------------------------------------------

/// A model and the API key that owns a batch for it.
type Owner = (String, Uuid);

/// What one replica's runner has in flight.
#[derive(Default)]
struct InFlight {
    total: usize,
    /// Items claimed and not yet given a slot, per owner.
    waiting: HashMap<Owner, usize>,
}

impl InFlight {
    fn add(&mut self, owner: &Owner, n: usize) {
        self.total += n;
        *self.waiting.entry(owner.clone()).or_default() += n;
    }

    fn waiting(&self, owner: &Owner) -> usize {
        self.waiting.get(owner).copied().unwrap_or(0)
    }

    fn wait_over(&mut self, owner: &Owner) {
        if let Some(n) = self.waiting.get_mut(owner) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.waiting.remove(owner);
            }
        }
    }

    fn done(&mut self) {
        self.total = self.total.saturating_sub(1);
    }
}

/// A claimed item's place among its owner's items waiting for a slot on this
/// replica. The wait is over when the item is given a slot, or ends without
/// one; either way the runner is woken to claim the next.
#[derive(Clone)]
pub(crate) struct SlotWait(Arc<SlotWaitState>);

struct SlotWaitState {
    in_flight: Arc<Mutex<InFlight>>,
    owner: Owner,
    over: std::sync::atomic::AtomicBool,
    wake: Arc<tokio::sync::Notify>,
}

impl SlotWaitState {
    fn end(&self) {
        if !self.over.swap(true, std::sync::atomic::Ordering::SeqCst) {
            self.in_flight.lock().unwrap().wait_over(&self.owner);
            self.wake.notify_one();
        }
    }
}

impl Drop for SlotWaitState {
    fn drop(&mut self) {
        self.end();
    }
}

impl SlotWait {
    fn new(
        in_flight: &Arc<Mutex<InFlight>>,
        owner: Owner,
        wake: &Arc<tokio::sync::Notify>,
    ) -> Self {
        SlotWait(Arc::new(SlotWaitState {
            in_flight: in_flight.clone(),
            owner,
            over: std::sync::atomic::AtomicBool::new(false),
            wake: wake.clone(),
        }))
    }

    /// The item was given its slot.
    pub(crate) fn admitted(&self) {
        self.0.end();
    }
}

impl std::fmt::Debug for SlotWait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SlotWait").field(&self.0.owner).finish()
    }
}

impl PartialEq for SlotWait {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// How an item's attempt ended.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Outcome {
    /// Keep the answer.
    Success,
    /// Try again after a delay (unless out of attempts).
    Retry,
    /// Final: the request itself is at fault.
    Fail,
}

/// What to do with an upstream status.
pub(crate) fn classify(status: StatusCode) -> Outcome {
    if status.is_success() {
        Outcome::Success
    } else if status == StatusCode::TOO_MANY_REQUESTS
        || status == StatusCode::REQUEST_TIMEOUT
        || status.is_server_error()
    {
        Outcome::Retry
    } else {
        Outcome::Fail
    }
}

/// Times a request that ended with the retryable `status` is tried in all.
/// One that ran out of time at its model server (a 504) held its slot for
/// the whole limit and mostly does so again, so it gets `max_attempts`.
/// Every other such answer (a 429, another 5xx) is the platform's doing, not
/// the request's: `None`, tried until it succeeds or the batch's window
/// ends.
pub(crate) fn attempts_for(status: StatusCode, max_attempts: i32) -> Option<i32> {
    (status == StatusCode::GATEWAY_TIMEOUT).then_some(max_attempts)
}

/// Delay before attempt `attempts + 1`: doubling from 5 s, at most 30 min,
/// with up to a fifth added at random. The long end is for a request that
/// keeps failing until its batch's window ends: it costs little by then.
pub(crate) fn backoff(attempts: i32) -> f64 {
    let base = (5.0 * 2f64.powi(attempts.saturating_sub(1).clamp(0, 10))).min(1800.0);
    base + base * 0.2 * rand::random::<f64>()
}

/// A running batch runner; [`Runner::finish`] hands its work back.
pub(crate) struct Runner {
    batches: Batches,
    in_flight: Arc<Mutex<InFlight>>,
}

impl Runner {
    /// After shutdown was requested (the runner already stopped claiming):
    /// wait up to [`STOP_WAIT`] for running items, then return every item
    /// still leased to the queue, so other replicas take them at once rather
    /// than after the lease lapses.
    pub(crate) async fn finish(self) {
        let started = std::time::Instant::now();
        while self.in_flight.lock().unwrap().total > 0 && started.elapsed() < STOP_WAIT {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        match self
            .batches
            .store
            .release_batch_leases(&self.batches.cfg.instance)
            .await
        {
            Ok(0) => {}
            Ok(n) => tracing::info!(items = n, "batch runner stopped; handed back its items"),
            Err(e) => {
                tracing::warn!(error = %e, "batch runner could not hand back its items; they return when their lease lapses")
            }
        }
    }
}

/// Start the runner on this replica, when batches and the runner are on. It
/// stops claiming once `shutdown` turns true.
pub(crate) fn spawn_runner(
    state: AppState,
    batches: Batches,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Option<Runner> {
    if !batches.cfg.runner {
        tracing::info!("batch runner off on this replica (OBLETH_BATCH_RUNNER)");
        return None;
    }
    tracing::info!(
        instance = %batches.cfg.instance,
        share = batches.cfg.share,
        "batch runner started"
    );
    let owners: moka::future::Cache<Uuid, Option<Arc<ResolvedKey>>> =
        moka::future::Cache::builder()
            .time_to_live(OWNER_TTL)
            .max_capacity(10_000)
            .build();
    let in_flight = Arc::new(Mutex::new(InFlight::default()));
    // An item given a slot, or finishing, is room for the next: fill again
    // without waiting for the tick.
    let finished = Arc::new(tokio::sync::Notify::new());
    {
        let batches = batches.clone();
        tokio::spawn(async move { housekeeping(batches).await });
    }
    let handle = Runner {
        batches: batches.clone(),
        in_flight: in_flight.clone(),
    };
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut runnable = Runnable::default();
        let mut turn = 0usize;
        loop {
            turn = turn.wrapping_add(1);
            tokio::select! {
                _ = tick.tick() => runnable.expire(),
                _ = finished.notified() => {}
                _ = shutdown.changed() => {}
            }
            if *shutdown.borrow() {
                tracing::info!("shutdown requested; batch runner claims no more work");
                return;
            }
            let filled = fill(
                &state,
                &batches,
                &owners,
                &in_flight,
                &finished,
                &mut runnable,
                turn,
            );
            if let Err(e) = filled.await {
                tracing::warn!(error = %e, "batch runner could not claim work");
            }
        }
    });
    Some(handle)
}

/// Renew this runner's leases, sweep lapsed ones, finish batches and delete
/// what is due. Every replica does this; each step is safe to race.
async fn housekeeping(batches: Batches) {
    let mut tick = tokio::time::interval(ADVANCE);
    let mut last_leases = std::time::Instant::now() - HOUSEKEEPING;
    let mut last_cleanup = std::time::Instant::now() - CLEANUP;
    loop {
        tick.tick().await;
        let store = &batches.store;
        let cfg = &batches.cfg;
        if last_leases.elapsed() >= HOUSEKEEPING {
            last_leases = std::time::Instant::now();
            if let Err(e) = store.renew_batch_leases(&cfg.instance, LEASE_SECS).await {
                tracing::warn!(error = %e, "batch lease renewal failed");
            }
            match store.sweep_batch_leases().await {
                Ok(0) => {}
                Ok(n) => tracing::info!(items = n, "batch items whose lease lapsed were swept"),
                Err(e) => tracing::warn!(error = %e, "batch lease sweep failed"),
            }
        }
        match store.advance_batches(&new_file_id).await {
            Ok(done) => {
                for b in done {
                    tracing::info!(batch = %b.id, status = %b.status, "batch finished");
                }
            }
            Err(e) => tracing::warn!(error = %e, "batch status update failed"),
        }
        if last_cleanup.elapsed() >= CLEANUP {
            last_cleanup = std::time::Instant::now();
            clean_up(&batches).await;
        }
    }
}

/// Delete the input files and batches that are due, objects first, then
/// rows. Each is claimed by one replica; one that fails is retried by
/// whichever replica claims it after the claim lapses.
async fn clean_up(batches: &Batches) {
    let (store, retention) = (&batches.store, batches.cfg.retention.as_secs() as i64);
    let mut files = 0;
    match store
        .claim_spent_batch_files(retention, STALE_UPLOAD_SECS, CLEANUP_RUN)
        .await
    {
        Ok(spent) => {
            for f in spent {
                match batches.delete_input_file(&f.id, f.bytes, f.uploading).await {
                    Ok(()) => files += 1,
                    Err(e) => {
                        tracing::warn!(error = %e, file = %f.id, "could not delete a batch file")
                    }
                }
            }
        }
        Err(e) => tracing::warn!(error = %e, "could not find batch files to delete"),
    }
    let mut done = 0;
    match store.claim_expired_batches(retention, CLEANUP_RUN).await {
        Ok(ids) => {
            for id in ids {
                match batches.delete_batch_data(&id).await {
                    Ok(()) => done += 1,
                    Err(e) => tracing::warn!(error = %e, batch = %id, "could not delete a batch"),
                }
            }
        }
        Err(e) => tracing::warn!(error = %e, "could not find batches to delete"),
    }
    if files + done > 0 {
        tracing::info!(
            files,
            batches = done,
            "deleted batch files and batches that were due"
        );
    }
}

/// The runnable batches as last read, and the owners found to have nothing
/// more to claim. An item finishing wakes the runner many times a second on a
/// busy replica; those wakes reuse both, and only the 1 s tick starts afresh.
#[derive(Default)]
struct Runnable {
    batches: Option<Vec<Arc<RunnableBatch>>>,
    /// Owners whose last claim returned less than it asked for: all they have
    /// left is running, waiting out a retry delay or held by another replica.
    dry: std::collections::HashSet<Owner>,
}

impl Runnable {
    fn expire(&mut self) {
        self.batches = None;
        self.dry.clear();
    }

    /// The batches, read with `read` when the list has expired, leaving out
    /// any whose deadline has passed since.
    async fn get<F, Fut>(
        &mut self,
        read: F,
    ) -> Result<Vec<Arc<RunnableBatch>>, obleth_store::StoreError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Vec<RunnableBatch>, obleth_store::StoreError>>,
    {
        if self.batches.is_none() {
            self.batches = Some(read().await?.into_iter().map(Arc::new).collect());
        }
        let now = Utc::now();
        Ok(self
            .batches
            .iter()
            .flatten()
            .filter(|b| b.deadline_at > now)
            .cloned()
            .collect())
    }
}

/// The owners with runnable batches, each with its batches in the order
/// given (earliest deadline first), owners in the order first met.
fn by_owner(runnable: Vec<Arc<RunnableBatch>>) -> Vec<(Owner, Vec<Arc<RunnableBatch>>)> {
    let mut owners: Vec<(Owner, Vec<Arc<RunnableBatch>>)> = Vec::new();
    let mut at: HashMap<Owner, usize> = HashMap::new();
    for batch in runnable {
        let owner = (batch.model.clone(), batch.key_id);
        let i = *at.entry(owner.clone()).or_insert_with(|| {
            owners.push((owner, Vec::new()));
            owners.len() - 1
        });
        owners[i].1.push(batch);
    }
    owners
}

/// Claim work for every owner whose waiting items are fewer than
/// [`QUEUE_BUFFER`], and start it: one claim per owner, however many batches
/// it has. The room is spread evenly across the owner's batches, starting
/// from a different one each `turn`, so when slots free one at a time every
/// batch still gets its share of them.
async fn fill(
    state: &AppState,
    batches: &Batches,
    owners: &moka::future::Cache<Uuid, Option<Arc<ResolvedKey>>>,
    in_flight: &Arc<Mutex<InFlight>>,
    finished: &Arc<tokio::sync::Notify>,
    runnable: &mut Runnable,
    turn: usize,
) -> Result<(), obleth_store::StoreError> {
    let cfg = &batches.cfg;
    let list = runnable.get(|| batches.store.runnable_batches()).await?;
    for (owner, mut theirs) in by_owner(list) {
        let room = QUEUE_BUFFER.saturating_sub(in_flight.lock().unwrap().waiting(&owner));
        if room == 0 || runnable.dry.contains(&owner) {
            continue;
        }
        let first = turn % theirs.len();
        theirs.rotate_left(first);
        let ids: Vec<&str> = theirs.iter().map(|b| b.id.as_str()).collect();
        let items = batches
            .store
            .claim_batch_items(&ids, &cfg.instance, room as i64, LEASE_SECS)
            .await?;
        if items.len() < room {
            runnable.dry.insert(owner.clone());
        }
        in_flight.lock().unwrap().add(&owner, items.len());
        for item in items {
            let Some(batch) = theirs.iter().find(|b| b.id == item.batch_id).cloned() else {
                continue; // Only the batches asked for are claimed from.
            };
            let slot = SlotWait::new(in_flight, owner.clone(), finished);
            let (state, batches, owners) = (state.clone(), batches.clone(), owners.clone());
            let (in_flight, finished) = (in_flight.clone(), finished.clone());
            tokio::spawn(async move {
                let (line, attempts) = (item.line, item.attempts);
                let run = {
                    let (batches, batch) = (batches.clone(), batch.clone());
                    async move { run_item(&state, &batches, &owners, &batch, item, slot).await }
                };
                if ended_in_panic(run).await {
                    after_panic(&batches, &batch.id, line, attempts).await;
                }
                in_flight.lock().unwrap().done();
                finished.notify_one();
            });
        }
    }
    Ok(())
}

/// Run `work` in a task of its own; true when it panicked. A panic in one
/// item then ends that item only: the caller still counts it as done and
/// hands it back.
async fn ended_in_panic(work: impl std::future::Future<Output = ()> + Send + 'static) -> bool {
    tokio::spawn(work).await.is_err_and(|e| e.is_panic())
}

/// Hand back an item whose task panicked. The attempt counts, unlike other
/// failures of the gateway's own, so that a request that panics every time
/// ends as failed and not in a loop.
async fn after_panic(batches: &Batches, batch_id: &str, line: i32, attempts: i32) {
    tracing::error!(batch = %batch_id, line, "a batch item's task panicked");
    let (store, cfg) = (&batches.store, &batches.cfg);
    let me = cfg.instance.as_str();
    let error = error_text(
        "internal_error",
        "the gateway failed while running the request",
    );
    let recorded = if attempts < cfg.max_attempts {
        store
            .retry_batch_item(batch_id, line, me, backoff(attempts), &error, false)
            .await
    } else {
        store
            .fail_batch_item(batch_id, line, me, None, None, &error, None, None)
            .await
    };
    if let Err(e) = recorded {
        tracing::warn!(error = %e, batch = %batch_id, line, "could not record a batch item");
    }
}

/// The response headers a batch item keeps for its line in the output file:
/// how the request was served, as a single request's response says it.
const RECORDED_HEADERS: [&str; 3] = [
    crate::reasoning::SERVED_HEADER,
    crate::reasoning::REQUESTED_HEADER,
    crate::lifecycle::REDIRECTED_FROM_HEADER,
];

/// The [`RECORDED_HEADERS`] in `headers`, as a JSON object (text); `None`
/// when there are none.
pub(crate) fn recorded_headers(headers: &HeaderMap) -> Option<String> {
    let kept: serde_json::Map<String, serde_json::Value> = RECORDED_HEADERS
        .iter()
        .filter_map(|name| {
            let value = headers.get(*name)?.to_str().ok()?;
            Some((name.to_string(), value.into()))
        })
        .collect();
    (!kept.is_empty()).then(|| serde_json::Value::Object(kept).to_string())
}

fn error_text(code: &str, message: &str) -> String {
    serde_json::json!({ "code": code, "message": message }).to_string()
}

/// A batch item's request to `endpoint`, for [`crate::proxy::run_internal`]:
/// `body` sent as `resolved`, as background work with `share`. The owner was
/// checked when the batch was submitted. Only the runner sets this.
pub(crate) fn item_request(
    endpoint: &str,
    body: serde_json::Value,
    resolved: Arc<ResolvedKey>,
    share: BackgroundShare,
) -> Request<Body> {
    let input = PipelineInput {
        credential: Some(crate::jwt_auth::Credential {
            resolved,
            device_id: String::new(),
            auth_kind: "batch",
        }),
        body: Some(body),
        batch: Some(share),
        ..PipelineInput::default()
    };
    let mut req = Request::builder()
        .method(Method::POST)
        .uri(endpoint)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::empty())
        .expect("static request parts");
    req.extensions_mut().insert(input);
    req
}

/// Send one item through the pipeline and record how it ended.
async fn run_item(
    state: &AppState,
    batches: &Batches,
    owners: &moka::future::Cache<Uuid, Option<Arc<ResolvedKey>>>,
    batch: &RunnableBatch,
    item: ClaimedItem,
    slot: SlotWait,
) {
    let store = &batches.store;
    let cfg = &batches.cfg;
    let me = cfg.instance.as_str();
    let finish_err = |e: obleth_store::StoreError| {
        tracing::warn!(error = %e, batch = %batch.id, line = item.line, "could not record a batch item");
    };

    // The owner, as of now: a disabled key or an inactive tenant pauses the
    // batch rather than failing it; a deleted key fails it.
    let owner = owners
        .try_get_with(batch.key_id, async {
            store
                .resolved_key_by_id(batch.key_id)
                .await
                .map(|r| r.map(Arc::new))
        })
        .await;
    let resolved = match owner {
        Ok(Some(r)) => r,
        Ok(None) => {
            let _ = store
                .fail_batch_item(
                    &batch.id,
                    item.line,
                    me,
                    None,
                    None,
                    &error_text(
                        "key_not_found",
                        "the API key that created this batch no longer exists",
                    ),
                    None,
                    None,
                )
                .await
                .map_err(finish_err);
            return;
        }
        Err(e) => {
            tracing::warn!(error = %e, "could not resolve a batch owner");
            let _ = store
                .retry_batch_item(
                    &batch.id,
                    item.line,
                    me,
                    OWNER_PAUSE_SECS,
                    &error_text("owner_unavailable", "the batch owner could not be read"),
                    true,
                )
                .await
                .map_err(finish_err);
            return;
        }
    };
    if crate::proxy::gate_resolved_key(state, &resolved, &crate::client::ClientInfo::in_process())
        .is_err()
    {
        let _ = store
            .retry_batch_item(
                &batch.id,
                item.line,
                me,
                OWNER_PAUSE_SECS,
                &error_text(
                    "owner_paused",
                    "the key or its tenant may not send requests right now",
                ),
                true,
            )
            .await
            .map_err(finish_err);
        return;
    }

    let raw = match read_request(
        &batches.bucket,
        &batch.input_file_id,
        item.input_offset,
        item.input_length,
    )
    .await
    {
        Ok(raw) => raw,
        Err(ObjectError::NotFound) => {
            let _ = store
                .fail_batch_item(
                    &batch.id,
                    item.line,
                    me,
                    None,
                    None,
                    &error_text("input_missing", "the batch's input file is gone"),
                    None,
                    None,
                )
                .await
                .map_err(finish_err);
            return;
        }
        Err(e) => {
            tracing::warn!(error = %e, batch = %batch.id, line = item.line, "could not read a batch request");
            let _ = store
                .retry_batch_item(
                    &batch.id,
                    item.line,
                    me,
                    STORAGE_PAUSE_SECS,
                    &error_text("storage_unavailable", "the batch's input could not be read"),
                    true,
                )
                .await
                .map_err(finish_err);
            return;
        }
    };
    let Some(body) = request_body(&raw) else {
        let _ = store
            .fail_batch_item(
                &batch.id,
                item.line,
                me,
                None,
                None,
                &error_text("invalid_body", "the stored request is not JSON"),
                None,
                None,
            )
            .await
            .map_err(finish_err);
        return;
    };
    let wait = (batch.deadline_at - Utc::now())
        .to_std()
        .unwrap_or(Duration::from_secs(1))
        .min(MAX_ADMISSION_WAIT);
    let req = item_request(
        &batch.endpoint,
        body,
        resolved,
        BackgroundShare {
            share: cfg.share,
            admission_wait: wait,
            slot: Some(slot),
        },
    );
    let request_id = Uuid::new_v4();
    let ran = tokio::time::timeout(wait + ITEM_RUN_LIMIT, async {
        let resp = crate::proxy::run_internal(state.clone(), req, request_id).await;
        let status = resp.status();
        let model_full = resp
            .extensions()
            .get::<crate::proxy::CapacityTimeout>()
            .is_some();
        let headers = recorded_headers(resp.headers());
        (
            status,
            model_full,
            headers,
            axum::body::to_bytes(resp.into_body(), ITEM_RESPONSE_MAX).await,
        )
    })
    .await;
    let Ok((status, model_full, headers, bytes)) = ran else {
        tracing::warn!(batch = %batch.id, line = item.line, "a batch request ran past its time limit");
        let error = error_text("timeout", "the request ran past the batch's time limit");
        let _ = if item.attempts < cfg.max_attempts {
            store
                .retry_batch_item(
                    &batch.id,
                    item.line,
                    me,
                    backoff(item.attempts),
                    &error,
                    false,
                )
                .await
        } else {
            store
                .fail_batch_item(
                    &batch.id,
                    item.line,
                    me,
                    None,
                    None,
                    &error,
                    Some(request_id),
                    None,
                )
                .await
        }
        .map_err(finish_err);
        return;
    };
    // The model stayed full for the item's whole wait: it reached no upstream,
    // so it goes back in the queue at once with its attempt not counted. Only
    // the batch's deadline ends the wait for room.
    if model_full {
        let _ = store
            .retry_batch_item(
                &batch.id,
                item.line,
                me,
                0.0,
                &error_text("model_full", "the model had no room for the request"),
                true,
            )
            .await
            .map_err(finish_err);
        return;
    }
    let attempts_allowed = attempts_for(status, cfg.max_attempts);
    // An answer worth keeping is stored before the item is finished with
    // it; if the item turns out not to be this runner's any more, or cannot
    // be finished, the object goes again.
    let key = result_key(&batch.id, item.line, item.attempts);
    let stored = |bytes: Bytes| {
        let (bucket, key) = (batches.bucket.clone(), key.clone());
        async move {
            let len = bytes.len() as i32;
            match bucket.put(&key, bytes).await {
                Ok(()) => Some(len),
                Err(e) => {
                    tracing::warn!(error = %e, batch = %batch.id, line = item.line, "could not store a batch answer");
                    None
                }
            }
        }
    };
    let (recorded, kept) = match (classify(status), bytes) {
        (Outcome::Success, Ok(bytes)) => match stored(bytes).await {
            Some(len) => (
                store
                    .complete_batch_item(
                        &batch.id,
                        item.line,
                        me,
                        status.as_u16() as i32,
                        len,
                        request_id,
                        headers.as_deref(),
                    )
                    .await,
                true,
            ),
            None => (
                store
                    .retry_batch_item(
                        &batch.id,
                        item.line,
                        me,
                        STORAGE_PAUSE_SECS,
                        &error_text(
                            "storage_unavailable",
                            "the answer could not be stored; the request runs again",
                        ),
                        // The bucket's fault, not the request's.
                        true,
                    )
                    .await,
                false,
            ),
        },
        (Outcome::Success, Err(_)) => (
            store
                .fail_batch_item(
                    &batch.id,
                    item.line,
                    me,
                    None,
                    None,
                    &error_text(
                        "response_too_large",
                        "the answer was larger than a batch keeps",
                    ),
                    Some(request_id),
                    None,
                )
                .await,
            false,
        ),
        (Outcome::Retry, bytes) if attempts_allowed.is_none_or(|most| item.attempts < most) => {
            let detail = bytes
                .ok()
                .map(|b| String::from_utf8_lossy(&b[..b.len().min(500)]).into_owned())
                .unwrap_or_default();
            (
                store
                    .retry_batch_item(
                        &batch.id,
                        item.line,
                        me,
                        backoff(item.attempts),
                        &error_text(&status.as_u16().to_string(), &detail),
                        false,
                    )
                    .await,
                false,
            )
        }
        (_, bytes) => {
            let len = match bytes {
                Ok(bytes) => stored(bytes).await,
                Err(_) => None,
            };
            (
                store
                    .fail_batch_item(
                        &batch.id,
                        item.line,
                        me,
                        Some(status.as_u16() as i32),
                        len,
                        &error_text(&status.as_u16().to_string(), "request failed"),
                        Some(request_id),
                        headers.as_deref(),
                    )
                    .await,
                len.is_some(),
            )
        }
    };
    let recorded = match recorded {
        Ok(mine) => mine,
        Err(e) => {
            finish_err(e);
            false
        }
    };
    if kept && !recorded {
        if let Err(e) = batches.bucket.delete(&key).await {
            tracing::warn!(error = %e, key = %key, "could not delete an answer that was not kept");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn batch_errors_are_request_errors_with_param_and_code() {
        async fn read(resp: Response<Body>) -> (StatusCode, serde_json::Value) {
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
                .await
                .unwrap();
            (status, serde_json::from_slice(&bytes).unwrap())
        }
        let (status, json) = read(invalid("missing `endpoint`")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json["error"]["type"], "invalid_request_error");
        assert!(json["error"]["param"].is_null() && json["error"]["code"].is_null());
        let (status, json) = read(not_found("batch", "b1")).await;
        assert_eq!(
            (status, json["error"]["param"].as_str()),
            (StatusCode::NOT_FOUND, Some("id"))
        );
        let (status, json) = read(too_large(7)).await;
        assert_eq!(
            (status, json["error"]["param"].as_str()),
            (StatusCode::PAYLOAD_TOO_LARGE, Some("file"))
        );
        assert_eq!(
            json["error"]["message"],
            "the file is larger than the 7 bytes allowed"
        );
    }

    #[test]
    fn routes_match_the_openai_paths() {
        let get = Method::GET;
        let post = Method::POST;
        let delete = Method::DELETE;
        assert_eq!(route(&post, "/v1/files"), Some(Route::FileUpload));
        assert_eq!(route(&get, "/v1/files"), Some(Route::FileList));
        assert_eq!(
            route(&get, "/v1/files/file-abc"),
            Some(Route::FileGet("file-abc"))
        );
        assert_eq!(
            route(&get, "/v1/files/file-abc/content"),
            Some(Route::FileContent("file-abc"))
        );
        assert_eq!(
            route(&delete, "/v1/files/file-abc"),
            Some(Route::FileDelete("file-abc"))
        );
        assert_eq!(route(&post, "/v1/batches"), Some(Route::BatchCreate));
        assert_eq!(route(&get, "/v1/batches/"), Some(Route::BatchList));
        assert_eq!(
            route(&get, "/v1/batches/batch_1"),
            Some(Route::BatchGet("batch_1"))
        );
        assert_eq!(
            route(&post, "/v1/batches/batch_1/cancel"),
            Some(Route::BatchCancel("batch_1"))
        );
        assert_eq!(
            route(&get, "/v1/batches/batch_1/results"),
            Some(Route::BatchResults("batch_1"))
        );
        assert_eq!(route(&post, "/v1/batches/batch_1/results"), None);
        assert_eq!(route(&get, "/v1/files/a.b"), None);
        assert_eq!(route(&post, "/v1/chat/completions"), None);
        assert_eq!(
            route(&delete, "/v1/batches/batch_1"),
            Some(Route::BatchDelete("batch_1"))
        );
        assert_eq!(route(&delete, "/v1/batches/batch_1/cancel"), None);
    }

    #[test]
    fn lines_are_counted_across_chunk_boundaries() {
        let mut c = LineCounter::default();
        for part in [&b"{\"a\":1}\n{\"b"[..], b"\":2}\n\n  \n{\"c\"", b":3}"] {
            c.feed(part);
        }
        assert_eq!(c.total(), 3);
        let parsed = parse_input(
            format!("{}\r\n{}\r\n", line("a", "m"), line("b", "m")).as_bytes(),
            "/v1/chat/completions",
            10,
        )
        .unwrap();
        assert_eq!(parsed.items.len(), 2);
    }

    #[test]
    fn windows_parse_hours_and_days() {
        assert_eq!(parse_window("24h"), Some(Duration::from_secs(86400)));
        assert_eq!(parse_window("2d"), Some(Duration::from_secs(172800)));
        assert_eq!(parse_window(" 1H "), Some(Duration::from_secs(3600)));
        assert_eq!(parse_window("0h"), None);
        assert_eq!(parse_window("h"), None);
        assert_eq!(parse_window("10m"), None);
        assert_eq!(parse_window(""), None);
    }

    fn line(id: &str, model: &str) -> String {
        format!(
            r#"{{"custom_id":"{id}","method":"POST","url":"/v1/chat/completions","body":{{"model":"{model}","messages":[]}}}}"#
        )
    }

    #[test]
    fn a_valid_file_becomes_items() {
        let file = format!("{}\n\n{}\n", line("a", "m"), line("b", "m"));
        let parsed = parse_input(file.as_bytes(), "/v1/chat/completions", 10).unwrap();
        assert_eq!(parsed.model, "m");
        assert_eq!(parsed.items.len(), 2);
        assert_eq!(
            (parsed.items[1].line, parsed.items[1].custom_id.as_str()),
            (1, "b")
        );
        // Each item is its line's place in the file, from which the runner
        // reads the request, never streamed.
        let second = &parsed.items[1];
        let raw = &file.as_bytes()[second.input_offset as usize..][..second.input_length as usize];
        assert_eq!(raw, line("b", "m").as_bytes());
        let body = request_body(raw).unwrap();
        assert_eq!(
            (body["model"].as_str(), body["stream"].as_bool()),
            (Some("m"), Some(false))
        );
        // A carriage return ends a line as a newline does.
        let crlf = format!("{}\r\n", line("c", "m"));
        let item = &parse_input(crlf.as_bytes(), "/v1/chat/completions", 10)
            .unwrap()
            .items[0];
        assert!(request_body(&crlf.as_bytes()[..item.input_length as usize]).is_some());
    }

    #[test]
    fn requests_are_read_back_never_streamed() {
        let raw = br#"{"custom_id":"a","method":"POST","url":"/v1/chat/completions","body":{"model":"m","stream":true,"stream_options":{"include_usage":true}}}"#;
        let body = request_body(raw).unwrap();
        assert_eq!(body["stream"], false);
        assert!(body.get("stream_options").is_none());
        assert!(request_body(b"not json").is_none());
        assert!(request_body(br#"{"custom_id":"a"}"#).is_none());
    }

    #[test]
    fn objects_are_named_by_file_chunk_and_answer_attempt() {
        assert_eq!(chunk_key("file-1", 3), "batches/files/file-1/00003");
        assert_eq!(chunk_count(0), 0);
        assert_eq!(chunk_count(1), 1);
        assert_eq!(chunk_count(CHUNK_BYTES as i64), 1);
        assert_eq!(chunk_count(CHUNK_BYTES as i64 + 1), 2);
        assert_eq!(result_key("batch_x", 7, 2), "batches/results/batch_x/7.2");
    }

    #[test]
    fn invalid_lines_are_reported_with_their_line_numbers() {
        let file = [
            line("a", "m"),
            "not json".into(),
            line("a", "m"),
            line("c", "other"),
            line("d", "m").replace("/v1/chat/completions", "/v1/embeddings"),
        ]
        .join("\n");
        let errors = parse_input(file.as_bytes(), "/v1/chat/completions", 10).unwrap_err();
        let codes: Vec<(&str, u64)> = errors
            .iter()
            .map(|e| (e["code"].as_str().unwrap(), e["line"].as_u64().unwrap()))
            .collect();
        assert_eq!(
            codes,
            vec![
                ("invalid_json_line", 2),
                ("duplicate_custom_id", 3),
                ("mismatched_model", 4),
                ("mismatched_endpoint", 5),
            ]
        );
    }

    #[test]
    fn too_many_lines_and_empty_files_are_refused() {
        let file = [line("a", "m"), line("b", "m"), line("c", "m")].join("\n");
        let errors = parse_input(file.as_bytes(), "/v1/chat/completions", 2).unwrap_err();
        assert_eq!(errors[0]["code"], "too_many_requests");
        let errors = parse_input(b"\n\n", "/v1/chat/completions", 2).unwrap_err();
        assert_eq!(errors[0]["code"], "empty_file");
    }

    #[test]
    fn statuses_decide_retry_or_fail() {
        assert_eq!(classify(StatusCode::OK), Outcome::Success);
        assert_eq!(classify(StatusCode::TOO_MANY_REQUESTS), Outcome::Retry);
        assert_eq!(classify(StatusCode::SERVICE_UNAVAILABLE), Outcome::Retry);
        assert_eq!(classify(StatusCode::BAD_GATEWAY), Outcome::Retry);
        assert_eq!(classify(StatusCode::BAD_REQUEST), Outcome::Fail);
        assert_eq!(classify(StatusCode::FORBIDDEN), Outcome::Fail);
        assert!((5.0..=6.0).contains(&backoff(1)));
        assert!((10.0..=12.0).contains(&backoff(2)));
        assert!((320.0..=384.0).contains(&backoff(7)));
        assert!((1800.0..=2160.0).contains(&backoff(20)));
    }

    #[test]
    fn only_a_request_that_runs_out_of_time_has_a_limit_of_tries() {
        assert_eq!(attempts_for(StatusCode::GATEWAY_TIMEOUT, 2), Some(2));
        // The platform's failures are tried until the batch's window ends.
        assert_eq!(attempts_for(StatusCode::SERVICE_UNAVAILABLE, 2), None);
        assert_eq!(attempts_for(StatusCode::BAD_GATEWAY, 2), None);
        assert_eq!(attempts_for(StatusCode::INTERNAL_SERVER_ERROR, 2), None);
        assert_eq!(attempts_for(StatusCode::TOO_MANY_REQUESTS, 2), None);
    }

    /// An item waits from its claim until it is given a slot or ends without
    /// one, is counted once, and wakes the runner when its wait is over.
    #[tokio::test]
    async fn an_item_waits_until_it_has_a_slot_or_ends() {
        let in_flight = Arc::new(Mutex::new(InFlight::default()));
        let wake = Arc::new(tokio::sync::Notify::new());
        let owner: Owner = ("m".into(), Uuid::new_v4());
        let other: Owner = ("m".into(), Uuid::new_v4());
        let waiting = |o: &Owner| in_flight.lock().unwrap().waiting(o);

        in_flight.lock().unwrap().add(&owner, 3);
        in_flight.lock().unwrap().add(&other, 1);
        let slots: Vec<SlotWait> = (0..3)
            .map(|_| SlotWait::new(&in_flight, owner.clone(), &wake))
            .collect();
        assert_eq!(waiting(&owner), 3);

        // Given a slot: no longer waiting, however often it is said, and
        // however many copies of the request carry it.
        let copy = slots[0].clone();
        slots[0].admitted();
        copy.admitted();
        assert_eq!(waiting(&owner), 2);
        tokio::time::timeout(Duration::from_secs(1), wake.notified())
            .await
            .expect("the runner is woken");
        drop(copy);
        assert_eq!(waiting(&owner), 2);

        // Ended without a slot (refused, failed before admission): the same.
        let mut slots = slots.into_iter();
        drop(slots.next());
        assert_eq!(waiting(&owner), 2, "the admitted one, dropped");
        drop(slots.next());
        assert_eq!(waiting(&owner), 1);
        drop(slots.next());
        assert_eq!(waiting(&owner), 0);
        assert_eq!(waiting(&other), 1, "another owner's items are its own");

        // Running items stay in flight until they finish.
        assert_eq!(in_flight.lock().unwrap().total, 4);
        in_flight.lock().unwrap().done();
        assert_eq!(in_flight.lock().unwrap().total, 3);
    }

    #[test]
    fn batches_are_grouped_by_model_and_key_in_deadline_order() {
        let now = Utc::now();
        let key_a = Uuid::new_v4();
        let key_b = Uuid::new_v4();
        let batch = |id: &str, model: &str, key: Uuid, hours: i64| {
            Arc::new(RunnableBatch {
                model: model.into(),
                key_id: key,
                ..batch_due(id, now + chrono::Duration::hours(hours))
            })
        };
        let grouped = by_owner(vec![
            batch("b1", "m", key_a, 1),
            batch("b2", "m", key_b, 2),
            batch("b3", "m", key_a, 3),
            batch("b4", "n", key_a, 4),
        ]);
        let ids: Vec<(Owner, Vec<&str>)> = grouped
            .iter()
            .map(|(o, bs)| (o.clone(), bs.iter().map(|b| b.id.as_str()).collect()))
            .collect();
        assert_eq!(
            ids,
            vec![
                (("m".to_string(), key_a), vec!["b1", "b3"]),
                (("m".to_string(), key_b), vec!["b2"]),
                (("n".to_string(), key_a), vec!["b4"]),
            ]
        );
    }

    /// One output line, parsed.
    fn output_line(batch_id: &str, row: &OutputRow, answer: Option<&[u8]>) -> serde_json::Value {
        let mut out = Vec::new();
        write_output_line(&mut out, batch_id, row, answer);
        assert_eq!(out.iter().filter(|b| **b == b'\n').count(), 1, "one line");
        serde_json::from_slice(&out).unwrap()
    }

    fn answered(line: i32, bytes: i32) -> OutputRow {
        OutputRow {
            line,
            custom_id: format!("c{line}"),
            status: "succeeded".into(),
            response_status: Some(200),
            response_bytes: Some(bytes),
            attempts: 1,
            error: None,
            request_id: Some(Uuid::nil()),
            response_headers: None,
        }
    }

    /// An answer goes into its line as stored. A body re-written the old way
    /// (parsed, keys sorted) reads the same where the backend already wrote
    /// it compact with sorted keys; otherwise the stored bytes are kept, and
    /// an answer with line breaks, or one that is not JSON, is handled as
    /// before so the line stays one line.
    #[test]
    fn answers_go_into_their_lines_as_stored() {
        let row = answered(7, 0);
        let line = |answer: &[u8]| {
            let mut out = Vec::new();
            write_output_line(&mut out, "batch_x", &row, Some(answer));
            String::from_utf8(out).unwrap()
        };
        let old = |body: &str| {
            format!(
                "{}\n",
                serde_json::json!({
                    "custom_id": "c7",
                    "error": null,
                    "id": "batch_req_x_7",
                    "response": {
                        "body": serde_json::from_str::<serde_json::Value>(body).unwrap(),
                        "request_id": Uuid::nil().to_string(),
                        "status_code": 200,
                    },
                })
            )
        };
        let sorted =
            r#"{"data":[{"embedding":[0.25,-1.5],"index":0}],"model":"e5","object":"list"}"#;
        assert_eq!(line(sorted.as_bytes()), old(sorted));

        let backend = r#"{"object":"list","data":[{"index":0,"embedding":[1e-7,0.1]}]}"#;
        assert!(
            line(backend.as_bytes()).contains(backend),
            "the stored bytes"
        );

        let pretty = "{\n  \"b\": 1,\n  \"a\": 2\n}";
        assert_eq!(
            line(pretty.as_bytes()),
            old(pretty),
            "re-written onto one line"
        );

        let v: serde_json::Value = serde_json::from_str(&line(b"not json\n")).unwrap();
        assert_eq!(v["response"]["body"], "not json\n");
    }

    /// A page stops at its byte budget as well as at its line count, and
    /// always holds at least one line.
    #[test]
    fn a_page_of_large_answers_stops_at_its_bytes() {
        let ten_mb = 10 << 20;
        let rows: Vec<OutputRow> = (1..=5).map(|l| answered(l, ten_mb)).collect();
        assert_eq!(rows_within(&rows, OUTPUT_PAGE_BYTES), 1);
        let rows: Vec<OutputRow> = (1..=40).map(|l| answered(l, 1 << 20)).collect();
        assert_eq!(rows_within(&rows, OUTPUT_PAGE_BYTES), 8);
        let rows: Vec<OutputRow> = (1..=500).map(|l| answered(l, 2_000)).collect();
        assert_eq!(rows_within(&rows, OUTPUT_PAGE_BYTES), 500);
        let failed = OutputRow {
            response_bytes: None,
            ..answered(1, 0)
        };
        assert_eq!(rows_within(&[failed.clone(), failed], OUTPUT_PAGE_BYTES), 2);
    }

    fn batch_due(id: &str, deadline_at: DateTime<Utc>) -> RunnableBatch {
        RunnableBatch {
            id: id.into(),
            key_id: Uuid::nil(),
            model: "m".into(),
            endpoint: "/v1/chat/completions".into(),
            input_file_id: "file_in".into(),
            deadline_at,
        }
    }

    /// Metadata is bounded the way OpenAI bounds it, so what a caller stores
    /// with a batch stays small. A value that is not a string counts by its
    /// JSON text.
    #[test]
    fn metadata_is_bounded() {
        use serde_json::json;
        let stored = |v: serde_json::Value| batch_metadata(Some(&v));
        assert_eq!(batch_metadata(None), Ok(None));
        assert_eq!(stored(json!(null)), Ok(None));
        let fine = json!({ "k".repeat(64): "é".repeat(512), "run": 7, "on": true });
        assert_eq!(stored(fine.clone()), Ok(Some(fine.to_string())));
        for (bad, why) in [
            (json!("text"), "at most 16 keys"),
            (
                (0..17)
                    .map(|i| (i.to_string(), json!(1)))
                    .collect::<serde_json::Map<_, _>>()
                    .into(),
                "at most 16 keys",
            ),
            (json!({ "k".repeat(65): "v" }), "at most 64 characters"),
            (json!({ "k": "v".repeat(513) }), "over 512 characters"),
            (json!({ "k": ["v".repeat(510)] }), "over 512 characters"),
        ] {
            let said = stored(bad).unwrap_err();
            assert!(said.contains(why), "{said}");
        }
        // At its limits, and escaped the longest way, it fits the body.
        let largest = METADATA_KEYS * (METADATA_KEY_CHARS + METADATA_VALUE_CHARS) * 12;
        assert!(largest + 64 * 1024 < CREATE_BODY_MAX);
    }

    /// An owner found to have nothing more to claim is not asked for again
    /// until the next tick; a panic in an item's task is told apart from its
    /// end.
    #[tokio::test]
    async fn a_dry_owner_waits_for_the_tick_and_a_panic_is_caught() {
        let mut runnable = Runnable::default();
        runnable.dry.insert(("m".into(), Uuid::nil()));
        runnable.expire();
        assert!(runnable.dry.is_empty());
        assert!(!ended_in_panic(async {}).await);
        assert!(ended_in_panic(async { panic!("expected by this test") }).await);
    }

    /// The runnable batches are read on the tick and reused on the wakes an
    /// item finishing causes, without a batch whose deadline has passed.
    #[tokio::test]
    async fn the_runner_reads_its_batches_once_a_tick() {
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let later = Utc::now() + chrono::Duration::hours(1);
        let earlier = Utc::now() - chrono::Duration::seconds(1);
        let read = || async {
            reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(vec![
                batch_due("batch_a", later),
                batch_due("batch_b", earlier),
            ])
        };
        let mut runnable = Runnable::default();
        for _ in 0..3 {
            let got = runnable.get(read).await.unwrap();
            assert_eq!(
                got.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(),
                ["batch_a"]
            );
        }
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);
        runnable.expire();
        runnable.get(read).await.unwrap();
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn output_lines_follow_the_openai_shape() {
        let ok = OutputRow {
            line: 3,
            custom_id: "a".into(),
            status: "succeeded".into(),
            response_status: Some(200),
            response_bytes: Some(19),
            attempts: 1,
            error: None,
            request_id: None,
            response_headers: None,
        };
        let v = output_line("batch_abc", &ok, Some(br#"{"id":"chatcmpl-1"}"#));
        assert_eq!(v["id"], "batch_req_abc_3");
        assert_eq!(v["custom_id"], "a");
        assert_eq!(v["response"]["status_code"], 200);
        assert_eq!(v["response"]["body"]["id"], "chatcmpl-1");
        assert!(v["error"].is_null());

        let expired = OutputRow {
            line: 4,
            custom_id: "b".into(),
            status: "expired".into(),
            response_status: None,
            response_bytes: None,
            attempts: 1,
            error: Some(r#"{"code":"batch_expired","message":"late"}"#.into()),
            request_id: None,
            response_headers: None,
        };
        let v = output_line("batch_abc", &expired, None);
        assert!(v["response"].is_null());
        assert_eq!(v["error"]["code"], "batch_expired");
    }

    fn header_map(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(k, v)| {
                (
                    header::HeaderName::from_static(k),
                    header::HeaderValue::from_static(v),
                )
            })
            .collect()
    }

    #[test]
    fn an_answer_keeps_only_the_headers_that_say_how_it_was_served() {
        let h = header_map(&[
            ("x-obleth-reasoning-effort", "low"),
            ("x-obleth-reasoning-effort-requested", "none"),
            ("x-obleth-redirected-from", "old-model"),
            ("x-obleth-request-id", "r1"),
            ("x-obleth-model-status", "retired"),
            ("content-type", "application/json"),
        ]);
        let kept: serde_json::Value = serde_json::from_str(&recorded_headers(&h).unwrap()).unwrap();
        assert_eq!(
            kept,
            serde_json::json!({
                "x-obleth-reasoning-effort": "low",
                "x-obleth-reasoning-effort-requested": "none",
                "x-obleth-redirected-from": "old-model",
            })
        );
        assert_eq!(
            recorded_headers(&header_map(&[("x-obleth-request-id", "r1")])),
            None,
            "nothing to keep: no object at all"
        );
    }

    #[test]
    fn an_output_line_carries_its_answers_headers_or_none() {
        let mut row = answered(0, 2);
        row.response_headers = Some(r#"{"x-obleth-reasoning-effort": "high"}"#.into());
        let v = output_line("batch_abc", &row, Some(b"{}"));
        assert_eq!(
            v["response"]["headers"],
            serde_json::json!({ "x-obleth-reasoning-effort": "high" })
        );
        assert_eq!(v["response"]["status_code"], 200);

        // Given none, the line is the OpenAI line as before.
        let v = output_line("batch_abc", &answered(1, 2), Some(b"{}"));
        assert!(v["response"].get("headers").is_none(), "{v}");

        // A failed answer keeps them too.
        let failed = OutputRow {
            status: "failed".into(),
            response_status: Some(404),
            error: Some(r#"{"code":"404","message":"request failed"}"#.into()),
            response_headers: Some(r#"{"x-obleth-redirected-from": "old-model"}"#.into()),
            ..answered(2, 2)
        };
        let v = output_line("batch_abc", &failed, Some(b"{}"));
        assert_eq!(
            v["response"]["headers"]["x-obleth-redirected-from"],
            "old-model"
        );
    }
}
