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
//! Readings are cached for [`INVENTORY_TTL`]; a save drops the cache.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use obleth_config::{
    known_resource_kind, ClusterInventorySettings, HardwareKind, InventorySource,
    InventorySourceKind,
};
use serde::Serialize;
use utoipa::ToSchema;

use crate::capacity_discovery::kube::{KubeClient, ListError};

pub mod cluster;

use cluster::{list_nodes, list_running_pods, Node, Pod};

/// How long a reading is reused.
pub const INVENTORY_TTL: Duration = Duration::from_secs(30);

/// Node resources that are never hardware a model is served on.
const NOT_HARDWARE: &[&str] = &["memory", "ephemeral-storage", "pods"];

/// One hardware kind's cluster, as its source reads it.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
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
}

/// Count `resource` on `nodes`: what they have, what of it is on nodes out
/// of service, and what the `pods` on the nodes in service request. Pods on
/// other nodes (not counted, or out of service) are not counted.
pub fn count(resource: &str, nodes: &[Node], pods: &[Pod]) -> Counted {
    let mut c = Counted::default();
    let mut serving: HashSet<&str> = HashSet::new();
    for node in nodes {
        let units = node.allocatable(resource);
        if units <= 0.0 {
            continue;
        }
        c.nodes += 1;
        c.total += units;
        if node.in_service() {
            serving.insert(node.metadata.name.as_str());
        } else {
            c.out_of_service += units;
        }
    }
    c.requested = pods
        .iter()
        .filter(|p| {
            p.spec
                .node_name
                .as_deref()
                .is_some_and(|n| serving.contains(n))
        })
        .map(|p| p.request(resource))
        .sum();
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

/// The gateway's reader of the cluster inventory.
pub struct Inventory {
    client: OnceLock<Result<KubeClient, String>>,
    cache: tokio::sync::Mutex<Option<(Instant, Arc<Vec<HardwareInventory>>)>>,
}

impl Default for Inventory {
    fn default() -> Self {
        Self::new()
    }
}

impl Inventory {
    /// A reader that talks to the cluster the gateway runs in, once a kind
    /// is set to read it.
    pub fn new() -> Self {
        Inventory {
            client: OnceLock::new(),
            cache: tokio::sync::Mutex::new(None),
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

    /// The saved settings' reading, at most [`INVENTORY_TTL`] old. Empty
    /// when every kind is off.
    pub async fn current(&self, store: &obleth_store::Store) -> Arc<Vec<HardwareInventory>> {
        let mut cache = self.cache.lock().await;
        if let Some((at, reading)) = cache.as_ref() {
            if at.elapsed() < INVENTORY_TTL {
                return reading.clone();
            }
        }
        let settings = match store.get_inventory_settings().await {
            Ok(s) => s.unwrap_or_default(),
            Err(e) => {
                tracing::warn!(error = %e, "cluster inventory settings unreadable");
                ClusterInventorySettings::default()
            }
        };
        let reading = Arc::new(self.read(&settings).await);
        *cache = Some((Instant::now(), reading.clone()));
        reading
    }

    /// Drop the cached reading, so the next one uses settings just saved.
    pub async fn forget(&self) {
        *self.cache.lock().await = None;
    }

    /// Read every kind that is not off. Nodes are listed once per selector
    /// and pods once, whatever the number of kinds.
    pub async fn read(&self, settings: &ClusterInventorySettings) -> Vec<HardwareInventory> {
        let mut nodes: HashMap<String, Result<Vec<Node>, ListError>> = HashMap::new();
        let mut pods: Option<Result<Vec<Pod>, ListError>> = None;
        let mut out = Vec::new();
        for (kind, source) in settings.kinds() {
            match source.source {
                InventorySourceKind::Off => {}
                InventorySourceKind::Fixed => out.push(HardwareInventory {
                    kind,
                    source: InventorySourceKind::Fixed,
                    total: source.total as f64,
                    out_of_service: 0.0,
                    requested: None,
                    nodes: None,
                    error: None,
                    forbidden: false,
                }),
                InventorySourceKind::Kubernetes => {
                    out.push(self.read_kind(kind, source, &mut nodes, &mut pods).await)
                }
            }
        }
        out
    }

    async fn read_kind(
        &self,
        kind: HardwareKind,
        source: &InventorySource,
        nodes: &mut HashMap<String, Result<Vec<Node>, ListError>>,
        pods: &mut Option<Result<Vec<Pod>, ListError>>,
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
        if !nodes.contains_key(&selector) {
            let listed = list_nodes(client, &selector).await;
            nodes.insert(selector.clone(), listed);
        }
        let node_list = match &nodes[&selector] {
            Ok(n) => n,
            Err(e) => return HardwareInventory::failed(kind, e),
        };
        if pods.is_none() {
            *pods = Some(list_running_pods(client).await);
        }
        let pod_list = match pods.as_ref().expect("listed above") {
            Ok(p) => p,
            Err(e) => return HardwareInventory::failed(kind, e),
        };
        let c = count(source.resource.trim(), node_list, pod_list);
        HardwareInventory {
            kind,
            source: InventorySourceKind::Kubernetes,
            total: c.total,
            out_of_service: c.out_of_service,
            requested: Some(c.requested),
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
        let nodes = list_nodes(client, "").await;
        let pods = list_running_pods(client).await;
        let access_error = [nodes.as_ref().err(), pods.as_ref().err()]
            .into_iter()
            .flatten()
            .next()
            .map(|e| e.message.clone());
        InventoryTest {
            kubernetes_unavailable: None,
            can_read_nodes: nodes.is_ok(),
            can_read_pods: pods.is_ok(),
            access_error,
            resources: nodes.as_deref().map(resources_on).unwrap_or_default(),
            kinds: self.read(settings).await,
        }
    }
}

#[cfg(test)]
mod tests {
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
            pod("n3", Some("8"), "1"), // on a cordoned node: out of service already
            pod("n5", None, "4"),
        ]);
        let c = count("habana.ai/gaudi", &nodes, &pods);
        assert_eq!(
            c,
            Counted {
                nodes: 4,
                total: 32.0,
                out_of_service: 16.0,
                requested: 10.0
            }
        );
        let cpu = count("cpu", &nodes, &pods);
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
                get(move |Query(q): Query<HashMap<String, String>>| async move {
                    assert!(q["fieldSelector"].contains("status.phase!=Succeeded"));
                    if pods_forbidden {
                        return (
                            axum::http::StatusCode::FORBIDDEN,
                            Json(json!({"message": "pods is forbidden"})),
                        );
                    }
                    (
                        axum::http::StatusCode::OK,
                        Json(json!({"items": [
                            pod("n1", Some("8"), "4"), pod("n2", Some("4"), "4"),
                            pod("u1", Some("2"), "4"), pod("n3", Some("8"), "4")
                        ], "metadata": {}})),
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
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
