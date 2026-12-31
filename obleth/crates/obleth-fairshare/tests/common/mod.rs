//! Several gateways in one process, with or without one order for all.
#![allow(dead_code)] // Each test file uses its part.

use std::sync::Arc;
use std::time::Duration;

use obleth_config::FairshareAlgorithm;
use obleth_fairshare::{FairShare, InMemoryCluster, SharedSlotsConfig, StaticCapacity};

pub mod network;

/// Whether this copy of the tests runs with the shared order: the test files
/// are compiled once by themselves and once as modules of `ordered.rs`.
pub fn ordered() -> bool {
    module_path!().starts_with("ordered::")
}

/// `n` schedulers sharing `cluster`, each told that all of them are live and
/// hearing of slots that come free elsewhere.
pub fn fleet(
    cluster: &InMemoryCluster,
    n: usize,
    ceiling: usize,
    algorithm: FairshareAlgorithm,
    config: &SharedSlotsConfig,
) -> Vec<FairShare> {
    let one = |i: usize| {
        let fs = FairShare::start(Arc::new(StaticCapacity::new(ceiling)), algorithm, 32);
        connect(cluster, &fs, &format!("gw-{i}"), n, algorithm, config);
        fs
    };
    (0..n).map(one).collect()
}

/// Connect `fs` to `cluster` as `instance`, one of `n`.
pub fn connect(
    cluster: &InMemoryCluster,
    fs: &FairShare,
    instance: &str,
    n: usize,
    algorithm: FairshareAlgorithm,
    config: &SharedSlotsConfig,
) {
    let config = SharedSlotsConfig {
        shared_order: ordered() || config.shared_order,
        order_rest: Duration::from_millis(300),
        ..config.clone()
    };
    let ordered = config.shared_order;
    fs.enable_shared_slots(Arc::new(cluster.gateway(instance)), config);
    if ordered {
        cluster.join_order(instance, algorithm, fs);
    }
    fs.set_fleet(n, ordered);
    cluster.subscribe(fs);
}
