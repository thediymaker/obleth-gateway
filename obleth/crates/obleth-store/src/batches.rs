//! Batches: uploaded files, batch records, and one row per request line.
//!
//! The data plane writes files and batches when a caller creates them, and
//! the batch runner (in every gateway replica) claims items with a lease,
//! finishes them with the upstream's answer, and moves batches through their
//! statuses. Every read on behalf of a caller takes a [`JobOwner`], so another
//! owner's file or batch reads exactly like a missing one.
//!
//! Only state is kept here; the bytes are in the gateway's object store. An
//! uploaded file is a row (its content is chunk objects), an item is its
//! place in the input file (`input_offset`, `input_length`), and an answer is
//! its size (`response_bytes`) and the run that got it. Output and error files have no content of
//! their own: their rows point at a batch, and they are read from the batch's
//! items, in line order, when downloaded.
//!
//! Deleting is two-step, objects before rows: the `claim_*` reads hand a
//! replica the files and batches that are due, and the `delete_*_row` calls
//! remove the rows once their objects are gone.

use chrono::{DateTime, Utc};
use sqlx::Row;
use uuid::Uuid;

use crate::{JobOwner, Result, Store};

/// Purpose of an uploaded input file.
pub const PURPOSE_BATCH: &str = "batch";
/// Purpose of a batch's output file.
pub const PURPOSE_BATCH_OUTPUT: &str = "batch_output";
/// Purpose of a batch's error file.
pub const PURPOSE_BATCH_ERROR: &str = "batch_error";

/// Statuses a batch is still working in.
const ACTIVE: &str = "('validating', 'in_progress', 'finalizing', 'cancelling')";

/// One file: an uploaded input file, or a batch's output or error file.
#[derive(Debug, Clone, PartialEq)]
pub struct BatchFile {
    pub id: String,
    pub tenant_id: Uuid,
    pub key_id: Uuid,
    pub purpose: String,
    pub filename: String,
    pub bytes: i64,
    /// For output and error files, the batch whose items they are read from.
    pub batch_id: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// A file to record.
#[derive(Debug, Clone)]
pub struct NewBatchFile<'a> {
    pub id: &'a str,
    pub tenant_id: Uuid,
    pub key_id: Uuid,
    pub purpose: &'a str,
    pub filename: &'a str,
    pub bytes: i64,
    pub batch_id: Option<&'a str>,
}

/// A batch being created: the batch row and its items go in one
/// transaction, so a batch is visible only once every item is stored.
pub struct BatchWriter {
    tx: sqlx::Transaction<'static, sqlx::Postgres>,
    id: String,
    tenant_id: Uuid,
    key_id: Uuid,
    input_file_id: String,
    total: i32,
}

impl BatchWriter {
    /// Store a run of items.
    pub async fn add_items(&mut self, items: &[NewBatchItem]) -> Result<()> {
        for chunk in items.chunks(ITEM_CHUNK) {
            let lines: Vec<i32> = chunk.iter().map(|i| i.line).collect();
            let ids: Vec<&str> = chunk.iter().map(|i| i.custom_id.as_str()).collect();
            let offsets: Vec<i64> = chunk.iter().map(|i| i.input_offset).collect();
            let lengths: Vec<i32> = chunk.iter().map(|i| i.input_length).collect();
            sqlx::query(
                "insert into batch_items (batch_id, line, custom_id, input_offset, input_length)
                 select $1, * from unnest($2::int[], $3::text[], $4::bigint[], $5::int[])",
            )
            .bind(&self.id)
            .bind(&lines)
            .bind(&ids)
            .bind(&offsets)
            .bind(&lengths)
            .execute(&mut *self.tx)
            .await?;
            self.total += chunk.len() as i32;
        }
        Ok(())
    }

    /// Commit the batch, `in_progress`, with its item count: unless its
    /// input file is being deleted, or its key would then have more than
    /// `max_requests` across its batches (0 sets no limit), when nothing of it
    /// is kept.
    ///
    /// Both are checked here, after the items are in, so that what they lock
    /// (the file's row, the key's count) is held only until the commit.
    pub async fn finish(mut self, max_requests: i64) -> Result<Created> {
        // Taken again: reading a large file may have outlasted
        // `INPUT_GRACE_SECS`. A delete waits for this row, and then finds the
        // batch.
        if !use_input_file(&mut *self.tx, &self.input_file_id).await? {
            return Ok(Created::InputGone);
        }
        if max_requests > 0 {
            // One create of a key at a time from here, so each counts the
            // lines of those before it.
            sqlx::query("select pg_advisory_xact_lock($1, hashtext($2::text))")
                .bind(crate::BATCH_LINES_LOCK_CLASS)
                .bind(self.key_id)
                .execute(&mut *self.tx)
                .await?;
            let stored = stored_lines(&mut *self.tx, self.tenant_id, self.key_id).await?;
            if stored + i64::from(self.total) > max_requests {
                return Ok(Created::TooManyLines { stored });
            }
        }
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "update batches set total = $2 where id = $1 returning {BATCH_COLUMNS}"
        )))
        .bind(&self.id)
        .bind(self.total)
        .fetch_one(&mut *self.tx)
        .await?;
        self.tx.commit().await?;
        Ok(Created::Batch(Box::new(row_to_batch(&row)?)))
    }
}

/// How creating a batch ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Created {
    Batch(Box<BatchRecord>),
    /// The input file is gone, or is being deleted.
    InputGone,
    /// The key's batches hold `stored` lines, and with this one would hold
    /// more than it may store.
    TooManyLines {
        stored: i64,
    },
}

/// How retrying a batch's failed requests ended ([`Store::retry_batch`]).
#[derive(Debug, Clone, PartialEq)]
pub enum Retried {
    /// The batch is in progress: this many went back in its queue.
    Requeued(Box<BatchRecord>, u64),
    /// The batch had ended: they run as this new batch.
    New(Box<BatchRecord>),
    /// The batch is on its way to ending.
    Stopping,
    /// The batch ended without a request that failed or expired.
    NothingFailed,
    /// They were retried before, as the batch with this id.
    Already(String),
    /// The batch's input file is gone, or is being deleted.
    InputGone,
    /// See [`Created::TooManyLines`].
    TooManyLines { stored: i64 },
}

/// A new batch's id.
pub fn new_batch_id() -> String {
    format!("batch_{}", Uuid::new_v4().simple())
}

/// Lines stored for a key: those of its batches not deleted yet, whatever
/// became of them. The tenant is passed so the sum reads `batches_owner_idx`.
async fn stored_lines(db: impl sqlx::PgExecutor<'_>, tenant_id: Uuid, key_id: Uuid) -> Result<i64> {
    let stored = sqlx::query_scalar(
        "select coalesce(sum(total), 0)::bigint from batches
         where tenant_id = $1 and key_id = $2",
    )
    .bind(tenant_id)
    .bind(key_id)
    .fetch_one(db)
    .await?;
    Ok(stored)
}

/// Note that a batch is being created from input file `id`, which keeps it
/// from the cleanup for [`INPUT_GRACE_SECS`]. False when the file is gone or
/// being deleted: some of its content may be missing already, even if the
/// replica deleting it has given up.
async fn use_input_file(db: impl sqlx::PgExecutor<'_>, id: &str) -> Result<bool> {
    let done = sqlx::query(
        "update batch_files set last_used_at = now()
         where id = $1 and not uploading and cleanup_at is null",
    )
    .bind(id)
    .execute(db)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// One batch.
#[derive(Debug, Clone, PartialEq)]
pub struct BatchRecord {
    pub id: String,
    pub tenant_id: Uuid,
    pub key_id: Uuid,
    pub model: String,
    pub endpoint: String,
    pub input_file_id: String,
    pub output_file_id: Option<String>,
    pub error_file_id: Option<String>,
    pub completion_window: String,
    pub deadline_at: DateTime<Utc>,
    pub status: String,
    pub total: i32,
    pub completed: i32,
    pub failed: i32,
    /// When a request of the batch last finished.
    pub last_progress_at: Option<DateTime<Utc>>,
    /// JSON text.
    pub metadata: Option<String>,
    /// JSON text: the OpenAI `errors` object's `data` list.
    pub errors: Option<String>,
    pub created_at: DateTime<Utc>,
    pub in_progress_at: Option<DateTime<Utc>>,
    pub finalizing_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub failed_at: Option<DateTime<Utc>>,
    pub expired_at: Option<DateTime<Utc>>,
    pub cancelling_at: Option<DateTime<Utc>>,
    pub cancelled_at: Option<DateTime<Utc>>,
    /// The batch whose failed requests this one runs again.
    pub retry_of: Option<String>,
    /// The batch that runs this one's failed requests again.
    pub retried_as: Option<String>,
}

/// How long a batch with requests left goes without one finishing before it
/// reads as waiting for capacity, when its model is full.
pub const BATCH_WAITING_AFTER_SECS: i64 = 120;

impl BatchRecord {
    /// Whether the batch is in progress with requests left and has gone
    /// [`BATCH_WAITING_AFTER_SECS`] without one finishing, while its model is
    /// full (`model_full`: background requests wait for a slot of it). With
    /// room on the model, a batch nothing of which has finished lately is
    /// running long requests, not waiting.
    pub fn waiting_for_capacity(&self, now: DateTime<Utc>, model_full: bool) -> bool {
        if !model_full || self.status != "in_progress" || self.completed + self.failed >= self.total
        {
            return false;
        }
        match self.last_progress_at.or(self.in_progress_at) {
            Some(since) => (now - since).num_seconds() >= BATCH_WAITING_AFTER_SECS,
            None => false,
        }
    }

    /// When the batch reached its final status, if it has.
    pub fn finished_at(&self) -> Option<DateTime<Utc>> {
        self.completed_at
            .or(self.failed_at)
            .or(self.expired_at)
            .or(self.cancelled_at)
    }
}

/// A batch to record.
#[derive(Debug, Clone)]
pub struct NewBatch<'a> {
    pub id: &'a str,
    pub tenant_id: Uuid,
    pub key_id: Uuid,
    pub model: &'a str,
    pub endpoint: &'a str,
    pub input_file_id: &'a str,
    pub completion_window: &'a str,
    pub deadline_at: DateTime<Utc>,
    /// JSON text.
    pub metadata: Option<&'a str>,
}

/// One request line of a batch, as its place in the input file.
#[derive(Debug, Clone, PartialEq)]
pub struct NewBatchItem {
    pub line: i32,
    pub custom_id: String,
    /// Byte offset of the line in the input file.
    pub input_offset: i64,
    /// Length of the line, without its newline.
    pub input_length: i32,
}

/// An item the runner has claimed.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaimedItem {
    pub batch_id: String,
    pub line: i32,
    pub custom_id: String,
    pub input_offset: i64,
    pub input_length: i32,
    /// Including this one.
    pub attempts: i32,
    /// The earlier tries that count toward the limit on tries ([`Tried::Limited`]).
    pub limited_tries: i32,
    /// This run of the item, new with every claim: also the id of its request,
    /// and part of the name of the object its answer is stored in.
    pub run_id: Uuid,
    /// The run whose stored answer the item had before it was put back in the
    /// queue ([`Store::retry_failed_batch_items`]). Nothing names it any more,
    /// so its object is the claimer's to delete.
    pub dropped_run: Option<Uuid>,
}

/// How a try that did not finish its item counts.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Tried {
    /// Not at all: the request never reached an upstream.
    Unstarted,
    /// The platform failed it: the next try waits longer, and there may be any
    /// number of them.
    Platform,
    /// Toward the limit on tries as well.
    Limited,
}

/// A stored answer, as what names its object.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredAnswer {
    pub line: i32,
    pub attempts: i32,
    /// The run that stored it; `None` for one stored by a release that named
    /// answers by line and attempt.
    pub run_id: Option<Uuid>,
}

/// The run an item's answer is stored under. A release from before `run_id`
/// leaves the id of an earlier run where it was when it takes an item over
/// (during an upgrade), but not as the item's request.
const ANSWER_RUN: &str = "case when request_id = run_id then run_id end as answer_run";

/// One line of an output or error file.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputRow {
    pub line: i32,
    pub custom_id: String,
    pub status: String,
    pub response_status: Option<i32>,
    /// Size of the stored answer, when there is one.
    pub response_bytes: Option<i32>,
    /// The attempt that finished the item, and its run: what the answer's
    /// object is named by (see [`StoredAnswer`]).
    pub attempts: i32,
    pub run_id: Option<Uuid>,
    /// JSON text.
    pub error: Option<String>,
    pub request_id: Option<Uuid>,
    /// The obleth headers the answer was given, as a JSON object (text).
    pub response_headers: Option<String>,
}

/// Which file of a batch to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchOutput {
    /// Succeeded items.
    Output,
    /// Failed, expired and cancelled items.
    Error,
}

/// Filters for [`Store::list_all_batches`].
#[derive(Debug, Clone, Default)]
pub struct AdminBatchFilter<'a> {
    /// One status, or `active` for every unfinished status.
    pub status: Option<&'a str>,
    pub tenant_id: Option<Uuid>,
    pub model: Option<&'a str>,
}

/// A batch with the names of its tenant and key.
#[derive(Debug, Clone, PartialEq)]
pub struct AdminBatchRow {
    pub batch: BatchRecord,
    pub tenant_name: Option<String>,
    pub key_name: Option<String>,
}

/// A batch that moved to a final status.
#[derive(Debug, Clone, PartialEq)]
pub struct FinishedBatch {
    pub id: String,
    pub status: String,
}

/// An uploaded input file that is due to be deleted (see
/// [`Store::claim_spent_batch_files`]).
#[derive(Debug, Clone, PartialEq)]
pub struct SpentFile {
    pub id: String,
    /// Bytes stored, so far for an abandoned upload.
    pub bytes: i64,
    /// An upload that never finished: one more object may exist past `bytes`.
    pub uploading: bool,
}

/// How long a replica's claim on a file or batch to delete lasts before
/// another may take it over.
const CLEANUP_CLAIM_SECS: f64 = 900.0;

/// How long after a batch was last being created from an input file the
/// cleanup leaves the file alone. Longer than reading and checking the largest
/// file takes: until the new batch is committed, nothing else shows that the
/// file is needed.
const INPUT_GRACE_SECS: f64 = 900.0;

/// Final statuses.
const FINAL: &str = "('completed', 'failed', 'expired', 'cancelled')";

const FILE_COLUMNS: &str = "id, tenant_id, key_id, purpose, filename, bytes, batch_id, created_at";

const BATCH_COLUMNS: &str = "id, tenant_id, key_id, model, endpoint, input_file_id,
    output_file_id, error_file_id, completion_window, deadline_at, status, total, completed,
    failed, last_progress_at, metadata::text as metadata, errors::text as errors, created_at, in_progress_at,
    finalizing_at, completed_at, failed_at, expired_at, cancelling_at, cancelled_at,
    retry_of, retried_as";

