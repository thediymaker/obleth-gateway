//! Knowledge-base storage: collections, documents, chunks, and chunk vectors.
//!
//! Vectors are stored as little-endian f32 `bytea` rather than pgvector. The
//! request hot path may not read Postgres, so vectors are only ever *stored*
//! here and searched in the proxy's in-memory slab — which means the extension
//! would buy nothing while costing every self-hoster a deployment requirement.

use std::collections::HashMap;

use sqlx::Row;
use uuid::Uuid;

use crate::{Result, Store, StoreError};

#[derive(Debug, Clone)]
pub struct KnowledgeCollection {
    pub id: Uuid,
    pub name: String,
    pub description: String,
    pub embedding_model: String,
    pub indexed_embedding_model: String,
    pub embedding_dim: i32,
    pub chunk_tokens: i32,
    pub chunk_overlap_tokens: i32,
    pub version: i64,
}

impl KnowledgeCollection {
    /// True when the operator changed the embedder but the active generation
    /// was built with a different one. Retrieval keeps working on the old
    /// vectors until a re-index actually runs.
    pub fn needs_reindex(&self) -> bool {
        !self.indexed_embedding_model.is_empty()
            && self.indexed_embedding_model != self.embedding_model
    }
}

fn row_to_collection(row: &sqlx::postgres::PgRow) -> KnowledgeCollection {
    KnowledgeCollection {
        id: row.get("id"),
        name: row.get("name"),
        description: row.get("description"),
        embedding_model: row.get("embedding_model"),
        indexed_embedding_model: row.get("indexed_embedding_model"),
        embedding_dim: row.get("embedding_dim"),
        chunk_tokens: row.get("chunk_tokens"),
        chunk_overlap_tokens: row.get("chunk_overlap_tokens"),
        version: row.get("version"),
    }
}

const COLLECTION_COLS: &str = "id, name, description, embedding_model, \
    indexed_embedding_model, embedding_dim, chunk_tokens, chunk_overlap_tokens, \
    version";

// A by-id lookup, update or delete of a missing row is `StoreError::NotFound`
// (`fetch_optional(..).ok_or(NotFound)`), the store's one rule, which the
// admin layer answers with 404.

/// True for Postgres SQLSTATE `40P01` (deadlock_detected) — an expected,
/// transient outcome of concurrent writers, safe to retry.
fn is_deadlock(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .and_then(|d| d.code())
        .is_some_and(|code| code == "40P01")
}

/// True for Postgres SQLSTATE `23505` (unique_violation) — specifically the
/// `knowledge_chunks_document_generation_ordinal_uq` index added to make a
/// same-document/same-generation double commit impossible at the storage
/// layer (see `0020_knowledge_chunk_unique.sql`). Deliberately NOT added to
/// `commit_document_generation`'s deadlock retry: unlike a deadlock, which
/// resolves once one of the two transactions proceeds, a losing worker here
/// is racing against chunk rows another worker already committed for this
/// exact `(document_id, generation)` — retrying the identical insert would
/// hit the same conflict again forever. Failing this attempt outright and
/// letting the indexer's existing `mark_document_failed` + reclaim-on-timeout
/// path pick the document back up is the correct recovery, not a retry loop.
fn is_unique_violation(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .and_then(|d| d.code())
        .is_some_and(|code| code == "23505")
}

impl Store {
    pub async fn create_collection(
        &self,
        name: &str,
        description: &str,
        embedding_model: &str,
    ) -> Result<KnowledgeCollection> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "insert into knowledge_collections (id, name, description, embedding_model)
             values ($1, $2, $3, $4) returning {COLLECTION_COLS}"
        )))
        .bind(Uuid::new_v4())
        .bind(name)
        .bind(description)
        .bind(embedding_model)
        .fetch_one(self.pool())
        .await?;
        Ok(row_to_collection(&row))
    }

    pub async fn list_collections(&self) -> Result<Vec<KnowledgeCollection>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select {COLLECTION_COLS} from knowledge_collections order by name"
        )))
        .fetch_all(self.pool())
        .await?;
        Ok(rows.iter().map(row_to_collection).collect())
    }

    pub async fn get_collection(&self, id: Uuid) -> Result<KnowledgeCollection> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select {COLLECTION_COLS} from knowledge_collections where id = $1"
        )))
        .bind(id)
        .fetch_optional(self.pool())
        .await?
        .ok_or(StoreError::NotFound)?;
        Ok(row_to_collection(&row))
    }

    pub async fn update_collection(
        &self,
        id: Uuid,
        name: &str,
        description: &str,
        embedding_model: &str,
        chunk_tokens: i32,
        chunk_overlap_tokens: i32,
    ) -> Result<KnowledgeCollection> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "update knowledge_collections
                set name = $2, description = $3, embedding_model = $4,
                    chunk_tokens = $5, chunk_overlap_tokens = $6, updated_at = now()
              where id = $1 returning {COLLECTION_COLS}"
        )))
        .bind(id)
        .bind(name)
        .bind(description)
        .bind(embedding_model)
        .bind(chunk_tokens)
        .bind(chunk_overlap_tokens)
        .fetch_optional(self.pool())
        .await?
        .ok_or(StoreError::NotFound)?;
        Ok(row_to_collection(&row))
    }

    /// Record which embedder built the active generation. Called only at
    /// generation flip, never when the operator edits the desired embedder.
    pub async fn set_indexed_embedder(
        &self,
        id: Uuid,
        model: &str,
        dim: i32,
    ) -> Result<KnowledgeCollection> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "update knowledge_collections
                set indexed_embedding_model = $2, embedding_dim = $3, updated_at = now()
              where id = $1 returning {COLLECTION_COLS}"
        )))
        .bind(id)
        .bind(model)
        .bind(dim)
        .fetch_optional(self.pool())
        .await?
        .ok_or(StoreError::NotFound)?;
        Ok(row_to_collection(&row))
    }

    /// Delete a collection and its documents; `NotFound` when there is none.
    pub async fn delete_collection(&self, id: Uuid) -> Result<()> {
        let deleted = sqlx::query("delete from knowledge_collections where id = $1")
            .bind(id)
            .execute(self.pool())
            .await?
            .rows_affected();
        if deleted == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }
}

/// Encode a vector as little-endian f32 bytes for the `bytea` column.
pub fn encode_vector(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for f in v {
        out.extend_from_slice(&f.to_le_bytes());
    }
    out
}

/// Decode a `bytea` vector. A length that is not a multiple of 4 means the row
/// is corrupt; return empty rather than a misaligned vector, because cosine
/// against a shifted vector produces a plausible-looking wrong answer instead
/// of an error.
pub fn decode_vector(bytes: &[u8]) -> Vec<f32> {
    if !bytes.len().is_multiple_of(4) {
        return Vec::new();
    }
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect()
}

#[derive(Debug, Clone)]
pub struct KnowledgeDocument {
    pub id: Uuid,
    pub collection_id: Uuid,
    pub title: String,
    pub filename: String,
    pub content_type: String,
    pub byte_size: i64,
    pub status: String,
    pub error: Option<String>,
    pub chunk_count: i32,
    pub active_generation: i32,
    pub indexed_embedding_model: String,
    pub indexing_started_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Set when a reindex is requested (upsert of identical content,
    /// `reindex_document`, or `reindex_collection_documents`) while this
    /// document is already `indexing`. Never makes the row claimable by
    /// itself -- `status` stays `indexing` so `claim_pending_document` can't
    /// double-claim it -- it only tells `commit_document_generation` to
    /// requeue (`pending`) instead of promote (`ready`) once the in-flight
    /// run finishes. Consumed (cleared) in that same commit, and cleared on
    /// `mark_document_failed` -- see the invariant note there.
    pub reindex_requested: bool,
}

/// One chunk awaiting insert. `embedding` is already normalized by the indexer.
#[derive(Debug, Clone)]
pub struct ChunkInsert {
    pub ordinal: i32,
    pub text: String,
    pub token_count: i32,
    pub embedding: Vec<f32>,
}

impl ChunkInsert {
    /// What the chunk adds to its collection's size: text characters plus
    /// embedding bytes, as `length(text) + octet_length(embedding)` counts
    /// them in Postgres.
    fn stored_bytes(&self) -> i64 {
        (self.text.chars().count() + self.embedding.len() * 4) as i64
    }
}

/// A document a collection serves chunks from (see
/// [`Store::active_documents`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveDocument {
    pub id: Uuid,
    pub generation: i32,
    pub title: String,
}

/// A chunk's vector and where it came from, without its text.
#[derive(Debug, Clone)]
pub struct ChunkVector {
    pub id: Uuid,
    pub document_id: Uuid,
    pub token_count: i32,
    pub embedding: Vec<f32>,
}

/// A chunk loaded for the proxy slab.
#[derive(Debug, Clone)]
pub struct KnowledgeChunk {
    pub id: Uuid,
    pub document_id: Uuid,
    pub text: String,
    pub token_count: i32,
    pub embedding: Vec<f32>,
}

/// Chunks per insert statement when a document's generation is committed.
const CHUNK_INSERT_ROWS: usize = 500;

/// A document's columns without its body: only the indexer reads the body, and
/// takes it from `claim_pending_document`.
const DOC_COLS: &str = "id, collection_id, title, filename, content_type, \
    byte_size, status, error, chunk_count, active_generation, indexed_embedding_model, \
    indexing_started_at, reindex_requested";

fn row_to_document(row: &sqlx::postgres::PgRow) -> KnowledgeDocument {
    KnowledgeDocument {
        id: row.get("id"),
        collection_id: row.get("collection_id"),
        title: row.get("title"),
        filename: row.get("filename"),
        content_type: row.get("content_type"),
        byte_size: row.get("byte_size"),
        status: row.get("status"),
        error: row.get("error"),
        chunk_count: row.get("chunk_count"),
        active_generation: row.get("active_generation"),
        indexed_embedding_model: row.get("indexed_embedding_model"),
        indexing_started_at: row.get("indexing_started_at"),
        reindex_requested: row.get("reindex_requested"),
    }
}

fn content_hash(content: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(content.as_bytes());
    format!("{:x}", h.finalize())
}

