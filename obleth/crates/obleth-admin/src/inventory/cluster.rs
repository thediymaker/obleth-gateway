//! The cluster inventory's reads of the Kubernetes API: the nodes, and the
//! pods placed on them. Only the fields counted are deserialized: of a node,
//! its name, readiness, whether it is cordoned and what it can allocate; of
//! a pod, which node it runs on and what it requests (no name, namespace,
//! image or environment). Pods are added up per node page by page and never
//! held whole. Nothing read here is logged.
//!
//! These need `list` on nodes and pods cluster-wide, which capacity
//! discovery never does: the Helm chart grants them only when
//! `obleth.clusterInventory.clusterRead` is on. The permission is wider than
//! this use of it: whoever has the gateway's token can read every pod's spec,
//! environment values written into it included.

use std::collections::HashMap;

use serde::Deserialize;

use crate::capacity_discovery::kube::{KubeClient, ListError};

/// The nodes matching the label `selector` (empty: every node).
pub async fn list_nodes(client: &KubeClient, selector: &str) -> Result<Vec<Node>, ListError> {
    let url = |cont: Option<&str>| {
        client.paged_url("/api/v1/nodes", &[("labelSelector", selector)], cont)
    };
    client
        .list_all(url, "the nodes", "list on nodes, cluster-wide")
        .await
}

/// What the pods on each node request, by node and then resource.
pub type NodeRequests = HashMap<String, HashMap<String, f64>>;

/// Add what `pods` request of `resources` to their nodes' sums.
pub fn add_requests(sums: &mut NodeRequests, resources: &[String], pods: Vec<Pod>) {
    for pod in pods {
        let Some(node) = pod.spec.node_name.as_deref() else {
            continue;
        };
        for resource in resources {
            let units = pod.request(resource);
            if units > 0.0 {
                *sums
                    .entry(node.to_string())
                    .or_default()
                    .entry(resource.clone())
                    .or_default() += units;
            }
        }
    }
}

/// What the pods placed on a node that have not finished, in every
/// namespace, request of `resources`.
pub async fn running_requests(
    client: &KubeClient,
    resources: &[String],
) -> Result<NodeRequests, ListError> {
    let url = |cont: Option<&str>| {
        client.paged_url(
            "/api/v1/pods",
            &[(
                "fieldSelector",
                "spec.nodeName!=,status.phase!=Succeeded,status.phase!=Failed",
            )],
            cont,
        )
    };
    let mut sums = NodeRequests::new();
    client
        .each_page(url, "the pods", "list on pods, cluster-wide", |pods| {
            add_requests(&mut sums, resources, pods)
        })
        .await?;
    Ok(sums)
}

fn null_as_empty<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(d)?.unwrap_or_default())
}

fn null_as_empty_map<'de, D>(d: D) -> Result<HashMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<HashMap<String, String>>::deserialize(d)?.unwrap_or_default())
}