fn row_to_file(row: &sqlx::postgres::PgRow) -> Result<BatchFile> {
    Ok(BatchFile {
        id: row.try_get("id")?,
        tenant_id: row.try_get("tenant_id")?,
        key_id: row.try_get("key_id")?,
        purpose: row.try_get("purpose")?,
        filename: row.try_get("filename")?,
        bytes: row.try_get("bytes")?,
        batch_id: row.try_get("batch_id")?,
        created_at: row.try_get("created_at")?,
    })
}

fn row_to_batch(row: &sqlx::postgres::PgRow) -> Result<BatchRecord> {
    Ok(BatchRecord {
        id: row.try_get("id")?,
        tenant_id: row.try_get("tenant_id")?,
        key_id: row.try_get("key_id")?,
        model: row.try_get("model")?,
        endpoint: row.try_get("endpoint")?,
        input_file_id: row.try_get("input_file_id")?,
        output_file_id: row.try_get("output_file_id")?,
        error_file_id: row.try_get("error_file_id")?,
        completion_window: row.try_get("completion_window")?,
        deadline_at: row.try_get("deadline_at")?,
        status: row.try_get("status")?,
        total: row.try_get("total")?,
        completed: row.try_get("completed")?,
        failed: row.try_get("failed")?,
        last_progress_at: row.try_get("last_progress_at")?,
        metadata: row.try_get("metadata")?,
        errors: row.try_get("errors")?,
        created_at: row.try_get("created_at")?,
        in_progress_at: row.try_get("in_progress_at")?,
        finalizing_at: row.try_get("finalizing_at")?,
        completed_at: row.try_get("completed_at")?,
        failed_at: row.try_get("failed_at")?,
        expired_at: row.try_get("expired_at")?,
        cancelling_at: row.try_get("cancelling_at")?,
        cancelled_at: row.try_get("cancelled_at")?,
        retry_of: row.try_get("retry_of")?,
        retried_as: row.try_get("retried_as")?,
    })
}

/// `and tenant_id = $n [and key_id = $n+1]` for `owner`, with the binds it
/// needs appended by [`bind_owner`].
fn owner_clause(owner: JobOwner, first: usize) -> String {
    match owner.key_id {
        Some(_) => format!(" and tenant_id = ${first} and key_id = ${}", first + 1),
        None => format!(" and tenant_id = ${first}"),
    }
}

fn bind_owner<'q>(
    q: sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
    owner: JobOwner,
) -> sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments> {
    let q = q.bind(owner.tenant_id);
    match owner.key_id {
        Some(key) => q.bind(key),
        None => q,
    }
}

/// Rows per insert when copying a batch's lines into `batch_items`.
const ITEM_CHUNK: usize = 1000;

/// Claims the next pending items of a set of batches: the first of each batch
/// in the order given, then the second of each, and so on, each batch's in
/// line order. `batch_items_pending_line_idx` returns a batch's items in that
/// order, so only the rows considered are read. They are considered without a
/// lock, more of them than are wanted ([`CLAIM_SPARE`]), so that items another
/// runner is taking at the same moment are passed over and not waited on; the
/// lock then checks that each is still pending.
const CLAIM_ITEMS_SQL: &str = "with next as (
         select b.id as batch_id, b.place, due.line, due.nth
         from unnest($1::text[]) with ordinality as b(id, place)
         cross join lateral (
             select d.line, row_number() over (order by d.line) as nth
             from (select line from batch_items
                   where batch_id = b.id and status = 'pending' and next_attempt_at <= now()
                   order by line
                   limit $5) d) due
         order by due.nth, b.place
         limit $5),
     taken as (
         select i.batch_id, i.line,
                case when i.response_bytes is not null and i.request_id = i.run_id
                     then i.run_id end as dropped_run
         from next n
         join batch_items i on i.batch_id = n.batch_id and i.line = n.line
         where i.status = 'pending' and i.next_attempt_at <= now()
         order by n.nth, n.place
         limit $3
         for update of i skip locked)
     update batch_items i
     set status = 'running', lease_owner = $2,
         lease_until = now() + make_interval(secs => $4),
         attempts = i.attempts + 1, run_id = gen_random_uuid(),
         request_id = null, response_bytes = null
     from taken t
     where i.batch_id = t.batch_id and i.line = t.line
     returning i.batch_id, i.line, i.custom_id, i.input_offset, i.input_length,
               i.attempts, i.limited_tries, i.run_id, t.dropped_run";

/// Starts a claim's transaction, and ends a claim that runs for longer. Lines
/// waiting out a retry delay are read and passed over, so a claim can find
/// a great many of them in its way. See [`COUNT_BEGIN`] for `jit`.
const CLAIM_BEGIN: &str = "begin; set local statement_timeout = '2s'; set local jit = off";

/// Starts a recount's transaction. Postgres expects both statements to read
/// far more than they do, and compiling them for it takes many times as long
/// as running them.
const COUNT_BEGIN: &str = "begin; set local jit = off";

/// How many items a claim considers for each one it is asked for.
const CLAIM_SPARE: i64 = 4;

/// Batches of one owner (a key and a model) the runner works on at a time,
/// those with the earliest deadlines; the owner's later ones wait their turn.
/// It keeps the runner's list and its claims the same size however many
/// batches a key creates.
const RUNNABLE_PER_OWNER: i64 = 1000;

/// What the runner needs to know of a batch. Not the whole record: every
/// replica reads all of these once a second, and a record carries what the
/// caller stored with it (`metadata`).
#[derive(Debug, Clone, PartialEq)]
pub struct RunnableBatch {
    pub id: String,
    pub key_id: Uuid,
    pub model: String,
    pub endpoint: String,
    pub input_file_id: String,
    pub deadline_at: DateTime<Utc>,
}

impl Store {
    // ---- files ------------------------------------------------------------

