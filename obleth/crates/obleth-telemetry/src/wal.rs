//! Bounded spill segments and checkpointed, at-least-once replay. The original
//! single WAL is read first for upgrade compatibility.
//!
//! Segments live in `<path>.segments/<process>/`. Each process appends only to
//! a directory of its own, on which it holds a lock for as long as it runs,
//! and replays its own directory and those whose lock is free: their process
//! is gone. So two gateways on one volume (an old and a new pod during a
//! rollout) never delete spill the other is still writing. Segments directly
//! in `<path>.segments`, written by releases before this layout, are replayed
//! together with the original WAL by whichever process holds the lock there.
//!
//! Each `append` is one insert batch followed by a blank line. Replay stops at
//! that boundary so a replayed batch has exactly the rows (and therefore the
//! ClickHouse deduplication token) of the insert that originally failed.

use obleth_config::UsageRecord;
use std::{
    collections::HashMap,
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

const MAX_DISK_BYTES: u64 = 256 * 1024 * 1024;
const MAX_SEGMENTS: usize = 1024;
const REPLAY_BYTES: usize = 1024 * 1024;
const SEGMENT_TARGET_BYTES: u64 = 1024 * 1024;
const SEGMENT_MAX_AGE: Duration = Duration::from_secs(60);
/// The file in each spill directory whose lock says who replays it.
const LOCK_FILE: &str = "lock";
/// Extension of a directory whose lock is not yet held.
const NEW_DIRECTORY: &str = "new";
/// `f64` fields a non-finite value serialised into as JSON `null`.
const FLOAT_FIELDS: [&str; 4] = ["cost_usd", "energy_wh", "energy_cost_usd", "co2_g"];

pub(crate) struct Wal {
    legacy: PathBuf,
    directory: PathBuf,
    max_bytes: u64,
    /// Segment this process is appending to. Never a segment from a previous
    /// process: its tail may be torn, and appending after a torn line would
    /// turn it into a corrupt middle line.
    active: Mutex<Option<Active>>,
    held: Arc<Mutex<Held>>,
}

/// The spill directories this process may replay, with the lock on each. A
/// lock is held until its file is closed, so a process that dies gives up its
/// directories.
#[derive(Default)]
struct Held {
    /// The directory this process appends to, once it has spilled.
    own: Option<PathBuf>,
    locks: HashMap<PathBuf, File>,
}

struct Active {
    path: PathBuf,
    opened: Instant,
    len: u64,
}

pub(crate) struct ReplayBatch {
    pub records: Vec<UsageRecord>,
    path: PathBuf,
    end: u64,
    file_len: u64,
}

enum ReadOutcome {
    Batch(ReplayBatch),
    /// The record starting at this offset cannot be replayed.
    BadRecord {
        at: u64,
        reason: String,
    },
    /// The file cannot be positioned at all (unreadable checkpoint).
    Corrupt(String),
}

/// `None` for a file or directory that is not there.
fn found<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

/// The segments and the process directories in `directory`; both empty when
/// it does not exist.
fn list(directory: &Path) -> io::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let (mut segments, mut processes) = (Vec::new(), Vec::new());
    let Some(entries) = found(std::fs::read_dir(directory))? else {
        return Ok((segments, processes));
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let extension = path.extension().and_then(|e| e.to_str());
        if extension == Some("jsonl") {
            segments.push(path);
        } else if extension != Some(NEW_DIRECTORY)
            && found(entry.file_type())?.is_some_and(|t| t.is_dir())
        {
            processes.push(path);
        }
    }
    Ok((segments, processes))
}

/// Lock `directory` without waiting; `None` while another process holds it,
/// or when it is gone.
fn try_hold(directory: &Path) -> io::Result<Option<File>> {
    let opened = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(directory.join(LOCK_FILE));
    let Some(file) = found(opened)? else {
        return Ok(None);
    };
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        // A file system without locks. Spill nobody replays is lost for
        // certain, and one process per volume is what the chart sets up.
        Err(std::fs::TryLockError::Error(e)) => {
            tracing::debug!(directory = %directory.display(), error = %e, "cannot lock the telemetry WAL");
            Ok(Some(file))
        }
    }
}

