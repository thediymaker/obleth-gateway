//! The resolver caches (`obleth:key3:*`, `obleth:model:*`, `obleth:mcp:*`) in
//! bulk, and the invalidation messages that tell every gateway to drop its
//! in-process copy of an entry.
//!
//! Two kinds of write reach these entries: an admin change, written as it is
//! saved, and a refresh that copies a snapshot of Postgres over them. A
//! refresh must never undo a change saved after its snapshot was read, so
//! every admin write or delete stamps its entries with a new revision (a
//! short-lived fence), and a refresh writes or deletes only entries no change
//! has fenced since its [`Snapshot`].

use std::time::{Duration, Instant};

use serde::Serialize;

use super::{
    resolved_delete_script, resolved_refresh_delete_script, resolved_refresh_script,
    resolved_write_script, RedisError, RedisStore, Result, INVALIDATE_CHANNEL, KEY_PREFIX,
    LEGACY_KEY_PREFIXES, MCP_PREFIX, MODEL_PREFIX,
};

/// Entries per round trip in a bulk write. The connection is shared with the
/// request path, so a chunk is kept small enough not to hold request commands
/// behind it for long.
const PIPELINE_CHUNK: usize = 200;

/// Counts admin changes to the resolver caches: the revision a fence holds.
const RESOLVER_REVISION_KEY: &str = "obleth:resolver_rev";
/// The fence of one entry: `obleth:fence:` + the entry's Redis key.
const FENCE_PREFIX: &str = "obleth:fence:";
/// How long a fence holds. A refresh takes seconds; one whose snapshot is
/// older than half this writes nothing, so a fence never expires under it.
const FENCE_TTL: Duration = Duration::from_secs(600);

/// Where admin changes stood when a refresh began reading Postgres. Taken
/// before the read: a change saved after it fences its entries with a later
/// revision, and the refresh leaves them alone.
#[derive(Debug, Clone, Copy)]
pub struct Snapshot {
    revision: u64,
    taken: Instant,
}

impl Snapshot {
    fn current(&self) -> Result<u64> {
        if self.taken.elapsed() > FENCE_TTL / 2 {
            return Err(RedisError::Redis(redis::RedisError::from((
                redis::ErrorKind::ClientError,
                "resolver snapshot is too old to refresh from",
            ))));
        }
        Ok(self.revision)
    }
}

fn fence(key: &str) -> String {
    format!("{FENCE_PREFIX}{key}")
}

/// One resolver namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Resolver {
    /// API keys by hash.
    Keys,
    /// Models by every name they answer to.
    Models,
    /// MCP servers by name.
    McpServers,
}

impl Resolver {
    pub(crate) fn prefix(self) -> &'static str {
        match self {
            Resolver::Keys => KEY_PREFIX,
            Resolver::Models => MODEL_PREFIX,
            Resolver::McpServers => MCP_PREFIX,
        }
    }

    /// The message that drops entry `id` of this namespace.
    pub fn invalidation(self, id: &str) -> Invalidation {
        match self {
            Resolver::Keys => Invalidation::Key(id.to_string()),
            Resolver::Models => Invalidation::Model(id.to_string()),
            Resolver::McpServers => Invalidation::Mcp(id.to_string()),
        }
    }

    fn redis_key(self, id: &str) -> String {
        format!("{}{id}", self.prefix())
    }

    /// Every Redis key entry `id` may live under (an API key also under the
    /// namespaces of older releases, so a revoke reaches them too).
    fn redis_keys(self, id: &str) -> Vec<String> {
        let mut keys = vec![format!("{}{id}", self.prefix())];
        if self == Resolver::Keys {
            keys.extend(LEGACY_KEY_PREFIXES.iter().map(|p| format!("{p}{id}")));
        }
        keys
    }
}

/// What an invalidation message tells gateways to drop. The wire format is
/// fixed, since replicas of different versions share the channel: a key's
/// bare hash, `model:<name>`, `mcp:<name>`, `settings:<name>`, or `*` for
/// everything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invalidation {
    Key(String),
    Model(String),
    Mcp(String),
    All,
    /// A crash-guard strike was just recorded for this model: replicas check
    /// its requests' strikes from now on (see `crash_recent_models`). Not a
    /// cache entry; older releases read it as an unknown key hash.
    CrashStrike(String),
    /// Saved settings every replica holds in memory changed: re-read them
    /// from Postgres. Older releases read it as an unknown key hash.
    Settings(SavedSetting),
}