impl Store {
    /// Insert a document, or update the existing row when identical content
    /// already lives in this collection (matched on `(collection_id,
    /// content_hash)`).
    ///
    /// The conflict path is a real update, not a duplicate-suppressing
    /// no-op: it was previously `set title = title` (a no-op disguised as an
    /// update, needed only because `ON CONFLICT DO NOTHING` can't combine
    /// with `RETURNING` on the conflicting row), which silently discarded a
    /// re-upload's corrected title/filename/content_type while still
    /// reporting success. Since the match is on content, `content`/`byte_size`
    /// never actually change here — updating them anyway costs nothing and
    /// avoids a second special case if the hash function ever changes.
    ///
    /// Re-queues the document (`status = 'pending'`, `error` cleared) rather
    /// than leaving it alone: `content_type` selects the chunker's boundary
    /// strategy (e.g. CSV record boundaries vs. generic token windows), so a
    /// re-upload that corrects it can change how this document *should* have
    /// been chunked even though the bytes didn't change. This is also the
    /// re-upload's recovery path for a document a bad `content_type` guess
    /// previously sent to `failed` — distinct from, and unaffected by, the
    /// existing per-document "Reindex" action.
    ///
    /// If the document is currently `indexing`, `status` is left alone
    /// instead — flipping it to `pending` here would let
    /// `claim_pending_document` hand the same document to a second worker
    /// while the first is still embedding it, and nothing enforced that two
    /// workers can't both derive and commit the same next generation (see
    /// `0020_knowledge_chunk_unique.sql`, added after exactly that race).
    /// `reindex_requested` records the request instead; the in-flight
    /// worker's own `commit_document_generation` consults it once that run
    /// finishes and requeues the document then, rather than concurrently
    /// with it.
    pub async fn upsert_document(
        &self,
        collection_id: Uuid,
        title: &str,
        filename: &str,
        content_type: &str,
        content: &str,
    ) -> Result<KnowledgeDocument> {
        let hash = content_hash(content);
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "insert into knowledge_documents
                 (id, collection_id, title, filename, content_type, content,
                  content_hash, byte_size, status)
             values ($1, $2, $3, $4, $5, $6, $7, $8, 'pending')
             on conflict (collection_id, content_hash) do update
                 set title = excluded.title,
                     filename = excluded.filename,
                     content_type = excluded.content_type,
                     content = excluded.content,
                     byte_size = excluded.byte_size,
                     status = case
                                 when knowledge_documents.status = 'indexing'
                                 then knowledge_documents.status
                                 else 'pending'
                              end,
                     error = case
                                when knowledge_documents.status = 'indexing'
                                then knowledge_documents.error
                                else null
                             end,
                     indexing_started_at = case
                                when knowledge_documents.status = 'indexing'
                                then knowledge_documents.indexing_started_at
                                else null
                             end,
                     reindex_requested = (knowledge_documents.status = 'indexing')
             returning {DOC_COLS}"
        )))
        .bind(Uuid::new_v4())
        .bind(collection_id)
        .bind(title)
        .bind(filename)
        .bind(content_type)
        .bind(content)
        .bind(&hash)
        .bind(content.len() as i64)
        .fetch_one(self.pool())
        .await?;
        Ok(row_to_document(&row))
    }

    pub async fn list_documents(&self, collection_id: Uuid) -> Result<Vec<KnowledgeDocument>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select {DOC_COLS} from knowledge_documents
              where collection_id = $1 order by created_at desc"
        )))
        .bind(collection_id)
        .fetch_all(self.pool())
        .await?;
        Ok(rows.iter().map(row_to_document).collect())
    }

    /// Atomically take one document for indexing.
    ///
    /// Matches `pending` rows, and also `indexing` rows whose claim is older than
    /// `stale_after_secs` — a document stranded by a crash or deploy is otherwise
    /// unreachable, because claiming already moved it off `pending`.
    ///
    /// Recovery is timeout-based rather than a reset at startup: with more than
    /// one gateway replica, a booting replica would otherwise yank a document
    /// another replica is actively embedding.
    ///
    /// The staleness path deliberately lets two workers hold the same document
    /// at once — that overlap is how stranded work gets recovered at all, not
    /// a bug to be closed. Both workers derive the same generation from
    /// `doc.active_generation + 1`, but only one of them can actually persist
    /// chunks for it: `knowledge_chunks_document_generation_ordinal_uq` (see
    /// `0020_knowledge_chunk_unique.sql`) rejects the second writer's insert
    /// with SQLSTATE `23505`, and `commit_document_generation` lets that
    /// failure propagate rather than retrying it — a retry would just collide
    /// with the same rows the other worker already committed. The loser's
    /// document is picked up again by a later claim, not by retrying this
    /// commit.
    /// Returns the document with its body, the one read that loads it.
    pub async fn claim_pending_document(
        &self,
        stale_after_secs: i64,
    ) -> Result<Option<(KnowledgeDocument, String)>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "update knowledge_documents
                set status = 'indexing', indexing_started_at = now()
              where id = (
                  select id from knowledge_documents
                   where status = 'pending'
                      or (
                          status = 'indexing'
                          and indexing_started_at is not null
                          and indexing_started_at
                              < now() - make_interval(secs => $1::double precision)
                      )
                   order by created_at
                   for update skip locked
                   limit 1
              ) returning {DOC_COLS}, content"
        )))
        .bind(stale_after_secs)
        .fetch_optional(self.pool())
        .await?;
        Ok(row.map(|r| (row_to_document(&r), r.get("content"))))
    }

    /// Also clears `reindex_requested`: a queued reindex is only ever
    /// consumed by `commit_document_generation` reaching the `indexing ->
    /// pending`/`indexing -> ready` decision, which a failed run never
    /// reaches. Leaving the flag set on a `failed` row would strand it —
    /// `failed` is neither `indexing` (so the flag can never be consulted
    /// again by that CASE) nor claimable on its own (`claim_pending_document`
    /// only matches `pending`, or stale `indexing`) — so it would sit inert
    /// until whatever the operator does next (reindex, or a matching
    /// re-upload) overwrites it anyway. Clearing it here up front means a
    /// `failed` document always reads as "no reindex is queued", which is
    /// simpler to reason about than relying on every future caller to
    /// re-derive that the stale value happened to be harmless.
    pub async fn mark_document_failed(&self, id: Uuid, error: &str) -> Result<()> {
        sqlx::query(
            "update knowledge_documents
                set status = 'failed', error = $2, reindex_requested = false
              where id = $1",
        )
        .bind(id)
        .bind(error)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    pub async fn delete_document(&self, id: Uuid) -> Result<Uuid> {
        let row =
            sqlx::query("delete from knowledge_documents where id = $1 returning collection_id")
                .bind(id)
                .fetch_optional(self.pool())
                .await?
                .ok_or(StoreError::NotFound)?;
        Ok(row.try_get("collection_id")?)
    }

    /// Commit one document's freshly embedded chunks and make them live, in a
    /// single transaction.
    ///
    /// This is deliberately ONE method rather than a write step followed by a
    /// flip step. When those were separate (`write_generation` then
    /// `flip_document_generation`), a crash in between left the document
    /// `ready` with its generation un-promoted — neither `pending` nor
    /// `indexing`, so no retry path could ever reclaim it, while retrieval saw
    /// either nothing (first index) or permanently stale content (re-index).
    ///
    /// Because everything commits together, a crash anywhere leaves the
    /// document still `indexing`, which the staleness reclaim in
    /// `claim_pending_document` picks up.
    ///
    /// The delete below is scoped to `document_id`, not `collection_id`:
    /// generation numbers are per-document, so a collection-wide delete on
    /// `generation <> $2` would drop every other document's chunks too — that
    /// was the Task 2 round-1 defect. `<>` rather than `<` is intentional and
    /// safe here: it also garbage-collects a higher generation orphaned by a
    /// crashed indexer.
    ///
    /// Two indexers CAN hold the same document concurrently — the staleness
    /// reclaim in `claim_pending_document` deliberately claims a document a
    /// second time when the first worker's claim looks abandoned. What makes
    /// that safe is not mutual exclusion here; it is
    /// `knowledge_chunks_document_generation_ordinal_uq` (`0020`), which lets
    /// only one of the two commits actually persist chunks for a given
    /// `(document_id, generation)` — the loser's insert fails with `23505`
    /// and is not retried (see `is_unique_violation`).
    ///
    /// The collection-level `indexed_embedding_model` advances only once EVERY
    /// document in the collection has been built with the collection's desired
    /// `embedding_model`. That gate is what keeps a collection-wide re-embed
    /// from ever exposing two embedding spaces at once: documents already moved
    /// to the new embedder are excluded from the slab (see
    /// `load_active_chunks`) until the last one lands, so retrieval serves the
    /// complete old set throughout and switches atomically.
    ///
    /// Retries on a Postgres deadlock (`40P01`) up to `MAX_DEADLOCK_RETRIES`
    /// times (4 attempts total: the first try plus 3 retries). Concurrent
    /// commits for different documents/collections (possibly from different
    /// gateway replicas, or — in this crate's own test suite — different
    /// tests running in parallel) can occasionally deadlock over shared
    /// FK-checked rows; that is an expected, transient outcome of concurrent
    /// writers against the same tables, not a correctness bug, and the whole
    /// transaction is safe to retry verbatim (see the idempotency note
    /// above).
    pub async fn commit_document_generation(
        &self,
        collection_id: Uuid,
        document_id: Uuid,
        generation: i32,
        embedding_model: &str,
        embedding_dim: i32,
        chunks: &[ChunkInsert],
    ) -> Result<()> {
        const MAX_DEADLOCK_RETRIES: u32 = 3;
        let mut attempt = 0;
        loop {
            match self
                .commit_document_generation_once(
                    collection_id,
                    document_id,
                    generation,
                    embedding_model,
                    embedding_dim,
                    chunks,
                )
                .await
            {
                Err(StoreError::Db(ref e)) if is_deadlock(e) && attempt < MAX_DEADLOCK_RETRIES => {
                    attempt += 1;
                    continue;
                }
                other => return other,
            }
        }
    }

    async fn commit_document_generation_once(
        &self,
        collection_id: Uuid,
        document_id: Uuid,
        generation: i32,
        embedding_model: &str,
        embedding_dim: i32,
        chunks: &[ChunkInsert],
    ) -> Result<()> {
        if chunks.is_empty() {
            return Err(StoreError::Conflict("document produced no chunks".into()));
        }
        let mut tx = self.pool().begin().await?;

        // Replace anything already written for this generation, so a retry
        // after a partial run is idempotent.
        sqlx::query("delete from knowledge_chunks where document_id = $1 and generation = $2")
            .bind(document_id)
            .bind(generation)
            .execute(&mut *tx)
            .await?;
        // Chunks go in CHUNK_INSERT_ROWS at a time, one statement each.
        for part in chunks.chunks(CHUNK_INSERT_ROWS) {
            let ids: Vec<Uuid> = part.iter().map(|_| Uuid::new_v4()).collect();
            let ordinals: Vec<i32> = part.iter().map(|c| c.ordinal).collect();
            let texts: Vec<&str> = part.iter().map(|c| c.text.as_str()).collect();
            let tokens: Vec<i32> = part.iter().map(|c| c.token_count).collect();
            let vectors: Vec<Vec<u8>> = part.iter().map(|c| encode_vector(&c.embedding)).collect();
            let dims: Vec<i32> = part.iter().map(|c| c.embedding.len() as i32).collect();
            sqlx::query(
                "insert into knowledge_chunks
                     (id, document_id, collection_id, generation, ordinal, text,
                      token_count, embedding, embedding_dim)
                 select c.id, $2, $3, $4, c.ordinal, c.text, c.token_count, c.embedding, c.dim
                   from unnest($1::uuid[], $5::int[], $6::text[], $7::int[], $8::bytea[],
                               $9::int[])
                        as c(id, ordinal, text, token_count, embedding, dim)",
            )
            .bind(&ids)
            .bind(document_id)
            .bind(collection_id)
            .bind(generation)
            .bind(&ordinals)
            .bind(&texts)
            .bind(&tokens)
            .bind(&vectors)
            .bind(&dims)
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                if is_unique_violation(&e) {
                    StoreError::Conflict(
                        "another commit already wrote chunks for this document's generation".into(),
                    )
                } else {
                    StoreError::Db(e)
                }
            })?;
        }

        // Drop this document's other generations. Scoped to `document_id`:
        // other documents' chunks are untouched.
        sqlx::query("delete from knowledge_chunks where document_id = $1 and generation <> $2")
            .bind(document_id)
            .bind(generation)
            .execute(&mut *tx)
            .await?;

        // Promote the generation and mark the document ready — unless a
        // reindex was requested while this worker was embedding
        // (`upsert_document`/`reindex_document`/`reindex_collection_documents`
        // run concurrently with an in-flight `claim_pending_document`/commit
        // pair, since a document is only locked for the duration of each
        // individual query, not across the whole embed). Those call sites no
        // longer touch `status` directly when it is `indexing` — they set
        // `reindex_requested` instead, specifically so this document can
        // never become claimable a second time while this transaction is
        // still in flight (see `0020_knowledge_chunk_unique.sql` for what
        // that race used to allow). The chunks below are always valid and
        // published either way; only the post-commit state differs:
        //
        // - `reindex_requested` false: promote to `ready` as before.
        // - `reindex_requested` true: requeue to `pending` instead of
        //   promoting, so the request is not silently discarded, and the
        //   document becomes claimable again only now that this commit has
        //   finished — never concurrently with it. The flag is cleared in
        //   this same statement (`reindex_requested = false` whenever
        //   `status = 'indexing'`), so this requeue fires exactly once per
        //   request rather than looping forever on a stale flag.
        // - Anything else (defensive: status already isn't `indexing` at
        //   commit time): leave `status`/`reindex_requested` untouched.
        sqlx::query(
            "update knowledge_documents
                set active_generation = $2, indexed_embedding_model = $3,
                    chunk_count = $4, chunk_bytes = $5, indexed_at = now(),
                    status = case
                                when status = 'indexing' and reindex_requested then 'pending'
                                when status = 'indexing' then 'ready'
                                else status
                             end,
                    error = case when status = 'indexing' then null else error end,
                    indexing_started_at = case
                                when status = 'indexing' and reindex_requested then null
                                else indexing_started_at
                             end,
                    reindex_requested = case
                                when status = 'indexing' then false
                                else reindex_requested
                             end
              where id = $1",
        )
        .bind(document_id)
        .bind(generation)
        .bind(embedding_model)
        .bind(chunks.len() as i32)
        .bind(chunks.iter().map(ChunkInsert::stored_bytes).sum::<i64>())
        .execute(&mut *tx)
        .await?;

        // Advance the collection's embedder only when no document lags behind.
        // Deliberately does NOT touch `version` — see the unconditional bump below.
        sqlx::query(
            "update knowledge_collections c
                set indexed_embedding_model = $2, embedding_dim = $3, updated_at = now()
              where c.id = $1
                and not exists (
                    select 1 from knowledge_documents d
                     where d.collection_id = c.id
                       and d.status = 'ready'
                       and d.indexed_embedding_model <> c.embedding_model
                )",
        )
        .bind(collection_id)
        .bind(embedding_model)
        .bind(embedding_dim)
        .execute(&mut *tx)
        .await?;

        // Bump `version` unconditionally and exactly once. This document's chunks
        // changed, so every proxy must rebuild its slab regardless of whether the
        // collection's embedder advanced. (An earlier two-conditional-statement
        // form left a reachable gap where neither statement fired and version
        // never moved — see the correction doc for the live-Postgres proof.)
        sqlx::query(
            "update knowledge_collections set version = version + 1, updated_at = now()
              where id = $1",
        )
        .bind(collection_id)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(())
    }

    /// Bump `version` without a generation change, for deletes.
    pub async fn bump_collection_version(&self, collection_id: Uuid) -> Result<()> {
        sqlx::query(
            "update knowledge_collections set version = version + 1, updated_at = now()
              where id = $1",
        )
        .bind(collection_id)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Chunks retrievable right now, excluding one document's own active
    /// chunks: each *other* document's own active generation, gated to
    /// documents whose embedder matches the collection's — a document
    /// mid-reindex to a new embedder is excluded until the whole collection
    /// has caught up (see `commit_document_generation`), so the count never
    /// includes a mixed embedding space. Pass a document id that cannot
    /// belong to this collection (e.g. a fresh `Uuid::new_v4()`) to get the
    /// unscoped total.
    ///
    /// The indexer sizes a re-index against the chunk cap by adding this
    /// count to the document's *new, incoming* chunk count. A document's
    /// existing chunks stay active until the new generation commits — so an
    /// unscoped count as "existing" would double-count that document: once
    /// as its still-active old generation, again as the incoming new one.
    /// That refuses a same-size (or shrinking) re-index of a document that
    /// alone makes up a large share of the cap, with advice ("delete
    /// documents or raise the cap") that doesn't fix anything, since storage
    /// would not actually have grown. Excluding the document being
    /// re-indexed here makes "existing" mean "everything that will still be
    /// active after this document's new generation replaces its old one".
    ///
    /// (There used to be a separate unscoped `collection_chunk_count`; it was
    /// removed once its only production caller switched to this method,
    /// rather than leave a same-shaped, test-only twin of the query around
    /// for a future caller to pick the wrong one by name.)
    pub async fn collection_chunk_count_excluding(
        &self,
        collection_id: Uuid,
        exclude_document_id: Uuid,
    ) -> Result<i64> {
        let row = sqlx::query(
            "select coalesce(sum(d.chunk_count), 0)::bigint as n
               from knowledge_documents d
               join knowledge_collections c on c.id = d.collection_id
              where d.collection_id = $1
                and d.indexed_embedding_model = c.indexed_embedding_model
                and d.id <> $2",
        )
        .bind(collection_id)
        .bind(exclude_document_id)
        .fetch_one(self.pool())
        .await?;
        Ok(row.try_get("n")?)
    }

    /// Chunk count and approximate stored bytes per collection, for the
    /// dashboard's size display: the documents' active generations whose
    /// embedder matches the collection's (the same scope as
    /// `collection_chunk_count_excluding`), so the size matches what is
    /// retrievable. Read from the document rows, which carry each active
    /// generation's count and bytes, not from the chunk table.
    pub async fn collection_sizes(&self) -> Result<Vec<(Uuid, i64, i64)>> {
        self.sizes_where(None).await
    }

    /// [`Self::collection_sizes`] for one collection; zeros for one with no
    /// retrievable chunks.
    pub async fn collection_size(&self, id: Uuid) -> Result<(i64, i64)> {
        Ok(self
            .sizes_where(Some(id))
            .await?
            .first()
            .map(|(_, chunks, bytes)| (*chunks, *bytes))
            .unwrap_or((0, 0)))
    }

    async fn sizes_where(&self, id: Option<Uuid>) -> Result<Vec<(Uuid, i64, i64)>> {
        let rows = sqlx::query(
            "select c.id as id,
                    coalesce(sum(d.chunk_count), 0)::bigint as chunks,
                    coalesce(sum(d.chunk_bytes), 0)::bigint as bytes
               from knowledge_collections c
               left join knowledge_documents d
                 on d.collection_id = c.id
                and d.indexed_embedding_model = c.indexed_embedding_model
              where $1::uuid is null or c.id = $1
              group by c.id",
        )
        .bind(id)
        .fetch_all(self.pool())
        .await?;
        Ok(rows
            .iter()
            .map(|r| (r.get("id"), r.get("chunks"), r.get("bytes")))
            .collect())
    }

    /// Load a collection's retrievable chunks for the proxy slab: each
    /// document's own active generation, gated to documents whose embedder
    /// matches the collection's (the mixed-embedding-space guard — see
    /// `commit_document_generation`). Ordered by document then ordinal so chunk
    /// order is stable within a document.
    /// Background-loop use only — never call this from the request path.
    pub async fn load_active_chunks(&self, collection_id: Uuid) -> Result<Vec<KnowledgeChunk>> {
        self.active_chunks_where(collection_id, None).await
    }

    /// [`Self::load_active_chunks`] for the given documents only, for
    /// reloading the documents that changed since a slab was built.
    pub async fn load_active_chunks_of(
        &self,
        collection_id: Uuid,
        document_ids: &[Uuid],
    ) -> Result<Vec<KnowledgeChunk>> {
        self.active_chunks_where(collection_id, Some(document_ids))
            .await
    }

    async fn active_chunks_where(
        &self,
        collection_id: Uuid,
        document_ids: Option<&[Uuid]>,
    ) -> Result<Vec<KnowledgeChunk>> {
        let rows = sqlx::query(
            "select k.id as id, k.document_id as document_id, k.text as text,
                    k.token_count as token_count, k.embedding as embedding
               from knowledge_chunks k
               join knowledge_documents d on d.id = k.document_id
               join knowledge_collections c on c.id = k.collection_id
              where k.collection_id = $1
                and k.generation = d.active_generation
                and d.indexed_embedding_model = c.indexed_embedding_model
                and ($2::uuid[] is null or k.document_id = any($2))
              order by k.document_id, k.ordinal",
        )
        .bind(collection_id)
        .bind(document_ids)
        .fetch_all(self.pool())
        .await?;
        Ok(rows
            .iter()
            .map(|r| KnowledgeChunk {
                id: r.get("id"),
                document_id: r.get("document_id"),
                text: r.get("text"),
                token_count: r.get("token_count"),
                embedding: decode_vector(r.get::<&[u8], _>("embedding")),
            })
            .collect())
    }

    /// The documents whose chunks a collection serves (their embedder
    /// matches the collection's), each with its active generation and title:
    /// what a slab compares against to reload only what changed.
    pub async fn active_documents(&self, collection_id: Uuid) -> Result<Vec<ActiveDocument>> {
        let rows = sqlx::query(
            "select d.id, d.active_generation, d.title
               from knowledge_documents d
               join knowledge_collections c on c.id = d.collection_id
              where d.collection_id = $1
                and d.chunk_count > 0
                and d.indexed_embedding_model = c.indexed_embedding_model
              order by d.id",
        )
        .bind(collection_id)
        .fetch_all(self.pool())
        .await?;
        Ok(rows
            .iter()
            .map(|r| ActiveDocument {
                id: r.get("id"),
                generation: r.get("active_generation"),
                title: r.get("title"),
            })
            .collect())
    }

    /// A collection's retrievable chunks without their text, for scoring a
    /// query (the admin search preview): the same scope and order as
    /// [`Self::load_active_chunks`]. Fetch the text of the hits with
    /// [`Self::chunk_texts`].
    pub async fn load_chunk_vectors(&self, collection_id: Uuid) -> Result<Vec<ChunkVector>> {
        let rows = sqlx::query(
            "select k.id as id, k.document_id as document_id,
                    k.token_count as token_count, k.embedding as embedding
               from knowledge_chunks k
               join knowledge_documents d on d.id = k.document_id
               join knowledge_collections c on c.id = k.collection_id
              where k.collection_id = $1
                and k.generation = d.active_generation
                and d.indexed_embedding_model = c.indexed_embedding_model
              order by k.document_id, k.ordinal",
        )
        .bind(collection_id)
        .fetch_all(self.pool())
        .await?;
        Ok(rows
            .iter()
            .map(|r| ChunkVector {
                id: r.get("id"),
                document_id: r.get("document_id"),
                token_count: r.get("token_count"),
                embedding: decode_vector(r.get::<&[u8], _>("embedding")),
            })
            .collect())
    }

    /// The text of the given chunks.
    pub async fn chunk_texts(&self, ids: &[Uuid]) -> Result<HashMap<Uuid, String>> {
        let rows = sqlx::query("select id, text from knowledge_chunks where id = any($1)")
            .bind(ids)
            .fetch_all(self.pool())
            .await?;
        Ok(rows.iter().map(|r| (r.get("id"), r.get("text"))).collect())
    }

    /// Collections a model grounds on. Used by the admin API to render the
    /// current attachment set for one model.
    pub async fn model_collection_ids(&self, model_id: Uuid) -> Result<Vec<Uuid>> {
        let rows = sqlx::query(
            "select collection_id from model_knowledge_collections where model_id = $1",
        )
        .bind(model_id)
        .fetch_all(self.pool())
        .await?;
        Ok(rows.iter().map(|r| r.get("collection_id")).collect())
    }

    /// Every model's collection attachments in one query, grouped by model.
    ///
    /// Used by `Store::all_resolved_models` (the proxy boot warm path, and the
    /// 15s registry refresh) so cost stays flat regardless of model count —
    /// one query over the whole join table rather than one per model.
    pub async fn all_model_collection_ids(&self) -> Result<HashMap<Uuid, Vec<Uuid>>> {
        let rows = sqlx::query("select model_id, collection_id from model_knowledge_collections")
            .fetch_all(self.pool())
            .await?;
        let mut out: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
        for row in &rows {
            out.entry(row.get("model_id"))
                .or_default()
                .push(row.get("collection_id"));
        }
        Ok(out)
    }

    /// Which of the given ids are real collections, checked in one query
    /// rather than one per id. Used to validate a caller-supplied attachment
    /// list before writing it, instead of relying on the FK to reject a bad
    /// id (which would otherwise surface as an opaque 500).
    pub async fn existing_collection_ids(&self, ids: &[Uuid]) -> Result<Vec<Uuid>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query("select id from knowledge_collections where id = any($1)")
            .bind(ids)
            .fetch_all(self.pool())
            .await?;
        Ok(rows.iter().map(|r| r.get("id")).collect())
    }

    /// Replace a model's full set of knowledge-collection attachments. A
    /// non-empty set also grants the `knowledge` boon in the same transaction,
    /// since retrieval needs both and a model with only the attachment silently
    /// answers without context. An empty set leaves `boons` as it is: the boon
    /// is also the operator's own switch, and with no collections it does
    /// nothing anyway.
    pub async fn set_model_collections(&self, model_id: Uuid, ids: &[Uuid]) -> Result<()> {
        let mut tx = self.pool().begin().await?;
        sqlx::query("delete from model_knowledge_collections where model_id = $1")
            .bind(model_id)
            .execute(&mut *tx)
            .await?;
        for id in ids {
            sqlx::query(
                "insert into model_knowledge_collections (model_id, collection_id)
                 values ($1, $2) on conflict do nothing",
            )
            .bind(model_id)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        if !ids.is_empty() {
            sqlx::query(
                "update models set boons = boons || '[\"knowledge\"]'::jsonb, updated_at = now()
                  where id = $1 and not boons @> '[\"knowledge\"]'::jsonb",
            )
            .bind(model_id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Reset every document in a collection back to `pending`, clearing any
    /// prior error, so a manual re-index requeues the whole collection for the
    /// background indexer. Returns the number of documents requeued.
    /// Reset every document in a collection back to `pending` for a fresh
    /// index. A document that is currently `indexing` is left alone (see
    /// `upsert_document` for why) and instead has `reindex_requested` set, so
    /// its own in-flight `commit_document_generation` requeues it once that
    /// run finishes rather than a second worker claiming it concurrently.
    pub async fn reindex_collection_documents(&self, collection_id: Uuid) -> Result<u64> {
        let result = sqlx::query(
            "update knowledge_documents
                set status = case when status = 'indexing' then status else 'pending' end,
                    error = case when status = 'indexing' then error else null end,
                    indexing_started_at = case
                                              when status = 'indexing' then indexing_started_at
                                              else null
                                           end,
                    reindex_requested = (status = 'indexing')
              where collection_id = $1",
        )
        .bind(collection_id)
        .execute(self.pool())
        .await?;
        Ok(result.rows_affected())
    }

    /// Reset a single document back to `pending`, clearing any prior error.
    /// Leaves `status` alone if it is currently `indexing` and sets
    /// `reindex_requested` instead — see `upsert_document` for why.
    pub async fn reindex_document(&self, id: Uuid) -> Result<KnowledgeDocument> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "update knowledge_documents
                set status = case when status = 'indexing' then status else 'pending' end,
                    error = case when status = 'indexing' then error else null end,
                    indexing_started_at = case
                                              when status = 'indexing' then indexing_started_at
                                              else null
                                           end,
                    reindex_requested = (status = 'indexing')
              where id = $1
              returning {DOC_COLS}"
        )))
        .bind(id)
        .fetch_optional(self.pool())
        .await?
        .ok_or(StoreError::NotFound)?;
        Ok(row_to_document(&row))
    }
}