    /// Record an upload that is starting. The file stays hidden from every
    /// read until [`Store::finish_batch_file`]; `file.bytes` is ignored.
    pub async fn begin_batch_file(&self, file: &NewBatchFile<'_>) -> Result<()> {
        sqlx::query(
            "insert into batch_files (id, tenant_id, key_id, purpose, filename, bytes, batch_id,
                                      uploading)
             values ($1, $2, $3, $4, $5, 0, $6, true)",
        )
        .bind(file.id)
        .bind(file.tenant_id)
        .bind(file.key_id)
        .bind(file.purpose)
        .bind(file.filename)
        .bind(file.batch_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Note how many bytes of an upload are stored, so that if it is
    /// abandoned its objects can still be found and deleted.
    pub async fn note_batch_file_progress(&self, id: &str, bytes: i64) -> Result<()> {
        sqlx::query("update batch_files set bytes = $2 where id = $1 and uploading")
            .bind(id)
            .bind(bytes)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Take an upload that failed for deletion, as the cleanup would take
    /// it. Returns the bytes it stored, or `None` if it is not an upload.
    pub async fn abandon_batch_file(&self, id: &str) -> Result<Option<i64>> {
        let row = sqlx::query(
            "update batch_files set cleanup_at = now() where id = $1 and uploading returning bytes",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|r| Ok(r.try_get("bytes")?)).transpose()
    }

    /// Finish an upload of `bytes`: the file becomes visible.
    pub async fn finish_batch_file(&self, id: &str, bytes: i64) -> Result<BatchFile> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "update batch_files set bytes = $2, uploading = false
             where id = $1 and uploading returning {FILE_COLUMNS}"
        )))
        .bind(id)
        .bind(bytes)
        .fetch_one(&self.pool)
        .await?;
        row_to_file(&row)
    }

    pub async fn get_batch_file(&self, id: &str, owner: JobOwner) -> Result<Option<BatchFile>> {
        let sql = format!(
            "select {FILE_COLUMNS} from batch_files where id = $1 and not uploading{}",
            owner_clause(owner, 2)
        );
        let row = bind_owner(
            sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(id),
            owner,
        )
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(row_to_file).transpose()
    }

    /// Files within `owner`, newest first, after the file `after` (by
    /// creation time), at most `limit`.
    pub async fn list_batch_files(
        &self,
        owner: JobOwner,
        purpose: Option<&str>,
        after: Option<&str>,
        limit: i64,
    ) -> Result<Vec<BatchFile>> {
        let mut sql = format!(
            "select {FILE_COLUMNS} from batch_files where not uploading{}",
            owner_clause(owner, 1)
        );
        let mut n = if owner.key_id.is_some() { 3 } else { 2 };
        if purpose.is_some() {
            sql.push_str(&format!(" and purpose = ${n}"));
            n += 1;
        }
        if after.is_some() {
            sql.push_str(&format!(
                " and (created_at, id) < (select created_at, id from batch_files where id = ${n})"
            ));
            n += 1;
        }
        sql.push_str(&format!(" order by created_at desc, id desc limit ${n}"));
        let mut q = bind_owner(sqlx::query(sqlx::AssertSqlSafe(sql.as_str())), owner);
        if let Some(p) = purpose {
            q = q.bind(p);
        }
        if let Some(a) = after {
            q = q.bind(a);
        }
        let rows = q.bind(limit.clamp(1, 10_000)).fetch_all(&self.pool).await?;
        rows.iter().map(row_to_file).collect()
    }

    /// Whether a batch may be created from input file `id`, and keep it from
    /// the cleanup while one is: false when it is being deleted.
    pub async fn use_batch_file(&self, id: &str) -> Result<bool> {
        use_input_file(&self.pool, id).await
    }

    /// Take input file `id` to delete it now, at its owner's word. False when
    /// a batch still working reads it. A batch being created from it at that
    /// moment is refused when it comes to commit.
    pub async fn claim_batch_file(&self, id: &str) -> Result<bool> {
        self.claim_file_unless(id, &format!("status in {ACTIVE}"))
            .await
    }

    /// Take input file `id` to delete it now that a batch made from it is
    /// gone. False while there is any other: one that ended may still have its
    /// failed requests retried.
    pub async fn claim_unused_batch_file(&self, id: &str) -> Result<bool> {
        self.claim_file_unless(id, "true").await
    }

    /// Take input file `id` to delete it, unless a batch made from it meets
    /// `keeps` (SQL).
    async fn claim_file_unless(&self, id: &str, keeps: &str) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        // A create commits holding this row, so once it is ours the next
        // statement sees every batch that will ever read the file.
        sqlx::query("select 1 from batch_files where id = $1 for update")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let done = sqlx::query(sqlx::AssertSqlSafe(format!(
            "update batch_files set cleanup_at = now()
             where id = $1
               and not exists (select 1 from batches
                               where input_file_id = $1 and {keeps})"
        )))
        .bind(id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected() > 0)
    }

    /// Delete a file's row once its objects are gone.
    pub async fn delete_batch_file_row(&self, id: &str) -> Result<bool> {
        let done = sqlx::query("delete from batch_files where id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    // ---- batches ----------------------------------------------------------

    /// Start a batch that passed validation (see [`BatchWriter`]). It
    /// starts `in_progress` once committed.
    pub async fn begin_batch(&self, batch: &NewBatch<'_>) -> Result<BatchWriter> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "insert into batches (id, tenant_id, key_id, model, endpoint, input_file_id,
                                  completion_window, deadline_at, status, total, metadata,
                                  in_progress_at)
             values ($1, $2, $3, $4, $5, $6, $7, $8, 'in_progress', 0, $9::jsonb, now())",
        )
        .bind(batch.id)
        .bind(batch.tenant_id)
        .bind(batch.key_id)
        .bind(batch.model)
        .bind(batch.endpoint)
        .bind(batch.input_file_id)
        .bind(batch.completion_window)
        .bind(batch.deadline_at)
        .bind(batch.metadata)
        .execute(&mut *tx)
        .await?;
        Ok(BatchWriter {
            tx,
            id: batch.id.to_string(),
            tenant_id: batch.tenant_id,
            key_id: batch.key_id,
            input_file_id: batch.input_file_id.to_string(),
            total: 0,
        })
    }

    /// Record a batch that passed validation with all of its items at once.
    pub async fn create_batch(
        &self,
        batch: &NewBatch<'_>,
        items: &[NewBatchItem],
    ) -> Result<Created> {
        let mut w = self.begin_batch(batch).await?;
        w.add_items(items).await?;
        w.finish(0).await
    }

    /// Record a batch whose input failed validation: status `failed`, with
    /// `errors` (JSON text, a list) saying why.
    pub async fn create_failed_batch(
        &self,
        batch: &NewBatch<'_>,
        errors: &str,
    ) -> Result<BatchRecord> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "insert into batches (id, tenant_id, key_id, model, endpoint, input_file_id,
                                  completion_window, deadline_at, status, metadata, errors,
                                  failed_at)
             values ($1, $2, $3, $4, $5, $6, $7, $8, 'failed', $9::jsonb, $10::jsonb, now())
             returning {BATCH_COLUMNS}"
        )))
        .bind(batch.id)
        .bind(batch.tenant_id)
        .bind(batch.key_id)
        .bind(batch.model)
        .bind(batch.endpoint)
        .bind(batch.input_file_id)
        .bind(batch.completion_window)
        .bind(batch.deadline_at)
        .bind(batch.metadata)
        .bind(errors)
        .fetch_one(&self.pool)
        .await?;
        row_to_batch(&row)
    }

    pub async fn get_batch(&self, id: &str, owner: JobOwner) -> Result<Option<BatchRecord>> {
        let sql = format!(
            "select {BATCH_COLUMNS} from batches where id = $1{}",
            owner_clause(owner, 2)
        );
        let row = bind_owner(
            sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(id),
            owner,
        )
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(row_to_batch).transpose()
    }

    /// Batches within `owner`, newest first, after the batch `after`, at most
    /// `limit`.
    pub async fn list_batches(
        &self,
        owner: JobOwner,
        after: Option<&str>,
        limit: i64,
    ) -> Result<Vec<BatchRecord>> {
        let mut sql = format!(
            "select {BATCH_COLUMNS} from batches where true{}",
            owner_clause(owner, 1)
        );
        let mut n = if owner.key_id.is_some() { 3 } else { 2 };
        if after.is_some() {
            sql.push_str(&format!(
                " and (created_at, id) < (select created_at, id from batches where id = ${n})"
            ));
            n += 1;
        }
        sql.push_str(&format!(" order by created_at desc, id desc limit ${n}"));
        let mut q = bind_owner(sqlx::query(sqlx::AssertSqlSafe(sql.as_str())), owner);
        if let Some(a) = after {
            q = q.bind(a);
        }
        let rows = q.bind(limit.clamp(1, 100)).fetch_all(&self.pool).await?;
        rows.iter().map(row_to_batch).collect()
    }

    /// How many batches a key has that are still working. The tenant is
    /// passed so the count reads `batches_owner_idx` (tenant, key, ...).
    pub async fn active_batch_count(&self, tenant_id: Uuid, key_id: Uuid) -> Result<i64> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select count(*) as n from batches
             where tenant_id = $1 and key_id = $2 and status in {ACTIVE}"
        )))
        .bind(tenant_id)
        .bind(key_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.try_get("n")?)
    }

    /// Request lines stored for a key, which are those of every batch of its
    /// not deleted yet: finished and cancelled ones keep theirs until then.
    pub async fn stored_batch_lines(&self, tenant_id: Uuid, key_id: Uuid) -> Result<i64> {
        stored_lines(&self.pool, tenant_id, key_id).await
    }

    /// A batch by id, whoever owns it (the admin API).
    pub async fn get_batch_any(&self, id: &str) -> Result<Option<BatchRecord>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select {BATCH_COLUMNS} from batches where id = $1"
        )))
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(row_to_batch).transpose()
    }

    /// Batches across every tenant, newest first, with their tenant and key
    /// names (the admin API). `status` filters to one status, or to the
    /// unfinished ones with `active`.
    pub async fn list_all_batches(
        &self,
        filter: &AdminBatchFilter<'_>,
        after: Option<&str>,
        limit: i64,
    ) -> Result<Vec<AdminBatchRow>> {
        let cols = BATCH_COLUMNS
            .split(',')
            .map(|c| {
                let c = c.trim();
                match c.split_once(" as ") {
                    Some((expr, alias)) => format!("b.{expr} as {alias}"),
                    None => format!("b.{c}"),
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        let mut sql = format!(
            "select {cols}, t.name as tenant_name, k.name as key_name
             from batches b
             left join tenants t on t.id = b.tenant_id
             left join api_keys k on k.id = b.key_id
             where true"
        );
        let mut n = 1;
        match filter.status {
            Some("active") => sql.push_str(
                " and b.status in ('validating', 'in_progress', 'finalizing', 'cancelling')",
            ),
            Some(_) => {
                sql.push_str(&format!(" and b.status = ${n}"));
                n += 1;
            }
            None => {}
        }
        if filter.tenant_id.is_some() {
            sql.push_str(&format!(" and b.tenant_id = ${n}"));
            n += 1;
        }
        if filter.model.is_some() {
            sql.push_str(&format!(" and b.model = ${n}"));
            n += 1;
        }
        if after.is_some() {
            sql.push_str(&format!(
                " and (b.created_at, b.id) < (select created_at, id from batches where id = ${n})"
            ));
            n += 1;
        }
        sql.push_str(&format!(
            " order by b.created_at desc, b.id desc limit ${n}"
        ));
        let mut q = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()));
        if let Some(s) = filter.status.filter(|s| *s != "active") {
            q = q.bind(s);
        }
        if let Some(t) = filter.tenant_id {
            q = q.bind(t);
        }
        if let Some(m) = filter.model {
            q = q.bind(m);
        }
        if let Some(a) = after {
            q = q.bind(a);
        }
        let rows = q.bind(limit.clamp(1, 200)).fetch_all(&self.pool).await?;
        rows.iter()
            .map(|r| {
                Ok(AdminBatchRow {
                    batch: row_to_batch(r)?,
                    tenant_name: r.try_get("tenant_name")?,
                    key_name: r.try_get("key_name")?,
                })
            })
            .collect()
    }

    /// Requests a runner holds right now, per batch, for the given batches
    /// (the admin API). A batch with none is left out.
    pub async fn running_batch_items(&self, ids: &[String]) -> Result<Vec<(String, i64)>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            "select batch_id, count(*) as n from batch_items
             where status = 'running' and batch_id = any($1)
             group by batch_id",
        )
        .bind(ids)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| Ok((r.try_get("batch_id")?, r.try_get("n")?)))
            .collect()
    }

    /// Batch counts by status across every tenant (the admin API).
    pub async fn batch_status_counts(&self) -> Result<Vec<(String, i64)>> {
        let rows = sqlx::query("select status, count(*) as n from batches group by status")
            .fetch_all(&self.pool)
            .await?;
        rows.iter()
            .map(|r| Ok((r.try_get("status")?, r.try_get("n")?)))
            .collect()
    }

    /// Cancel a batch within `owner`: an active batch moves to `cancelling`
    /// and its pending items to `cancelled`; requests already running finish
    /// and the runner then moves the batch to `cancelled`. A batch in a final
    /// status is returned unchanged. `None` when there is no such batch.
    pub async fn cancel_batch(&self, id: &str, owner: JobOwner) -> Result<Option<BatchRecord>> {
        let mut tx = self.pool.begin().await?;
        let sql = format!(
            "update batches set status = 'cancelling', cancelling_at = now()
             where id = $1 and status in ('validating', 'in_progress'){}
             returning id",
            owner_clause(owner, 2)
        );
        let moved = bind_owner(
            sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(id),
            owner,
        )
        .fetch_optional(&mut *tx)
        .await?;
        if moved.is_some() {
            sqlx::query(
                "update batch_items set status = 'cancelled', finished_at = now()
                 where batch_id = $1 and status = 'pending'",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        self.get_batch(id, owner).await
    }

    /// Put a batch's failed requests back in its queue, within `owner`, with
    /// their tries starting over. Only a batch in progress takes them back.
    /// Returns the batch and how many requests went back, or `None` when there
    /// is no such batch.
    ///
    /// A failed request that had an answer stored keeps its size and its run
    /// until it is claimed again, so that the object can still be deleted.
    async fn retry_failed_batch_items(
        &self,
        id: &str,
        owner: JobOwner,
    ) -> Result<Option<(BatchRecord, u64)>> {
        let mut tx = self.pool.begin().await?;
        let sql = format!(
            "select id from batches where id = $1 and status = 'in_progress'{} for update",
            owner_clause(owner, 2)
        );
        let running = bind_owner(
            sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(id),
            owner,
        )
        .fetch_optional(&mut *tx)
        .await?
        .is_some();
        let mut retried = 0;
        if running {
            retried = sqlx::query(
                "update batch_items
                 set status = 'pending', attempts = 0, limited_tries = 0,
                     next_attempt_at = now(),
                     finished_at = null, response_status = null, response_headers = null,
                     lease_owner = null, lease_until = null,
                     run_id = case when response_bytes is not null then run_id end
                 where batch_id = $1 and status = 'failed'",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            // The recount reads only batches with an item just finished.
            sqlx::query("update batches set failed = greatest(failed - $2, 0) where id = $1")
                .bind(id)
                .bind(retried as i32)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(self.get_batch(id, owner).await?.map(|b| (b, retried)))
    }

    /// Run a batch's failed requests again. A batch in progress takes them
    /// back in its queue. One that ended stays as it is, since its caller may
    /// have read its results already: the requests that failed or expired go in
    /// a new batch, `new_id`, which reads the same input file, has as long as
    /// the first one had, and counts toward `max_requests` as any new batch
    /// ([`BatchWriter::finish`]). That is done once: what fails again is the
    /// new batch's to retry. `None` when there is no such batch.
    pub async fn retry_batch(
        &self,
        id: &str,
        owner: JobOwner,
        new_id: &str,
        max_requests: i64,
    ) -> Result<Option<Retried>> {
        let Some((b, requeued)) = self.retry_failed_batch_items(id, owner).await? else {
            return Ok(None);
        };
        if b.status == "in_progress" {
            return Ok(Some(Retried::Requeued(Box::new(b), requeued)));
        }
        if b.finished_at().is_none() {
            return Ok(Some(Retried::Stopping));
        }
        let mut tx = self.pool.begin().await?;
        // Held to the end, so that two retries at once make one batch.
        let first: Option<Option<String>> =
            sqlx::query_scalar("select retried_as from batches where id = $1 for update")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        match first {
            None => return Ok(None),
            Some(Some(retry)) => return Ok(Some(Retried::Already(retry))),
            Some(None) => {}
        }
        sqlx::query(
            "insert into batches (id, tenant_id, key_id, model, endpoint, input_file_id,
                                  completion_window, deadline_at, status, total, metadata,
                                  in_progress_at, retry_of)
             select $2, tenant_id, key_id, model, endpoint, input_file_id, completion_window,
                    now() + (deadline_at - created_at), 'in_progress', 0, metadata, now(), id
             from batches where id = $1",
        )
        .bind(id)
        .bind(new_id)
        .execute(&mut *tx)
        .await?;
        let copied = sqlx::query(
            "insert into batch_items (batch_id, line, custom_id, input_offset, input_length)
             select $2, line, custom_id, input_offset, input_length from batch_items
             where batch_id = $1 and status in ('failed', 'expired')",
        )
        .bind(id)
        .bind(new_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if copied == 0 {
            return Ok(Some(Retried::NothingFailed));
        }
        sqlx::query("update batches set retried_as = $2 where id = $1")
            .bind(id)
            .bind(new_id)
            .execute(&mut *tx)
            .await?;
        let retry = BatchWriter {
            tx,
            id: new_id.to_string(),
            tenant_id: b.tenant_id,
            key_id: b.key_id,
            input_file_id: b.input_file_id,
            total: copied as i32,
        };
        Ok(Some(match retry.finish(max_requests).await? {
            Created::Batch(b) => Retried::New(b),
            Created::InputGone => Retried::InputGone,
            Created::TooManyLines { stored } => Retried::TooManyLines { stored },
        }))
    }

    /// The answers a batch stored.
    pub async fn batch_result_objects(&self, batch_id: &str) -> Result<Vec<StoredAnswer>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select line, attempts, {ANSWER_RUN} from batch_items
             where batch_id = $1 and response_bytes is not null order by line"
        )))
        .bind(batch_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(StoredAnswer {
                    line: r.try_get("line")?,
                    attempts: r.try_get("attempts")?,
                    run_id: r.try_get("answer_run")?,
                })
            })
            .collect()
    }

    /// Delete a batch's rows once its objects are gone: the batch, its items,
    /// and its output and error files' rows. Its input file is not touched.
    pub async fn delete_batch_rows(&self, id: &str) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let done = sqlx::query("delete from batches where id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("delete from batch_files where batch_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        // What it retried may be retried again.
        sqlx::query("update batches set retried_as = null where retried_as = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(done.rows_affected() > 0)
    }

    /// Take up to `limit` input files that are due to be deleted, for
    /// `CLEANUP_CLAIM_SECS`: those uploaded `retention_secs` ago or longer that
    /// no batch names (a batch keeps its input for as long as it is kept
    /// itself, so that its failed requests can be retried), those whose
    /// deletion was begun and not finished, and uploads abandoned for
    /// `stale_upload_secs`. A file a batch was being created from within
    /// `INPUT_GRACE_SECS` waits.
    pub async fn claim_spent_batch_files(
        &self,
        retention_secs: i64,
        stale_upload_secs: i64,
        limit: i64,
    ) -> Result<Vec<SpentFile>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "update batch_files f set cleanup_at = now()
             where f.id in (
                 select id from batch_files g
                 where g.purpose = 'batch'
                   and (g.cleanup_at is null
                        or g.cleanup_at < now() - make_interval(secs => $4))
                   and case when g.uploading
                            then g.created_at < now() - make_interval(secs => $2)
                            else (g.last_used_at is null
                                  or g.last_used_at < now() - make_interval(secs => $5))
                                 and (g.cleanup_at is not null
                                      or g.created_at < now() - make_interval(secs => $1))
                                 and not exists (select 1 from batches b
                                                 where b.input_file_id = g.id
                                                   and (g.cleanup_at is null
                                                        or b.status in {ACTIVE}))
                       end
                 order by g.created_at
                 limit $3
                 for update skip locked)
             returning f.id, f.bytes, f.uploading"
        )))
        .bind(retention_secs as f64)
        .bind(stale_upload_secs as f64)
        .bind(limit.max(0))
        .bind(CLEANUP_CLAIM_SECS)
        .bind(INPUT_GRACE_SECS)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(SpentFile {
                    id: r.try_get("id")?,
                    bytes: r.try_get("bytes")?,
                    uploading: r.try_get("uploading")?,
                })
            })
            .collect()
    }

    /// Take up to `limit` batches that have been over for `retention_secs`,
    /// for `CLEANUP_CLAIM_SECS`. Returns their ids.
    pub async fn claim_expired_batches(
        &self,
        retention_secs: i64,
        limit: i64,
    ) -> Result<Vec<String>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "update batches b set cleanup_at = now()
             where b.id in (
                 select id from batches c
                 where c.status in {FINAL}
                   and coalesce(c.completed_at, c.failed_at, c.expired_at, c.cancelled_at,
                                c.created_at) < now() - make_interval(secs => $1)
                   and (c.cleanup_at is null
                        or c.cleanup_at < now() - make_interval(secs => $3))
                 order by c.created_at
                 limit $2
                 for update skip locked)
             returning b.id"
        )))
        .bind(retention_secs as f64)
        .bind(limit.max(0))
        .bind(CLEANUP_CLAIM_SECS)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|r| Ok(r.try_get("id")?)).collect()
    }

    // ---- runner -----------------------------------------------------------

    /// Batches with work the runner may start: `in_progress`, before their
    /// deadline, earliest deadline first, at most [`RUNNABLE_PER_OWNER`] per
    /// key and model.
    pub async fn runnable_batches(&self) -> Result<Vec<RunnableBatch>> {
        let rows = sqlx::query(
            "select id, key_id, model, endpoint, input_file_id, deadline_at
             from (select id, key_id, model, endpoint, input_file_id, deadline_at, created_at,
                          row_number() over (partition by key_id, model
                                             order by deadline_at, created_at) as nth
                   from batches
                   where status = 'in_progress' and deadline_at > now()) b
             where nth <= $1
             order by deadline_at, created_at",
        )
        .bind(RUNNABLE_PER_OWNER)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(RunnableBatch {
                    id: r.try_get("id")?,
                    key_id: r.try_get("key_id")?,
                    model: r.try_get("model")?,
                    endpoint: r.try_get("endpoint")?,
                    input_file_id: r.try_get("input_file_id")?,
                    deadline_at: r.try_get("deadline_at")?,
                })
            })
            .collect()
    }

    /// Items of runnable batches that could start now and no runner has
    /// claimed, per batch model (the name the batch was created with). An
    /// item waiting out a retry delay is left out, and so is every item of
    /// `held`, the owners (model and key) whose requests are being refused
    /// for now.
    pub async fn ready_batch_items_by_model(
        &self,
        held: &[(String, Uuid)],
    ) -> Result<Vec<(String, i64)>> {
        let models: Vec<&str> = held.iter().map(|h| h.0.as_str()).collect();
        let keys: Vec<Uuid> = held.iter().map(|h| h.1).collect();
        let rows = sqlx::query(
            "select b.model, count(*) as n
             from batches b
             join batch_items i on i.batch_id = b.id
                 and i.status = 'pending' and i.next_attempt_at <= now()
             where b.status = 'in_progress' and b.deadline_at > now()
               and not exists (select 1 from unnest($1::text[], $2::uuid[]) as h(model, key_id)
                               where h.model = b.model and h.key_id = b.key_id)
             group by b.model",
        )
        .bind(&models)
        .bind(&keys)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| Ok((r.try_get("model")?, r.try_get("n")?)))
            .collect()
    }

    /// Claim up to `limit` pending items of `batch_ids` for `instance`,
    /// leased for `lease_secs`: one of each batch in the order given, then a
    /// second of each. Items another runner holds are skipped, never waited
    /// on. Returned by batch and line, each with a run id of its own. A claim
    /// that takes longer than [`CLAIM_BEGIN`] allows is ended, with an error
    /// and nothing claimed.
    pub async fn claim_batch_items(
        &self,
        batch_ids: &[&str],
        instance: &str,
        limit: i64,
        lease_secs: i64,
    ) -> Result<Vec<ClaimedItem>> {
        let mut tx = self.pool.begin_with(CLAIM_BEGIN).await?;
        let rows = sqlx::query(CLAIM_ITEMS_SQL)
            .bind(batch_ids)
            .bind(instance)
            .bind(limit.max(0))
            .bind(lease_secs as f64)
            .bind(limit.max(0) * CLAIM_SPARE)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        let mut items = rows
            .iter()
            .map(|r| {
                Ok(ClaimedItem {
                    batch_id: r.try_get("batch_id")?,
                    line: r.try_get("line")?,
                    custom_id: r.try_get("custom_id")?,
                    input_offset: r.try_get("input_offset")?,
                    input_length: r.try_get("input_length")?,
                    attempts: r.try_get("attempts")?,
                    limited_tries: r.try_get("limited_tries")?,
                    run_id: r.try_get("run_id")?,
                    dropped_run: r.try_get("dropped_run")?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        items.sort_by(|a, b| (&a.batch_id, a.line).cmp(&(&b.batch_id, b.line)));
        Ok(items)
    }

    /// Extend the leases of `runs` (batch, line and run id), which `instance`
    /// is still working on. An item it holds that is not among them has nobody
    /// to finish it, and returns to the queue when its lease lapses.
    pub async fn renew_batch_leases(
        &self,
        instance: &str,
        runs: &[(String, i32, Uuid)],
        lease_secs: i64,
    ) -> Result<u64> {
        if runs.is_empty() {
            return Ok(0);
        }
        let batches: Vec<&str> = runs.iter().map(|r| r.0.as_str()).collect();
        let lines: Vec<i32> = runs.iter().map(|r| r.1).collect();
        let ids: Vec<Uuid> = runs.iter().map(|r| r.2).collect();
        let done = sqlx::query(
            "update batch_items i set lease_until = now() + make_interval(secs => $2)
             from unnest($3::text[], $4::int[], $5::uuid[]) as r(batch_id, line, run_id)
             where i.batch_id = r.batch_id and i.line = r.line and i.run_id = r.run_id
               and i.lease_owner = $1 and i.status = 'running'",
        )
        .bind(instance)
        .bind(lease_secs as f64)
        .bind(&batches)
        .bind(&lines)
        .bind(&ids)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected())
    }

    /// Finish `item` with the upstream's successful answer, already stored
    /// (`response_bytes` long) under the item's run, and the obleth headers it
    /// was given (`response_headers`, a JSON object). Returns false when the
    /// item is no longer this run's (its lease lapsed and it went back in the
    /// queue, or it is finished already).
    ///
    /// Only the item's own row is written. The batch's counts are recomputed
    /// from its items by [`Store::advance_batches`]; updating them here would
    /// make every finishing request wait on the batch row's lock.
    pub async fn complete_batch_item(
        &self,
        item: &ClaimedItem,
        instance: &str,
        status_code: i32,
        response_bytes: i32,
        response_headers: Option<&str>,
    ) -> Result<bool> {
        let done = sqlx::query(
            "update batch_items
             set status = 'succeeded', response_status = $5, response_bytes = $6,
                 request_id = run_id, response_headers = $7::jsonb, error = null,
                 lease_owner = null, lease_until = null, finished_at = now()
             where batch_id = $1 and line = $2 and run_id = $3 and lease_owner = $4
               and status = 'running'",
        )
        .bind(&item.batch_id)
        .bind(item.line)
        .bind(item.run_id)
        .bind(instance)
        .bind(status_code)
        .bind(response_bytes)
        .bind(response_headers)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Finish `item` as failed, with `error` (JSON text) and, when the
    /// upstream answered, its status, the size of its body (already stored
    /// under the item's run) and the obleth headers it was given
    /// (`response_headers`, a JSON object). Returns false as
    /// [`Store::complete_batch_item`] does.
    pub async fn fail_batch_item(
        &self,
        item: &ClaimedItem,
        instance: &str,
        status_code: Option<i32>,
        response_bytes: Option<i32>,
        error: &str,
        response_headers: Option<&str>,
    ) -> Result<bool> {
        let done = sqlx::query(
            "update batch_items
             set status = 'failed', response_status = $5, response_bytes = $6,
                 error = $7::jsonb, request_id = run_id, response_headers = $8::jsonb,
                 lease_owner = null, lease_until = null, finished_at = now()
             where batch_id = $1 and line = $2 and run_id = $3 and lease_owner = $4
               and status = 'running'",
        )
        .bind(&item.batch_id)
        .bind(item.line)
        .bind(item.run_id)
        .bind(instance)
        .bind(status_code)
        .bind(response_bytes)
        .bind(error)
        .bind(response_headers)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// The run that holds an item or finished it: `None` when the item is
    /// waiting for its next one, or is gone.
    pub async fn batch_item_run(&self, batch_id: &str, line: i32) -> Result<Option<Uuid>> {
        let run: Option<Option<Uuid>> =
            sqlx::query_scalar("select run_id from batch_items where batch_id = $1 and line = $2")
                .bind(batch_id)
                .bind(line)
                .fetch_optional(&self.pool)
                .await?;
        Ok(run.flatten())
    }

    /// Put `item` back in the queue, to be tried again after `delay_secs`,
    /// noting why (JSON text) and counting the try as `tried` says. Returns
    /// false as [`Store::complete_batch_item`] does.
    pub async fn retry_batch_item(
        &self,
        item: &ClaimedItem,
        instance: &str,
        delay_secs: f64,
        error: &str,
        tried: Tried,
    ) -> Result<bool> {
        let done = sqlx::query(
            "update batch_items
             set status = 'pending', error = $6::jsonb,
                 attempts = case when $7 then greatest(attempts - 1, 0) else attempts end,
                 limited_tries = limited_tries + case when $8 then 1 else 0 end,
                 next_attempt_at = now() + make_interval(secs => $5),
                 lease_owner = null, lease_until = null, run_id = null
             where batch_id = $1 and line = $2 and run_id = $3 and lease_owner = $4
               and status = 'running'",
        )
        .bind(&item.batch_id)
        .bind(item.line)
        .bind(item.run_id)
        .bind(instance)
        .bind(delay_secs.max(0.0))
        .bind(error)
        .bind(tried == Tried::Unstarted)
        .bind(tried == Tried::Limited)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Hand back every item `instance` holds, at once and without counting the
    /// attempt: the runner is shutting down. Returns how many.
    pub async fn release_batch_leases(&self, instance: &str) -> Result<u64> {
        let done = sqlx::query(
            "update batch_items
             set status = 'pending', lease_owner = null, lease_until = null, run_id = null,
                 attempts = greatest(attempts - 1, 0), next_attempt_at = now()
             where lease_owner = $1 and status = 'running'",
        )
        .bind(instance)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected())
    }

    /// Return items whose lease lapsed (their runner died or stalled) to the
    /// queue, the lost try not counted: the gateway's fault, never the
    /// request's. Returns how many were swept.
    pub async fn sweep_batch_leases(&self) -> Result<u64> {
        let requeued = sqlx::query(
            "update batch_items
             set status = 'pending', lease_owner = null, lease_until = null, run_id = null,
                 attempts = greatest(attempts - 1, 0), next_attempt_at = now()
             where status = 'running' and lease_until < now()",
        )
        .execute(&self.pool)
        .await?;
        Ok(requeued.rows_affected())
    }

    /// Recompute the counts of active batches from their items: `completed` is
    /// succeeded items, `failed` is failed and expired ones. Only batches with
    /// an item finished since a minute before they were last counted are read:
    /// an item's `finished_at` is its transaction's start, so one that commits
    /// just after a recount can carry a slightly earlier time. `counted_at` is
    /// written even when the counts did not change, so that a batch with
    /// nothing more finishing is left alone a minute later. Returns how many
    /// batches were counted.
    ///
    /// Written so that Postgres reads no batch but those: the last finish as a
    /// `max` is one look into `batch_items_finished_idx` per batch (an
    /// `exists` reads the entry of every finished item), and the lateral count
    /// reads one batch's items (a join may read the whole table).
    pub async fn refresh_batch_counts(&self) -> Result<u64> {
        let mut tx = self.pool.begin_with(COUNT_BEGIN).await?;
        let done = sqlx::query(
            "update batches b set completed = c.ok, failed = c.bad, last_progress_at = c.last,
                                  counted_at = now()
             from batches a
             cross join lateral (
                 select count(*) filter (where i.status = 'succeeded')::int as ok,
                        count(*) filter (where i.status in ('failed', 'expired'))::int as bad,
                        max(i.finished_at) filter (where i.status in ('succeeded', 'failed')) as last
                 from batch_items i where i.batch_id = a.id) c
             where b.id = a.id and a.status in ('in_progress', 'cancelling')
               and (select max(f.finished_at) from batch_items f
                    where f.batch_id = a.id and f.finished_at is not null)
                   > coalesce(a.counted_at, '-infinity') - interval '1 minute'",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected())
    }

    /// Move batches on: expire pending items of batches past their deadline,
    /// refresh the counts of active batches, and give every active batch with
    /// nothing pending or running its final status, with its output and
    /// error files. `new_file_id` mints file ids. Returns the batches that
    /// reached a final status. One replica advances at a time: another that
    /// ticks meanwhile returns at once with nothing.
    pub async fn advance_batches(
        &self,
        new_file_id: &(dyn Fn() -> String + Send + Sync),
    ) -> Result<Vec<FinishedBatch>> {
        // Held until `turn` ends, committed or dropped.
        let mut turn = self.pool.begin().await?;
        let ours: bool = sqlx::query_scalar("select pg_try_advisory_xact_lock($1)")
            .bind(crate::BATCH_ADVANCE_LOCK_KEY)
            .fetch_one(&mut *turn)
            .await?;
        if !ours {
            return Ok(Vec::new());
        }
        // Expire the queue of every batch past its deadline.
        sqlx::query(
            "update batch_items i
             set status = 'expired', finished_at = now(),
                 error = jsonb_build_object('code', 'batch_expired',
                     'message', 'the batch reached its completion window before this request ran')
             from batches b
             where b.id = i.batch_id and b.status = 'in_progress' and b.deadline_at <= now()
               and i.status = 'pending'",
        )
        .execute(&self.pool)
        .await?;
        // A cancelled batch runs nothing more. Cancelling cancels what is
        // pending then, but an item running at that moment can come back to
        // pending later (a retry, or a lapsed lease), and would keep the
        // batch from ever finishing.
        sqlx::query(
            "update batch_items i set status = 'cancelled', finished_at = now()
             from batches b
             where b.id = i.batch_id and b.status = 'cancelling' and i.status = 'pending'",
        )
        .execute(&self.pool)
        .await?;
        self.refresh_batch_counts().await?;

        let candidates = sqlx::query(
            "select b.id from batches b
             where b.status in ('in_progress', 'cancelling')
               and not exists (select 1 from batch_items i
                               where i.batch_id = b.id and i.status in ('pending', 'running'))",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut finished = Vec::new();
        for row in candidates {
            let id: String = row.try_get("id")?;
            if let Some(done) = self.finish_batch(&id, new_file_id).await? {
                finished.push(done);
            }
        }
        turn.commit().await?;
        Ok(finished)
    }

    /// Give one batch its final status, unless another replica already did.
    async fn finish_batch(
        &self,
        id: &str,
        new_file_id: &(dyn Fn() -> String + Send + Sync),
    ) -> Result<Option<FinishedBatch>> {
        let mut tx = self.pool.begin().await?;
        let Some(row) = sqlx::query(
            "select tenant_id, key_id, status, deadline_at <= now() as past_deadline
             from batches where id = $1 and status in ('in_progress', 'cancelling')
             for update",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        let busy: bool = sqlx::query(
            "select exists (select 1 from batch_items
                            where batch_id = $1 and status in ('pending', 'running')) as busy",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?
        .try_get("busy")?;
        if busy {
            return Ok(None);
        }
        let tenant_id: Uuid = row.try_get("tenant_id")?;
        let key_id: Uuid = row.try_get("key_id")?;
        let status: String = row.try_get("status")?;
        let past_deadline: bool = row.try_get("past_deadline")?;
        let sizes = sqlx::query(
            "select
                 count(*) filter (where status = 'succeeded') as ok,
                 count(*) filter (where status <> 'succeeded') as bad,
                 count(*) filter (where status in ('failed', 'expired'))::int as failed,
                 coalesce(sum(response_bytes) filter (where status = 'succeeded'), 0)::bigint as ok_bytes,
                 coalesce(sum(coalesce(response_bytes, octet_length(error::text)))
                     filter (where status <> 'succeeded'), 0)::bigint as bad_bytes
             from batch_items where batch_id = $1",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        let ok: i64 = sizes.try_get("ok")?;
        let bad: i64 = sizes.try_get("bad")?;
        let mut output = None;
        let mut errors = None;
        for (count, bytes_col, purpose, slot) in [
            (ok, "ok_bytes", PURPOSE_BATCH_OUTPUT, &mut output),
            (bad, "bad_bytes", PURPOSE_BATCH_ERROR, &mut errors),
        ] {
            if count == 0 {
                continue;
            }
            let file_id = new_file_id();
            let bytes: i64 = sizes.try_get(bytes_col)?;
            let filename = if purpose == PURPOSE_BATCH_OUTPUT {
                format!("batch_{id}_output.jsonl")
            } else {
                format!("batch_{id}_error.jsonl")
            };
            sqlx::query(
                "insert into batch_files (id, tenant_id, key_id, purpose, filename, bytes, batch_id)
                 values ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(&file_id)
            .bind(tenant_id)
            .bind(key_id)
            .bind(purpose)
            .bind(&filename)
            .bind(bytes)
            .bind(id)
            .execute(&mut *tx)
            .await?;
            *slot = Some(file_id);
        }
        let final_status = match (status.as_str(), past_deadline) {
            ("cancelling", _) => "cancelled",
            (_, true) => "expired",
            _ => "completed",
        };
        let stamp = match final_status {
            "cancelled" => "cancelled_at",
            "expired" => "expired_at",
            _ => "completed_at",
        };
        let failed: i32 = sizes.try_get("failed")?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "update batches set status = $2, output_file_id = $3, error_file_id = $4,
                 completed = $5, failed = $6, finalizing_at = now(), {stamp} = now()
             where id = $1"
        )))
        .bind(id)
        .bind(final_status)
        .bind(&output)
        .bind(&errors)
        .bind(ok as i32)
        .bind(failed)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(FinishedBatch {
            id: id.to_string(),
            status: final_status.to_string(),
        }))
    }

    /// A page of a batch's output or error file: items after line
    /// `after_line`, in line order, at most `limit`.
    pub async fn batch_output_rows(
        &self,
        batch_id: &str,
        which: BatchOutput,
        after_line: i32,
        limit: i64,
    ) -> Result<Vec<OutputRow>> {
        let filter = match which {
            BatchOutput::Output => "status = 'succeeded'",
            BatchOutput::Error => "status in ('failed', 'expired', 'cancelled')",
        };
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select line, custom_id, status, response_status, attempts,
                    case when response_status is not null then response_bytes end as response_bytes,
                    {ANSWER_RUN}, error::text as error, request_id,
                    response_headers::text as response_headers
             from batch_items
             where batch_id = $1 and line > $2 and {filter}
             order by line limit $3"
        )))
        .bind(batch_id)
        .bind(after_line)
        .bind(limit.clamp(1, 10_000))
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(OutputRow {
                    line: r.try_get("line")?,
                    custom_id: r.try_get("custom_id")?,
                    status: r.try_get("status")?,
                    response_status: r.try_get("response_status")?,
                    response_bytes: r.try_get("response_bytes")?,
                    attempts: r.try_get("attempts")?,
                    run_id: r.try_get("answer_run")?,
                    error: r.try_get("error")?,
                    request_id: r.try_get("request_id")?,
                    response_headers: r.try_get("response_headers")?,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{serial, test_db_url};
    use std::collections::HashMap;

    fn uid(prefix: &str) -> String {
        format!("{prefix}_{}", Uuid::new_v4().simple())
    }

    /// Connects and migrates. Call it with `serial()` held: `migrate()` re-runs
    /// the schema's DDL, which deadlocks with another test's writes.
    async fn store() -> Option<Store> {
        let Some(url) = test_db_url() else {
            eprintln!("skipping: set OBLETH_TEST_DATABASE_URL to run");
            return None;
        };
        let store = Store::connect(&url).await.expect("connect");
        store.migrate().await.expect("migrate");
        Some(store)
    }

    async fn make_batch(
        store: &Store,
        owner: JobOwner,
        lines: usize,
        deadline: DateTime<Utc>,
    ) -> BatchRecord {
        make_batch_for(store, owner, "m", lines, deadline).await
    }

    async fn make_batch_for(
        store: &Store,
        owner: JobOwner,
        model: &str,
        lines: usize,
        deadline: DateTime<Utc>,
    ) -> BatchRecord {
        let id = uid("batch");
        let input = uid("file");
        let items: Vec<NewBatchItem> = (0..lines)
            .map(|i| NewBatchItem {
                line: i as i32,
                custom_id: format!("req-{i}"),
                input_offset: i as i64 * 10,
                input_length: 9,
            })
            .collect();
        upload(store, owner, &input, lines as i64 * 10).await;
        let made = store
            .create_batch(
                &NewBatch {
                    id: &id,
                    tenant_id: owner.tenant_id,
                    key_id: owner.key_id.unwrap(),
                    model,
                    endpoint: "/v1/chat/completions",
                    input_file_id: &input,
                    completion_window: "24h",
                    deadline_at: deadline,
                    metadata: Some(r#"{"project":"x"}"#),
                },
                &items,
            )
            .await
            .expect("create");
        batch(made)
    }

    /// The batch that was created.
    fn batch(made: Created) -> BatchRecord {
        match made {
            Created::Batch(b) => *b,
            other => panic!("no batch was created: {other:?}"),
        }
    }

    /// Have a file last used for a batch `secs` ago.
    async fn last_used(store: &Store, file: &str, secs: f64) {
        sqlx::query(
            "update batch_files set last_used_at = now() - make_interval(secs => $2) where id = $1",
        )
        .bind(file)
        .bind(secs)
        .execute(&store.pool)
        .await
        .unwrap();
    }

    /// Record an uploaded file of `bytes`, finished, for `owner`.
    async fn upload(store: &Store, owner: JobOwner, id: &str, bytes: i64) -> BatchFile {
        store
            .begin_batch_file(&NewBatchFile {
                id,
                tenant_id: owner.tenant_id,
                key_id: owner.key_id.unwrap(),
                purpose: PURPOSE_BATCH,
                filename: "in.jsonl",
                bytes: 0,
                batch_id: None,
            })
            .await
            .unwrap();
        store.finish_batch_file(id, bytes).await.unwrap()
    }

    /// Integration test; runs only when `OBLETH_TEST_DATABASE_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn files_are_scoped_to_their_owner_and_hidden_while_uploading() {
        let _g = serial().lock().await;
        let Some(store) = store().await else {
            return;
        };
        let owner = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let other = JobOwner::key(owner.tenant_id, Uuid::new_v4());
        let id = uid("file");
        store
            .begin_batch_file(&NewBatchFile {
                id: &id,
                tenant_id: owner.tenant_id,
                key_id: owner.key_id.unwrap(),
                purpose: PURPOSE_BATCH,
                filename: "in.jsonl",
                bytes: 0,
                batch_id: None,
            })
            .await
            .unwrap();
        store.note_batch_file_progress(&id, 4096).await.unwrap();
        // Still arriving: nobody sees it.
        assert!(store.get_batch_file(&id, owner).await.unwrap().is_none());
        assert!(store
            .list_batch_files(owner, None, None, 10)
            .await
            .unwrap()
            .is_empty());
        let file = store.finish_batch_file(&id, 5000).await.unwrap();
        assert_eq!(file.bytes, 5000);
        // Finishing twice is refused: the row is no longer an upload.
        assert!(store.finish_batch_file(&id, 1).await.is_err());
        assert!(store.get_batch_file(&id, owner).await.unwrap().is_some());
        assert!(store.get_batch_file(&id, other).await.unwrap().is_none());
        // The tenant scope sees every key's files.
        assert!(store
            .get_batch_file(&id, JobOwner::tenant(owner.tenant_id))
            .await
            .unwrap()
            .is_some());
        upload(&store, owner, &uid("file"), 10).await;
        assert_eq!(
            store
                .list_batch_files(owner, Some(PURPOSE_BATCH), None, 10)
                .await
                .unwrap()
                .len(),
            2
        );
        assert!(store.delete_batch_file_row(&id).await.unwrap());
        assert!(store.get_batch_file(&id, owner).await.unwrap().is_none());
        // A failed upload hands back how far it got, once; a finished file
        // is not an upload.
        let failed = uid("file");
        store
            .begin_batch_file(&NewBatchFile {
                id: &failed,
                tenant_id: owner.tenant_id,
                key_id: owner.key_id.unwrap(),
                purpose: PURPOSE_BATCH,
                filename: "x.jsonl",
                bytes: 0,
                batch_id: None,
            })
            .await
            .unwrap();
        store.note_batch_file_progress(&failed, 123).await.unwrap();
        assert_eq!(store.abandon_batch_file(&failed).await.unwrap(), Some(123));
        let finished = upload(&store, owner, &uid("file"), 1).await;
        assert_eq!(store.abandon_batch_file(&finished.id).await.unwrap(), None);
        store.delete_batch_file_row(&failed).await.unwrap();
    }

    /// Integration test; runs only when `OBLETH_TEST_DATABASE_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_claim_reads_pending_items_in_line_order_from_the_index() {
        let _g = serial().lock().await;
        let Some(store) = store().await else {
            return;
        };
        let owner = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let batch = make_batch(
            &store,
            owner,
            50_000,
            Utc::now() + chrono::Duration::hours(1),
        )
        .await;
        sqlx::query("analyze batch_items")
            .execute(&store.pool)
            .await
            .unwrap();
        let plan: Vec<String> =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("explain {CLAIM_ITEMS_SQL}")))
                .bind([&batch.id])
                .bind("gw-a")
                .bind(64_i64)
                .bind(60.0_f64)
                .bind(64 * CLAIM_SPARE)
                .fetch_all(&store.pool)
                .await
                .unwrap();
        let plan = plan.join("\n");
        assert!(plan.contains("batch_items_pending_line_idx"), "{plan}");
        assert!(!plan.contains("Seq Scan on batch_items"), "{plan}");
        let claimed = store
            .claim_batch_items(&[&batch.id], "gw-a", 64, 60)
            .await
            .unwrap();
        assert_eq!(claimed.first().map(|i| i.line), Some(0));
        assert_eq!(claimed.len(), 64);
        sqlx::query("delete from batches where id = $1")
            .bind(&batch.id)
            .execute(&store.pool)
            .await
            .unwrap();
    }

    /// Integration test; runs only when `OBLETH_TEST_DATABASE_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn one_replica_advances_batches_at_a_time() {
        let _g = serial().lock().await;
        let Some(store) = store().await else {
            return;
        };
        let owner = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let batch = make_batch(&store, owner, 1, Utc::now() + chrono::Duration::hours(1)).await;
        let item = store
            .claim_batch_items(&[&batch.id], "gw-a", 1, 60)
            .await
            .unwrap();
        assert!(store
            .complete_batch_item(&item[0], "gw-a", 200, 2, None)
            .await
            .unwrap());
        // Another replica is advancing: this one does nothing this tick.
        let mut other = store.pool.acquire().await.unwrap();
        sqlx::query("select pg_advisory_lock($1)")
            .bind(crate::BATCH_ADVANCE_LOCK_KEY)
            .execute(&mut *other)
            .await
            .unwrap();
        assert!(store
            .advance_batches(&|| uid("file"))
            .await
            .unwrap()
            .is_empty());
        let b = store.get_batch(&batch.id, owner).await.unwrap().unwrap();
        assert_eq!((b.status.as_str(), b.completed), ("in_progress", 0));
        sqlx::query("select pg_advisory_unlock($1)")
            .bind(crate::BATCH_ADVANCE_LOCK_KEY)
            .execute(&mut *other)
            .await
            .unwrap();
        // Its turn: the batch finishes with its count.
        let done = store.advance_batches(&|| uid("file")).await.unwrap();
        assert!(done
            .iter()
            .any(|d| d.id == batch.id && d.status == "completed"));
        let b = store.get_batch(&batch.id, owner).await.unwrap().unwrap();
        assert_eq!(b.completed, 1);
    }

    /// Integration test; runs only when `OBLETH_TEST_DATABASE_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn ready_items_count_only_unclaimed_work_that_can_start_now() {
        let _g = serial().lock().await;
        let Some(store) = store().await else {
            return;
        };
        let owner = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let (busy, done, late) = (uid("model"), uid("model"), uid("model"));
        let hour = Utc::now() + chrono::Duration::hours(1);
        let a = make_batch_for(&store, owner, &busy, 6, hour).await;
        make_batch_for(&store, owner, &busy, 2, hour).await;
        let cancelled = make_batch_for(&store, owner, &done, 3, hour).await;
        store.cancel_batch(&cancelled.id, owner).await.unwrap();
        make_batch_for(
            &store,
            owner,
            &late,
            4,
            Utc::now() - chrono::Duration::seconds(1),
        )
        .await;
        let ready = |store: Store| async move {
            store
                .ready_batch_items_by_model(&[])
                .await
                .unwrap()
                .into_iter()
                .collect::<HashMap<String, i64>>()
        };
        let counts = ready(store.clone()).await;
        assert_eq!(counts.get(&busy), Some(&8));
        // A cancelled batch and one past its deadline have nothing to run.
        assert_eq!((counts.get(&done), counts.get(&late)), (None, None));

        // A claimed item is the runner's: counted by fairshare or the engine.
        let claimed = store
            .claim_batch_items(&[&a.id], "gw-a", 2, 60)
            .await
            .unwrap();
        assert_eq!(ready(store.clone()).await.get(&busy), Some(&6));
        // An item waiting out a retry delay cannot start yet.
        assert!(store
            .retry_batch_item(
                &claimed[0],
                "gw-a",
                600.0,
                r#"{"code":"503"}"#,
                Tried::Platform
            )
            .await
            .unwrap());
        assert_eq!(ready(store.clone()).await.get(&busy), Some(&6));
        // One retried at once is ready again.
        assert!(store
            .retry_batch_item(
                &claimed[1],
                "gw-a",
                0.0,
                r#"{"code":"503"}"#,
                Tried::Platform
            )
            .await
            .unwrap());
        assert_eq!(ready(store.clone()).await.get(&busy), Some(&7));
        // An owner whose requests are refused for now has none that could.
        let held = [(busy.clone(), owner.key_id.unwrap())];
        let counts = store.ready_batch_items_by_model(&held).await.unwrap();
        assert!(counts.iter().all(|(model, _)| *model != busy));
        let elsewhere = [(busy.clone(), Uuid::new_v4())];
        let counts = store.ready_batch_items_by_model(&elsewhere).await.unwrap();
        assert!(counts.contains(&(busy, 7)));
    }

    /// Integration test; runs only when `OBLETH_TEST_DATABASE_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn tries_the_platform_failed_leave_the_limited_ones() {
        let _g = serial().lock().await;
        let Some(store) = store().await else {
            return;
        };
        let owner = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let hour = Utc::now() + chrono::Duration::hours(1);
        let batch = make_batch(&store, owner, 1, hour).await;
        let claim = || async {
            let mut items = store
                .claim_batch_items(&[&batch.id], "gw", 1, 60)
                .await
                .unwrap();
            items.remove(0)
        };
        let mut seen = Vec::new();
        for tried in [
            Tried::Platform,
            Tried::Platform,
            Tried::Unstarted,
            Tried::Limited,
            Tried::Platform,
        ] {
            let item = claim().await;
            seen.push((item.attempts, item.limited_tries));
            assert!(store
                .retry_batch_item(&item, "gw", 0.0, "{}", tried)
                .await
                .unwrap());
        }
        assert_eq!(seen, [(1, 0), (2, 0), (3, 0), (3, 0), (4, 1)]);

        // Retrying the batch's failed requests starts both counts over.
        let item = claim().await;
        assert_eq!((item.attempts, item.limited_tries), (5, 1));
        assert!(store
            .fail_batch_item(&item, "gw", Some(504), None, "{}", None)
            .await
            .unwrap());
        let (_, retried) = store
            .retry_failed_batch_items(&batch.id, owner)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retried, 1);
        let item = claim().await;
        assert_eq!((item.attempts, item.limited_tries), (1, 0));
    }

    /// Integration test; runs only when `OBLETH_TEST_DATABASE_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn running_items_are_counted_per_batch() {
        let _g = serial().lock().await;
        let Some(store) = store().await else {
            return;
        };
        let owner = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let deadline = Utc::now() + chrono::Duration::hours(1);
        let busy = make_batch(&store, owner, 5, deadline).await;
        let idle = make_batch(&store, owner, 2, deadline).await;
        assert!(store.running_batch_items(&[]).await.unwrap().is_empty());

        let claimed = store
            .claim_batch_items(&[&busy.id], "gw-a", 3, 60)
            .await
            .unwrap();
        assert_eq!(claimed.len(), 3);
        let counts = |ids: Vec<String>| {
            let store = &store;
            async move {
                store
                    .running_batch_items(&ids)
                    .await
                    .unwrap()
                    .into_iter()
                    .collect::<std::collections::HashMap<_, _>>()
            }
        };
        let all = vec![busy.id.clone(), idle.id.clone()];
        assert_eq!(counts(all.clone()).await.get(&busy.id), Some(&3));
        // A batch with none running is left out.
        assert_eq!(counts(all.clone()).await.get(&idle.id), None);

        // A finished request no longer counts.
        assert!(store
            .complete_batch_item(&claimed[0], "gw-a", 200, 11, None)
            .await
            .unwrap());
        assert_eq!(counts(all).await.get(&busy.id), Some(&2));
    }

    /// Integration test; runs only when `OBLETH_TEST_DATABASE_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn items_are_claimed_once_finished_and_the_batch_completes() {
        let _g = serial().lock().await;
        let Some(store) = store().await else {
            return;
        };
        let owner = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let batch = make_batch(&store, owner, 5, Utc::now() + chrono::Duration::hours(1)).await;
        assert_eq!((batch.status.as_str(), batch.total), ("in_progress", 5));
        assert_eq!(
            store
                .active_batch_count(owner.tenant_id, owner.key_id.unwrap())
                .await
                .unwrap(),
            1
        );

        let a = store
            .claim_batch_items(&[&batch.id], "gw-a", 3, 60)
            .await
            .unwrap();
        let b = store
            .claim_batch_items(&[&batch.id], "gw-b", 3, 60)
            .await
            .unwrap();
        assert_eq!(a.iter().map(|i| i.line).collect::<Vec<_>>(), vec![0, 1, 2]);
        assert_eq!(b.iter().map(|i| i.line).collect::<Vec<_>>(), vec![3, 4]);
        assert_eq!(a[0].attempts, 1);

        for item in &a {
            assert!(store
                .complete_batch_item(item, "gw-a", 200, 11, None)
                .await
                .unwrap());
        }
        // Not gw-a's item: refused.
        assert!(!store
            .complete_batch_item(&b[0], "gw-a", 200, 2, None)
            .await
            .unwrap());
        assert!(store
            .fail_batch_item(
                &b[0],
                "gw-b",
                Some(400),
                Some(3),
                r#"{"code":"bad"}"#,
                Some(r#"{"x-obleth-redirected-from":"old-model"}"#)
            )
            .await
            .unwrap());
        // A retry puts it back; the next claim takes it again.
        assert!(store
            .retry_batch_item(&b[1], "gw-b", 0.0, r#"{"code":"503"}"#, Tried::Platform)
            .await
            .unwrap());
        let again = store
            .claim_batch_items(&[&batch.id], "gw-a", 10, 60)
            .await
            .unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!((again[0].line, again[0].attempts), (4, 2));
        assert_eq!((again[0].input_offset, again[0].input_length), (40, 9));
        // Not finished while a request is still running (other tests' batches
        // may finish in the same pass).
        assert!(!store
            .advance_batches(&|| uid("file"))
            .await
            .unwrap()
            .iter()
            .any(|d| d.id == batch.id));
        store
            .complete_batch_item(
                &again[0],
                "gw-a",
                200,
                2,
                Some(r#"{"x-obleth-reasoning-effort":"high"}"#),
            )
            .await
            .unwrap();

        let done = store.advance_batches(&|| uid("file")).await.unwrap();
        assert!(done
            .iter()
            .any(|d| d.id == batch.id && d.status == "completed"));
        let b = store.get_batch(&batch.id, owner).await.unwrap().unwrap();
        assert_eq!(
            (b.status.as_str(), b.completed, b.failed),
            ("completed", 4, 1)
        );
        let out = b.output_file_id.clone().expect("output file");
        let err = b.error_file_id.clone().expect("error file");
        let out_file = store.get_batch_file(&out, owner).await.unwrap().unwrap();
        assert_eq!(out_file.purpose, PURPOSE_BATCH_OUTPUT);
        assert_eq!(out_file.batch_id.as_deref(), Some(batch.id.as_str()));
        assert!(store.get_batch_file(&err, owner).await.unwrap().is_some());
        let rows = store
            .batch_output_rows(&batch.id, BatchOutput::Output, -1, 100)
            .await
            .unwrap();
        assert_eq!(
            rows.iter().map(|r| r.line).collect::<Vec<_>>(),
            vec![0, 1, 2, 4]
        );
        let page = store
            .batch_output_rows(&batch.id, BatchOutput::Output, 1, 1)
            .await
            .unwrap();
        assert_eq!(page[0].line, 2);
        // An answer's headers come back as the JSON object they went in as;
        // an answer given none has none.
        let headers = |r: &OutputRow| {
            r.response_headers
                .as_deref()
                .map(|h| serde_json::from_str::<serde_json::Value>(h).unwrap())
        };
        assert_eq!(headers(&rows[0]), None);
        assert_eq!(
            headers(&rows[3]),
            Some(serde_json::json!({ "x-obleth-reasoning-effort": "high" }))
        );
        let errs = store
            .batch_output_rows(&batch.id, BatchOutput::Error, -1, 100)
            .await
            .unwrap();
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].response_status, Some(400));
        assert_eq!(
            headers(&errs[0]),
            Some(serde_json::json!({ "x-obleth-redirected-from": "old-model" }))
        );
        assert_eq!(
            store
                .active_batch_count(owner.tenant_id, owner.key_id.unwrap())
                .await
                .unwrap(),
            0
        );
        // A second pass finds nothing more to do.
        assert!(!store
            .advance_batches(&|| uid("file"))
            .await
            .unwrap()
            .iter()
            .any(|d| d.id == batch.id));
    }

    /// Integration test; runs only when `OBLETH_TEST_DATABASE_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn progress_and_the_admin_list() {
        let _g = serial().lock().await;
        let Some(store) = store().await else {
            return;
        };
        let owner = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let batch = make_batch(&store, owner, 3, Utc::now() + chrono::Duration::hours(1)).await;
        let now = Utc::now();
        assert!(batch.last_progress_at.is_none());
        assert!(!batch.waiting_for_capacity(now, true));
        // Nothing finished for longer than the waiting threshold.
        let later = now + chrono::Duration::seconds(BATCH_WAITING_AFTER_SECS + 5);
        assert!(batch.waiting_for_capacity(later, true));
        // With room on its model it is running long requests, not waiting.
        assert!(!batch.waiting_for_capacity(later, false));

        let got = store.get_batch_any(&batch.id).await.unwrap().unwrap();
        assert_eq!(got.id, batch.id);
        assert!(store.get_batch_any("batch_none").await.unwrap().is_none());

        let active = AdminBatchFilter {
            status: Some("active"),
            tenant_id: Some(owner.tenant_id),
            model: None,
        };
        let rows = store.list_all_batches(&active, None, 10).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].batch.id, batch.id);
        // No tenant or key rows behind these ids.
        assert_eq!(
            (rows[0].tenant_name.clone(), rows[0].key_name.clone()),
            (None, None)
        );
        let done = AdminBatchFilter {
            status: Some("completed"),
            ..active.clone()
        };
        assert!(store
            .list_all_batches(&done, None, 10)
            .await
            .unwrap()
            .is_empty());
        let other_model = AdminBatchFilter {
            model: Some("other"),
            ..active.clone()
        };
        assert!(store
            .list_all_batches(&other_model, None, 10)
            .await
            .unwrap()
            .is_empty());

        let items = store
            .claim_batch_items(&[&batch.id], "gw-a", 1, 60)
            .await
            .unwrap();
        store
            .complete_batch_item(&items[0], "gw-a", 200, 2, None)
            .await
            .unwrap();
        store.refresh_batch_counts().await.unwrap();
        let b = store.get_batch(&batch.id, owner).await.unwrap().unwrap();
        assert_eq!(b.completed, 1);
        let progress = b.last_progress_at.expect("progress recorded");
        assert!(!b.waiting_for_capacity(progress + chrono::Duration::seconds(10), true));
        assert!(b.waiting_for_capacity(
            progress + chrono::Duration::seconds(BATCH_WAITING_AFTER_SECS),
            true
        ));
        let counts = store.batch_status_counts().await.unwrap();
        assert!(counts.iter().any(|(s, n)| s == "in_progress" && *n >= 1));

        store.cancel_batch(&batch.id, owner).await.unwrap();
        let b = store.get_batch_any(&batch.id).await.unwrap().unwrap();
        assert!(!b.waiting_for_capacity(later, true));
        // Nothing of it runs: finish it, so no other test's pass picks it up.
        store.advance_batches(&|| uid("file")).await.unwrap();
    }

    /// Integration test; runs only when `OBLETH_TEST_DATABASE_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn spent_files_and_expired_batches_are_claimed_for_deletion() {
        let _g = serial().lock().await;
        let Some(store) = store().await else {
            return;
        };
        let owner = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let batch = make_batch(&store, owner, 2, Utc::now() + chrono::Duration::hours(1)).await;
        let claimed = |files: Vec<SpentFile>, id: &str| files.iter().any(|f| f.id == id);
        let day = 86_400;

        // Running: its input is in use and nothing of it is due.
        assert!(!store.claim_batch_file(&batch.input_file_id).await.unwrap());
        let spent = store.claim_spent_batch_files(day, day, 1000).await.unwrap();
        assert!(!claimed(spent, &batch.input_file_id));
        assert!(!store
            .claim_expired_batches(0, 1000)
            .await
            .unwrap()
            .contains(&batch.id));

        // Over: its input stays with it, for its failed requests to be retried.
        let item = store
            .claim_batch_items(&[&batch.id], "gw", 1, 60)
            .await
            .unwrap()
            .remove(0);
        store
            .complete_batch_item(&item, "gw", 200, 2, None)
            .await
            .unwrap();
        store.cancel_batch(&batch.id, owner).await.unwrap();
        store.advance_batches(&|| uid("file")).await.unwrap();
        last_used(&store, &batch.input_file_id, INPUT_GRACE_SECS + 1.0).await;
        let spent = store.claim_spent_batch_files(0, day, 1000).await.unwrap();
        assert!(!claimed(spent, &batch.input_file_id));
        assert!(!store
            .claim_unused_batch_file(&batch.input_file_id)
            .await
            .unwrap());

        // Kept for the retention, then due.
        assert!(!store
            .claim_expired_batches(day, 1000)
            .await
            .unwrap()
            .contains(&batch.id));
        assert!(store
            .claim_expired_batches(0, 1000)
            .await
            .unwrap()
            .contains(&batch.id));
        assert_eq!(
            store.batch_result_objects(&batch.id).await.unwrap(),
            vec![StoredAnswer {
                line: item.line,
                attempts: 1,
                run_id: Some(item.run_id),
            }]
        );
        let stopped = store.get_batch_any(&batch.id).await.unwrap().unwrap();
        assert!(store.delete_batch_rows(&batch.id).await.unwrap());
        assert!(store.get_batch_any(&batch.id).await.unwrap().is_none());
        for made in [stopped.output_file_id, stopped.error_file_id]
            .into_iter()
            .flatten()
        {
            assert!(store.get_batch_file(&made, owner).await.unwrap().is_none());
        }
        let items: i64 = sqlx::query_scalar("select count(*) from batch_items where batch_id = $1")
            .bind(&batch.id)
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(items, 0);
        // The input file goes after the batch. Another could be on its way from
        // it: left alone for a while, then taken by one claimer only.
        let input = &batch.input_file_id;
        assert!(store.get_batch_file(input, owner).await.unwrap().is_some());
        last_used(&store, input, 0.0).await;
        let spent = store.claim_spent_batch_files(0, day, 1000).await.unwrap();
        assert!(!claimed(spent, input));
        last_used(&store, input, INPUT_GRACE_SECS + 1.0).await;
        let spent = store.claim_spent_batch_files(0, day, 1000).await.unwrap();
        assert!(claimed(spent, input));
        let again = store.claim_spent_batch_files(0, day, 1000).await.unwrap();
        assert!(!claimed(again, input));

        // A file no batch read is due after the retention; an upload
        // abandoned for long enough is due too.
        let unused = upload(&store, owner, &uid("file"), 5).await;
        let stale = uid("file");
        store
            .begin_batch_file(&NewBatchFile {
                id: &stale,
                tenant_id: owner.tenant_id,
                key_id: owner.key_id.unwrap(),
                purpose: PURPOSE_BATCH,
                filename: "x.jsonl",
                bytes: 0,
                batch_id: None,
            })
            .await
            .unwrap();
        store.note_batch_file_progress(&stale, 7).await.unwrap();
        let spent = store.claim_spent_batch_files(day, day, 1000).await.unwrap();
        assert!(!claimed(spent.clone(), &unused.id) && !claimed(spent, &stale));
        sqlx::query(
            "update batch_files set created_at = now() - interval '2 days' where id = any($1)",
        )
        .bind(vec![unused.id.clone(), stale.clone()])
        .execute(&store.pool)
        .await
        .unwrap();
        let spent = store.claim_spent_batch_files(day, day, 1000).await.unwrap();
        assert!(spent.contains(&SpentFile {
            id: unused.id.clone(),
            bytes: 5,
            uploading: false
        }));
        assert!(spent.contains(&SpentFile {
            id: stale.clone(),
            bytes: 7,
            uploading: true
        }));
        for id in [&batch.input_file_id, &unused.id, &stale] {
            assert!(store.delete_batch_file_row(id).await.unwrap());
        }
    }

    /// Integration test; runs only when `OBLETH_TEST_DATABASE_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn lapsed_leases_return_to_the_queue_without_costing_a_try() {
        let _g = serial().lock().await;
        let Some(store) = store().await else {
            return;
        };
        let owner = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let batch = make_batch(&store, owner, 2, Utc::now() + chrono::Duration::hours(1)).await;
        // Leased for no time at all: lapsed at once.
        let claimed = store
            .claim_batch_items(&[&batch.id], "dead", 2, 0)
            .await
            .unwrap();
        assert_eq!(claimed.len(), 2);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        // The sweep is of every batch, so its count can include others' rows.
        assert!(store.sweep_batch_leases().await.unwrap() >= 2);
        store.refresh_batch_counts().await.unwrap();
        // Both go back, however often their runners died, on their first try
        // again.
        let again = store
            .claim_batch_items(&[&batch.id], "alive", 5, 60)
            .await
            .unwrap();
        assert_eq!(again.iter().map(|i| i.line).collect::<Vec<_>>(), vec![0, 1]);
        assert!(again.iter().all(|i| i.attempts == 1));
        let b = store.get_batch(&batch.id, owner).await.unwrap().unwrap();
        assert_eq!(b.failed, 0);
    }

    /// Integration test; runs only when `OBLETH_TEST_DATABASE_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn failed_requests_of_a_running_batch_go_back_in_its_queue() {
        let _g = serial().lock().await;
        let Some(store) = store().await else {
            return;
        };
        let owner = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let other = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let batch = make_batch(&store, owner, 3, Utc::now() + chrono::Duration::hours(1)).await;
        let items = store
            .claim_batch_items(&[&batch.id], "gw", 3, 60)
            .await
            .unwrap();
        store
            .complete_batch_item(&items[0], "gw", 200, 2, None)
            .await
            .unwrap();
        for item in &items[1..] {
            store
                .fail_batch_item(item, "gw", Some(503), None, "{}", None)
                .await
                .unwrap();
        }
        store.refresh_batch_counts().await.unwrap();
        let b = store.get_batch(&batch.id, owner).await.unwrap().unwrap();
        assert_eq!((b.completed, b.failed), (1, 2));

        // Not another owner's to retry.
        assert!(store
            .retry_failed_batch_items(&batch.id, other)
            .await
            .unwrap()
            .is_none());
        let (b, retried) = store
            .retry_failed_batch_items(&batch.id, owner)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retried, 2);
        assert_eq!((b.completed, b.failed), (1, 0));
        // They run again, on their first try; the answered one stays.
        let again = store
            .claim_batch_items(&[&batch.id], "gw", 5, 60)
            .await
            .unwrap();
        assert_eq!(again.len(), 2);
        assert!(again.iter().all(|i| i.attempts == 1));
        // Nothing failed is left to retry.
        let (_, retried) = store
            .retry_failed_batch_items(&batch.id, owner)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retried, 0);

        // A batch that ended takes nothing back.
        for item in &again {
            store
                .fail_batch_item(item, "gw", Some(503), None, "{}", None)
                .await
                .unwrap();
        }
        store.advance_batches(&|| uid("file")).await.unwrap();
        let (b, retried) = store
            .retry_failed_batch_items(&batch.id, owner)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((b.status.as_str(), retried), ("completed", 0));
    }

    /// Integration test; runs only when `OBLETH_TEST_DATABASE_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn failed_requests_of_an_ended_batch_run_again_as_a_new_one() {
        let _g = serial().lock().await;
        let Some(store) = store().await else {
            return;
        };
        let owner = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let other = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let retry = |id: &str, owner, max| {
            let (store, id) = (store.clone(), id.to_string());
            async move {
                store
                    .retry_batch(&id, owner, &uid("batch"), max)
                    .await
                    .unwrap()
            }
        };
        // Line 0 succeeds, 1 fails and 2 never runs.
        let batch = make_batch(&store, owner, 3, Utc::now() + chrono::Duration::hours(2)).await;
        let items = store
            .claim_batch_items(&[&batch.id], "gw", 2, 60)
            .await
            .unwrap();
        store
            .complete_batch_item(&items[0], "gw", 200, 2, None)
            .await
            .unwrap();
        store
            .fail_batch_item(&items[1], "gw", Some(504), None, "{}", None)
            .await
            .unwrap();
        sqlx::query(
            "update batches set created_at = now() - interval '3 hours',
                                deadline_at = now() - interval '1 hour' where id = $1",
        )
        .bind(&batch.id)
        .execute(&store.pool)
        .await
        .unwrap();
        store.advance_batches(&|| uid("file")).await.unwrap();
        let before = store.get_batch(&batch.id, owner).await.unwrap().unwrap();
        assert_eq!((before.status.as_str(), before.failed), ("expired", 2));

        assert_eq!(retry(&batch.id, other, 0).await, None);
        // Its three requests count, and two more would be too many.
        assert_eq!(
            retry(&batch.id, owner, 4).await,
            Some(Retried::TooManyLines { stored: 3 })
        );
        // Two at once make one batch.
        let (a, b) = tokio::join!(retry(&batch.id, owner, 5), retry(&batch.id, owner, 5));
        let (made, refused) = match (a.unwrap(), b.unwrap()) {
            (Retried::New(b), other) | (other, Retried::New(b)) => (*b, other),
            both => panic!("no batch was made: {both:?}"),
        };
        assert_eq!(refused, Retried::Already(made.id.clone()));
        assert_eq!((made.status.as_str(), made.total), ("in_progress", 2));
        assert_eq!(made.retry_of.as_ref(), Some(&batch.id));
        assert_eq!(made.input_file_id, batch.input_file_id);
        assert_eq!(made.metadata, batch.metadata);
        assert_eq!((made.deadline_at - made.created_at).num_minutes(), 120);
        // The first stays as it ended, but for the new one's name.
        let after = store.get_batch(&batch.id, owner).await.unwrap().unwrap();
        assert_eq!(after.retried_as.as_ref(), Some(&made.id));
        assert_eq!(
            BatchRecord {
                retried_as: None,
                ..after
            },
            before
        );

        // Same lines, from the same places in the file, tries starting over.
        let again = store
            .claim_batch_items(&[&made.id], "gw", 5, 60)
            .await
            .unwrap();
        let seen: Vec<_> = again
            .iter()
            .map(|i| (i.line, i.custom_id.as_str(), i.input_offset, i.attempts))
            .collect();
        assert_eq!(seen, [(1, "req-1", 10, 1), (2, "req-2", 20, 1)]);

        // The input outlives the first batch, whose rows and file go.
        let input = &batch.input_file_id;
        store.delete_batch_rows(&batch.id).await.unwrap();
        last_used(&store, input, INPUT_GRACE_SECS + 1.0).await;
        let spent = store.claim_spent_batch_files(0, 0, 1000).await.unwrap();
        assert!(!spent.iter().any(|f| &f.id == input));
        assert!(!store.claim_unused_batch_file(input).await.unwrap());

        // The retry can be retried in turn; and again once that one is deleted.
        store
            .complete_batch_item(&again[0], "gw", 200, 2, None)
            .await
            .unwrap();
        store
            .fail_batch_item(&again[1], "gw", Some(504), None, "{}", None)
            .await
            .unwrap();
        store.advance_batches(&|| uid("file")).await.unwrap();
        let Some(Retried::New(third)) = retry(&made.id, owner, 0).await else {
            panic!("retried")
        };
        assert_eq!(third.total, 1);
        store.cancel_batch(&third.id, owner).await.unwrap();
        store.advance_batches(&|| uid("file")).await.unwrap();
        assert_eq!(
            retry(&third.id, owner, 0).await,
            Some(Retried::NothingFailed)
        );
        store.delete_batch_rows(&third.id).await.unwrap();
        // Not from a file that is being deleted.
        assert!(store.claim_batch_file(input).await.unwrap());
        assert_eq!(retry(&made.id, owner, 0).await, Some(Retried::InputGone));
        let left = store.get_batch(&made.id, owner).await.unwrap().unwrap();
        assert_eq!(left.retried_as, None);
        store.delete_batch_rows(&made.id).await.unwrap();
        store.delete_batch_file_row(input).await.unwrap();
    }

    /// Integration test; runs only when `OBLETH_TEST_DATABASE_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_cancelled_batch_ends_when_a_running_item_comes_back_to_pending() {
        let _g = serial().lock().await;
        let Some(store) = store().await else {
            return;
        };
        let owner = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let batch = make_batch(&store, owner, 2, Utc::now() + chrono::Duration::hours(1)).await;
        let running = store
            .claim_batch_items(&[&batch.id], "gw", 1, 60)
            .await
            .unwrap();
        store.cancel_batch(&batch.id, owner).await.unwrap().unwrap();
        // The request running at the cancel is retried: back to pending.
        store
            .retry_batch_item(&running[0], "gw", 0.0, "{}", Tried::Platform)
            .await
            .unwrap();
        let done = store.advance_batches(&|| uid("file")).await.unwrap();
        assert!(done
            .iter()
            .any(|d| d.id == batch.id && d.status == "cancelled"));
    }

    /// Integration test; runs only when `OBLETH_TEST_DATABASE_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn cancel_and_expiry_end_batches() {
        let _g = serial().lock().await;
        let Some(store) = store().await else {
            return;
        };
        let owner = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());

        // Cancel: pending items are cancelled, the running one finishes.
        let batch = make_batch(&store, owner, 3, Utc::now() + chrono::Duration::hours(1)).await;
        let running = store
            .claim_batch_items(&[&batch.id], "gw", 1, 60)
            .await
            .unwrap();
        let b = store.cancel_batch(&batch.id, owner).await.unwrap().unwrap();
        assert_eq!(b.status, "cancelling");
        assert!(store
            .claim_batch_items(&[&batch.id], "gw", 5, 60)
            .await
            .unwrap()
            .is_empty());
        assert!(!store
            .advance_batches(&|| uid("file"))
            .await
            .unwrap()
            .iter()
            .any(|d| d.id == batch.id));
        store
            .complete_batch_item(&running[0], "gw", 200, 2, None)
            .await
            .unwrap();
        let done = store.advance_batches(&|| uid("file")).await.unwrap();
        assert!(done
            .iter()
            .any(|d| d.id == batch.id && d.status == "cancelled"));
        let b = store.get_batch(&batch.id, owner).await.unwrap().unwrap();
        assert_eq!((b.completed, b.failed), (1, 0));
        assert!(b.cancelled_at.is_some());
        // Another owner cannot cancel or see it.
        let stranger = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        assert!(store
            .cancel_batch(&batch.id, stranger)
            .await
            .unwrap()
            .is_none());

        // Expiry: past the deadline, pending items expire into the error file.
        let late = make_batch(&store, owner, 2, Utc::now() - chrono::Duration::seconds(1)).await;
        assert!(store
            .runnable_batches()
            .await
            .unwrap()
            .iter()
            .all(|b| b.id != late.id));
        let done = store.advance_batches(&|| uid("file")).await.unwrap();
        assert!(done
            .iter()
            .any(|d| d.id == late.id && d.status == "expired"));
        let b = store.get_batch(&late.id, owner).await.unwrap().unwrap();
        assert_eq!(b.failed, 2);
        assert!(b.output_file_id.is_none());
        let errs = store
            .batch_output_rows(&late.id, BatchOutput::Error, -1, 10)
            .await
            .unwrap();
        assert!(errs.iter().all(|r| r.status == "expired"));
        assert!(errs[0].error.as_deref().unwrap().contains("batch_expired"));
    }

    /// One claim over an owner's batches takes the first item of each in the
    /// order given, then the second of each; what a batch has not got goes to
    /// the others, and an item waiting out a delay is passed over.
    /// Integration test; runs only when `OBLETH_TEST_DATABASE_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_claim_is_spread_over_an_owners_batches() {
        let _g = serial().lock().await;
        let Some(store) = store().await else {
            return;
        };
        let owner = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let later = Utc::now() + chrono::Duration::hours(1);
        let a = make_batch(&store, owner, 50, later).await;
        let b = make_batch(&store, owner, 2, later).await;
        let c = make_batch(&store, owner, 50, later).await;
        let taken = |items: &[ClaimedItem], id: &str| -> Vec<i32> {
            items
                .iter()
                .filter(|i| i.batch_id == id)
                .map(|i| i.line)
                .collect()
        };
        let ids = [a.id.as_str(), b.id.as_str(), c.id.as_str()];
        let first = store.claim_batch_items(&ids, "gw", 8, 60).await.unwrap();
        assert_eq!(first.len(), 8);
        assert_eq!(taken(&first, &a.id), [0, 1, 2]);
        assert_eq!(taken(&first, &b.id), [0, 1]);
        assert_eq!(taken(&first, &c.id), [0, 1, 2]);
        // The first in the order given gets the odd one.
        let turned = [c.id.as_str(), a.id.as_str(), b.id.as_str()];
        let got = store.claim_batch_items(&turned, "gw", 1, 60).await.unwrap();
        assert_eq!((got[0].batch_id.as_str(), got[0].line), (c.id.as_str(), 3));
        // An item waiting out a delay is not due.
        let first = first.iter().find(|i| i.batch_id == a.id).unwrap();
        store
            .retry_batch_item(first, "gw", 600.0, "{}", Tried::Platform)
            .await
            .unwrap();
        let got = store
            .claim_batch_items(&[&a.id], "gw", 2, 60)
            .await
            .unwrap();
        assert_eq!(taken(&got, &a.id), [3, 4]);
        assert!(store
            .claim_batch_items(&[], "gw", 8, 60)
            .await
            .unwrap()
            .is_empty());
        for id in ids {
            store.cancel_batch(id, owner).await.unwrap();
        }
    }

    /// Two runners claiming at the same moment never take the same item, and
    /// neither comes away empty while there is work for both.
    /// Integration test; runs only when `OBLETH_TEST_DATABASE_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_runners_never_claim_the_same_item() {
        let _g = serial().lock().await;
        let Some(store) = store().await else {
            return;
        };
        let owner = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let later = Utc::now() + chrono::Duration::hours(1);
        let a = make_batch(&store, owner, 100, later).await;
        let b = make_batch(&store, owner, 100, later).await;
        let mut seen = std::collections::HashSet::new();
        for _ in 0..10 {
            let ids = [a.id.as_str(), b.id.as_str()];
            let (x, y) = tokio::join!(
                store.claim_batch_items(&ids, "gw-a", 8, 60),
                store.claim_batch_items(&ids, "gw-b", 8, 60),
            );
            let (x, y) = (x.unwrap(), y.unwrap());
            assert!(!x.is_empty() && !y.is_empty());
            for i in x.into_iter().chain(y) {
                assert!(seen.insert((i.batch_id.clone(), i.line)), "{i:?} twice");
                assert_eq!(i.attempts, 1);
            }
        }
        for id in [&a.id, &b.id] {
            store.cancel_batch(id, owner).await.unwrap();
        }
    }

    /// An item the runner lost track of (its end could not be recorded, or the
    /// answer to its claim was lost) is not among the runs renewed: its lease
    /// lapses and it goes back, while the gateway that held it runs on.
    /// Integration test; runs only when `OBLETH_TEST_DATABASE_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn only_the_runs_still_worked_on_keep_their_lease() {
        let _g = serial().lock().await;
        let Some(store) = store().await else {
            return;
        };
        let owner = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let batch = make_batch(&store, owner, 2, Utc::now() + chrono::Duration::hours(1)).await;
        let items = store
            .claim_batch_items(&[&batch.id], "gw", 2, 0)
            .await
            .unwrap();
        let run = |i: &ClaimedItem| (i.batch_id.clone(), i.line, i.run_id);
        assert_eq!(store.renew_batch_leases("gw", &[], 60).await.unwrap(), 0);
        let renewed = store
            .renew_batch_leases("gw", &[run(&items[0])], 60)
            .await
            .unwrap();
        assert_eq!(renewed, 1);
        store.sweep_batch_leases().await.unwrap();
        let held = |line: i32| store.batch_item_run(&batch.id, line);
        assert_eq!(held(0).await.unwrap(), Some(items[0].run_id));
        assert_eq!(held(1).await.unwrap(), None, "back in the queue");
        // A run that is over does not renew the lease of the next one.
        let again = store
            .claim_batch_items(&[&batch.id], "gw", 1, 0)
            .await
            .unwrap();
        let renewed = store
            .renew_batch_leases("gw", &[run(&items[1])], 60)
            .await
            .unwrap();
        assert_eq!((again[0].line, renewed), (1, 0));
        store.cancel_batch(&batch.id, owner).await.unwrap();
    }

    /// Two runs of an item never share a name for its answer, and only the one
    /// that holds the item can finish it, also when the same gateway claimed
    /// it twice.
    /// Integration test; runs only when `OBLETH_TEST_DATABASE_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_run_whose_lease_lapsed_cannot_finish_the_item() {
        let _g = serial().lock().await;
        let Some(store) = store().await else {
            return;
        };
        let owner = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let batch = make_batch(&store, owner, 1, Utc::now() + chrono::Duration::hours(1)).await;
        let claim = |secs| {
            let (store, id) = (store.clone(), batch.id.clone());
            async move {
                store
                    .claim_batch_items(&[&id], "gw", 1, secs)
                    .await
                    .unwrap()
                    .remove(0)
            }
        };
        let lapsed = claim(0).await;
        store.sweep_batch_leases().await.unwrap();
        let holds = claim(60).await;
        assert_eq!((lapsed.attempts, holds.attempts), (1, 1));
        assert_ne!(lapsed.run_id, holds.run_id);
        // The lapsed run comes to its end in one way or another.
        assert!(!store
            .complete_batch_item(&lapsed, "gw", 200, 9, None)
            .await
            .unwrap());
        assert!(!store
            .fail_batch_item(&lapsed, "gw", None, None, "{}", None)
            .await
            .unwrap());
        assert!(!store
            .retry_batch_item(&lapsed, "gw", 0.0, "{}", Tried::Platform)
            .await
            .unwrap());
        assert!(store
            .complete_batch_item(&holds, "gw", 200, 9, None)
            .await
            .unwrap());
        let answer = |run_id| StoredAnswer {
            line: 0,
            attempts: 1,
            run_id,
        };
        assert_eq!(
            store.batch_result_objects(&batch.id).await.unwrap(),
            [answer(Some(holds.run_id))]
        );
        // Finished by a release that knows no runs, after one that does held
        // it: the answer is under the old name.
        sqlx::query("update batch_items set request_id = gen_random_uuid() where batch_id = $1")
            .bind(&batch.id)
            .execute(&store.pool)
            .await
            .unwrap();
        assert_eq!(
            store.batch_result_objects(&batch.id).await.unwrap(),
            [answer(None)]
        );
        let rows = store
            .batch_output_rows(&batch.id, BatchOutput::Output, -1, 10)
            .await
            .unwrap();
        assert_eq!((rows[0].attempts, rows[0].run_id), (1, None));
        store.advance_batches(&|| uid("file")).await.unwrap();
    }

    /// The stored answer of a failed request that is retried is named to
    /// whoever claims the request again, and until then by the batch.
    /// Integration test; runs only when `OBLETH_TEST_DATABASE_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn the_answer_of_a_retried_failure_can_still_be_deleted() {
        let _g = serial().lock().await;
        let Some(store) = store().await else {
            return;
        };
        let owner = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let batch = make_batch(&store, owner, 2, Utc::now() + chrono::Duration::hours(1)).await;
        let ids = [batch.id.as_str()];
        let items = store.claim_batch_items(&ids, "gw", 2, 60).await.unwrap();
        assert!(items.iter().all(|i| i.dropped_run.is_none()));
        // One failed with an answer, the other without.
        for (item, bytes) in items.iter().zip([Some(7), None]) {
            assert!(store
                .fail_batch_item(item, "gw", Some(400), bytes, "{}", None)
                .await
                .unwrap());
        }
        store
            .retry_failed_batch_items(&batch.id, owner)
            .await
            .unwrap();
        let left = store.batch_result_objects(&batch.id).await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].run_id, Some(items[0].run_id));
        let again = store.claim_batch_items(&ids, "gw", 2, 60).await.unwrap();
        assert_eq!(again[0].dropped_run, Some(items[0].run_id));
        assert_eq!(again[1].dropped_run, None);
        assert!(store
            .batch_result_objects(&batch.id)
            .await
            .unwrap()
            .is_empty());
        store.cancel_batch(&batch.id, owner).await.unwrap();
    }

    /// A claim that would run for long is ended, takes nothing, and leaves the
    /// connection as it found it.
    /// Integration test; runs only when `OBLETH_TEST_DATABASE_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_claim_has_a_time_limit_of_its_own() {
        let _g = serial().lock().await;
        let Some(store) = store().await else {
            return;
        };
        let owner = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let batch = make_batch(&store, owner, 1, Utc::now() + chrono::Duration::hours(1)).await;
        let mut other = store.pool.begin().await.unwrap();
        sqlx::query("lock table batch_items in access exclusive mode")
            .execute(&mut *other)
            .await
            .unwrap();
        let started = std::time::Instant::now();
        let refused = store
            .claim_batch_items(&[&batch.id], "gw", 1, 60)
            .await
            .unwrap_err();
        assert!(refused.timed_out(), "{refused}");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        other.rollback().await.unwrap();
        let limit: String = sqlx::query_scalar("show statement_timeout")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(limit, "0");
        let items = store.claim_batch_items(&[&batch.id], "gw", 1, 60).await;
        assert_eq!(items.unwrap().len(), 1);
        store.cancel_batch(&batch.id, owner).await.unwrap();
    }

    /// A batch is counted while its requests finish, and left alone once none
    /// has for a minute, however long ago the last one was.
    /// Integration test; runs only when `OBLETH_TEST_DATABASE_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_batch_nothing_finishes_in_is_not_counted_again() {
        let _g = serial().lock().await;
        let Some(store) = store().await else {
            return;
        };
        let owner = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let batch = make_batch(&store, owner, 3, Utc::now() + chrono::Duration::hours(1)).await;
        let counted_at = || async {
            let at: Option<DateTime<Utc>> =
                sqlx::query_scalar("select counted_at from batches where id = $1")
                    .bind(&batch.id)
                    .fetch_one(&store.pool)
                    .await
                    .unwrap();
            at
        };
        store.refresh_batch_counts().await.unwrap();
        assert_eq!(counted_at().await, None, "nothing has finished");
        let items = store
            .claim_batch_items(&[&batch.id], "gw", 2, 60)
            .await
            .unwrap();
        store
            .complete_batch_item(&items[0], "gw", 200, 2, None)
            .await
            .unwrap();
        store.refresh_batch_counts().await.unwrap();
        let first = counted_at().await.expect("counted");
        // Within the minute it is counted again, though nothing changed.
        store.refresh_batch_counts().await.unwrap();
        assert!(counted_at().await.unwrap() > first);

        // The last one finished an hour ago, and it has been counted since:
        // left alone.
        for sql in [
            "update batch_items set finished_at = finished_at - interval '1 hour'
             where batch_id = $1 and finished_at is not null",
            "update batches set last_progress_at = last_progress_at - interval '1 hour'
             where id = $1",
        ] {
            sqlx::query(sql)
                .bind(&batch.id)
                .execute(&store.pool)
                .await
                .unwrap();
        }
        let last = counted_at().await;
        store.refresh_batch_counts().await.unwrap();
        assert_eq!(counted_at().await, last);

        // The next one to finish is counted.
        store
            .complete_batch_item(&items[1], "gw", 200, 2, None)
            .await
            .unwrap();
        store.refresh_batch_counts().await.unwrap();
        assert!(counted_at().await > last);
        let b = store.get_batch(&batch.id, owner).await.unwrap().unwrap();
        assert_eq!(b.completed, 2);
        store.cancel_batch(&batch.id, owner).await.unwrap();
    }

    fn new_batch<'a>(id: &'a str, owner: JobOwner, input: &'a str) -> NewBatch<'a> {
        NewBatch {
            id,
            tenant_id: owner.tenant_id,
            key_id: owner.key_id.unwrap(),
            model: "m",
            endpoint: "/v1/chat/completions",
            input_file_id: input,
            completion_window: "24h",
            deadline_at: Utc::now() + chrono::Duration::hours(1),
            metadata: None,
        }
    }

    fn lines(n: i32) -> Vec<NewBatchItem> {
        (0..n)
            .map(|line| NewBatchItem {
                line,
                custom_id: format!("req-{line}"),
                input_offset: 0,
                input_length: 1,
            })
            .collect()
    }

    /// The requests a key may have are those of all its batches, stopped
    /// ones too, and batches created at the same moment do not get past the
    /// limit together.
    /// Integration test; runs only when `OBLETH_TEST_DATABASE_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_key_has_a_limit_of_stored_lines() {
        let _g = serial().lock().await;
        let Some(store) = store().await else {
            return;
        };
        let owner = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let stored = || store.stored_batch_lines(owner.tenant_id, owner.key_id.unwrap());
        // Six at once, of 40 lines each and from files of their own, all with
        // their lines in before any commits: two fit under 100.
        let ids: Vec<String> = (0..6).map(|_| uid("batch")).collect();
        let mut writers = Vec::new();
        for id in &ids {
            let input = uid("file");
            upload(&store, owner, &input, 1).await;
            let new = new_batch(id, owner, &input);
            let mut w = store.begin_batch(&new).await.unwrap();
            w.add_items(&lines(40)).await.unwrap();
            writers.push(w);
        }
        assert_eq!(stored().await.unwrap(), 0);
        let commits: Vec<_> = writers
            .into_iter()
            .map(|w| tokio::spawn(w.finish(100)))
            .collect();
        let mut made = Vec::new();
        for commit in commits {
            made.push(commit.await.unwrap().unwrap());
        }
        let created: Vec<&BatchRecord> = made
            .iter()
            .filter_map(|m| match m {
                Created::Batch(b) => Some(b.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(created.len(), 2, "{made:?}");
        assert!(made.contains(&Created::TooManyLines { stored: 80 }));
        assert_eq!(stored().await.unwrap(), 80);
        let kept: i64 = sqlx::query_scalar("select count(*) from batches where id = any($1)")
            .bind(&ids)
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(kept, 2, "nothing is kept of the others");

        // Cancelling makes no room: the lines are still stored. Deleting does.
        for b in &created {
            store.cancel_batch(&b.id, owner).await.unwrap();
        }
        store.advance_batches(&|| uid("file")).await.unwrap();
        let input = uid("file");
        upload(&store, owner, &input, 1).await;
        let create = |limit| {
            let (store, input) = (store.clone(), input.clone());
            async move {
                let id = uid("batch");
                let new = new_batch(&id, owner, &input);
                let mut w = store.begin_batch(&new).await.unwrap();
                w.add_items(&lines(40)).await.unwrap();
                w.finish(limit).await.unwrap()
            }
        };
        assert_eq!(
            create(100).await,
            Created::TooManyLines { stored: 80 },
            "cancelled batches count"
        );
        store.delete_batch_rows(&created[0].id).await.unwrap();
        assert!(matches!(create(100).await, Created::Batch(_)));
        // No limit.
        let last = batch(create(0).await);
        assert_eq!(stored().await.unwrap(), 120);
        for id in ids.iter().chain([&last.id]) {
            store.cancel_batch(id, owner).await.unwrap();
        }
    }

    /// An input file is not cleaned up while a batch is being created from it,
    /// and no batch is created from one that is being deleted.
    /// Integration test; runs only when `OBLETH_TEST_DATABASE_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_input_file_is_not_deleted_under_a_new_batch() {
        let _g = serial().lock().await;
        let Some(store) = store().await else {
            return;
        };
        let owner = JobOwner::key(Uuid::new_v4(), Uuid::new_v4());
        let first = make_batch(&store, owner, 1, Utc::now() + chrono::Duration::hours(1)).await;
        let input = first.input_file_id.as_str();
        store.cancel_batch(&first.id, owner).await.unwrap();
        store.advance_batches(&|| uid("file")).await.unwrap();
        last_used(&store, input, INPUT_GRACE_SECS + 1.0).await;
        let day = 86_400;
        let spent = || async {
            let files = store.claim_spent_batch_files(day, day, 1000).await.unwrap();
            files.iter().any(|f| f.id == input)
        };

        // The first batch has ended, and a second is being created: its file
        // is read, which takes a while, with nothing committed.
        assert!(store.use_batch_file(input).await.unwrap());
        assert!(!spent().await);
        let (id, never) = (uid("batch"), uid("batch"));
        let mut w = store
            .begin_batch(&new_batch(&id, owner, input))
            .await
            .unwrap();
        w.add_items(&lines(1)).await.unwrap();

        // Its owner deletes the file at the very moment the batch commits: the
        // delete waits, and finds the batch.
        let mut held = store.pool.begin().await.unwrap();
        sqlx::query("select 1 from batch_files where id = $1 for update")
            .bind(input)
            .execute(&mut *held)
            .await
            .unwrap();
        let commit = tokio::spawn(w.finish(0));
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let delete = {
            let (store, input) = (store.clone(), input.to_string());
            tokio::spawn(async move { store.claim_batch_file(&input).await.unwrap() })
        };
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        held.rollback().await.unwrap();
        assert!(matches!(commit.await.unwrap(), Ok(Created::Batch(_))));
        assert!(!delete.await.unwrap(), "a batch reads it");

        // Taken for deletion while another is being created: that one is not,
        // nor any later one, even when the deletion was given up half way.
        let w = store
            .begin_batch(&new_batch(&never, owner, input))
            .await
            .unwrap();
        store.cancel_batch(&id, owner).await.unwrap();
        store.advance_batches(&|| uid("file")).await.unwrap();
        assert!(store.claim_batch_file(input).await.unwrap());
        sqlx::query("update batch_files set cleanup_at = now() - interval '1 day' where id = $1")
            .bind(input)
            .execute(&store.pool)
            .await
            .unwrap();
        assert_eq!(w.finish(0).await.unwrap(), Created::InputGone);
        assert!(!store.use_batch_file(input).await.unwrap());
        assert!(store.get_batch_any(&never).await.unwrap().is_none());
        // The cleanup sees the deletion through.
        last_used(&store, input, INPUT_GRACE_SECS + 1.0).await;
        for b in [&first.id, &id] {
            store.delete_batch_rows(b).await.unwrap();
        }
        assert!(spent().await);
        store.delete_batch_file_row(input).await.unwrap();
    }
}