/// Settings each replica applies from memory, so a save on one replica must
/// reach the others.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SavedSetting {
    /// Alert targets (Slack, email) and their interval.
    Alerts,
    /// The global in-flight ceiling.
    Capacity,
}

impl SavedSetting {
    fn as_str(self) -> &'static str {
        match self {
            SavedSetting::Alerts => "alerts",
            SavedSetting::Capacity => "capacity",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        [SavedSetting::Alerts, SavedSetting::Capacity]
            .into_iter()
            .find(|s| s.as_str() == name)
    }
}

impl Invalidation {
    pub fn encode(&self) -> String {
        match self {
            Invalidation::Key(hash) => hash.clone(),
            Invalidation::Model(name) => format!("model:{name}"),
            Invalidation::Mcp(name) => format!("mcp:{name}"),
            Invalidation::All => "*".to_string(),
            Invalidation::CrashStrike(model) => format!("crash:{model}"),
            Invalidation::Settings(setting) => format!("settings:{}", setting.as_str()),
        }
    }

    /// Read a message off the channel. Anything that is not `*` and has
    /// neither prefix is a key hash, as older releases send it.
    pub fn parse(message: &str) -> Self {
        if message == "*" {
            Invalidation::All
        } else if let Some(name) = message.strip_prefix("model:") {
            Invalidation::Model(name.to_string())
        } else if let Some(name) = message.strip_prefix("mcp:") {
            Invalidation::Mcp(name.to_string())
        } else if let Some(model) = message.strip_prefix("crash:") {
            Invalidation::CrashStrike(model.to_string())
        } else if let Some(setting) = message
            .strip_prefix("settings:")
            .and_then(SavedSetting::parse)
        {
            Invalidation::Settings(setting)
        } else {
            Invalidation::Key(message.to_string())
        }
    }
}

impl RedisStore {
    /// Publish one invalidation.
    pub async fn publish_invalidation(&self, target: &Invalidation) -> Result<()> {
        self.publish_invalidations(std::slice::from_ref(target))
            .await
    }

    /// Publish many invalidations, pipelined.
    pub async fn publish_invalidations(&self, targets: &[Invalidation]) -> Result<()> {
        let mut conn = self.conn.clone();
        for chunk in targets.chunks(PIPELINE_CHUNK) {
            let mut pipe = redis::pipe();
            for target in chunk {
                pipe.cmd("PUBLISH")
                    .arg(INVALIDATE_CHANNEL)
                    .arg(target.encode())
                    .ignore();
            }
            let _: () = pipe.query_async(&mut conn).await?;
        }
        Ok(())
    }

    /// Write many entries of one namespace as an admin change: a few round
    /// trips for thousands of keys instead of one each, each entry fenced
    /// against a refresh from an older snapshot.
    pub async fn put_resolved_bulk<T: Serialize>(
        &self,
        resolver: Resolver,
        entries: &[(String, T)],
    ) -> Result<()> {
        let mut conn = self.conn.clone();
        for chunk in entries.chunks(PIPELINE_CHUNK) {
            let mut invocation = resolved_write_script().prepare_invoke();
            invocation
                .key(RESOLVER_REVISION_KEY)
                .arg(FENCE_TTL.as_millis() as u64);
            for (id, value) in chunk {
                let key = resolver.redis_key(id);
                invocation
                    .key(fence(&key))
                    .key(key)
                    .arg(serde_json::to_string(value)?);
            }
            let _: u64 = invocation.invoke_async(&mut conn).await?;
        }
        Ok(())
    }

