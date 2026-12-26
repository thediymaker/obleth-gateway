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
