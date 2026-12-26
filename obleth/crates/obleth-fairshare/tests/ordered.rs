//! The tests of several gateways once more, with one order for all of them
//! ([`common::ordered`]).

// Each file brings its own copy of `common`, as it does by itself.
#![allow(clippy::duplicate_mod)]

#[path = "background.rs"]
mod background;
#[path = "cluster_view.rs"]
mod cluster_view;
#[path = "session_affinity.rs"]
mod session_affinity;
#[path = "shared_slots.rs"]
mod shared_slots;

/// These copies ask the order, and make no claims.
#[tokio::test]
async fn the_copies_run_through_the_order() {
    use obleth_config::FairshareAlgorithm::Hierarchical;
    use obleth_fairshare::{AdmitRequest, InMemoryCluster, SharedSlotsConfig};
    use std::sync::atomic::Ordering;

    let cluster = InMemoryCluster::new();
    let config = SharedSlotsConfig::default();
    let fleet = background::common::fleet(&cluster, 2, 8, Hierarchical, &config);
    for fs in &fleet {
        let request = AdmitRequest::new(uuid::Uuid::new_v4(), "m", 1);
        assert!(fs.admit(request).await.is_some());
        assert!(fs.stats().order.on.load(Ordering::Relaxed));
    }
    assert!(cluster.calls().order.load(Ordering::Relaxed) >= 4);
    assert_eq!(cluster.calls().acquire.load(Ordering::Relaxed), 0);
}