    /// Delete many entries of one namespace as an admin change, fenced as
    /// [`RedisStore::put_resolved_bulk`] fences a write.
    pub async fn delete_resolved_bulk(&self, resolver: Resolver, ids: &[String]) -> Result<()> {
        let mut conn = self.conn.clone();
        let per_entry = resolver.redis_keys("").len();
        for chunk in ids.chunks(PIPELINE_CHUNK) {
            let mut invocation = resolved_delete_script().prepare_invoke();
            invocation
                .key(RESOLVER_REVISION_KEY)
                .arg(FENCE_TTL.as_millis() as u64)
                .arg(per_entry);
            for id in chunk {
                invocation.key(fence(&resolver.redis_key(id)));
                for key in resolver.redis_keys(id) {
                    invocation.key(key);
                }
            }
            let _: u64 = invocation.invoke_async(&mut conn).await?;
        }
        Ok(())
    }

    /// A [`Snapshot`] for a refresh about to read Postgres.
    pub async fn resolver_snapshot(&self) -> Result<Snapshot> {
        let mut conn = self.conn.clone();
        let revision: Option<u64> = redis::cmd("GET")
            .arg(RESOLVER_REVISION_KEY)
            .query_async(&mut conn)
            .await?;
        Ok(Snapshot {
            revision: revision.unwrap_or(0),
            taken: Instant::now(),
        })
    }

    /// Write many entries of one namespace from `snapshot`: an entry an admin
    /// change fenced after it keeps that change, and one already holding its
    /// value is not written. The ids written are added to `written`, on a
    /// failure too: those of the chunks before it, and all of the chunk that
    /// failed, which Redis may have applied before the answer was lost.
    pub async fn refresh_resolved_bulk<T: Serialize>(
        &self,
        resolver: Resolver,
        entries: &[(String, T)],
        snapshot: &Snapshot,
        written: &mut Vec<String>,
    ) -> Result<()> {
        let mut conn = self.conn.clone();
        for chunk in entries.chunks(PIPELINE_CHUNK) {
            let mut invocation = resolved_refresh_script().prepare_invoke();
            invocation.arg(snapshot.current()?);
            for (id, value) in chunk {
                let key = resolver.redis_key(id);
                invocation
                    .key(fence(&key))
                    .key(key)
                    .arg(serde_json::to_string(value)?);
            }
            let at: Vec<usize> = match invocation.invoke_async(&mut conn).await {
                Ok(at) => at,
                Err(e) => {
                    written.extend(chunk.iter().map(|(id, _)| id.clone()));
                    return Err(e.into());
                }
            };
            written.extend(at.into_iter().map(|n| chunk[n - 1].0.clone()));
        }
        Ok(())
    }