/// One scored candidate: an index into the caller's vector slice, and its
/// cosine similarity to the query.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Scored {
    pub index: usize,
    pub score: f32,
}

/// The dot product of two equal-length vectors, summed in eight lanes so the
/// compiler can use SIMD; the lanes are added at the end, so the result can
/// differ from a left-to-right sum in the last bits.
pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    const LANES: usize = 8;
    let (a_body, a_tail) = a.as_chunks::<LANES>();
    let (b_body, b_tail) = b.as_chunks::<LANES>();
    let mut acc = [0.0f32; LANES];
    for (x, y) in a_body.iter().zip(b_body) {
        for i in 0..LANES {
            acc[i] += x[i] * y[i];
        }
    }
    let tail: f32 = a_tail.iter().zip(b_tail).map(|(x, y)| x * y).sum();
    acc.iter().sum::<f32>() + tail
}

/// Rank `vectors` against `query` by cosine similarity, keeping the best
/// `top_k` at or above `min_score`.
///
/// Both sides are expected to be unit-normalized at write time, so this is a
/// plain dot product. Vectors whose dimension differs from the query are
/// skipped: they come from a different embedding space, where a similarity
/// score is meaningless rather than merely low. This is a pure function that
/// cannot fail, so it takes no `Result`; the proxy's retrieval path uses it
/// too (a later task), which is why it lives here rather than in
/// `obleth-admin`.
///
/// Returned hits are sorted in descending score order -- callers (the admin
/// preview's `would_inject` token-budget walk, and the boon's own packing)
/// rely on that ordering rather than re-sorting themselves.
///
/// `vectors` is generic over any iterator of `&[f32]` rather than
/// `&[Vec<f32>]` so a caller holding vectors behind another layer of
/// indirection (the proxy's `SlabChunk::embedding`) can pass borrowed slices
/// straight through — at the collection chunk cap (100k chunks x 768 dims)
/// materializing an intermediate `Vec<Vec<f32>>` on every request-path
/// retrieval would allocate and copy ~300MB per call for no reason.
pub fn score_against<'a, I>(query: &[f32], vectors: I, top_k: usize, min_score: f32) -> Vec<Scored>
where
    I: IntoIterator<Item = &'a [f32]>,
{
    // No `vectors.is_empty()` guard here: an arbitrary `IntoIterator` cannot
    // report emptiness up front, and an empty iterator already falls out of
    // the chain below with an empty result, so the guard would be redundant.
    if query.is_empty() || top_k == 0 {
        return Vec::new();
    }
    let mut scored: Vec<Scored> = vectors
        .into_iter()
        .enumerate()
        .filter(|(_, v)| v.len() == query.len())
        .map(|(index, v)| Scored {
            index,
            score: dot(query, v),
        })
        // A NaN sorts ABOVE every real number under `total_cmp`, so an
        // unfiltered NaN from a corrupt stored vector would rank first and be
        // injected ahead of every genuine match. Skip it instead. (An
        // infinite score, e.g. from an infinite component in a corrupt
        // vector, is caught by the same check.)
        .filter(|s| s.score.is_finite())
        .filter(|s| s.score >= min_score)
        .collect();
    // Best first, ties by position, so the result does not depend on how the
    // selection below happened to partition. Only the best `top_k` are
    // sorted: the rest are cut off by a linear-time selection first.
    let better = |a: &Scored, b: &Scored| b.score.total_cmp(&a.score).then(a.index.cmp(&b.index));
    if scored.len() > top_k {
        scored.select_nth_unstable_by(top_k - 1, better);
        scored.truncate(top_k);
    }
    scored.sort_unstable_by(better);
    debug_assert!(
        scored.windows(2).all(|w| w[0].score >= w[1].score),
        "score_against must return hits in descending score order; \
         `would_inject` packing and the boon's token budget both rely on it"
    );
    scored
}