/// The parts of a node the inventory reads.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Node {
    #[serde(default)]
    pub spec: NodeSpec,
    #[serde(default)]
    pub status: NodeStatus,
    #[serde(default)]
    pub metadata: ObjectName,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ObjectName {
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct NodeSpec {
    /// Cordoned.
    #[serde(default)]
    pub unschedulable: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct NodeStatus {
    #[serde(default, deserialize_with = "null_as_empty_map")]
    pub allocatable: HashMap<String, String>,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub conditions: Vec<NodeCondition>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct NodeCondition {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub status: String,
}

impl Node {
    /// Takes new work: `Ready` and not cordoned.
    pub fn in_service(&self) -> bool {
        self.spec.unschedulable != Some(true) && self.ready()
    }

    /// `Ready`, cordoned or not: what runs on it still does.
    pub fn ready(&self) -> bool {
        self.status
            .conditions
            .iter()
            .any(|c| c.kind == "Ready" && c.status == "True")
    }

    /// How much of `resource` it can allocate; 0 when it has none.
    pub fn allocatable(&self, resource: &str) -> f64 {
        self.status
            .allocatable
            .get(resource)
            .map_or(0.0, |q| parse_quantity(q))
    }
}

/// The parts of a pod the cluster inventory reads: where it runs and what
/// its containers request. Nothing that names or describes it.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Pod {
    #[serde(default)]
    pub spec: PodSpec,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PodSpec {
    #[serde(rename = "nodeName", default)]
    pub node_name: Option<String>,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub containers: Vec<Container>,
    #[serde(rename = "initContainers", default, deserialize_with = "null_as_empty")]
    pub init_containers: Vec<Container>,
    /// What the pod's runtime class adds on top.
    #[serde(default, deserialize_with = "null_as_empty_map")]
    pub overhead: HashMap<String, String>,
    /// Pod-level resources, which stand in for the containers' sum.
    #[serde(default)]
    pub resources: Option<Resources>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Container {
    #[serde(default)]
    pub resources: Resources,
    /// `Always` on an init container makes it a sidecar, which keeps running.
    #[serde(rename = "restartPolicy", default)]
    pub restart_policy: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Resources {
    #[serde(default, deserialize_with = "null_as_empty_map")]
    pub requests: HashMap<String, String>,
    #[serde(default, deserialize_with = "null_as_empty_map")]
    pub limits: HashMap<String, String>,
}

impl Resources {
    /// What is requested of `resource`: the request, else the limit (an
    /// extended resource set only as a limit is requested at that limit).
    fn request(&self, resource: &str) -> Option<f64> {
        self.requests
            .get(resource)
            .or_else(|| self.limits.get(resource))
            .map(|q| parse_quantity(q))
    }
}

impl Container {
    fn request(&self, resource: &str) -> f64 {
        self.resources.request(resource).unwrap_or(0.0)
    }

    fn is_sidecar(&self) -> bool {
        self.restart_policy.as_deref() == Some("Always")
    }
}

impl Pod {
    /// What it holds of `resource` on its node, as the scheduler counts it:
    /// the most it needs at any one time, plus its overhead. That is either
    /// its containers with every sidecar, or one of its init containers (they
    /// run one at a time, before the containers) with the sidecars started
    /// before it. For CPU and memory a request on the pod itself replaces
    /// that.
    pub fn request(&self, resource: &str) -> f64 {
        let spec = &self.spec;
        let (mut sidecars, mut most) = (0.0, 0.0f64);
        for init in &spec.init_containers {
            if init.is_sidecar() {
                sidecars += init.request(resource);
                most = most.max(sidecars);
            } else {
                most = most.max(sidecars + init.request(resource));
            }
        }
        let running: f64 = spec.containers.iter().map(|c| c.request(resource)).sum();
        let containers = most.max(running + sidecars);
        let whole_pod = spec
            .resources
            .as_ref()
            .filter(|_| matches!(resource, "cpu" | "memory"))
            .and_then(|r| r.request(resource));
        let overhead = spec
            .overhead
            .get(resource)
            .map_or(0.0, |q| parse_quantity(q));
        whole_pod.unwrap_or(containers) + overhead
    }
}

/// A Kubernetes quantity as a number: `8`, `63500m` (63.5), `2k`, `4Ki`.
/// Anything unreadable is 0.
pub fn parse_quantity(q: &str) -> f64 {
    let q = q.trim();
    let (number, scale) = [
        ("Ki", 1024f64),
        ("Mi", 1024f64.powi(2)),
        ("Gi", 1024f64.powi(3)),
        ("Ti", 1024f64.powi(4)),
        ("m", 1e-3),
        ("k", 1e3),
        ("M", 1e6),
        ("G", 1e9),
        ("T", 1e12),
    ]
    .iter()
    .find_map(|(suffix, scale)| q.strip_suffix(suffix).map(|n| (n, *scale)))
    .unwrap_or((q, 1.0));
    number.parse::<f64>().map_or(0.0, |n| n * scale)
}
