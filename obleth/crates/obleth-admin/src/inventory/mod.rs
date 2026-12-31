//! The cluster inventory: how big the cluster is, per hardware kind, so the
//! overview can show how much of all of it is working, held by models, used
//! by other work, or free, and not only how busy the models are.
//!
//! What the models hold is the gateway's own count (each model's
//! `hardware_per_replica` times its serving replicas, see
//! `live::hardware_by_model`). What the cluster has comes from the source an
//! operator picks per kind on the settings page
//! ([`obleth_config::ClusterInventorySettings`]):
//!
//! - `kubernetes`: the nodes of the cluster the gateway runs in that carry
//!   the named resource (optionally those matching a label selector), and
//!   what the pods placed on them request. A node that is cordoned or not
//!   ready is out of service. Needs `list` on nodes and pods cluster-wide,
//!   which the Helm chart grants only when `obleth.clusterInventory.clusterRead`
//!   is on; without it the reading says the API server refused, and the
//!   settings page says what to grant.
//! - `fixed`: a total the operator types in, for clusters the gateway cannot
//!   read. Nothing is known then of other work or free units.
//!
//! A reading is reused for [`INVENTORY_TTL`] and shared by the replicas
//! through Redis, so a cluster's pods are listed about once a minute while
//! somebody looks, however many gateways there are. A stale one is still
//! served while the next is read in the background, so the live view does not
//! wait for the Kubernetes API.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use obleth_config::{
    known_resource_kind, ClusterInventorySettings, HardwareKind, InventorySource,
    InventorySourceKind,
};
use obleth_redis::RedisStore;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::capacity_discovery::kube::{KubeClient, ListError};

pub mod cluster;

use cluster::{list_nodes, running_requests, Node, NodeRequests};

/// How long a reading is reused.
pub const INVENTORY_TTL: Duration = Duration::from_secs(60);
/// A reading that takes longer than this has failed.
const READ_DEADLINE: Duration = Duration::from_secs(45);
/// How long the live view waits for the first reading of new settings.
const FIRST_READING_WAIT: Duration = Duration::from_secs(2);

/// Node resources that are never hardware a model is served on.
const NOT_HARDWARE: &[&str] = &["memory", "ephemeral-storage", "pods"];

/// One hardware kind's cluster, as its source reads it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct HardwareInventory {
    pub kind: HardwareKind,
    pub source: InventorySourceKind,
    /// Units on the counted nodes, out of service or not, or the fixed total.
    pub total: f64,
    /// Units on counted nodes that take no new work: cordoned or not ready.
    pub out_of_service: f64,
    /// Units the pods on counted nodes in service request; `None` for a
    /// fixed total, which knows nothing of what runs.
    pub requested: Option<f64>,
    /// Units the pods on cordoned nodes request: still in use, though the
    /// node takes no new work. Part of `out_of_service`. Pods on a node that
    /// is not ready are not counted, as they may no longer run.
    #[serde(default)]
    pub requested_cordoned: f64,
    /// Counted nodes that have the resource; `None` for a fixed total.
    pub nodes: Option<u32>,
    /// Why it could not be read; the numbers are then 0.
    pub error: Option<String>,
    /// The error is the API server refusing for want of permission.
    pub forbidden: bool,
}

impl HardwareInventory {
    fn failed(kind: HardwareKind, e: &ListError) -> Self {
        HardwareInventory {
            kind,
            source: InventorySourceKind::Kubernetes,
            total: 0.0,
            out_of_service: 0.0,
            requested: None,
            requested_cordoned: 0.0,
            nodes: None,
            error: Some(e.message.clone()),
            forbidden: e.forbidden,
        }
    }
}

/// What a resource adds up to on a set of nodes and the pods on them.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Counted {
    pub nodes: u32,
    pub total: f64,
    pub out_of_service: f64,
    pub requested: f64,
    pub requested_cordoned: f64,
}