/// See [`Wal::files`].
fn replayable(held: &mut Held, legacy: &Path, directory: &Path) -> io::Result<Vec<PathBuf>> {
    let mut first = Vec::new();
    if found(std::fs::metadata(legacy))?.is_some() {
        first.push(legacy.to_path_buf());
    }
    let (mut files, processes) = list(directory)?;
    if first.is_empty() && files.is_empty() {
        held.locks.remove(directory);
    } else if !held.locks.contains_key(directory) {
        std::fs::create_dir_all(directory)?;
        match try_hold(directory)? {
            Some(lock) => {
                held.locks.insert(directory.to_path_buf(), lock);
            }
            None => {
                first.clear();
                files.clear();
            }
        }
    }
    held.locks
        .retain(|path, _| path == directory || processes.contains(path));
    for process in processes {
        if !held.locks.contains_key(&process) {
            let Some(lock) = try_hold(&process)? else {
                continue;
            };
            held.locks.insert(process.clone(), lock);
        }
        // Listed only once the lock is held: its process may have written up
        // to that moment.
        let (segments, _) = list(&process)?;
        if segments.is_empty() && held.own.as_ref() != Some(&process) {
            remove_empty(held, &process);
        }
        files.extend(segments);
    }
    // The names start with the time a segment was opened.
    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    first.extend(files);
    Ok(first)
}

/// Remove a directory taken over from another process once only its lock is
/// left. Records moved aside as unreadable keep it.
fn remove_empty(held: &mut Held, directory: &Path) {
    let only_lock = std::fs::read_dir(directory).is_ok_and(|mut entries| {
        entries.all(|entry| entry.is_ok_and(|entry| entry.file_name() == LOCK_FILE))
    });
    if only_lock {
        let _ = std::fs::remove_file(directory.join(LOCK_FILE));
        let _ = std::fs::remove_dir(directory);
        held.locks.remove(directory);
    }
}

impl Wal {
    pub fn new(path: &str) -> Self {
        Self {
            legacy: path.into(),
            directory: format!("{path}.segments").into(),
            max_bytes: MAX_DISK_BYTES,
            active: Mutex::new(None),
            held: Arc::default(),
        }
    }

    /// Check that spill can be written, so a volume this process has no
    /// rights on shows at startup and not in the first ClickHouse outage.
    pub async fn probe(&self) -> io::Result<()> {
        tokio::fs::create_dir_all(&self.directory).await?;
        let path = self
            .directory
            .join(format!("write-test-{}", uuid::Uuid::new_v4()));
        let written = async {
            let mut file = tokio::fs::File::create(&path).await?;
            file.write_all(b"write test\n").await?;
            file.sync_data().await
        }
        .await;
        let removed = tokio::fs::remove_file(&path).await;
        written.and(removed)
    }

    /// The files this process may replay, oldest first, taking over the
    /// directories of processes that are gone.
    async fn files(&self) -> io::Result<Vec<PathBuf>> {
        let (legacy, directory) = (self.legacy.clone(), self.directory.clone());
        self.with_held(move |held| replayable(held, &legacy, &directory))
            .await
    }

    /// This process's own directory, created and locked on first use.
    async fn own_directory(&self) -> io::Result<PathBuf> {
        let directory = self.directory.clone();
        self.with_held(move |held| {
            if let Some(own) = &held.own {
                if own.is_dir() {
                    return Ok(own.clone());
                }
                held.locks.remove(own);
            }
            let own = directory.join(format!("{:020}-{}", unix_nanos(), uuid::Uuid::new_v4()));
            // Locked before it gets its final name, so no other process can
            // take it for an abandoned one.
            let new = own.with_extension(NEW_DIRECTORY);
            std::fs::create_dir_all(&new)?;
            let lock = try_hold(&new)?
                .ok_or_else(|| io::Error::other("telemetry WAL directory is locked"))?;
            std::fs::rename(&new, &own)?;
            held.locks.insert(own.clone(), lock);
            held.own = Some(own.clone());
            Ok(own)
        })
        .await
    }