    /// Delete entries of one namespace that `snapshot` no longer lists, under
    /// every key each may live at, except those an admin change fenced after
    /// it. The ids deleted are added to `deleted`, on a failure too, as
    /// [`RedisStore::refresh_resolved_bulk`] does.
    pub async fn refresh_delete_resolved(
        &self,
        resolver: Resolver,
        ids: &[String],
        snapshot: &Snapshot,
        deleted: &mut Vec<String>,
    ) -> Result<()> {
        let mut conn = self.conn.clone();
        let per_entry = resolver.redis_keys("").len();
        for chunk in ids.chunks(PIPELINE_CHUNK) {
            let mut invocation = resolved_refresh_delete_script().prepare_invoke();
            invocation.arg(snapshot.current()?).arg(per_entry);
            for id in chunk {
                invocation.key(fence(&resolver.redis_key(id)));
                for key in resolver.redis_keys(id) {
                    invocation.key(key);
                }
            }
            let at: Vec<usize> = match invocation.invoke_async(&mut conn).await {
                Ok(at) => at,
                Err(e) => {
                    deleted.extend_from_slice(chunk);
                    return Err(e.into());
                }
            };
            deleted.extend(at.into_iter().map(|n| chunk[n - 1].clone()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::connect_for_tests;

    #[test]
    fn invalidations_keep_their_wire_format() {
        let cases = [
            (Invalidation::Key("ab12".into()), "ab12"),
            (Invalidation::Model("qwen3".into()), "model:qwen3"),
            (Invalidation::Model("a:b".into()), "model:a:b"),
            (Invalidation::Mcp("search".into()), "mcp:search"),
            (Invalidation::All, "*"),
            (Invalidation::CrashStrike("m".into()), "crash:m"),
            (
                Invalidation::Settings(SavedSetting::Alerts),
                "settings:alerts",
            ),
            (
                Invalidation::Settings(SavedSetting::Capacity),
                "settings:capacity",
            ),
        ];
        for (target, wire) in cases {
            assert_eq!(target.encode(), wire);
            assert_eq!(Invalidation::parse(wire), target);
        }
        // A setting a newer release added reads as a key hash nothing has,
        // as every unknown message does.
        assert_eq!(
            Invalidation::parse("settings:later"),
            Invalidation::Key("settings:later".into())
        );
    }

    #[test]
    fn a_key_delete_reaches_the_older_namespaces() {
        assert_eq!(
            Resolver::Keys.redis_keys("h"),
            vec!["obleth:key3:h", "obleth:key:h", "obleth:key2:h"]
        );
        assert_eq!(Resolver::Models.redis_keys("m"), vec!["obleth:model:m"]);
    }

    /// A refresh paused between reading Postgres and writing Redis keeps
    /// an edit and a removal saved meanwhile, writes what nothing changed,
    /// and skips a value Redis already holds; one from a later snapshot
    /// writes again. Integration test; runs only when `OBLETH_TEST_REDIS_URL`
    /// is set.
    #[tokio::test]
    async fn a_refresh_never_undoes_a_later_admin_change() {
        use redis::AsyncCommands;
        let Ok(url) = std::env::var("OBLETH_TEST_REDIS_URL") else {
            eprintln!("skipping: set OBLETH_TEST_REDIS_URL to run");
            return;
        };
        let _serial = crate::test_util::RESOLVER_TEST_LOCK.lock().await;
        let store = connect_for_tests(&url).await.expect("connect");
        let tag = uuid::Uuid::new_v4();
        let [edited, removed, readded, untouched] =
            ["edited", "removed", "readded", "untouched"].map(|n| format!("fence-{n}-{tag}"));
        let old = serde_json::json!({ "v": "old" });
        let new = serde_json::json!({ "v": "new" });
        let entries =
            |ids: &[&String], v: &serde_json::Value| -> Vec<(String, serde_json::Value)> {
                ids.iter().map(|id| ((*id).clone(), v.clone())).collect()
            };
        store
            .put_resolved_bulk(Resolver::Models, &entries(&[&edited, &removed], &old))
            .await
            .unwrap();

        // The refresh reads Postgres (the old rows) after this...
        let snapshot = store.resolver_snapshot().await.unwrap();
        // ...and meanwhile an admin edits one entry, removes one, and adds
        // one back that the old rows do not list.
        store
            .put_resolved_bulk(Resolver::Models, &entries(&[&edited, &readded], &new))
            .await
            .unwrap();
        store
            .delete_resolved_bulk(Resolver::Models, std::slice::from_ref(&removed))
            .await
            .unwrap();

        let mut written = Vec::new();
        store
            .refresh_resolved_bulk(
                Resolver::Models,
                &entries(&[&edited, &removed, &untouched], &old),
                &snapshot,
                &mut written,
            )
            .await
            .unwrap();
        assert_eq!(written, vec![untouched.clone()]);
        let mut deleted = Vec::new();
        store
            .refresh_delete_resolved(
                Resolver::Models,
                std::slice::from_ref(&readded),
                &snapshot,
                &mut deleted,
            )
            .await
            .unwrap();
        assert!(deleted.is_empty(), "{deleted:?}");

        let mut conn = store.conn.clone();
        let read = |id: &String| {
            let mut conn = conn.clone();
            let key = Resolver::Models.redis_key(id);
            async move { conn.get::<_, Option<String>>(key).await.unwrap() }
        };
        assert_eq!(read(&edited).await.as_deref(), Some(r#"{"v":"new"}"#));
        assert_eq!(read(&removed).await, None, "a removal is not brought back");
        assert_eq!(read(&readded).await.as_deref(), Some(r#"{"v":"new"}"#));
        assert_eq!(read(&untouched).await.as_deref(), Some(r#"{"v":"old"}"#));

        // A refresh that read Postgres after the changes writes what differs.
        let later = store.resolver_snapshot().await.unwrap();
        let rows = [
            (edited.clone(), old.clone()),
            (untouched.clone(), old.clone()),
        ];
        let mut written = Vec::new();
        store
            .refresh_resolved_bulk(Resolver::Models, &rows, &later, &mut written)
            .await
            .unwrap();
        assert_eq!(written, vec![edited.clone()]);

        // A snapshot a fence may have outlived writes nothing.
        let stale = Snapshot {
            taken: Instant::now() - FENCE_TTL,
            ..later
        };
        assert!(store
            .refresh_resolved_bulk(Resolver::Models, &rows, &stale, &mut Vec::new())
            .await
            .is_err());

        let ids = [edited, removed, readded, untouched];
        let mut keys: Vec<String> = ids
            .iter()
            .map(|id| Resolver::Models.redis_key(id))
            .collect();
        keys.extend(ids.iter().map(|id| fence(&Resolver::Models.redis_key(id))));
        let _: () = conn.del(keys).await.unwrap();
    }

    /// A key the snapshot no longer lists is deleted under the namespaces of
    /// older releases too, as a revoke deletes it. Integration test; runs
    /// only when `OBLETH_TEST_REDIS_URL` is set.
    #[tokio::test]
    async fn a_refresh_deletes_a_stale_key_under_every_namespace() {
        use redis::AsyncCommands;
        let Ok(url) = std::env::var("OBLETH_TEST_REDIS_URL") else {
            eprintln!("skipping: set OBLETH_TEST_REDIS_URL to run");
            return;
        };
        let _serial = crate::test_util::RESOLVER_TEST_LOCK.lock().await;
        let store = connect_for_tests(&url).await.expect("connect");
        let mut conn = store.conn.clone();
        let [current, legacy_only] =
            ["current", "legacy"].map(|n| format!("stale-{n}-{}", uuid::Uuid::new_v4()));
        let keys: Vec<String> = Resolver::Keys
            .redis_keys(&current)
            .into_iter()
            .chain(Resolver::Keys.redis_keys(&legacy_only).into_iter().skip(1))
            .collect();
        for key in &keys {
            let _: () = conn.set(key, "{}").await.unwrap();
        }
        let snapshot = store.resolver_snapshot().await.unwrap();
        let mut deleted = Vec::new();
        store
            .refresh_delete_resolved(
                Resolver::Keys,
                &[current.clone(), legacy_only.clone()],
                &snapshot,
                &mut deleted,
            )
            .await
            .unwrap();
        assert_eq!(deleted, [current, legacy_only]);
        let left: usize = conn.exists(&keys).await.unwrap();
        assert_eq!(left, 0);
    }

    /// 10,000 keys go in and out in chunks of [`PIPELINE_CHUNK`] commands,
    /// 50 round trips each way rather than 10,000. Integration test; runs
    /// only when `OBLETH_TEST_REDIS_URL` is set.
    #[tokio::test]
    async fn ten_thousand_keys_push_and_delete_in_bulk() {
        use redis::AsyncCommands;
        let Ok(url) = std::env::var("OBLETH_TEST_REDIS_URL") else {
            eprintln!("skipping: set OBLETH_TEST_REDIS_URL to run");
            return;
        };
        let _serial = crate::test_util::RESOLVER_TEST_LOCK.lock().await;
        let store = connect_for_tests(&url).await.expect("connect");
        let tag = uuid::Uuid::new_v4();
        let entries: Vec<(String, serde_json::Value)> = (0..10_000)
            .map(|i| (format!("bulk-{tag}-{i}"), serde_json::json!({ "n": i })))
            .collect();
        assert_eq!(entries.len().div_ceil(PIPELINE_CHUNK), 50);

        store
            .put_resolved_bulk(Resolver::Keys, &entries)
            .await
            .unwrap();
        let mut conn = store.conn.clone();
        let last: Option<String> = conn
            .get(format!("{KEY_PREFIX}bulk-{tag}-9999"))
            .await
            .unwrap();
        assert_eq!(last.as_deref(), Some(r#"{"n":9999}"#));

        let ids: Vec<String> = entries.into_iter().map(|(id, _)| id).collect();
        store
            .delete_resolved_bulk(Resolver::Keys, &ids)
            .await
            .unwrap();
        let left: usize = conn
            .exists(
                ids.iter()
                    .map(|id| format!("{KEY_PREFIX}{id}"))
                    .collect::<Vec<_>>(),
            )
            .await
            .unwrap();
        assert_eq!(left, 0);
    }
}