/// Count `resource` on `nodes`: what they have, what of it is on nodes out
/// of service, and what the pods on the nodes in service, and on the cordoned
/// ones, request. Pods on other nodes are not counted.
pub fn count(resource: &str, nodes: &[Node], requests: &NodeRequests) -> Counted {
    let mut c = Counted::default();
    for node in nodes {
        let units = node.allocatable(resource);
        if units <= 0.0 {
            continue;
        }
        let requested = requests
            .get(&node.metadata.name)
            .and_then(|r| r.get(resource))
            .copied()
            .unwrap_or(0.0);
        c.nodes += 1;
        c.total += units;
        if node.in_service() {
            c.requested += requested;
        } else {
            c.out_of_service += units;
            if node.ready() {
                c.requested_cordoned += requested.min(units);
            }
        }
    }
    c
}

/// A resource the nodes offer, for picking one on the settings page.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct FoundResource {
    pub name: String,
    /// Nodes that have some of it.
    pub nodes: u32,
    pub total: f64,
    /// The kind it is known to count, if it is a well-known one.
    pub kind: Option<HardwareKind>,
}

/// The resources `nodes` offer that could be hardware: extended resources
/// (a `vendor/name`) and `cpu`. Well-known ones first.
pub fn resources_on(nodes: &[Node]) -> Vec<FoundResource> {
    let mut found: BTreeMap<&str, (u32, f64)> = BTreeMap::new();
    for node in nodes {
        for name in node.status.allocatable.keys() {
            let name = name.as_str();
            if NOT_HARDWARE.contains(&name) || name.starts_with("hugepages-") {
                continue;
            }
            if name != "cpu" && !name.contains('/') {
                continue;
            }
            let units = node.allocatable(name);
            if units > 0.0 {
                let e = found.entry(name).or_default();
                e.0 += 1;
                e.1 += units;
            }
        }
    }
    let mut out: Vec<FoundResource> = found
        .into_iter()
        .map(|(name, (nodes, total))| FoundResource {
            name: name.to_string(),
            nodes,
            total,
            kind: known_resource_kind(name),
        })
        .collect();
    out.sort_by_key(|r| (r.kind.is_none(), r.kind, r.name.clone()));
    out
}

/// What a test of the settings found.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct InventoryTest {
    /// Why the gateway cannot reach the Kubernetes API at all (it is not in
    /// a pod, or has no token); `None` when it can.
    pub kubernetes_unavailable: Option<String>,
    pub can_read_nodes: bool,
    pub can_read_pods: bool,
    /// The first refusal or failure reading nodes or pods.
    pub access_error: Option<String>,
    /// The resources the nodes offer.
    pub resources: Vec<FoundResource>,
    /// Each kind that is not off, read with the settings tested.
    pub kinds: Vec<HardwareInventory>,
}

/// The gateway's reader of the cluster inventory. A cheap handle: clones
/// share the client and the last reading.
#[derive(Clone)]
pub struct Inventory {
    client: Arc<OnceLock<Result<KubeClient, String>>>,
    cache: Arc<Mutex<Cache>>,
    /// Signalled when a background reading has finished.
    done: Arc<tokio::sync::Notify>,
}

#[derive(Default)]
struct Cache {
    last: Option<Reading>,
    /// The settings being read in the background, and since when.
    under_way: Option<(ClusterInventorySettings, Instant)>,
}

/// What reading `settings` gave.
#[derive(Clone)]
struct Reading {
    settings: ClusterInventorySettings,
    at: Instant,
    kinds: Vec<HardwareInventory>,
}

/// A [`Reading`] as the replicas pass it on through Redis.
#[derive(Serialize, Deserialize)]
struct SharedReading {
    settings: ClusterInventorySettings,
    read_at_ms: i64,
    kinds: Vec<HardwareInventory>,
}

/// The lists one reading makes, each asked for once: nodes per selector, and
/// the pods' requests.
#[derive(Default)]
struct Lists {
    nodes: HashMap<String, Result<Vec<Node>, ListError>>,
    requests: Option<Result<NodeRequests, ListError>>,
}

impl Default for Inventory {
    fn default() -> Self {
        Self::new()
    }
}

fn fixed(kind: HardwareKind, source: &InventorySource) -> HardwareInventory {
    HardwareInventory {
        kind,
        source: InventorySourceKind::Fixed,
        total: source.total as f64,
        out_of_service: 0.0,
        requested: None,
        requested_cordoned: 0.0,
        nodes: None,
        error: None,
        forbidden: false,
    }
}