#[cfg(test)]
mod tests {
    use super::{dot, score_against};

    /// The selection-based ranking keeps what a full stable sort by score
    /// kept, in the same order, and the lane-summed dot matches a plain sum.
    #[test]
    fn the_top_k_matches_a_full_sort() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            // Coarse values, so equal scores (ties) actually occur.
            ((seed % 9) as f32 - 4.0) / 4.0
        };
        for dims in [3usize, 8, 13, 64] {
            let query: Vec<f32> = (0..dims).map(|_| next()).collect();
            let vectors: Vec<Vec<f32>> = (0..500)
                .map(|_| (0..dims).map(|_| next()).collect())
                .collect();
            for v in &vectors {
                let plain: f32 = query.iter().zip(v).map(|(a, b)| a * b).sum();
                assert!((dot(&query, v) - plain).abs() < 1e-4);
            }
            for top_k in [1usize, 5, 37, 500, 900] {
                let mut want: Vec<(usize, f32)> = vectors
                    .iter()
                    .enumerate()
                    .map(|(i, v)| (i, dot(&query, v)))
                    .collect();
                want.sort_by(|a, b| b.1.total_cmp(&a.1));
                want.truncate(top_k);
                let got: Vec<(usize, f32)> =
                    score_against(&query, vectors.iter().map(Vec::as_slice), top_k, f32::MIN)
                        .into_iter()
                        .map(|s| (s.index, s.score))
                        .collect();
                assert_eq!(got, want, "dims {dims}, top_k {top_k}");
            }
        }
    }

    /// Migrate the test database exactly once per test binary.
    ///
    /// Every test calling `migrate()` meant N parallel threads each running the
    /// full DDL script. The migration advisory lock serialized those against
    /// each other, but the DDL inside takes ACCESS EXCLUSIVE locks that conflict
    /// with other tests' concurrent DML, which deadlocked intermittently.
    ///
    /// Re-runnability is asserted HERE rather than in a test body: we migrate
    /// twice inside this initialiser, while every other test is still awaiting
    /// it and therefore issuing no DML at all. If the second run fails, init
    /// panics and the whole suite fails — a louder signal than one test failing.
    /// The integration store, with the suite-wide lock held for the test's
    /// duration: these tests share the database with the main suite, which
    /// serialises every DB test the same way. `None` (the test skips) only when
    /// `OBLETH_TEST_DATABASE_URL` is unset outside CI; see `test_db_url`.
    async fn test_store() -> Option<(crate::Store, tokio::sync::MutexGuard<'static, ()>)> {
        let url = crate::test_support::test_db_url()?;
        let guard = crate::test_support::serial().lock().await;
        let store = crate::Store::connect(&url).await.expect("connect");
        store.migrate().await.expect("migrate test database");
        Some((store, guard))
    }

    /// Every migration runs on every boot, so it must be re-runnable: a second
    /// `migrate()` on an already migrated database must be a no-op.
    #[tokio::test]
    async fn migrate_is_rerunnable() {
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        store
            .migrate()
            .await
            .expect("migrations must be re-runnable");
    }

    /// A lookup, an update or a delete of a missing row is `NotFound`, the
    /// store's one rule, not a database error.
    #[tokio::test]
    async fn a_missing_collection_or_document_is_not_found() {
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let missing = uuid::Uuid::new_v4();
        assert!(matches!(
            store.get_collection(missing).await,
            Err(crate::StoreError::NotFound)
        ));
        assert!(matches!(
            store.delete_document(missing).await,
            Err(crate::StoreError::NotFound)
        ));
        assert!(matches!(
            store.set_indexed_embedder(missing, "m", 2).await,
            Err(crate::StoreError::NotFound)
        ));
    }

    #[tokio::test]
    async fn create_and_get_collection() {
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let name = format!("policies-{}", uuid::Uuid::new_v4());
        let created = store
            .create_collection(&name, "HR policies", "qwen4-embedding")
            .await
            .expect("create");
        assert_eq!(created.name, name);
        assert_eq!(created.embedding_model, "qwen4-embedding");
        assert_eq!(created.version, 0);
        // Not yet indexed, so there is no embedder on record and no dimension.
        assert_eq!(created.indexed_embedding_model, "");
        assert_eq!(created.embedding_dim, 0);

        let fetched = store.get_collection(created.id).await.expect("get");
        assert_eq!(fetched.id, created.id);

        store.delete_collection(created.id).await.expect("delete");
        assert!(store.get_collection(created.id).await.is_err());
    }

    #[tokio::test]
    async fn needs_reindex_when_embedder_differs() {
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let name = format!("catalog-{}", uuid::Uuid::new_v4());
        let c = store
            .create_collection(&name, "", "embed-a")
            .await
            .expect("create");
        // Nothing indexed yet, so this is not a re-index prompt.
        assert!(!c.needs_reindex());

        let c = store
            .set_indexed_embedder(c.id, "embed-a", 768)
            .await
            .expect("flip");
        assert!(!c.needs_reindex());

        let c = store
            .update_collection(c.id, &c.name, &c.description, "embed-b", 400, 50)
            .await
            .expect("update");
        assert!(
            c.needs_reindex(),
            "changing the embedder must flag re-index"
        );

        store.delete_collection(c.id).await.ok();
    }

    #[test]
    fn vector_roundtrips_through_bytea() {
        let v = vec![0.5f32, -0.25, 0.0, 1.0];
        let bytes = super::encode_vector(&v);
        assert_eq!(bytes.len(), v.len() * 4);
        assert_eq!(super::decode_vector(&bytes), v);
    }

    #[test]
    fn decode_rejects_truncated_vector() {
        // A short read must yield nothing rather than a silently wrong vector:
        // cosine against a misaligned vector is wrong, not an error.
        assert!(super::decode_vector(&[0u8; 7]).is_empty());
    }

    #[tokio::test]
    async fn upsert_document_dedupes_by_content_hash() {
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let c = store
            .create_collection(&format!("dedupe-{}", uuid::Uuid::new_v4()), "", "e")
            .await
            .expect("collection");

        let a = store
            .upsert_document(c.id, "Policy", "policy.md", "text/markdown", "same body")
            .await
            .expect("first");
        let b = store
            .upsert_document(
                c.id,
                "Policy renamed",
                "policy-v2.md",
                "text/markdown",
                "same body",
            )
            .await
            .expect("second");
        assert_eq!(a.id, b.id, "identical content must not create a second row");
        // The conflict path must be a real update, not `set title = title`
        // disguised as one -- a re-upload correcting the title/filename must
        // not silently discard the correction while still reporting success.
        assert_eq!(b.title, "Policy renamed");
        assert_eq!(b.filename, "policy-v2.md");

        let docs = store.list_documents(c.id).await.expect("list");
        assert_eq!(docs.len(), 1);
        store.delete_collection(c.id).await.ok();
    }

    #[tokio::test]
    async fn reupload_of_identical_content_requeues_a_failed_document() {
        // A bad `content_type` guess (or an upstream hiccup) can send a
        // document to `failed`. Re-uploading the same bytes under a
        // corrected filename/content type is a real recovery path distinct
        // from the "Reindex" action, and must actually requeue the document
        // rather than leaving it stuck `failed` while reporting success.
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let c = store
            .create_collection(&format!("recover-{}", uuid::Uuid::new_v4()), "", "e")
            .await
            .expect("collection");
        let a = store
            .upsert_document(c.id, "Ledger", "ledger.txt", "text/plain", "a,b,c\n1,2,3")
            .await
            .expect("first");
        store
            .mark_document_failed(a.id, "unsupported file type")
            .await
            .expect("mark failed");

        let b = store
            .upsert_document(c.id, "Ledger", "ledger.csv", "text/csv", "a,b,c\n1,2,3")
            .await
            .expect("reupload");
        assert_eq!(a.id, b.id, "identical content must update the same row");
        assert_eq!(b.status, "pending", "must requeue rather than stay failed");
        assert_eq!(b.error, None, "the stale failure reason must be cleared");
        assert_eq!(b.content_type, "text/csv");

        store.delete_collection(c.id).await.ok();
    }

    #[tokio::test]
    async fn duplicate_document_generation_ordinal_is_rejected_by_the_unique_index() {
        // Direct proof that `knowledge_chunks_document_generation_ordinal_uq`
        // (migration 0020) holds: two chunk rows for the same
        // `(document_id, generation, ordinal)` can never both persist.
        // Exercised with two raw inserts rather than two racing
        // `commit_document_generation` calls, since the real race is a
        // timing-dependent scheduling accident this test would rather not
        // depend on to be deterministic -- the index is what makes the
        // outcome deterministic regardless of timing, so asserting on the
        // index directly is the more honest test.
        //
        // Failing mutation: dropping the `create unique index ... on
        // knowledge_chunks (document_id, generation, ordinal)` statement (or
        // skipping migration 0020) makes the second insert below succeed
        // instead of erroring, and this test fails.
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let c = store
            .create_collection(&format!("dup-{}", uuid::Uuid::new_v4()), "", "embed-a")
            .await
            .expect("collection");
        let a = store
            .upsert_document(c.id, "Doc A", "a.md", "text/markdown", "body a")
            .await
            .expect("doc a");

        sqlx::query(
            "insert into knowledge_chunks
                 (id, document_id, collection_id, generation, ordinal, text,
                  token_count, embedding, embedding_dim)
             values ($1, $2, $3, 1, 0, 'first', 1, $4, 2)",
        )
        .bind(uuid::Uuid::new_v4())
        .bind(a.id)
        .bind(c.id)
        .bind(super::encode_vector(&[1.0, 0.0]))
        .execute(store.pool())
        .await
        .expect("first insert must succeed");

        let second = sqlx::query(
            "insert into knowledge_chunks
                 (id, document_id, collection_id, generation, ordinal, text,
                  token_count, embedding, embedding_dim)
             values ($1, $2, $3, 1, 0, 'second', 1, $4, 2)",
        )
        .bind(uuid::Uuid::new_v4())
        .bind(a.id)
        .bind(c.id)
        .bind(super::encode_vector(&[0.0, 1.0]))
        .execute(store.pool())
        .await;

        let err = second.expect_err(
            "a second row at the same (document, generation, ordinal) must be rejected",
        );
        assert!(
            super::is_unique_violation(&err),
            "must fail specifically as a unique violation (23505), not some other error: {err}"
        );

        store.delete_collection(c.id).await.ok();
    }

    #[tokio::test]
    async fn a_large_document_commits_every_chunk_in_order() {
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let c = store
            .create_collection(&format!("large-{}", uuid::Uuid::new_v4()), "", "embed-a")
            .await
            .expect("collection");
        let d = store
            .upsert_document(c.id, "Large", "large.md", "text/markdown", "a large body")
            .await
            .expect("doc");
        // More than several insert statements' worth.
        let chunks: Vec<super::ChunkInsert> = (0..6_000)
            .map(|i| super::ChunkInsert {
                ordinal: i,
                text: format!("chunk {i}"),
                token_count: 2,
                embedding: vec![i as f32, 1.0],
            })
            .collect();
        mark_indexing(&store, d.id).await;
        store
            .commit_document_generation(c.id, d.id, 1, "embed-a", 2, &chunks)
            .await
            .expect("commit");
        let loaded = store.load_active_chunks(c.id).await.expect("load");
        assert_eq!(loaded.len(), 6_000);
        assert_eq!(loaded[5_999].text, "chunk 5999");
        assert_eq!(loaded[5_999].embedding, vec![5_999.0, 1.0]);
        // A retry of the same generation replaces what it wrote.
        mark_indexing(&store, d.id).await;
        let again = store
            .commit_document_generation(c.id, d.id, 1, "embed-a", 2, &chunks[..1])
            .await;
        assert!(
            again.is_ok(),
            "a retry of the same generation replaces its own rows"
        );
        store.delete_collection(c.id).await.ok();
    }

    #[tokio::test]
    async fn indexing_a_second_document_preserves_the_first() {
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let c = store
            .create_collection(&format!("multi-{}", uuid::Uuid::new_v4()), "", "embed-a")
            .await
            .expect("collection");
        let a = store
            .upsert_document(c.id, "Doc A", "a.md", "text/markdown", "body a")
            .await
            .expect("doc a");
        let b = store
            .upsert_document(c.id, "Doc B", "b.md", "text/markdown", "body b")
            .await
            .expect("doc b");

        mark_indexing(&store, a.id).await;
        store
            .commit_document_generation(
                c.id,
                a.id,
                1,
                "embed-a",
                2,
                &[super::ChunkInsert {
                    ordinal: 0,
                    text: "chunk a".into(),
                    token_count: 2,
                    embedding: vec![1.0, 0.0],
                }],
            )
            .await
            .expect("commit a");

        mark_indexing(&store, b.id).await;
        store
            .commit_document_generation(
                c.id,
                b.id,
                1,
                "embed-a",
                2,
                &[super::ChunkInsert {
                    ordinal: 0,
                    text: "chunk b".into(),
                    token_count: 2,
                    embedding: vec![0.0, 1.0],
                }],
            )
            .await
            .expect("commit b");

        // The original defect: indexing Doc B deleted Doc A's chunks.
        let chunks = store.load_active_chunks(c.id).await.expect("load");
        assert_eq!(chunks.len(), 2, "both documents must remain retrievable");
        let texts: Vec<&str> = chunks.iter().map(|k| k.text.as_str()).collect();
        assert!(texts.contains(&"chunk a"));
        assert!(texts.contains(&"chunk b"));

        store.delete_collection(c.id).await.ok();
    }

    #[tokio::test]
    async fn a_documents_own_reindex_replaces_only_its_chunks() {
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let c = store
            .create_collection(&format!("reidx-{}", uuid::Uuid::new_v4()), "", "embed-a")
            .await
            .expect("collection");
        let a = store
            .upsert_document(c.id, "Doc A", "a.md", "text/markdown", "body a")
            .await
            .expect("doc a");

        mark_indexing(&store, a.id).await;
        store
            .commit_document_generation(
                c.id,
                a.id,
                1,
                "embed-a",
                2,
                &[super::ChunkInsert {
                    ordinal: 0,
                    text: "old".into(),
                    token_count: 1,
                    embedding: vec![1.0, 0.0],
                }],
            )
            .await
            .expect("gen 1");

        mark_indexing(&store, a.id).await;
        store
            .commit_document_generation(
                c.id,
                a.id,
                2,
                "embed-a",
                2,
                &[super::ChunkInsert {
                    ordinal: 0,
                    text: "new".into(),
                    token_count: 1,
                    embedding: vec![0.0, 1.0],
                }],
            )
            .await
            .expect("gen 2");

        let chunks = store.load_active_chunks(c.id).await.expect("load");
        assert_eq!(chunks.len(), 1, "the old generation must be gone");
        assert_eq!(chunks[0].text, "new");

        store.delete_collection(c.id).await.ok();
    }

    /// The chunk-table aggregate the sizes used to be read from, as the
    /// reference the document-row figures must match.
    async fn sizes_from_chunks(store: &crate::Store, collection_id: uuid::Uuid) -> (i64, i64) {
        let row = sqlx::query(
            "select count(k.id) as chunks,
                    coalesce(sum(length(k.text) + octet_length(k.embedding)), 0)::bigint as bytes
               from knowledge_collections c
               left join knowledge_documents d on d.collection_id = c.id
               left join knowledge_chunks k
                 on k.document_id = d.id
                and k.generation = d.active_generation
                and d.indexed_embedding_model = c.indexed_embedding_model
              where c.id = $1",
        )
        .bind(collection_id)
        .fetch_one(store.pool())
        .await
        .expect("reference sizes");
        use sqlx::Row;
        (row.get("chunks"), row.get("bytes"))
    }

    /// Sizes and the cap count come from document rows and agree with the
    /// chunk table through a commit, a re-index to a different size, a
    /// pending upload, and a delete.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn sizes_from_document_rows_match_the_chunk_table() {
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let c = store
            .create_collection(&format!("size-{}", uuid::Uuid::new_v4()), "", "embed-a")
            .await
            .expect("collection");
        let chunks = |prefix: &str, n: i32, dim: usize| -> Vec<super::ChunkInsert> {
            (0..n)
                .map(|i| super::ChunkInsert {
                    ordinal: i,
                    text: format!("{prefix}-chunk-{i} \u{e9}t\u{e9}"),
                    token_count: 2,
                    embedding: vec![0.5; dim],
                })
                .collect()
        };
        let agree = |label: &'static str| {
            let store = store.clone();
            async move {
                let reference = sizes_from_chunks(&store, c.id).await;
                assert_eq!(
                    store.collection_size(c.id).await.unwrap(),
                    reference,
                    "{label}"
                );
                let listed = store.collection_sizes().await.unwrap();
                let (_, chunks, bytes) = listed.iter().find(|(id, _, _)| *id == c.id).unwrap();
                assert_eq!((*chunks, *bytes), reference, "{label}: listed");
                assert_eq!(
                    store
                        .collection_chunk_count_excluding(c.id, uuid::Uuid::new_v4())
                        .await
                        .unwrap(),
                    reference.0,
                    "{label}: cap count"
                );
                reference
            }
        };
        assert_eq!(agree("empty").await, (0, 0));

        let a = store
            .upsert_document(c.id, "A", "a.md", "text/markdown", "body a")
            .await
            .expect("doc a");
        let b = store
            .upsert_document(c.id, "B", "b.md", "text/markdown", "body b")
            .await
            .expect("doc b");
        mark_indexing(&store, a.id).await;
        store
            .commit_document_generation(c.id, a.id, 1, "embed-a", 4, &chunks("a", 3, 4))
            .await
            .expect("commit a");
        let one = agree("one committed, one pending").await;
        assert_eq!(one.0, 3);

        mark_indexing(&store, b.id).await;
        store
            .commit_document_generation(c.id, b.id, 1, "embed-a", 4, &chunks("b", 2, 4))
            .await
            .expect("commit b");
        assert_eq!(agree("both committed").await.0, 5);

        mark_indexing(&store, a.id).await;
        store
            .commit_document_generation(c.id, a.id, 2, "embed-a", 4, &chunks("a2", 6, 4))
            .await
            .expect("re-index a");
        assert_eq!(agree("a re-indexed larger").await.0, 8);

        store.delete_document(b.id).await.expect("delete b");
        assert_eq!(agree("b deleted").await.0, 6);
        store.delete_collection(c.id).await.ok();
    }

    #[tokio::test]
    async fn chunk_count_excluding_omits_the_named_documents_own_chunks() {
        // Regression for the double-count bug: `collection_chunk_count`
        // includes a document's own currently-active chunks, which are still
        // "active" mid-re-index (until the new generation commits). Sizing a
        // re-index's cap check against that unscoped count adds the
        // document's existing chunks to its own incoming ones, refusing a
        // same-size re-index of a document that alone makes up a large share
        // of the cap even though the collection's real storage wouldn't grow.
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let c = store
            .create_collection(&format!("cap-{}", uuid::Uuid::new_v4()), "", "embed-a")
            .await
            .expect("collection");
        let a = store
            .upsert_document(c.id, "Doc A", "a.md", "text/markdown", "body a")
            .await
            .expect("doc a");
        let b = store
            .upsert_document(c.id, "Doc B", "b.md", "text/markdown", "body b")
            .await
            .expect("doc b");

        mark_indexing(&store, a.id).await;
        let a_chunks: Vec<super::ChunkInsert> = (0..3)
            .map(|i| super::ChunkInsert {
                ordinal: i,
                text: format!("a-chunk-{i}"),
                token_count: 2,
                embedding: vec![1.0, 0.0],
            })
            .collect();
        store
            .commit_document_generation(c.id, a.id, 1, "embed-a", 2, &a_chunks)
            .await
            .expect("commit a");

        mark_indexing(&store, b.id).await;
        store
            .commit_document_generation(
                c.id,
                b.id,
                1,
                "embed-a",
                2,
                &[super::ChunkInsert {
                    ordinal: 0,
                    text: "b-chunk-0".into(),
                    token_count: 2,
                    embedding: vec![0.0, 1.0],
                }],
            )
            .await
            .expect("commit b");

        assert_eq!(
            store
                .collection_chunk_count_excluding(c.id, uuid::Uuid::new_v4())
                .await
                .expect("count excluding an unrelated id"),
            4,
            "sanity: excluding a document that isn't in this collection must be a no-op, \
             leaving both documents' chunks active"
        );

        // This is the count the indexer now feeds `check_chunk_cap` as
        // "existing" when re-indexing A: A's own 3 (about to be replaced)
        // are excluded, leaving only what will still be active regardless of
        // how A's re-index turns out.
        assert_eq!(
            store
                .collection_chunk_count_excluding(c.id, a.id)
                .await
                .expect("excl a"),
            1,
            "excluding A's own chunks must leave only B's"
        );
        assert_eq!(
            store
                .collection_chunk_count_excluding(c.id, b.id)
                .await
                .expect("excl b"),
            3,
            "excluding B's own chunk must leave only A's"
        );

        // A re-index of A into the *same* 3 chunks does not grow the
        // collection at all (1 + 3 = 4, unchanged). The old, unscoped
        // `collection_chunk_count` (4) would have made that look like 4 + 3 =
        // 7 against the cap -- refusing a re-index that doesn't add a single
        // chunk of real storage.
        let existing_for_as_reindex = store
            .collection_chunk_count_excluding(c.id, a.id)
            .await
            .expect("excl a for reindex sizing");
        assert_eq!(existing_for_as_reindex + a_chunks.len() as i64, 4);

        store.delete_collection(c.id).await.ok();
    }

    #[tokio::test]
    async fn flip_bumps_version_even_when_the_embedder_does_not_advance() {
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let c = store
            .create_collection(&format!("bump-{}", uuid::Uuid::new_v4()), "", "embed-a")
            .await
            .expect("collection");
        let a = store
            .upsert_document(c.id, "Doc A", "a.md", "text/markdown", "body a")
            .await
            .expect("doc a");
        mark_indexing(&store, a.id).await;
        store
            .commit_document_generation(
                c.id,
                a.id,
                1,
                "embed-a",
                2,
                &[super::ChunkInsert {
                    ordinal: 0,
                    text: "a".into(),
                    token_count: 1,
                    embedding: vec![1.0, 0.0],
                }],
            )
            .await
            .expect("commit 1");
        let after_first = store.get_collection(c.id).await.expect("get").version;

        // Second commit with identical embedder and dimension: the collection's
        // embedder cannot advance, but version MUST still move or the proxy
        // never rebuilds its slab.
        mark_indexing(&store, a.id).await;
        store
            .commit_document_generation(
                c.id,
                a.id,
                2,
                "embed-a",
                2,
                &[super::ChunkInsert {
                    ordinal: 0,
                    text: "a2".into(),
                    token_count: 1,
                    embedding: vec![0.0, 1.0],
                }],
            )
            .await
            .expect("commit 2");
        let after_second = store.get_collection(c.id).await.expect("get").version;

        assert!(
            after_second > after_first,
            "version must bump on every commit"
        );

        store.delete_collection(c.id).await.ok();
    }

    #[tokio::test]
    async fn a_stranded_indexing_document_is_reclaimed_after_the_window() {
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let c = store
            .create_collection(&format!("stranded-{}", uuid::Uuid::new_v4()), "", "embed-a")
            .await
            .expect("collection");
        let first = store
            .upsert_document(c.id, "First", "a.md", "text/markdown", "body a")
            .await
            .expect("first");
        let second = store
            .upsert_document(c.id, "Second", "b.md", "text/markdown", "body b")
            .await
            .expect("second");

        // `claim_pending_document` is deliberately global and oldest-first: a
        // production worker drains every collection, so an unscoped queue is
        // correct there — it is this test that was wrong to assume the claim
        // could be scoped to a document it didn't otherwise own. Backdate OUR
        // two rows so they are the two oldest pending documents in the whole
        // table, making every claim below deterministic and guaranteeing we
        // never claim — and so never disturb — a document belonging to a test
        // running in parallel. Do NOT restore or touch any document this test
        // did not create, and do not reintroduce a claim-and-cleanup loop:
        // `delete_collection`'s cascade (documents -> chunks) is sufficient.
        sqlx::query(
            "update knowledge_documents set created_at = now() - interval '2 days'
              where id = $1",
        )
        .bind(first.id)
        .execute(store.pool())
        .await
        .expect("backdate first");
        sqlx::query(
            "update knowledge_documents set created_at = now() - interval '1 day'
              where id = $1",
        )
        .bind(second.id)
        .execute(store.pool())
        .await
        .expect("backdate second");

        // Oldest first: this must be `first`, and it becomes `indexing` with a
        // fresh `indexing_started_at`.
        let claimed = store.claim_pending_document(1_800).await.expect("claim");
        let (claimed, body) = claimed.expect("claimed");
        assert_eq!(claimed.id, first.id);
        assert!(!body.is_empty(), "the claim carries the document's body");

        // A FRESH claim must not be stealable. With a long window `first` is
        // excluded by its recent stamp, so the next-oldest of our own rows
        // comes back instead — proving `first` was skipped without consuming
        // anyone else's document.
        let next = store.claim_pending_document(1_800).await.expect("claim");
        assert_eq!(
            next.expect("second").0.id,
            second.id,
            "a freshly claimed document must not be reclaimable"
        );

        // Both of our rows are now `indexing`. With a zero window both are
        // stale, so oldest-first must still pick `first` (backdated a full day
        // further than `second`) — the stranded row is reclaimed rather than
        // lost, and reclaim order is not ambiguous between our own two rows.
        let reclaimed = store.claim_pending_document(0).await.expect("reclaim");
        assert_eq!(
            reclaimed.expect("reclaimed").0.id,
            first.id,
            "a stranded indexing row must be reclaimable on timeout"
        );

        store.delete_collection(c.id).await.ok();
    }

    #[tokio::test]
    async fn commit_is_atomic_so_a_document_is_never_ready_without_live_chunks() {
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let c = store
            .create_collection(&format!("atomic-{}", uuid::Uuid::new_v4()), "", "embed-a")
            .await
            .expect("collection");
        let doc = store
            .upsert_document(c.id, "Doc", "d.md", "text/markdown", "body")
            .await
            .expect("doc");

        mark_indexing(&store, doc.id).await;
        store
            .commit_document_generation(
                c.id,
                doc.id,
                1,
                "embed-a",
                2,
                &[super::ChunkInsert {
                    ordinal: 0,
                    text: "live".into(),
                    token_count: 1,
                    embedding: vec![1.0, 0.0],
                }],
            )
            .await
            .expect("commit");

        // `ready` and retrievable must become true together, never separately.
        let docs = store.list_documents(c.id).await.expect("list");
        assert_eq!(docs[0].status, "ready");
        assert_eq!(docs[0].chunk_count, 1);
        let chunks = store.load_active_chunks(c.id).await.expect("load");
        assert_eq!(chunks.len(), 1, "a ready document must have live chunks");
        assert_eq!(chunks[0].text, "live");

        store.delete_collection(c.id).await.ok();
    }

    /// Mark a specific document `indexing` directly — bypassing
    /// `claim_pending_document`, which scans the whole table with no scoping
    /// and is unsafe to use here since this suite's tests run concurrently
    /// against a shared database. Mirrors what the real indexer does before
    /// calling `commit_document_generation`: the commit's status transition
    /// is conditional on the document actually being `indexing` (a document
    /// reset to `pending` by a concurrent re-index request must survive the
    /// commit — see `commit_preserves_a_concurrent_reindex_request_but_still_publishes_chunks`),
    /// so any test that commits straight after `upsert_document` (which always
    /// starts a document `pending`) must simulate the claim step first.
    async fn mark_indexing(store: &crate::Store, id: uuid::Uuid) {
        sqlx::query(
            "update knowledge_documents set status = 'indexing', indexing_started_at = now()
              where id = $1",
        )
        .bind(id)
        .execute(store.pool())
        .await
        .expect("mark indexing");
    }

    /// Insert a minimal `models` row directly (bypassing `create_model`'s long
    /// argument list, which is irrelevant to these attachment tests).
    async fn make_model(store: &crate::Store, name: &str) -> uuid::Uuid {
        let id = uuid::Uuid::new_v4();
        sqlx::query(
            "insert into models (id, model_name, upstream_model, api_base)
             values ($1, $2, 'upstream', 'http://localhost')",
        )
        .bind(id)
        .bind(name)
        .execute(store.pool())
        .await
        .expect("insert model");
        id
    }

    #[tokio::test]
    async fn model_collections_roundtrip_and_replace() {
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let model_id = make_model(&store, &format!("model-{}", uuid::Uuid::new_v4())).await;
        let c1 = store
            .create_collection(&format!("kc-a-{}", uuid::Uuid::new_v4()), "", "embed-a")
            .await
            .expect("c1");
        let c2 = store
            .create_collection(&format!("kc-b-{}", uuid::Uuid::new_v4()), "", "embed-a")
            .await
            .expect("c2");

        store
            .set_model_collections(model_id, &[c1.id, c2.id])
            .await
            .expect("set");
        let mut ids = store.model_collection_ids(model_id).await.expect("get");
        ids.sort();
        let mut expected = vec![c1.id, c2.id];
        expected.sort();
        assert_eq!(ids, expected);

        // Replacing must clear the old set, not append to it.
        store
            .set_model_collections(model_id, &[c1.id])
            .await
            .expect("replace");
        assert_eq!(
            store.model_collection_ids(model_id).await.expect("get2"),
            vec![c1.id]
        );

        store.delete_collection(c1.id).await.ok();
        store.delete_collection(c2.id).await.ok();
        store.delete_model(model_id).await.ok();
    }

    #[tokio::test]
    async fn all_model_collection_ids_groups_by_model_in_one_query() {
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let m1 = make_model(&store, &format!("model-a-{}", uuid::Uuid::new_v4())).await;
        let m2 = make_model(&store, &format!("model-b-{}", uuid::Uuid::new_v4())).await;
        let c = store
            .create_collection(&format!("kc-{}", uuid::Uuid::new_v4()), "", "embed-a")
            .await
            .expect("c");

        store
            .set_model_collections(m1, &[c.id])
            .await
            .expect("set m1");
        // m2 deliberately gets nothing attached.

        let all = store.all_model_collection_ids().await.expect("bulk");
        assert_eq!(all.get(&m1), Some(&vec![c.id]));
        assert!(
            !all.contains_key(&m2),
            "a model with no attachments must be absent from the map, not an empty vec"
        );

        store.delete_collection(c.id).await.ok();
        store.delete_model(m1).await.ok();
        store.delete_model(m2).await.ok();
    }

    #[tokio::test]
    async fn reindex_collection_documents_requeues_only_that_collection() {
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let a = store
            .create_collection(&format!("reidx-a-{}", uuid::Uuid::new_v4()), "", "embed-a")
            .await
            .expect("a");
        let b = store
            .create_collection(&format!("reidx-b-{}", uuid::Uuid::new_v4()), "", "embed-a")
            .await
            .expect("b");
        let doc_a = store
            .upsert_document(a.id, "Doc A", "a.md", "text/markdown", "body a")
            .await
            .expect("doc a");
        let doc_b = store
            .upsert_document(b.id, "Doc B", "b.md", "text/markdown", "body b")
            .await
            .expect("doc b");
        store
            .mark_document_failed(doc_a.id, "boom")
            .await
            .expect("fail a");
        store
            .mark_document_failed(doc_b.id, "boom")
            .await
            .expect("fail b");

        let n = store
            .reindex_collection_documents(a.id)
            .await
            .expect("reindex a");
        assert_eq!(n, 1);

        let docs_a = store.list_documents(a.id).await.expect("list a");
        assert_eq!(docs_a[0].status, "pending");
        assert!(docs_a[0].error.is_none());

        let docs_b = store.list_documents(b.id).await.expect("list b");
        assert_eq!(
            docs_b[0].status, "failed",
            "a different collection's document must be untouched"
        );

        store.delete_collection(a.id).await.ok();
        store.delete_collection(b.id).await.ok();
    }

    #[tokio::test]
    async fn collection_reindex_leaves_an_indexing_document_indexing_and_queues_the_flag() {
        // The bulk path shares the same conditional CASE as the single-
        // document `reindex_document`. Failing mutation: reverting
        // `reindex_collection_documents`'s conditional CASE back to an
        // unconditional `status = 'pending'` -- the in-flight document
        // would then read back `status == "pending"` here.
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let c = store
            .create_collection(
                &format!("bulk-queue-{}", uuid::Uuid::new_v4()),
                "",
                "embed-a",
            )
            .await
            .expect("collection");
        let doc = store
            .upsert_document(c.id, "Doc", "d.md", "text/markdown", "body")
            .await
            .expect("doc");
        mark_indexing(&store, doc.id).await;

        let n = store
            .reindex_collection_documents(c.id)
            .await
            .expect("bulk reindex");
        assert_eq!(
            n, 1,
            "the row is affected even though status doesn't change"
        );

        let docs = store.list_documents(c.id).await.expect("list");
        assert_eq!(docs.len(), 1);
        assert_eq!(
            docs[0].status, "indexing",
            "a document a worker is still embedding must not become claimable a second time"
        );
        assert!(
            docs[0].reindex_requested,
            "the request must be recorded instead of dropped"
        );

        store.delete_collection(c.id).await.ok();
    }

    #[tokio::test]
    async fn reindex_document_resets_status_and_clears_error() {
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let c = store
            .create_collection(
                &format!("reidx-doc-{}", uuid::Uuid::new_v4()),
                "",
                "embed-a",
            )
            .await
            .expect("c");
        let doc = store
            .upsert_document(c.id, "Doc", "d.md", "text/markdown", "body")
            .await
            .expect("doc");
        store
            .mark_document_failed(doc.id, "boom")
            .await
            .expect("fail");

        let reindexed = store.reindex_document(doc.id).await.expect("reindex");
        assert_eq!(reindexed.status, "pending");
        assert!(reindexed.error.is_none());

        store.delete_collection(c.id).await.ok();
    }

    #[tokio::test]
    async fn get_collection_on_a_missing_id_is_not_found() {
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let err = store
            .get_collection(uuid::Uuid::new_v4())
            .await
            .expect_err("must fail");
        assert!(
            matches!(err, crate::StoreError::NotFound),
            "a missing collection must map to StoreError::NotFound (so the \
             admin layer returns 404, not 500), got {err:?}"
        );
    }

    #[tokio::test]
    async fn existing_collection_ids_excludes_unknown_ids_so_the_admin_guard_can_reject_before_writing(
    ) {
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let model_id = make_model(&store, &format!("model-guard-{}", uuid::Uuid::new_v4())).await;
        let c1 = store
            .create_collection(&format!("kc-guard-{}", uuid::Uuid::new_v4()), "", "embed-a")
            .await
            .expect("c1");
        store
            .set_model_collections(model_id, &[c1.id])
            .await
            .expect("attach c1");

        let bogus = uuid::Uuid::new_v4();
        let existing = store
            .existing_collection_ids(&[c1.id, bogus])
            .await
            .expect("existence check");
        assert_eq!(
            existing,
            vec![c1.id],
            "the bogus id must not be reported as existing"
        );

        // Mirrors the admin handler: the guard (`existing_collection_ids` plus
        // the pure `first_unknown_collection_id` check in
        // `obleth-admin::knowledge`) rejects before ever calling
        // `set_model_collections`, so the model's prior attachment is
        // untouched by the rejected request.
        assert_eq!(
            store.model_collection_ids(model_id).await.expect("get"),
            vec![c1.id],
            "a rejected request must leave existing attachments unchanged"
        );

        store.delete_collection(c1.id).await.ok();
        store.delete_model(model_id).await.ok();
    }

    #[tokio::test]
    async fn commit_preserves_a_concurrent_reindex_request_but_still_publishes_chunks() {
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let c = store
            .create_collection(&format!("race-{}", uuid::Uuid::new_v4()), "", "embed-a")
            .await
            .expect("c");
        let doc = store
            .upsert_document(c.id, "Doc", "d.md", "text/markdown", "body")
            .await
            .expect("doc");

        // Mark it `indexing` directly (rather than via `claim_pending_document`,
        // which selects the oldest pending row across the *entire* table with
        // no scoping — safe with a single caller, but this test suite runs
        // concurrently and another test's pending document would race for that
        // claim). This scopes "the worker is embedding it" to our own row.
        mark_indexing(&store, doc.id).await;

        // While the embed is in flight, an operator requests a re-index. This
        // races the worker's eventual commit and must not be silently lost.
        // Since the document is `indexing`, this leaves `status` alone
        // (still `indexing`) and sets `reindex_requested` instead -- flipping
        // straight to `pending` here would let a second worker claim this
        // same document while the first is still embedding it.
        store
            .reindex_document(doc.id)
            .await
            .expect("reindex mid-flight");

        // The worker's commit lands after the race, unaware of the request;
        // it consults `reindex_requested` and requeues to `pending` instead
        // of promoting to `ready`, consuming the flag in the same statement.
        store
            .commit_document_generation(
                c.id,
                doc.id,
                doc.active_generation + 1,
                "embed-a",
                2,
                &[super::ChunkInsert {
                    ordinal: 0,
                    text: "chunk".into(),
                    token_count: 1,
                    embedding: vec![1.0, 0.0],
                }],
            )
            .await
            .expect("commit");

        let docs = store.list_documents(c.id).await.expect("list");
        assert_eq!(
            docs[0].status, "pending",
            "a concurrent reindex request must survive the commit, not be clobbered back to ready"
        );

        let chunks = store.load_active_chunks(c.id).await.expect("load");
        assert_eq!(
            chunks.len(),
            1,
            "the freshly committed chunks must still be published/retrievable \
             even though the document row stays pending"
        );
        assert_eq!(chunks[0].text, "chunk");

        store.delete_collection(c.id).await.ok();
    }

    #[tokio::test]
    async fn reindex_of_an_indexing_document_leaves_it_indexing_and_queues_the_flag() {
        // Failing mutation: reverting `reindex_document`'s conditional CASE
        // back to an unconditional `status = 'pending'` -- the document
        // would then read back `status == "pending"` here, which is exactly
        // what let a second `claim_pending_document` reclaim a document a
        // first worker still holds.
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let c = store
            .create_collection(
                &format!("queue-reindex-{}", uuid::Uuid::new_v4()),
                "",
                "embed-a",
            )
            .await
            .expect("collection");
        let doc = store
            .upsert_document(c.id, "Doc", "d.md", "text/markdown", "body")
            .await
            .expect("doc");
        mark_indexing(&store, doc.id).await;

        let updated = store
            .reindex_document(doc.id)
            .await
            .expect("reindex mid-flight");
        assert_eq!(
            updated.status, "indexing",
            "a document a worker is still embedding must not become claimable a second time"
        );
        assert!(
            updated.reindex_requested,
            "the request must be recorded instead of dropped"
        );

        store.delete_collection(c.id).await.ok();
    }

    #[tokio::test]
    async fn reupload_of_an_indexing_documents_content_leaves_it_indexing_and_queues_the_flag() {
        // Failing mutation: reverting `upsert_document`'s ON CONFLICT clause
        // to the unconditional `status = 'pending'` it had before this round
        // -- the document would then read back `status == "pending"` here,
        // reopening the same double-claim race for the re-upload path.
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let c = store
            .create_collection(
                &format!("queue-reupload-{}", uuid::Uuid::new_v4()),
                "",
                "embed-a",
            )
            .await
            .expect("collection");
        let doc = store
            .upsert_document(c.id, "Doc", "d.md", "text/markdown", "body")
            .await
            .expect("doc");
        mark_indexing(&store, doc.id).await;

        let updated = store
            .upsert_document(c.id, "Doc renamed", "d2.md", "text/markdown", "body")
            .await
            .expect("reupload mid-flight");
        assert_eq!(
            updated.id, doc.id,
            "identical content must update the same row"
        );
        assert_eq!(
            updated.status, "indexing",
            "a document a worker is still embedding must not become claimable a second time"
        );
        assert!(
            updated.reindex_requested,
            "the request must be recorded instead of dropped"
        );
        // The cosmetic correction still lands immediately; only the reindex
        // itself is deferred to the in-flight run's own commit.
        assert_eq!(updated.title, "Doc renamed");
        assert_eq!(updated.filename, "d2.md");

        store.delete_collection(c.id).await.ok();
    }

    #[tokio::test]
    async fn a_queued_reindex_is_honoured_exactly_once_and_then_settles_at_ready() {
        // Failing mutation: removing `reindex_requested = false` from
        // `commit_document_generation_once`'s promotion CASE (i.e. not
        // clearing the flag once it is acted on). Without that, the flag
        // set by round 1 below would still be `true` going into round 2, so
        // the second commit would *also* requeue to `pending` instead of
        // settling at `ready` -- an infinite reindex loop, one full
        // embedding run per cycle, forever.
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let c = store
            .create_collection(&format!("no-loop-{}", uuid::Uuid::new_v4()), "", "embed-a")
            .await
            .expect("collection");
        let doc = store
            .upsert_document(c.id, "Doc", "d.md", "text/markdown", "body")
            .await
            .expect("doc");

        // Round 1: claim, a reindex is requested mid-flight, then the
        // worker commits. Must requeue to `pending` (the request honoured),
        // with the flag consumed rather than left set.
        mark_indexing(&store, doc.id).await;
        store
            .reindex_document(doc.id)
            .await
            .expect("reindex mid-flight");
        store
            .commit_document_generation(
                c.id,
                doc.id,
                1,
                "embed-a",
                2,
                &[super::ChunkInsert {
                    ordinal: 0,
                    text: "v1".into(),
                    token_count: 1,
                    embedding: vec![1.0, 0.0],
                }],
            )
            .await
            .expect("commit 1");

        let docs = store.list_documents(c.id).await.expect("list");
        assert_eq!(docs.len(), 1);
        assert_eq!(
            docs[0].status, "pending",
            "the queued reindex must requeue the document"
        );
        assert!(
            !docs[0].reindex_requested,
            "the flag must be consumed by the commit that honours it"
        );

        // Round 2: claimed again (simulating the indexer picking the
        // requeued document back up), with no new reindex requested this
        // time. This commit must settle at `ready`, not requeue again.
        mark_indexing(&store, doc.id).await;
        store
            .commit_document_generation(
                c.id,
                doc.id,
                2,
                "embed-a",
                2,
                &[super::ChunkInsert {
                    ordinal: 0,
                    text: "v2".into(),
                    token_count: 1,
                    embedding: vec![1.0, 0.0],
                }],
            )
            .await
            .expect("commit 2");

        let docs = store.list_documents(c.id).await.expect("list");
        assert_eq!(docs.len(), 1);
        assert_eq!(
            docs[0].status, "ready",
            "with no new request queued, the second run must settle at ready rather than loop"
        );
        assert!(!docs[0].reindex_requested);

        store.delete_collection(c.id).await.ok();
    }

    #[tokio::test]
    async fn mark_document_failed_clears_a_queued_reindex_flag() {
        // Failing mutation: dropping `reindex_requested = false` from
        // `mark_document_failed`'s UPDATE. Without it, a flag set while a
        // run was in flight survives into `failed`, where nothing will ever
        // consult it again -- stranded until some unrelated write happens to
        // overwrite it.
        let Some((store, _serial)) = test_store().await else {
            return;
        };
        let c = store
            .create_collection(
                &format!("fail-clears-flag-{}", uuid::Uuid::new_v4()),
                "",
                "embed-a",
            )
            .await
            .expect("collection");
        let doc = store
            .upsert_document(c.id, "Doc", "d.md", "text/markdown", "body")
            .await
            .expect("doc");
        mark_indexing(&store, doc.id).await;
        store
            .reindex_document(doc.id)
            .await
            .expect("reindex mid-flight");

        store
            .mark_document_failed(doc.id, "boom")
            .await
            .expect("mark failed");

        let docs = store.list_documents(c.id).await.expect("list");
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].status, "failed");
        assert!(
            !docs[0].reindex_requested,
            "a failed run must not strand a queued reindex flag"
        );

        store.delete_collection(c.id).await.ok();
    }

    #[test]
    fn scores_rank_by_cosine_similarity() {
        let query = vec![1.0f32, 0.0];
        let diag = std::f32::consts::FRAC_1_SQRT_2;
        let vectors = [
            vec![0.0, 1.0], // orthogonal
            vec![1.0, 0.0], // identical
            vec![diag, diag],
        ];
        let out = super::score_against(&query, vectors.iter().map(|v| v.as_slice()), 3, -1.0);
        assert_eq!(out[0].index, 1, "identical vector ranks first");
        assert_eq!(out[1].index, 2);
        assert_eq!(out[2].index, 0);
    }

    #[test]
    fn min_score_drops_weak_matches() {
        let query = vec![1.0f32, 0.0];
        let vectors = [vec![1.0, 0.0], vec![0.0, 1.0]];
        let out = super::score_against(&query, vectors.iter().map(|v| v.as_slice()), 5, 0.5);
        assert_eq!(out.len(), 1, "the orthogonal vector is below threshold");
        assert_eq!(out[0].index, 0);
    }

    #[test]
    fn top_k_truncates() {
        let query = vec![1.0f32, 0.0];
        let vectors = vec![vec![1.0, 0.0]; 10];
        assert_eq!(
            super::score_against(&query, vectors.iter().map(|v| v.as_slice()), 3, -1.0).len(),
            3
        );
    }

    #[test]
    fn dimension_mismatch_scores_nothing() {
        // Comparing across embedding spaces is silently wrong, not an error,
        // so mismatched vectors must be excluded rather than scored.
        let query = vec![1.0f32, 0.0];
        let vectors = [vec![1.0, 0.0, 0.0]];
        assert!(
            super::score_against(&query, vectors.iter().map(|v| v.as_slice()), 5, -1.0).is_empty()
        );
    }

    #[test]
    fn empty_inputs_score_nothing() {
        let one = [vec![1.0f32]];
        assert!(super::score_against(&[], one.iter().map(|v| v.as_slice()), 5, -1.0).is_empty());
        let none: Vec<Vec<f32>> = Vec::new();
        assert!(
            super::score_against(&[1.0], none.iter().map(|v| v.as_slice()), 5, -1.0).is_empty()
        );
    }

    #[test]
    fn non_finite_scores_are_skipped_not_ranked_first() {
        // A NaN sorts ABOVE every real number under `total_cmp`, so an
        // unfiltered NaN from a corrupt stored vector would rank first and be
        // injected ahead of every genuine match.
        let query = vec![1.0f32, 0.0];
        let vectors = [
            vec![f32::NAN, 0.0],
            vec![f32::INFINITY, 0.0],
            vec![1.0, 0.0],
        ];
        let out = super::score_against(&query, vectors.iter().map(|v| v.as_slice()), 5, -1.0);
        assert_eq!(
            out.len(),
            1,
            "the NaN and infinite vectors must both be skipped entirely"
        );
        assert_eq!(out[0].index, 2, "the real match must rank first");
    }
}
