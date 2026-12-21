//! The cluster inventory's reads of the Kubernetes API: the nodes, and the
//! pods placed on them. Only the fields counted are deserialized: of a node,
//! its name, readiness, whether it is cordoned and what it can allocate; of
//! a pod, which node it runs on and what its containers request (no name,
//! namespace, image or environment). Nothing read here is logged.
//!
//! These need `list` on nodes and pods cluster-wide, which capacity
//! discovery never does: the Helm chart grants them only when
//! `obleth.clusterInventory.clusterRead` is on.

use std::collections::HashMap;

use serde::Deserialize;

use crate::capacity_discovery::kube::{KubeClient, ListError};

/// The nodes matching the label `selector` (empty: every node).
pub async fn list_nodes(client: &KubeClient, selector: &str) -> Result<Vec<Node>, ListError> {
    let url =
        |cont: Option<&str>| client.list_url("/api/v1/nodes", &[("labelSelector", selector)], cont);
    client
        .list_all(url, "the nodes", "list on nodes, cluster-wide")
        .await
}

/// The pods placed on a node that have not finished, in every namespace.
pub async fn list_running_pods(client: &KubeClient) -> Result<Vec<Pod>, ListError> {
    let url = |cont: Option<&str>| {
        client.list_url(
            "/api/v1/pods",
            &[(
                "fieldSelector",
                "spec.nodeName!=,status.phase!=Succeeded,status.phase!=Failed",
            )],
            cont,
        )
    };
    client
        .list_all(url, "the pods", "list on pods, cluster-wide")
        .await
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
        self.spec.unschedulable != Some(true)
            && self
                .status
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
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Container {
    #[serde(default)]
    pub resources: Resources,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Resources {
    #[serde(default, deserialize_with = "null_as_empty_map")]
    pub requests: HashMap<String, String>,
    #[serde(default, deserialize_with = "null_as_empty_map")]
    pub limits: HashMap<String, String>,
}

impl Container {
    /// What it requests of `resource`: its request, else its limit (an
    /// extended resource set only as a limit is requested at that limit).
    fn request(&self, resource: &str) -> f64 {
        let r = &self.resources;
        r.requests
            .get(resource)
            .or_else(|| r.limits.get(resource))
            .map_or(0.0, |q| parse_quantity(q))
    }
}

impl Pod {
    /// What it holds of `resource` on its node, as the scheduler counts it:
    /// its containers' requests added up, or its largest init container's
    /// when that is more (init containers run one at a time, before them).
    pub fn request(&self, resource: &str) -> f64 {
        let running: f64 = self
            .spec
            .containers
            .iter()
            .map(|c| c.request(resource))
            .sum();
        let init = self
            .spec
            .init_containers
            .iter()
            .map(|c| c.request(resource))
            .fold(0.0, f64::max);
        running.max(init)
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