/// Every kind that is not off, the Kubernetes ones as not read for `why`.
fn unread(settings: &ClusterInventorySettings, why: &str) -> Vec<HardwareInventory> {
    let e = ListError {
        message: why.to_string(),
        forbidden: false,
    };
    settings
        .kinds()
        .into_iter()
        .filter_map(|(kind, source)| match source.source {
            InventorySourceKind::Off => None,
            InventorySourceKind::Fixed => Some(fixed(kind, source)),
            InventorySourceKind::Kubernetes => Some(HardwareInventory::failed(kind, &e)),
        })
        .collect()
}

impl Inventory {
    /// A reader that talks to the cluster the gateway runs in, once a kind
    /// is set to read it.
    pub fn new() -> Self {
        Inventory {
            client: Arc::default(),
            cache: Arc::default(),
            done: Arc::default(),
        }
    }

    /// A reader with a given client, for tests against a fake API server.
    pub fn with_client(client: KubeClient) -> Self {
        let inventory = Self::new();
        let _ = inventory.client.set(Ok(client));
        inventory
    }

    fn client(&self) -> Result<&KubeClient, String> {
        self.client
            .get_or_init(KubeClient::in_cluster)
            .as_ref()
            .map_err(Clone::clone)
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The saved settings' reading. Empty when every kind is off. One older
    /// than [`INVENTORY_TTL`] is returned as it is, and read again in the
    /// background. Only when these settings have never been read does this
    /// wait, and then for [`FIRST_READING_WAIT`] at most.
    pub async fn current(
        &self,
        store: &obleth_store::Store,
        redis: &RedisStore,
    ) -> Vec<HardwareInventory> {
        let settings = match store.get_inventory_settings().await {
            Ok(s) => s.unwrap_or_default(),
            Err(e) => {
                tracing::warn!(error = %e, "cluster inventory settings unreadable");
                return self
                    .cache()
                    .last
                    .as_ref()
                    .map(|r| r.kinds.clone())
                    .unwrap_or_default();
            }
        };
        self.latest(&settings, Some(redis)).await
    }

    async fn latest(
        &self,
        settings: &ClusterInventorySettings,
        redis: Option<&RedisStore>,
    ) -> Vec<HardwareInventory> {
        if !settings.reads_kubernetes() {
            return unread(settings, "");
        }
        let finished = self.done.notified();
        tokio::pin!(finished);
        finished.as_mut().enable();
        if let Some(kinds) = self.known_or_start(settings, redis) {
            return kinds;
        }
        let _ = tokio::time::timeout(FIRST_READING_WAIT, finished).await;
        match &self.cache().last {
            Some(r) if r.settings == *settings => r.kinds.clone(),
            _ => unread(settings, "the first reading has not finished yet"),
        }
    }

    /// The last reading of `settings`, if there is one; starts the next one
    /// when it is missing or stale and none is under way.
    fn known_or_start(
        &self,
        settings: &ClusterInventorySettings,
        redis: Option<&RedisStore>,
    ) -> Option<Vec<HardwareInventory>> {
        let mut cache = self.cache();
        let known = cache.last.as_ref().filter(|r| r.settings == *settings);
        let fresh = known.is_some_and(|r| r.at.elapsed() < INVENTORY_TTL);
        let kinds = known.map(|r| r.kinds.clone());
        // One past its deadline ended without saying so.
        let under_way = cache.under_way.as_ref().is_some_and(|(of, since)| {
            of == settings && since.elapsed() < READ_DEADLINE + Duration::from_secs(5)
        });
        if !fresh && !under_way {
            cache.under_way = Some((settings.clone(), Instant::now()));
            let (this, settings, redis) = (self.clone(), settings.clone(), redis.cloned());
            tokio::spawn(async move { this.refresh(settings, redis).await });
        }
        kinds
    }

    async fn refresh(&self, settings: ClusterInventorySettings, redis: Option<RedisStore>) {
        let shared = match &redis {
            Some(redis) => shared_reading(redis, &settings).await,
            None => None,
        };
        let reading = match shared {
            Some(reading) => reading,
            None => {
                let kinds = self.read(&settings).await;
                if let Some(redis) = &redis {
                    share_reading(redis, &settings, &kinds).await;
                }
                Reading {
                    settings,
                    at: Instant::now(),
                    kinds,
                }
            }
        };
        let mut cache = self.cache();
        // Other settings may have been saved meanwhile.
        if cache.under_way.as_ref().map(|(of, _)| of) == Some(&reading.settings) {
            cache.under_way = None;
            cache.last = Some(reading);
        }
        drop(cache);
        self.done.notify_waiters();
    }

    /// Drop the last reading, so settings just saved are read anew.
    pub fn forget(&self) {
        *self.cache() = Cache::default();
    }

    /// Read every kind that is not off, within [`READ_DEADLINE`].
    pub async fn read(&self, settings: &ClusterInventorySettings) -> Vec<HardwareInventory> {
        self.read_with(settings, Lists::default()).await
    }

    async fn read_with(
        &self,
        settings: &ClusterInventorySettings,
        mut lists: Lists,
    ) -> Vec<HardwareInventory> {
        let resources = resources_read(settings);
        let reading = async {
            let mut out = Vec::new();
            for (kind, source) in settings.kinds() {
                match source.source {
                    InventorySourceKind::Off => {}
                    InventorySourceKind::Fixed => out.push(fixed(kind, source)),
                    InventorySourceKind::Kubernetes => {
                        out.push(self.read_kind(kind, source, &resources, &mut lists).await)
                    }
                }
            }
            out
        };
        match tokio::time::timeout(READ_DEADLINE, reading).await {
            Ok(kinds) => kinds,
            Err(_) => unread(
                settings,
                &format!(
                    "the Kubernetes API took longer than {} seconds",
                    READ_DEADLINE.as_secs()
                ),
            ),
        }
    }

    async fn read_kind(
        &self,
        kind: HardwareKind,
        source: &InventorySource,
        resources: &[String],
        lists: &mut Lists,
    ) -> HardwareInventory {
        let client = match self.client() {
            Ok(c) => c,
            Err(e) => {
                let e = ListError {
                    message: e,
                    forbidden: false,
                };
                return HardwareInventory::failed(kind, &e);
            }
        };
        let selector = source.node_selector.trim().to_string();
        if !lists.nodes.contains_key(&selector) {
            let listed = list_nodes(client, &selector).await;
            lists.nodes.insert(selector.clone(), listed);
        }
        let nodes = match &lists.nodes[&selector] {
            Ok(n) => n,
            Err(e) => return HardwareInventory::failed(kind, e),
        };
        if lists.requests.is_none() {
            lists.requests = Some(running_requests(client, resources).await);
        }
        let requests = match lists.requests.as_ref().expect("listed above") {
            Ok(r) => r,
            Err(e) => return HardwareInventory::failed(kind, e),
        };
        let c = count(source.resource.trim(), nodes, requests);
        HardwareInventory {
            kind,
            source: InventorySourceKind::Kubernetes,
            total: c.total,
            out_of_service: c.out_of_service,
            requested: Some(c.requested),
            requested_cordoned: c.requested_cordoned,
            nodes: Some(c.nodes),
            error: None,
            forbidden: false,
        }
    }

    /// Check what the gateway can read, list the resources its nodes offer,
    /// and read `settings` as they would be once saved.
    pub async fn test(&self, settings: &ClusterInventorySettings) -> InventoryTest {
        let client = match self.client() {
            Ok(c) => c,
            Err(e) => {
                return InventoryTest {
                    kubernetes_unavailable: Some(e),
                    can_read_nodes: false,
                    can_read_pods: false,
                    access_error: None,
                    resources: Vec::new(),
                    kinds: self.read(settings).await,
                }
            }
        };
        let resources = resources_read(settings);
        let late = || ListError {
            message: "the Kubernetes API took too long".into(),
            forbidden: false,
        };
        let (nodes, requests) = tokio::join!(
            tokio::time::timeout(READ_DEADLINE, list_nodes(client, "")),
            tokio::time::timeout(READ_DEADLINE, running_requests(client, &resources)),
        );
        let nodes = nodes.unwrap_or_else(|_| Err(late()));
        let requests = requests.unwrap_or_else(|_| Err(late()));
        let access_error = [nodes.as_ref().err(), requests.as_ref().err()]
            .into_iter()
            .flatten()
            .next()
            .map(|e| e.message.clone());
        InventoryTest {
            kubernetes_unavailable: None,
            can_read_nodes: nodes.is_ok(),
            can_read_pods: requests.is_ok(),
            access_error,
            resources: nodes.as_deref().map(resources_on).unwrap_or_default(),
            // What was just listed is not listed again.
            kinds: self
                .read_with(
                    settings,
                    Lists {
                        nodes: HashMap::from([(String::new(), nodes)]),
                        requests: Some(requests),
                    },
                )
                .await,
        }
    }
}

/// The node resources `settings` count from Kubernetes.
fn resources_read(settings: &ClusterInventorySettings) -> Vec<String> {
    let mut resources: Vec<String> = settings
        .kinds()
        .into_iter()
        .filter(|(_, s)| s.source == InventorySourceKind::Kubernetes)
        .map(|(_, s)| s.resource.trim().to_string())
        .collect();
    resources.sort();
    resources.dedup();
    resources
}

/// Another replica's reading of `settings`, while it is fresh.
async fn shared_reading(
    redis: &RedisStore,
    settings: &ClusterInventorySettings,
) -> Option<Reading> {
    let json = match redis.get_inventory_reading().await {
        Ok(json) => json?,
        Err(e) => {
            tracing::debug!(error = %e, "could not look for another replica's cluster inventory");
            return None;
        }
    };
    let shared: SharedReading = serde_json::from_str(&json).ok()?;
    let age = u64::try_from(chrono::Utc::now().timestamp_millis() - shared.read_at_ms)
        .map_or(Duration::ZERO, Duration::from_millis);
    if shared.settings != *settings || age >= INVENTORY_TTL {
        return None;
    }
    Some(Reading {
        settings: shared.settings,
        at: Instant::now().checked_sub(age).unwrap_or_else(Instant::now),
        kinds: shared.kinds,
    })
}

/// Pass a reading on to the other replicas. One with an error is kept to
/// this replica: the next may be able to read what this one could not.
async fn share_reading(
    redis: &RedisStore,
    settings: &ClusterInventorySettings,
    kinds: &[HardwareInventory],
) {
    if kinds.iter().any(|k| k.error.is_some()) {
        return;
    }
    let shared = SharedReading {
        settings: settings.clone(),
        read_at_ms: chrono::Utc::now().timestamp_millis(),
        kinds: kinds.to_vec(),
    };
    let written = match serde_json::to_string(&shared) {
        Ok(json) => {
            redis
                .set_inventory_reading(&json, INVENTORY_TTL.as_secs())
                .await
        }
        Err(_) => return,
    };
    if let Err(e) = written {
        tracing::debug!(error = %e, "could not share the cluster inventory");
    }
}

#[cfg(test)]
mod tests {
    use super::cluster::{add_requests, Pod};
    use super::*;
    use axum::extract::Query;
    use axum::{routing::get, Json, Router};
    use serde_json::{json, Value};

