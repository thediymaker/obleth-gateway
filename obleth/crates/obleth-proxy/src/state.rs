//! Shared data-plane state.

use std::sync::Arc;

use moka::future::Cache;
use obleth_config::ResolvedKey;
use obleth_config::ResolvedMcpServer;
use obleth_config::ResolvedModel;
use obleth_fairshare::FairShare;
use obleth_redis::RedisStore;
use obleth_telemetry::TelemetrySink;
use obleth_tokenizer::HeuristicTokenizer;

use crate::boons::BoonEngine;
use crate::classifier::Classifier;
use crate::metrics::Metrics;
use crate::router::ModelRegistry;

/// All handles needed on the request hot path. Every field is a handle (an
/// `Arc`, a moka cache, a connection manager, a channel sender) or a small
/// value, so a clone copies the struct and bumps a few dozen reference
/// counts: around a microsecond, done a few times per request (per spawned
/// task). Not free; keep it out of per-chunk and per-item loops.
#[derive(Clone)]
pub struct AppState {
    pub redis: RedisStore,
    pub fairshare: FairShare,
    pub tokenizer: Arc<HeuristicTokenizer>,
    pub telemetry: TelemetrySink,
    pub http: reqwest::Client,
    pub upstream_base: String,
    /// Default per-request upstream timeout, used when a model does not set its
    /// own `request_timeout_secs`. From `OBLETH_UPSTREAM_TIMEOUT_SECS`.
    pub upstream_timeout: std::time::Duration,
    /// hash -> resolved key, with a short TTL as a backstop to pub/sub invalidation.
    /// Values are `Arc`-wrapped so a per-request lookup clones a pointer, not the
    /// whole struct (these are read on every data-plane and MCP request).
    pub key_cache: Cache<String, Arc<ResolvedKey>>,
    /// API key hashes Redis recently did not know, so a repeated made-up or
    /// deleted key skips Redis for a minute.
    pub key_misses: crate::key_miss::KeyMissCache,
    /// Model names Redis recently did not know (a family's name, or a name
    /// the Messages surface serves with its default model), so a request
    /// naming one skips Redis; forgotten when a model by that name is
    /// published (see [`crate::key_miss::MODEL_MISS_TTL`]).
    pub model_misses: crate::key_miss::KeyMissCache,
    pub model_cache: Cache<String, Arc<ResolvedModel>>,
    /// Variant names to their parent's route with the variant's boons added
    /// (see `proxy::serve_variant`), so a variant request does not copy the
    /// route each time. Cleared with `model_cache`: the admin invalidates a
    /// model under every name it answers to, variants included.
    pub variant_cache: Cache<String, Arc<ResolvedModel>>,
    pub mcp_cache: Cache<String, Arc<ResolvedMcpServer>>,
    /// Enumerable list of candidate models for `auto` selection. Kept fresh by
    /// a background refresh task; the `model_cache` above is not enumerable.
    pub model_registry: ModelRegistry,
    /// Model families by name, refreshed by the same background task that
    /// refreshes `model_registry`.
    pub families: crate::reasoning::FamilyRegistry,
    /// Intent classifier for `auto` routing; its settings are refreshed by the
    /// same background task that refreshes `model_registry`.
    pub classifier: Classifier,
    /// Rolling per-model completion-length averages, recorded at settle time
    /// and read by the `auto` scorer (and, same-process, the admin simulate
    /// endpoint) so cost is estimated per request rather than per token.
    pub output_stats: crate::router::OutputStats,
    /// Engine for model "boons" (e.g. the vision boon). Its settings are
    /// refreshed by the same background task that refreshes `model_registry`.
    pub boons: BoonEngine,
    /// Short-TTL cache of discovered MCP tool lists, keyed by server name, so
    /// the gateway tool loop pays one `tools/list` per server per TTL instead
    /// of one per request.
    pub tool_cache: Cache<String, Arc<Vec<crate::boons::mcp_tools::McpTool>>>,
    pub metrics: Arc<Metrics>,
    pub fail_open: bool,
    pub alerts: obleth_admin::AlertDispatcher,
    /// When false, never derive a conversation id from content (client ids only).
    pub session_id_derivation: bool,
    /// The gateway's session affinity switch: its values while on, for
    /// models without a setting of their own.
    pub session_affinity: Option<obleth_config::SessionAffinityConfig>,
    /// The gateway's session affinity values, on or not, for models that
    /// turn affinity on themselves.
    pub session_affinity_settings: obleth_config::SessionAffinityConfig,
    /// Optional compressor neural scoring sidecar. `None` when `OBLETH_COMPRESSOR_URL`
    /// is unset; the lossy compression pass skips neural scoring gracefully.
    pub compressor: Option<crate::boons::compressor::CompressorClient>,
    /// Energy & carbon accounting: hot-swappable settings + latest cluster
    /// power reading from the background Prometheus poller.
    pub energy: crate::energy::EnergyEngine,
    /// JWT bearer authentication. `None` when `OBLETH_JWT_ISSUERS` is unset;
    /// the key path is then byte-identical to a build without this feature.
    /// Besides `jobs`, this is the only handle on the request path that
    /// can reach Postgres (single-flight identity provisioning, once per
    /// identity).
    pub jwt: Option<Arc<crate::jwt_auth::JwtAuth>>,
    /// Generation job records (videos and meshes): which tenant and key own
    /// each job and where it lives, plus the `OBLETH_VIDEO_JOB_SCOPE` that decides whose
    /// jobs a caller may follow up. Written once per successful create and
    /// read by each follow-up;
    /// Postgres because a record must survive a render that takes minutes,
    /// which a TTL'd Redis key under `volatile-lru` does not promise.
    pub jobs: crate::jobs::JobStore,
    /// In-process mirror of the knowledge-base corpus, kept fresh by a
    /// background refresh loop. Starts empty and fills asynchronously; the
    /// request path only ever reads the current snapshot, never Postgres.
    /// Read by the knowledge boon (`boons::knowledge::apply`) via
    /// `CollectionSlab::retrieve`.
    pub knowledge: Arc<crate::knowledge::KnowledgeIndex>,
    /// What `GET /v1/load` reads pool load with. `None` when
    /// `OBLETH_LOAD_ENDPOINT` is off; the path then answers 404.
    pub load: Option<crate::load::LoadReporter>,
    /// Files and batches; `None` unless `OBLETH_BATCHES` is on.
    pub batches: Option<crate::batches::Batches>,
    /// Keeps one request from taking down every server of a model; see
    /// [`crate::crash_guard`].
    pub crash_guard: crate::crash_guard::CrashGuard,
    /// Discovered pool sizes, for sharing load across a model's upstreams.
    pub capacity_discovery: obleth_admin::capacity_discovery::CapacityDiscovery,
    /// Requests in flight at each upstream, in this process.
    pub upstream_load: crate::upstream_load::UpstreamLoad,
}