    /// Run file system work that needs the held locks off the async threads.
    async fn with_held<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Held) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let held = self.held.clone();
        tokio::task::spawn_blocking(move || {
            work(&mut held.lock().unwrap_or_else(|e| e.into_inner()))
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Bytes of spill on the volume, other processes' included.
    async fn disk_use(&self) -> io::Result<u64> {
        let (legacy, directory) = (self.legacy.clone(), self.directory.clone());
        self.with_held(move |_| {
            let mut files = vec![legacy];
            let (segments, processes) = list(&directory)?;
            files.extend(segments);
            for process in processes {
                files.extend(list(&process)?.0);
            }
            files.iter().try_fold(0u64, |total, path| {
                Ok(total.saturating_add(found(std::fs::metadata(path))?.map_or(0, |m| m.len())))
            })
        })
        .await
    }

    fn take_active(&self) -> Option<Active> {
        self.active.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    fn set_active(&self, active: Option<Active>) {
        *self.active.lock().unwrap_or_else(|e| e.into_inner()) = active;
    }

    /// Refuse new spill at the cap; never evict older accounting silently.
    /// A batch from [`batches`] always fits unless it is one record that is
    /// alone larger than a replay batch.
    pub async fn append(&self, records: &[UsageRecord]) -> io::Result<()> {
        let mut bytes = Vec::new();
        for record in records {
            serde_json::to_writer(&mut bytes, record)?;
            bytes.push(b'\n');
        }
        bytes.push(b'\n');
        if bytes.len() > REPLAY_BYTES {
            return Err(io::Error::other(if records.len() == 1 {
                "usage record alone exceeds the 1 MiB telemetry spill batch"
            } else {
                "telemetry spill batch exceeds 1 MiB"
            }));
        }
        let total = self.disk_use().await?.saturating_add(bytes.len() as u64);
        if total > self.max_bytes {
            return Err(io::Error::other("telemetry WAL disk/segment limit reached"));
        }

        // Taken out and only put back after a complete write, so a failed
        // write leaves its (possibly torn) segment closed to further appends.
        if let Some(mut active) = self.take_active() {
            let fits = active.len + bytes.len() as u64 <= SEGMENT_TARGET_BYTES
                && active.opened.elapsed() < SEGMENT_MAX_AGE;
            if fits {
                // Replay deletes a fully drained segment; then roll a new one.
                match tokio::fs::OpenOptions::new()
                    .append(true)
                    .open(&active.path)
                    .await
                {
                    Ok(mut file) => {
                        file.write_all(&bytes).await?;
                        file.sync_data().await?;
                        active.len += bytes.len() as u64;
                        self.set_active(Some(active));
                        return Ok(());
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
        }

        let own = self.own_directory().await?;
        if list(&own)?.0.len() >= MAX_SEGMENTS {
            return Err(io::Error::other("telemetry WAL disk/segment limit reached"));
        }
        let path = own.join(format!(
            "{:020}-{}.jsonl",
            unix_nanos(),
            uuid::Uuid::new_v4()
        ));
        let mut file = tokio::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .await?;
        file.write_all(&bytes).await?;
        file.sync_data().await?;
        self.set_active(Some(Active {
            path,
            opened: Instant::now(),
            len: bytes.len() as u64,
        }));
        Ok(())
    }

    /// Read one spilled insert batch (at most 1 MiB and 500 records, including
    /// when the legacy WAL is huge). A record that cannot be replayed is moved
    /// to `<name>.corrupt` and skipped, so replay never stalls on it and the
    /// valid records around it still replay.
    pub async fn next_batch(&self) -> io::Result<Option<ReplayBatch>> {
        for path in self.files().await? {
            loop {
                match read_batch(&path).await? {
                    ReadOutcome::Batch(batch) => return Ok(Some(batch)),
                    ReadOutcome::BadRecord { at, reason } => {
                        quarantine_record(&path, at, &reason).await?;
                    }
                    ReadOutcome::Corrupt(reason) => {
                        quarantine(&path, &reason).await?;
                        break;
                    }
                }
            }
        }
        Ok(None)
    }

    /// When the oldest spill still waiting for replay was written, if any: a
    /// segment's creation time, which its name records, or the legacy WAL's
    /// last write. A partly replayed file counts from its start.
    pub async fn oldest(&self) -> io::Result<Option<SystemTime>> {
        let Some(path) = self.files().await?.into_iter().next() else {
            return Ok(None);
        };
        let created = (path != self.legacy)
            .then(|| {
                path.file_name()?
                    .to_str()?
                    .split('-')
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
            .flatten();
        match created {
            Some(nanos) => Ok(Some(SystemTime::UNIX_EPOCH + Duration::from_nanos(nanos))),
            None => tokio::fs::metadata(&path).await?.modified().map(Some),
        }
    }

    /// Persist progress only after the insert succeeds. A crash in between can
    /// replay that batch twice; failed checkpoint writes keep the data intact.
    pub async fn commit(&self, batch: &ReplayBatch) -> io::Result<()> {
        if batch.end == batch.file_len {
            tokio::fs::remove_file(&batch.path).await?;
            match tokio::fs::remove_file(checkpoint(&batch.path)).await {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        } else {
            write_checkpoint(&batch.path, batch.end).await?;
        }
        Ok(())
    }
}

/// Split `records` into the insert batches the WAL holds whole: at most
/// `BATCH_MAX` rows and one replay batch of bytes each. Splitting before the
/// first insert attempt keeps a batch's rows, and so its deduplication token,
/// the same whether it is inserted now or replayed later. A record too large
/// for a replay batch on its own gets a batch of its own.
pub(crate) fn batches(records: &[UsageRecord]) -> Vec<&[UsageRecord]> {
    let mut out = Vec::new();
    let mut start = 0;
    // The blank line that ends every batch.
    let mut bytes = 1;
    for (i, record) in records.iter().enumerate() {
        let len = spilled_len(record);
        if i > start && (i - start == super::BATCH_MAX || bytes + len > REPLAY_BYTES) {
            out.push(&records[start..i]);
            start = i;
            bytes = 1;
        }
        bytes += len;
    }
    if start < records.len() {
        out.push(&records[start..]);
    }
    out
}

/// The bytes `record` takes in a segment, its newline included, as `append`
/// writes it.
fn spilled_len(record: &UsageRecord) -> usize {
    struct Count(usize);
    impl io::Write for Count {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    match serde_json::to_writer(&mut count, record) {
        Ok(()) => count.0 + 1,
        // `append` fails on it too; alone, it fails without taking others along.
        Err(_) => REPLAY_BYTES,
    }
}

async fn write_checkpoint(path: &Path, offset: u64) -> io::Result<()> {
    let target = checkpoint(path);
    let temporary = target.with_extension("offset.tmp");
    let mut file = tokio::fs::File::create(&temporary).await?;
    file.write_all(offset.to_string().as_bytes()).await?;
    file.sync_data().await?;
    drop(file);
    tokio::fs::rename(temporary, target).await
}

async fn read_batch(path: &Path) -> io::Result<ReadOutcome> {
    let mut file = tokio::fs::File::open(path).await?;
    let file_len = file.metadata().await?.len();
    let offset = match tokio::fs::read_to_string(checkpoint(path)).await {
        Ok(text) => match text.trim().parse::<u64>() {
            Ok(offset) if offset <= file_len => offset,
            _ => return Ok(ReadOutcome::Corrupt(format!("invalid checkpoint {text:?}"))),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e),
    };
    file.seek(io::SeekFrom::Start(offset)).await?;
    let mut reader = tokio::io::BufReader::new(file.take(REPLAY_BYTES as u64));
    let mut records = Vec::new();
    let mut consumed = 0u64;
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line).await? as u64;
        if n == 0 {
            break;
        }
        if !line.ends_with(b"\n") {
            if offset + consumed + n < file_len {
                // The byte window ended mid-record.
                if records.is_empty() {
                    return Ok(ReadOutcome::BadRecord {
                        at: offset + consumed,
                        reason: "record exceeds replay byte limit".into(),
                    });
                }
                break;
            }
            // Unterminated at EOF: a crash mid-append. Keep it only if it is
            // nonetheless a complete record.
            match parse_record(&line) {
                Ok(record) => records.push(record),
                Err(e) => tracing::warn!(
                    path = %path.display(),
                    bytes = n,
                    error = %e,
                    "discarding torn record at end of telemetry WAL"
                ),
            }
            consumed += n;
            break;
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            consumed += n;
            if records.is_empty() {
                continue;
            }
            break;
        }
        match parse_record(&line) {
            Ok(record) => records.push(record),
            // Replay what precedes the bad line; the next read quarantines.
            Err(_) if !records.is_empty() => break,
            Err(e) => {
                return Ok(ReadOutcome::BadRecord {
                    at: offset + consumed,
                    reason: format!("unparseable record: {e}"),
                })
            }
        }
        consumed += n;
        if records.len() == super::BATCH_MAX {
            break;
        }
    }
    Ok(ReadOutcome::Batch(ReplayBatch {
        records,
        path: path.to_path_buf(),
        end: offset + consumed,
        file_len,
    }))
}

/// Parse one WAL line. Non-finite `f64`s were written as `null`; they read back
/// as `0.0` so an already-poisoned WAL still replays.
fn parse_record(line: &[u8]) -> serde_json::Result<UsageRecord> {
    let mut value: serde_json::Value = serde_json::from_slice(line)?;
    if let Some(object) = value.as_object_mut() {
        for field in FLOAT_FIELDS {
            if object.get(field).is_some_and(serde_json::Value::is_null) {
                object.insert(field.into(), 0.0.into());
            }
        }
    }
    serde_json::from_value(value)
}

/// Append the line starting at `at` (through its newline, or EOF) to
/// `<name>.corrupt`, then checkpoint past it. Copied in chunks because an
/// oversized line is exactly the case that does not fit the replay window.
/// A crash between the copy and the checkpoint only duplicates the line in
/// the `.corrupt` file.
async fn quarantine_record(path: &Path, at: u64, reason: &str) -> io::Result<()> {
    let target = with_suffix(path, ".corrupt");
    let mut source = tokio::fs::File::open(path).await?;
    source.seek(io::SeekFrom::Start(at)).await?;
    let mut reader = tokio::io::BufReader::new(source);
    let mut sink = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&target)
        .await?;
    let mut end = at;
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            break;
        }
        let (take, done) = match chunk.iter().position(|b| *b == b'\n') {
            Some(i) => (i + 1, true),
            None => (chunk.len(), false),
        };
        sink.write_all(&chunk[..take]).await?;
        reader.consume(take);
        end += take as u64;
        if done {
            break;
        }
    }
    sink.sync_data().await?;
    tracing::error!(
        path = %path.display(),
        moved_to = %target.display(),
        offset = at,
        bytes = end - at,
        reason,
        "telemetry WAL record unreadable; moved aside, replay continues"
    );
    write_checkpoint(path, end).await
}

async fn quarantine(path: &Path, reason: &str) -> io::Result<()> {
    let target = with_suffix(path, ".corrupt");
    tracing::error!(
        path = %path.display(),
        moved_to = %target.display(),
        reason,
        "telemetry WAL file unreadable; moved aside, replay continues"
    );
    tokio::fs::rename(path, &target).await?;
    // Keep the checkpoint beside it: it marks which rows were already inserted.
    match tokio::fs::rename(checkpoint(path), checkpoint(&target)).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

fn checkpoint(path: &Path) -> PathBuf {
    with_suffix(path, ".offset")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> UsageRecord {
        serde_json::from_value(serde_json::json!({
            "request_id":uuid::Uuid::new_v4(), "tenant_id":uuid::Uuid::nil(), "key_id":uuid::Uuid::nil(),
            "model":"test", "admission":"ok", "weight":1, "input_tokens":1, "output_tokens":1,
            "estimated_tokens":2, "queue_wait_ms":0, "ttft_ms":0, "total_ms":1,
            "status_code":200, "cache_status":"off", "cost_usd":0.0, "ts_ms":0
        })).unwrap()
    }

    async fn fixture() -> (PathBuf, Wal) {
        let directory =
            std::env::temp_dir().join(format!("obleth-wal-test-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir(&directory).await.unwrap();
        let wal = Wal::new(directory.join("usage.jsonl").to_str().unwrap());
        (directory, wal)
    }

    fn segment_count(wal: &Wal) -> usize {
        let own = wal.held.lock().unwrap().own.clone();
        own.map_or(0, |own| list(&own).unwrap().0.len())
    }

    async fn drain(wal: &Wal) -> Vec<UsageRecord> {
        let mut out = Vec::new();
        while let Some(batch) = wal.next_batch().await.unwrap() {
            out.extend(batch.records.iter().cloned());
            wal.commit(&batch).await.unwrap();
        }
        out
    }

    #[test]
    fn batches_are_bounded_by_rows_and_bytes() {
        let records: Vec<_> = (0..1201).map(|_| record()).collect();
        let sizes: Vec<_> = batches(&records).iter().map(|b| b.len()).collect();
        assert_eq!(sizes, [500, 500, 201]);

        let mut wide = record();
        wide.error_reason = "x".repeat(REPLAY_BYTES / 3);
        let mut huge = record();
        huge.error_reason = "x".repeat(REPLAY_BYTES);
        let records = vec![wide.clone(), wide.clone(), wide, record(), huge, record()];
        let sizes: Vec<_> = batches(&records).iter().map(|b| b.len()).collect();
        assert_eq!(sizes, [2, 2, 1, 1]);
    }

    #[tokio::test]
    async fn small_appends_share_segments_and_replay_in_order() {
        let (directory, wal) = fixture().await;
        let mut written = Vec::new();
        for _ in 0..3000 {
            let rec = record();
            wal.append(std::slice::from_ref(&rec)).await.unwrap();
            written.push(rec.request_id);
        }
        assert!(segment_count(&wal) <= 4);
        let replayed: Vec<_> = drain(&wal).await.iter().map(|r| r.request_id).collect();
        assert_eq!(replayed, written);
        tokio::fs::remove_dir_all(&directory).await.unwrap();
    }

    #[tokio::test]
    async fn oldest_is_the_first_segment_still_waiting() {
        let (directory, wal) = fixture().await;
        assert!(wal.oldest().await.unwrap().is_none());
        let before = SystemTime::now();
        wal.append(&[record()]).await.unwrap();
        let oldest = wal.oldest().await.unwrap().unwrap();
        assert!(oldest >= before - Duration::from_secs(1) && oldest <= SystemTime::now());
        drain(&wal).await;
        assert!(wal.oldest().await.unwrap().is_none());
        tokio::fs::remove_dir_all(&directory).await.unwrap();
    }

    #[tokio::test]
    async fn torn_final_line_is_discarded() {
        let (directory, wal) = fixture().await;
        let good = record();
        let mut bytes = format!("{}\n", serde_json::to_string(&good).unwrap()).into_bytes();
        bytes.extend_from_slice(br#"{"request_id":"#);
        tokio::fs::write(&wal.legacy, &bytes).await.unwrap();
        let replayed = drain(&wal).await;
        assert_eq!(replayed.len(), 1);
        assert_eq!(replayed[0].request_id, good.request_id);
        assert!(tokio::fs::metadata(&wal.legacy).await.is_err());
        tokio::fs::remove_dir_all(&directory).await.unwrap();
    }

    #[tokio::test]
    async fn corrupt_middle_line_is_moved_aside_and_rest_of_segment_replays() {
        let (directory, wal) = fixture().await;
        let before = record();
        let after = record();
        let mut bytes = format!("{}\n", serde_json::to_string(&before).unwrap()).into_bytes();
        bytes.extend_from_slice(b"not json\n");
        bytes.extend_from_slice(format!("{}\n", serde_json::to_string(&after).unwrap()).as_bytes());
        tokio::fs::write(&wal.legacy, &bytes).await.unwrap();
        let later = record();
        wal.append(std::slice::from_ref(&later)).await.unwrap();
        let replayed: Vec<_> = drain(&wal).await.iter().map(|r| r.request_id).collect();
        assert_eq!(
            replayed,
            vec![before.request_id, after.request_id, later.request_id]
        );
        let quarantined = with_suffix(&wal.legacy, ".corrupt");
        assert_eq!(tokio::fs::read(&quarantined).await.unwrap(), b"not json\n");
        tokio::fs::remove_dir_all(&directory).await.unwrap();
    }

    #[tokio::test]
    async fn null_float_fields_from_old_wal_replay_as_zero() {
        let (directory, wal) = fixture().await;
        let mut value = serde_json::to_value(record()).unwrap();
        value["energy_wh"] = serde_json::Value::Null;
        value["co2_g"] = serde_json::Value::Null;
        tokio::fs::write(&wal.legacy, format!("{value}\n"))
            .await
            .unwrap();
        let replayed = drain(&wal).await;
        assert_eq!(replayed.len(), 1);
        assert_eq!(replayed[0].energy_wh, 0.0);
        assert_eq!(replayed[0].co2_g, 0.0);
        tokio::fs::remove_dir_all(&directory).await.unwrap();
    }

    #[tokio::test]
    async fn non_finite_figures_round_trip_through_the_wal() {
        let (directory, wal) = fixture().await;
        let mut rec = record();
        rec.energy_wh = f64::NAN;
        rec.cost_usd = f64::INFINITY;
        wal.append(std::slice::from_ref(&rec)).await.unwrap();
        let replayed = drain(&wal).await;
        assert_eq!(replayed.len(), 1);
        assert_eq!(replayed[0].energy_wh, 0.0);
        assert_eq!(replayed[0].cost_usd, 0.0);
        tokio::fs::remove_dir_all(&directory).await.unwrap();
    }

    #[tokio::test]
    async fn legacy_replay_is_bounded_and_checkpoint_survives_restart() {
        let (directory, wal) = fixture().await;
        let line = format!("{}\n", serde_json::to_string(&record()).unwrap());
        tokio::fs::write(&wal.legacy, line.repeat(1201))
            .await
            .unwrap();
        let first = wal.next_batch().await.unwrap().unwrap();
        assert_eq!(first.records.len(), 500);
        // An unacknowledged insert is replayed rather than lost.
        assert_eq!(wal.next_batch().await.unwrap().unwrap().end, first.end);
        wal.commit(&first).await.unwrap();
        let restarted = Wal::new(wal.legacy.to_str().unwrap());
        // Not while the process that has it still runs.
        assert!(restarted.next_batch().await.unwrap().is_none());
        drop(wal);
        let second = restarted.next_batch().await.unwrap().unwrap();
        assert_eq!(second.records.len(), 500);
        assert!(second.end > first.end);
        restarted.commit(&second).await.unwrap();
        let last = restarted.next_batch().await.unwrap().unwrap();
        assert_eq!(last.records.len(), 201);
        restarted.commit(&last).await.unwrap();
        assert!(restarted.next_batch().await.unwrap().is_none());
        tokio::fs::remove_dir_all(&directory).await.unwrap();
    }

    #[tokio::test]
    async fn cap_preserves_existing_spill_and_segments_replay() {
        let (directory, mut wal) = fixture().await;
        let rec = record();
        wal.append(std::slice::from_ref(&rec)).await.unwrap();
        wal.max_bytes = 1;
        assert!(wal.append(&[record()]).await.is_err());
        let batch = wal.next_batch().await.unwrap().unwrap();
        assert_eq!(batch.records[0].request_id, rec.request_id);
        wal.commit(&batch).await.unwrap();
        assert!(wal.next_batch().await.unwrap().is_none());
        tokio::fs::remove_dir_all(&directory).await.unwrap();
    }

    #[tokio::test]
    async fn corrupt_or_oversized_legacy_record_is_retained_aside() {
        let (directory, wal) = fixture().await;
        let quarantined = with_suffix(&wal.legacy, ".corrupt");
        let good = record();
        let good_line = format!("{}\n", serde_json::to_string(&good).unwrap());
        for bad in [
            b"invalid\n".to_vec(),
            [vec![b'x'; REPLAY_BYTES + 1], vec![b'\n']].concat(),
        ] {
            let mut bytes = bad.clone();
            bytes.extend_from_slice(good_line.as_bytes());
            tokio::fs::write(&wal.legacy, &bytes).await.unwrap();
            let replayed = drain(&wal).await;
            assert_eq!(replayed.len(), 1);
            assert_eq!(replayed[0].request_id, good.request_id);
            assert_eq!(tokio::fs::read(&quarantined).await.unwrap(), bad);
            assert!(tokio::fs::metadata(&wal.legacy).await.is_err());
            tokio::fs::remove_file(&quarantined).await.unwrap();
        }
        tokio::fs::remove_dir_all(&directory).await.unwrap();
    }

    /// Two gateways on one volume: neither replays, nor removes, what the
    /// other still writes to; what a stopped one left is taken over whole.
    #[tokio::test]
    async fn spill_of_a_running_process_is_left_to_it() {
        let (directory, old) = fixture().await;
        let new = Wal::new(old.legacy.to_str().unwrap());
        let (a, b, c) = (record(), record(), record());
        old.append(std::slice::from_ref(&a)).await.unwrap();
        new.append(std::slice::from_ref(&b)).await.unwrap();

        // The new process drains while the old one goes on spilling.
        let ids = |records: Vec<UsageRecord>| -> Vec<_> {
            records.iter().map(|r| r.request_id).collect()
        };
        assert_eq!(ids(drain(&new).await), [b.request_id]);
        old.append(std::slice::from_ref(&c)).await.unwrap();
        assert!(drain(&new).await.is_empty());
        // Both count towards the space the volume may use.
        assert!(new.disk_use().await.unwrap() > 0);

        let left = old.held.lock().unwrap().own.clone().unwrap();
        drop(old);
        assert_eq!(ids(drain(&new).await), [a.request_id, c.request_id]);
        assert!(!left.exists(), "an emptied directory is removed");
        assert!(new.held.lock().unwrap().own.clone().unwrap().exists());
        tokio::fs::remove_dir_all(&directory).await.unwrap();
    }

    /// Segments of releases that wrote them straight into the directory are
    /// replayed by one process, after the original WAL.
    #[tokio::test]
    async fn segments_of_the_older_layout_replay() {
        let (directory, wal) = fixture().await;
        let (first, second) = (record(), record());
        let line = |r: &UsageRecord| format!("{}\n\n", serde_json::to_string(r).unwrap());
        tokio::fs::create_dir(&wal.directory).await.unwrap();
        tokio::fs::write(wal.directory.join("0001-a.jsonl"), line(&second))
            .await
            .unwrap();
        tokio::fs::write(&wal.legacy, line(&first)).await.unwrap();
        let replayed: Vec<_> = drain(&wal).await.iter().map(|r| r.request_id).collect();
        assert_eq!(replayed, [first.request_id, second.request_id]);
        tokio::fs::remove_dir_all(&directory).await.unwrap();
    }

    #[tokio::test]
    async fn the_probe_tells_a_directory_that_cannot_be_written() {
        let (directory, wal) = fixture().await;
        wal.probe().await.unwrap();
        assert!(drain(&wal).await.is_empty());
        // A file where the directory should be fails for root as well.
        let blocked = directory.join("blocked");
        tokio::fs::write(&blocked, "").await.unwrap();
        let wal = Wal::new(blocked.join("usage").to_str().unwrap());
        assert!(wal.probe().await.is_err());
        tokio::fs::remove_dir_all(&directory).await.unwrap();
    }
}