    fn node(name: &str, gaudi: &str, cpu: &str, ready: bool, cordoned: bool) -> Value {
        json!({
            "metadata": {"name": name, "labels": {"pool": if name.starts_with("u") {"user"} else {"models"}}},
            "spec": if cordoned { json!({"unschedulable": true}) } else { json!({}) },
            "status": {
                "allocatable": {"habana.ai/gaudi": gaudi, "cpu": cpu, "memory": "1Ti",
                                "hugepages-2Mi": "0", "pods": "110"},
                "conditions": [{"type": "Ready", "status": if ready {"True"} else {"False"}}]
            }
        })
    }

    fn pod(node: &str, gaudi: Option<&str>, cpu: &str) -> Value {
        let mut requests = json!({"cpu": cpu});
        if let Some(g) = gaudi {
            requests["habana.ai/gaudi"] = json!(g);
        }
        json!({"spec": {"nodeName": node, "containers": [{"resources": {"requests": requests}}]}})
    }

    fn parse<T: serde::de::DeserializeOwned>(v: Vec<Value>) -> Vec<T> {
        v.into_iter()
            .map(|x| serde_json::from_value(x).unwrap())
            .collect()
    }

    #[test]
    fn a_resource_is_counted_on_its_nodes_with_what_runs_on_those_in_service() {
        let nodes: Vec<Node> = parse(vec![
            node("n1", "8", "160", true, false),
            node("n2", "8", "160", true, false),
            node("n3", "8", "160", true, true),   // cordoned
            node("n4", "8", "160", false, false), // not ready
            node("n5", "0", "160", true, false),  // no cards
        ]);
        let pods: Vec<Pod> = parse(vec![
            pod("n1", Some("8"), "10"),
            pod("n2", Some("2"), "500m"),
            pod("n3", Some("6"), "1"), // on a cordoned node: still running
            pod("n4", Some("8"), "1"), // on a node that is down: maybe not
            pod("n5", None, "4"),
        ]);
        let mut requests = NodeRequests::new();
        let resources = ["cpu".to_string(), "habana.ai/gaudi".to_string()];
        for page in pods.chunks(2) {
            add_requests(&mut requests, &resources, page.to_vec());
        }
        let c = count("habana.ai/gaudi", &nodes, &requests);
        assert_eq!(
            c,
            Counted {
                nodes: 4,
                total: 32.0,
                out_of_service: 16.0,
                requested: 10.0,
                requested_cordoned: 6.0
            }
        );
        let cpu = count("cpu", &nodes, &requests);
        assert_eq!(cpu.nodes, 5);
        assert_eq!(cpu.requested, 14.5);
    }

    #[test]
    fn a_pod_holds_its_containers_or_its_largest_init_container() {
        let p: Pod = serde_json::from_value(json!({"spec": {"nodeName": "n1",
            "containers": [{"resources": {"requests": {"habana.ai/gaudi": "2"}}},
                           {"resources": {"limits": {"habana.ai/gaudi": "1"}}}],
            "initContainers": [{"resources": {"requests": {"habana.ai/gaudi": "4"}}}]}}))
        .unwrap();
        assert_eq!(p.request("habana.ai/gaudi"), 4.0);
        assert_eq!(p.request("nvidia.com/gpu"), 0.0);
    }

    /// A pod that requests `spec` on n1.
    fn pod_with(spec: Value) -> Pod {
        serde_json::from_value(json!({ "spec": spec })).unwrap()
    }

    fn cpu(request: &str) -> Value {
        json!({"resources": {"requests": {"cpu": request}}})
    }

    fn sidecar(request: &str) -> Value {
        let mut c = cpu(request);
        c["restartPolicy"] = json!("Always");
        c
    }

    #[test]
    fn sidecars_run_beside_the_containers_and_later_init_containers() {
        // 2 + 1 while it runs; the init container after the sidecar needs 1 + 1.
        let small_init = pod_with(json!({"containers": [cpu("2")],
            "initContainers": [sidecar("1"), cpu("1")]}));
        assert_eq!(small_init.request("cpu"), 3.0);
        // The init container needs 1 + 4, more than 2 + 1 later.
        let large_init = pod_with(json!({"containers": [cpu("2")],
            "initContainers": [sidecar("1"), cpu("4")]}));
        assert_eq!(large_init.request("cpu"), 5.0);
        // A sidecar started after it does not count beside it.
        let before = pod_with(json!({"containers": [cpu("2")],
            "initContainers": [cpu("4"), sidecar("1")]}));
        assert_eq!(before.request("cpu"), 4.0);
    }

    #[test]
    fn overhead_is_added_and_a_request_on_the_pod_replaces_its_containers() {
        let runtime = pod_with(json!({"containers": [cpu("2")], "overhead": {"cpu": "250m"}}));
        assert_eq!(runtime.request("cpu"), 2.25);
        let gaudi = json!({"resources": {"requests": {"cpu": "2", "habana.ai/gaudi": "4"}}});
        let whole = pod_with(json!({"containers": [gaudi], "overhead": {"cpu": "250m"},
            "resources": {"requests": {"cpu": "8", "habana.ai/gaudi": "1"}}}));
        assert_eq!(whole.request("cpu"), 8.25);
        // Not a resource a pod can request as a whole.
        assert_eq!(whole.request("habana.ai/gaudi"), 4.0);
    }

    #[test]
    fn quantities_read_as_numbers() {
        use super::cluster::parse_quantity;
        assert_eq!(parse_quantity("8"), 8.0);
        assert_eq!(parse_quantity("63500m"), 63.5);
        assert_eq!(parse_quantity("2k"), 2000.0);
        assert_eq!(parse_quantity("4Ki"), 4096.0);
        assert_eq!(parse_quantity("junk"), 0.0);
    }

    #[test]
    fn the_resources_offered_are_hardware_only_well_known_first() {
        let mut odd = node("n2", "8", "160", true, false);
        odd["status"]["allocatable"]["example.com/widget"] = json!("3");
        let nodes: Vec<Node> = parse(vec![node("n1", "8", "160", true, false), odd]);
        let found = resources_on(&nodes);
        let names: Vec<&str> = found.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["habana.ai/gaudi", "cpu", "example.com/widget"]);
        assert_eq!(found[0].total, 16.0);
        assert_eq!(found[0].nodes, 2);
        assert_eq!(found[0].kind, Some(HardwareKind::Accelerator));
        assert_eq!(found[2].kind, None);
    }

    /// A fake API server with the nodes and pods above; it refuses pods
    /// when `pods_forbidden`.
    async fn fake_api(pods_forbidden: bool) -> String {
        counting_api(pods_forbidden, Duration::ZERO).await.0
    }

    /// The same, counting the first pages of pods asked for, each answered
    /// after `delay`. The pods come in two pages.
    async fn counting_api(
        pods_forbidden: bool,
        delay: Duration,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let lists = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = lists.clone();
        let nodes = vec![
            node("n1", "8", "160", true, false),
            node("n2", "8", "160", true, false),
            node("u1", "8", "160", true, false),
            node("n3", "8", "160", true, true),
        ];
        let app = Router::new()
            .route(
                "/api/v1/nodes",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let nodes = nodes.clone();
                    async move {
                        let items: Vec<Value> = match q.get("labelSelector").map(String::as_str) {
                            Some("pool!=user") => nodes
                                .into_iter()
                                .filter(|n| n["metadata"]["labels"]["pool"] != "user")
                                .collect(),
                            _ => nodes,
                        };
                        Json(json!({"items": items, "metadata": {}}))
                    }
                }),
            )
            .route(
                "/api/v1/pods",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let counter = counter.clone();
                    async move {
                        assert!(q["fieldSelector"].contains("status.phase!=Succeeded"));
                        assert_eq!(q["limit"], "500");
                        // The API server would answer with every pod at once.
                        assert!(!q.contains_key("resourceVersion"));
                        let second = q.contains_key("continue");
                        if !second {
                            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            tokio::time::sleep(delay).await;
                        }
                        if pods_forbidden {
                            return (
                                axum::http::StatusCode::FORBIDDEN,
                                Json(json!({"message": "pods is forbidden"})),
                            );
                        }
                        let page = if second {
                            json!({"items": [pod("u1", Some("2"), "4"), pod("n3", Some("8"), "4")],
                               "metadata": {}})
                        } else {
                            json!({"items": [pod("n1", Some("8"), "4"), pod("n2", Some("4"), "4")],
                               "metadata": {"continue": "page-2"}})
                        };
                        (axum::http::StatusCode::OK, Json(page))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), lists)
    }

    fn gaudi_settings(selector: &str) -> ClusterInventorySettings {
        ClusterInventorySettings {
            accelerator: InventorySource {
                source: InventorySourceKind::Kubernetes,
                resource: "habana.ai/gaudi".into(),
                node_selector: selector.into(),
                total: 0,
            },
            cpu: InventorySource {
                source: InventorySourceKind::Fixed,
                total: 512,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn the_cluster_is_read_from_its_nodes_and_pods() {
        let inv = Inventory::with_client(KubeClient::with_base(fake_api(false).await, None));
        let all = inv.read(&gaudi_settings("")).await;
        assert_eq!(all.len(), 2);
        let gaudi = &all[0];
        assert_eq!(gaudi.kind, HardwareKind::Accelerator);
        assert_eq!(
            (
                gaudi.total,
                gaudi.out_of_service,
                gaudi.requested,
                gaudi.nodes
            ),
            (32.0, 8.0, Some(14.0), Some(4))
        );
        assert_eq!(all[1].kind, HardwareKind::Cpu);
        assert_eq!((all[1].total, all[1].requested), (512.0, None));

        let models_only = inv.read(&gaudi_settings("pool!=user")).await;
        assert_eq!(
            (models_only[0].total, models_only[0].requested),
            (24.0, Some(12.0))
        );
    }

    /// A stale reading is served at once while one new one is made, however
    /// many ask; settings just saved are never shown the old ones' figures.
    #[tokio::test]
    async fn a_stale_reading_is_served_while_the_next_is_made() {
        use std::sync::atomic::Ordering;
        let (base, lists) = counting_api(false, Duration::from_millis(300)).await;
        let inv = Inventory::with_client(KubeClient::with_base(base, None));
        let every_node = gaudi_settings("");
        // The first waits for the reading, and the others for the same one.
        let (a, b) = tokio::join!(inv.latest(&every_node, None), inv.latest(&every_node, None));
        assert_eq!(a[0].requested, Some(14.0));
        assert_eq!(a[0].requested_cordoned, 8.0);
        assert_eq!(a, b);
        assert_eq!(lists.load(Ordering::SeqCst), 1);

        inv.cache().last.as_mut().unwrap().at = Instant::now()
            .checked_sub(INVENTORY_TTL)
            .expect("up for a minute");
        let started = Instant::now();
        for _ in 0..5 {
            assert_eq!(inv.latest(&every_node, None).await, a);
        }
        assert!(started.elapsed() < Duration::from_millis(250));
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(lists.load(Ordering::SeqCst), 2);
        assert_eq!(inv.latest(&every_node, None).await, a);
        assert_eq!(lists.load(Ordering::SeqCst), 2);

        let models_only = inv.latest(&gaudi_settings("pool!=user"), None).await;
        assert_eq!(models_only[0].requested, Some(12.0));
        inv.forget();
        assert_eq!(inv.latest(&every_node, None).await, a);
        assert_eq!(lists.load(Ordering::SeqCst), 4);
    }

    /// An API server that does not answer holds nobody up for long, and the
    /// figures that need no reading are there meanwhile.
    #[tokio::test]
    async fn a_first_reading_that_hangs_is_not_waited_for() {
        let (base, _) = counting_api(false, Duration::from_secs(600)).await;
        let inv = Inventory::with_client(KubeClient::with_base(base, None));
        let started = Instant::now();
        let kinds = inv.latest(&gaudi_settings(""), None).await;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(kinds[0].error.as_deref().unwrap().contains("not finished"));
        assert_eq!(kinds[1].total, 512.0);
    }

    /// Replicas pass a reading on, but only for the same settings.
    /// Integration test; runs only when `OBLETH_TEST_REDIS_URL` is set.
    #[tokio::test]
    async fn a_reading_is_shared_between_replicas() {
        use std::sync::atomic::Ordering;
        let Ok(url) = std::env::var("OBLETH_TEST_REDIS_URL") else {
            eprintln!("skipping: set OBLETH_TEST_REDIS_URL to run");
            return;
        };
        let redis = RedisStore::connect(&url).await.unwrap();
        let (base, lists) = counting_api(false, Duration::ZERO).await;
        let replica = || Inventory::with_client(KubeClient::with_base(base.clone(), None));
        // Settings no other run uses.
        let settings = gaudi_settings(&format!("run!={}", uuid::Uuid::new_v4()));
        let first = replica().latest(&settings, Some(&redis)).await;
        assert_eq!(first[0].error, None);
        assert_eq!(replica().latest(&settings, Some(&redis)).await, first);
        assert_eq!(lists.load(Ordering::SeqCst), 1);
        replica().latest(&gaudi_settings(""), Some(&redis)).await;
        assert_eq!(lists.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_refusal_is_reported_as_one_and_the_test_says_what_it_can_read() {
        let inv = Inventory::with_client(KubeClient::with_base(fake_api(true).await, None));
        let test = inv.test(&gaudi_settings("")).await;
        assert!(test.can_read_nodes);
        assert!(!test.can_read_pods);
        assert!(test
            .access_error
            .as_deref()
            .unwrap()
            .contains("list on pods, cluster-wide"));
        assert_eq!(test.resources[0].name, "habana.ai/gaudi");
        assert!(test.kinds[0].forbidden);
        assert!(test.kinds[0].error.is_some());
        // A fixed total needs no access.
        assert_eq!(test.kinds[1].total, 512.0);
    }

    #[tokio::test]
    async fn every_kind_off_reads_nothing() {
        let inv = Inventory::new();
        assert!(inv
            .read(&ClusterInventorySettings::default())
            .await
            .is_empty());
    }
}
